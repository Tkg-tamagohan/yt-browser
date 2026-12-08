-- wheel.lua: 一時停止中はコマ送り、再生中は音量（設計書 §4.2 / 仕様決定 D）
-- 音量の変化量は script-opts の wheel-volume_delta（設定キー wheel.volume_delta）で上書きできる
local options = { volume_delta = 2 }
require("mp.options").read_options(options, "wheel")

-- コマ送りの無音化（FR-22、仕様決定 AO）。mpv はステップ実行時に短い音声
-- 断片を出しうるため、mute=yes の窓で包み、タイマーで元の状態へ復帰する。
-- 連続ステップでは最初に捕捉したミュート値で復帰し、窓の途中でユーザーが
-- ミュートを切り替えた場合は開始時の値で上書きされる（既知の制約）。
local STEP_UNMUTE_DELAY = 0.15
local saved_mute = nil
local unmute_timer = nil

-- mpv の frame-step（既定 play モード）は次フレーム表示完了まで一時的に
-- pause=false へ遷移してから pause=true へ戻る。一時停止中の連続ホイール
-- 操作で後続ノッチが pause=false と誤認して音量変更へ流れないよう、
-- ステップ実行中の間だけ stepping を立てて保護する。
local STEP_STATE_TIMEOUT = 1.0
local STEP_POLL_INTERVAL = 0.05
local stepping = false
local step_from_paused = false
local step_seq = 0
local fenced_seq = 0
local step_deadline = 0
local step_timer = nil

local function clear_stepping()
  stepping = false
  step_from_paused = false
  step_deadline = 0
  if step_timer ~= nil then
    step_timer:kill()
    step_timer = nil
  end
end

-- ステップ完了で mpv が pause=true へ戻ったら即座に stepping を解除する。
-- 遅延配送された古い pause=true 通知で進行中の新ステップを誤解除しないよう、
-- 現在の pause プロパティ値も確認する。
mp.observe_property("pause", "bool", function(_, paused)
  if paused and stepping and mp.get_property_bool("pause") then
    clear_stepping()
  end
end)

-- FIFO 同一イベントキュー上の自己宛フェンスで、直前の frame-back-step 等に
-- 由来する古い seek 通知と、ステップ開始後に割り込んだ後発 seek を区別する。
mp.register_script_message("_yb_step_fence", function(seq_str)
  local seq = tonumber(seq_str)
  if seq ~= nil and seq > fenced_seq then
    fenced_seq = seq
  end
end)

mp.register_event("seek", function()
  if not stepping or fenced_seq < step_seq then
    return
  end
  -- 一時停止起点のステップ中に後発シークが割り込むと mpv は pause=false のまま
  -- step_frames を 0 にリセットするため、一時停止状態を復元してから解除する。
  if step_from_paused and not mp.get_property_bool("pause") then
    mp.set_property_bool("pause", true)
  end
  clear_stepping()
end)

mp.register_event("end-file", clear_stepping)
mp.register_event("file-loaded", clear_stepping)

local function silent_step(cmd)
  -- アイドル状態や映像出力チェーン不在（--vid=no / 音声のみ再生等）では
  -- frame-step / frame-back-step が無作用で pause=false のまま返るため早期終了する。
  if mp.get_property_number("frame-drop-count") == nil then
    clear_stepping()
    return
  end
  -- EOF 終端待機中（--keep-open=yes）の順送りは進めるフレームがなく、
  -- pause=false への一瞬の遷移で連続ノッチが音量変更へ漏れるため早期終了する。
  if cmd == "frame-step" and mp.get_property_bool("eof-reached") then
    if mp.get_property_bool("pause") then
      clear_stepping()
    end
    return
  end

  local was_paused = mp.get_property_bool("pause")
  local can_enter_stepping = (cmd == "frame-step") or stepping
  local next_from_paused = step_from_paused or was_paused

  if saved_mute == nil then
    saved_mute = mp.get_property_bool("mute") or false
  end
  mp.set_property_bool("mute", true)
  local ok = mp.command(cmd)
  if not ok or not can_enter_stepping or mp.get_property_bool("pause") or mp.get_property_bool("eof-reached") then
    clear_stepping()
  else
    stepping = true
    step_from_paused = next_from_paused
    step_seq = step_seq + 1
    mp.commandv("script-message-to", mp.get_script_name(), "_yb_step_fence", tostring(step_seq))
    step_deadline = mp.get_time() + STEP_STATE_TIMEOUT
    -- 1ms 未満で pause: true -> false -> true が完結して observe_property が
    -- 統合された場合でも取りこぼさないよう、stepping 中だけ軽量に再確認する。
    if step_timer == nil then
      step_timer = mp.add_periodic_timer(STEP_POLL_INTERVAL, function()
        if not stepping or mp.get_property_bool("pause") or mp.get_time() >= step_deadline then
          clear_stepping()
        end
      end)
    end
  end
  if unmute_timer ~= nil then
    unmute_timer:kill()
  end
  unmute_timer = mp.add_timeout(STEP_UNMUTE_DELAY, function()
    unmute_timer = nil
    if saved_mute ~= nil then
      mp.set_property_bool("mute", saved_mute)
      saved_mute = nil
    end
  end)
end

local function wheel(ev, paused_cmd, playing_delta)
  -- マウスホイールのノッチは複合バインドで press として届く（down が来るバックエンドも一応許容）
  if ev.event ~= "press" and ev.event ~= "down" then return end
  if mp.get_property_bool("pause") or stepping then
    silent_step(paused_cmd)
  else
    mp.commandv("add", "volume", playing_delta)
  end
end

mp.add_key_binding("WHEEL_UP",   "yb_wheel_up",   function(e) wheel(e, "frame-step",       options.volume_delta) end, {complex=true})
mp.add_key_binding("WHEEL_DOWN", "yb_wheel_down", function(e) wheel(e, "frame-back-step", -options.volume_delta) end, {complex=true})

-- mpv 標準の , / . キーバインドを上書きし、mpv 窓上のキー操作も無音化の対象に含める
mp.add_key_binding(",", "yb_frame_back_step_key", function() silent_step("frame-back-step") end)
mp.add_key_binding(".", "yb_frame_step_key",      function() silent_step("frame-step") end)

-- アプリ側 UI（player_control）からの委譲経路。同じラッパで実行して二重実装を避ける
mp.register_script_message("yb_frame_step",      function() silent_step("frame-step") end)
mp.register_script_message("yb_frame_back_step", function() silent_step("frame-back-step") end)
