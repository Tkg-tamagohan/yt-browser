# 実機と手動の検証および Devin 引き継ぎ手順書

Phase 82（Step 1）から Phase 85（Step 2c）および Phase 88 から Phase 96 までの実装（ならびに Phase 75 の診断エクスポートと通知履歴の再検証）に対し、自動テストでは覆えない実機と手動の検証項目および環境別の引き継ぎ条件を定める。
CI と事前検証コマンド（`cargo test` や `pnpm test`、ドキュメント整合性チェック）はコード修正時点で通過している。
この文書は、WebView2 実画面、ブラウザ拡張機能、ローカル IPC、mpv 実再生など未実施の動作検証を後続作業へ引き継ぐために用いる。

## 作業環境別の検証可否

| 検証領域 | Windows 実機 / Windows セッション | Devin Cloud（Linux VM） | 備考 |
|---|---|---|---|
| 自動ゲート（Rust、フロント、文書、Dry-run） | 可 | 可 | コミット前後の基準ゲート |
| WebView2 CDP スモーク（[e2e_smoke.py](../scripts/e2e_smoke.py)） | 可 | 不可 | Windows WebView2 専用のため Linux WebKitGTK は対象外 |
| Tauri 実ウィンドウでの UI 操作と目視確認 | 可 | 条件付き | Linux はディスプレイ環境（Xvfb 等）がある場合のみ |
| Chrome / Edge 拡張機能とローカル IPC 往復 | 可 | 条件付き | Linux はブラウザ導入済みかつ表示環境がある場合のみ |
| mpv 実再生と画質切替および残留プロセス確認 | 可 | 不可相当 | 音声デバイスや実動画ストリーム環境が必要 |

Devin Cloud（Linux VM）を主環境として作業する場合は、Linux 側で再現できる事前確認とビルド確認までを実施する。
WebView2 CDP スモークや Windows 拡張機能連携は、Windows 子セッションまたはユーザー実機へ切り出して確認する。
環境制約で実施できない項目は推測で合格にせず、「未検証」として理由を記録する。

## 環境分離と事前注意

開発環境や本番インストーラ済み環境が同居している端末では、以下の競合とパス固定仕様に注意する。

### 1. Named Pipe 名の本番と開発での共有（Windows）

[native_host.rs](../src-tauri/src/native_host.rs) の `LOCAL_IPC_PIPE` は `\\.\pipe\io.github.tkg-tamagohan.yt-browser-nm-ipc` 固定となっている。
[e2e_dev.py](../scripts/e2e_dev.py) は Tauri の `identifier` を `io.github.tkg-tamagohan.yt-browser-dev` へ切り替えて WebView2 データディレクトリを分離するが、パイプ名は分離されない。
本番の `yt-browser` が起動中だと、Chrome や Edge 拡張機能からのローカル IPC が本番アプリ側へ届く場合がある。
IPC 検証の前に、本番アプリとトレイ常駐やバックグラウンドプロセスをすべて終了させる。

### 2. ホストモードが参照するデータディレクトリの固定仕様

`native_host.rs` の `app_data_dir()` は本番識別子 `io.github.tkg-tamagohan.yt-browser` を固定で参照する（Windows は `%APPDATA%\io.github.tkg-tamagohan.yt-browser`、Linux は `$XDG_DATA_HOME` または `~/.local/share` 配下）。
このためホストモードのプレイリスト取得（`list_playlists`）は、`-dev` 用 DB の配下ではなく本番データディレクトリ配下の `yt-browser.db` を読み取る（busy timeout `5000ms`）。
Linux ではローカル IPC の Unix ドメインソケットも本番データディレクトリ配下の `native-ipc.sock` となるため、`--identifier` を `-dev` へ変えた起動ではホスト側とソケット位置が噛み合わない。
Linux でソケット IPC を実機検証する場合は、`--identifier` 上書きなしの `pnpm tauri dev` または通常ビルドバイナリを使用する。

### 3. `YB_DEV_NO_NM=1` と `--no-suppress-nm` の使い分け

[e2e_dev.py](../scripts/e2e_dev.py) は既定で `YB_DEV_NO_NM=1` を設定し、debug ビルド時のみ Native Messaging の自動登録を抑止する（ログ出力は `YB_DEV_NO_NM=1 のため Native Messaging 登録を省略する`）。
UI のみの確認時は既定のまま起動し、本番レジストリやマニフェスト書き換えを防ぐ。
開発ビルドでブラウザ拡張機能と Native Messaging を実際に結ぶときだけ `--no-suppress-nm` を付けて起動し、検証後は本番状態へ戻す。
プロファイル分離とレジストリ後片付けの詳細手順は [yt-browser-windows-cdp-testing](../.devin/skills/yt-browser-windows-cdp-testing/SKILL.md) に従う。

### 4. コールドスタート直接起動（`try_spawn_binary`）における `devUrl` 要件

`src-tauri/tauri.conf.json` は `"devUrl": "http://localhost:1420"` を定義している。
開発版バイナリ（`target/debug/yt-browser.exe` 等）がホスト第 2 段の `try_spawn_binary` によりブラウザから直接起動される際、別プロセスで `pnpm dev`（Vite サーバー）が動いていないと WebView が空白になる。
コールドスタートの起動確認は、`pnpm dev` を別ターミナルで立ち上げた状態で行うか、`pnpm tauri build` でフロントエンドを同梱したバイナリを作成して実施する。

### 5. 拡張機能の固定識別子と Native Messaging 登録先

[extension/manifest.json](../extension/manifest.json)（MV3、version `0.3.0`、名称 `yt-browser opener`）の固定 ID は `hmfhiknpeefgjdmkjoofahdpkflfnkdl` である。
Windows の登録先レジストリは `HKCU\Software\Google\Chrome\NativeMessagingHosts\io.github.tkg_tamagohan.yt_browser`（`Microsoft\Edge` と `Chromium` も同構成）であり、`%APPDATA%\<app_data_dir>\native-messaging\io.github.tkg_tamagohan.yt_browser.json` を指す。
Linux はユーザー構成ディレクトリ配下の `google-chrome`（必須）、`microsoft-edge`（存在時）、`chromium`（存在時）それぞれの `NativeMessagingHosts/io.github.tkg_tamagohan.yt_browser.json` へ書き出される。

## 事前確認コマンド

実機検証の前段として、検証対象ブランチ上で以下の基準チェックを通しておく。
Windows PowerShell 5.1 では文字化けとエンコーディングエラーを防ぐため `$env:PYTHONUTF8="1"` と `$env:PYTHONIOENCODING="utf-8"` を設定し、ワイルドカード展開が効かない `py_compile` には `(Get-ChildItem scripts\*.py).FullName` で展開済みパスを渡す。
`cargo test --locked --lib` では Common Controls v6 マニフェストを埋め込むため `CARGO_ENCODED_RUSTFLAGS` を付与し、直後に環境変数を解除してから `--bin yt-browser` と `--doc` を個別に実行する（残すと `CVT1100` リソース重複で失敗する）。
また `pnpm` は実行ポリシー回避のため `pnpm.cmd` で呼び出し、Windows SDK（`signtool.exe`）が入っていない環境では `scripts\test_windows_signing_ci.ps1` を対象外として扱う。
詳細と最新のコマンド規則は [yt-browser-pre-push-verification](../.devin/skills/yt-browser-pre-push-verification/SKILL.md) に従う。

```powershell
$env:PYTHONUTF8="1"; $env:PYTHONIOENCODING="utf-8"
python -m py_compile (Get-ChildItem scripts\*.py).FullName; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
python -m unittest discover -s scripts -p "test_*.py" -v; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
python scripts/check_docs_consistency.py; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
python scripts/bump_version.py --check; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
python scripts/e2e_dev.py --dry-run
```

```powershell
Set-Location src-tauri
cargo fmt --check; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo clippy --locked --all-targets -- -D warnings; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$sep = [char]0x1f
$env:CARGO_ENCODED_RUSTFLAGS = "-Clink-arg=/MANIFEST:EMBED${sep}-Clink-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
cargo test --locked --lib; $rc = $LASTEXITCODE
Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
if ($rc -ne 0) { exit $rc }
cargo test --locked --bin yt-browser; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo test --locked --doc; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Set-Location ..
pnpm.cmd check; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
pnpm.cmd test; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
pnpm.cmd build; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$signtool = Get-ChildItem 'C:\Program Files (x86)\Windows Kits\10\bin' -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue | Where-Object { $_.FullName -like '*\x64\signtool.exe' } | Select-Object -First 1
if ($signtool) {
  & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File 'scripts\test_windows_signing_ci.ps1'; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} else {
  Write-Host 'signtool.exe が見つからないため署名スクリプト検証を省略します'
}
```

Windows 環境で WebView2 CDP スモークを実行する手順は [scripts/README.md](../scripts/README.md) を参照する。

## 実機検証チェックリスト

各項目は `PASS`、`FAIL`、`BLOCKED`（環境制約で未実施）のいずれかで判定し、証跡となるコマンド出力または操作結果の記録を残す。

### 共通スモーク

#### `V-01`: Windows WebView2 CDP スモーク

対象は [e2e_dev.py](../scripts/e2e_dev.py) と [e2e_smoke.py](../scripts/e2e_smoke.py) である。
手順として、本番競合がない状態で `e2e_dev.py` 経由の dev インスタンスを起動し、CDP ポートに対して `e2e_smoke.py` を流す。
期待結果は、全スモーク項目が失敗なく完了し、開発サーバー終了後に一時ファイルや不正プロセスが残らないことである。

### Step 1（Phase 82: P0 安定化修正とリーク解消）

#### `V-02`: プレイヤー操作失敗時の選択値ロールバック

対象は `src/lib/PlayerCards.svelte` である。
手順として、動画を再生しているプレイヤーカードで、`画質`、`音声出力`、`字幕` の切替と `終了` の通常動作を確認したあと、mpv 側でコマンド失敗が起きる状況（終了直前の操作や無効値相当）を発生させる。
期待結果として、正常時は各設定が反映され、操作失敗時は `<select>` の表示値が操作前の値へ戻ること。
あわせて、失敗した画質指定が次回以降のオーバーライドとして記憶されないことも確認する。

#### `V-03`: `ui.shortcuts` と非表示行スキップ

対象は `src/lib/shortcuts-logic.ts` と `src/lib/shortcuts.svelte.ts` である。
手順として、`設定` 画面の `ショートカット` で `キーボードショートカットを有効にする` をオンにし、ライブラリ一覧で絞り込み検索をかけて非表示行が発生した状態にする。
そのうえで `j`、`k`、`ArrowDown`、`ArrowUp`、`Enter`、`a`、`q` を押下する。
期待結果は、選択枠 `[data-shortcut-selected]` が可視行 `li.vr[data-video-id]` のみを移動し、フィルタで隠れた行へ飛ばないこと（自動テスト `KS-07` の実画面補完）である。

#### `V-04`: コンテキストメニュー共有化と多重開閉抑止

対象は `src/lib/VideoActions.svelte`、`src/lib/VideoContextMenu.svelte`、`src/lib/VideoActionsMenu.svelte` である。
手順として、動画行の右クリックと `プレイリストに追加`（`＋`）ボタンを連続で別々の行に対してクリックし、さらにメニュー外クリック（`pointerdown`）、`Escape` キー、別ルートへの画面遷移を試す。
期待結果は、画面上で同時に 1 つのメニューしか開かず、外クリック、Esc キー、画面遷移のいずれでもメニューが確実に閉じることである。

#### `V-05`: 設定全項目読み取り、一括画質適用、mpv プロセス終了安全性

対象は `src/routes/settings/+page.svelte`、`src-tauri/src/mpv/devices.rs`、`src-tauri/src/lib.rs` である。
手順として、複数のプレイヤーを起動した状態で `設定` 画面を開き、既定画質を変更して `保存` を押す。
さらに音声出力デバイスの再取得を試したあと、アプリウィンドウを閉じて終了する。
期待結果として、既定画質変更時に `再生中の <count> 台へ適用しました` 通知（一部失敗時は失敗件数通知）が破綻なく表示され、アプリ終了後（`RunEvent::Exit`）にバックグラウンドの `mpv` プロセスがタスク一覧へ残らないこと。

#### `V-06`: `YB_DEV_NO_NM=1` 起動時の本番レジストリ非破壊

対象は `src-tauri/src/lib.rs` と [e2e_dev.py](../scripts/e2e_dev.py) である。
手順として、Windows で本番 `HKCU\Software\Classes\yt-browser\shell\open\command` と Native Messaging ホストの JSON パスを控えておき、オプションなしの `python scripts/e2e_dev.py`（`YB_DEV_NO_NM=1` 付与）を起動して終了する。
期待結果として、debug ログに `YB_DEV_NO_NM=1 のため Native Messaging 登録を省略する` が出力され、終了後も本番側のカスタムスキームと Native Messaging 登録先が書き換わっていないこと。

### Step 2a（Phase 83: 応答性改善、DB ロック対策、拡張機能の耐障害性）

#### `V-07`: 拡張機能の 5000ms タイムアウトとタブ単位エラー表示

対象は `extension/background.js`、`extension/popup.html`、`extension/popup.js` である。
手順 1 として、YouTube の動画ページで拡張ポップアップを開き、`yt-browser で開く`、`再生位置を引き継いで開く`、`キューに追加`、プレイリスト選択 `<select id="plSelect">`、`プレイリストへ追加`、およびページ上の右クリックメニュー（`yt-browser で開く`、`yt-browser のキューに追加`）を実行する。
手順 2 として、ホストが応答しない状態（ホストバイナリ無効化やテスト用遅延等）で実行し、別タブへの切り替えと対象タブでの再実行を行う。
期待結果 1 は、ポップアップ上でプレイリストが `プレイリストを取得中…` の後に実データへ切り替わり（取得不可時は `プレイリストを取得できません`、0 件時は `プレイリストがありません`）、各起動操作が成功することである。
期待結果 2 は、応答不能時に約 `5000ms`（`NATIVE_TIMEOUT_MS`）でタイムアウトし、`#statusMsg` やツールチップ（`前回の失敗:`）、対象タブ限定の赤い `"!"` バッジが表示されることである。
あわせて、別タブにはバッジが出ず、問題解消後に同じタブで操作が成功するとバッジとエラー表示が消えること。

#### `V-08`: 検索、履歴、再開位置ヒントのデバウンスと世代管理

対象は `src/lib/library-page.svelte.ts` と `src/routes/+page.svelte` である。
手順として、ライブラリ検索欄および履歴検索欄に素早く連続して文字列の入力と消去を行う。
さらに開く画面の URL 欄へ、視聴履歴のある動画 URL と別 URL を連続して貼り替える。
期待結果として、`180ms` デバウンスと世代管理により古い検索結果で画面が上書きされないこと。
開く画面の `前回 {position} まで視聴` ヒントも、`150ms` デバウンス後に最新の入力 URL に対応した表示へ落ち着くこと。

#### `V-09`: 初期セットアップ完了と大量件数時の操作性

対象は `src/routes/+page.svelte` とライブラリ一覧である。
手順として、`初期セットアップ` が表示される状態（新規プロファイル等）で `はじめる` からセットアップを完了させる。
さらに登録動画や履歴が多い環境で、一覧のスクロールとフィルタ操作を行う。
期待結果として、初期セットアップ後に通常画面へ遷移して操作でき、一覧スクロールやフィルタ入力で顕著な引っかかりや表示崩れが起きないこと。

### Step 2b（Phase 84: 構造整理と DX 改善）

#### `V-10`: メニュー経路統一と設定通知の重複抑止

対象は `src/lib/video-actions.svelte.ts` と `src/routes/settings/+page.svelte` である。
手順として、行の `＋` ボタン経由と右クリックメニュー経由の双方でプレイリスト追加を試し、また設定画面で同じ操作を連続して実行して通知の出方を見る。
期待結果として、どちらのメニュー経路でも同一の追加挙動となり、同一文言の通知が多重に残らず単一タイマーで自然に消えること。

### Step 2c（Phase 85: Native Messaging ローカル IPC 化）

#### `V-11`: ウォームスタート（起動中アプリへのローカル IPC 即時配送）

対象は `src-tauri/src/native_host.rs` と `src-tauri/src/lib.rs` である。
手順として、本番競合を止めた状態で対象バージョンの `yt-browser` を起動したままにし、Chrome または Edge の拡張機能から `yt-browser で開く`、`再生位置を引き継いで開く`、`キューに追加`、およびプレイリスト取得を実行する。
Windows は `--no-suppress-nm` 付き開発版またはビルド版、Linux はソケットパス制約を踏まえた通常起動を使う。
期待結果として、新規アプリプロセスが二重起動されず、既存の `yt-browser` ウィンドウへ即座に URL が届いて再生やキュー追加が動き、拡張機能側もタイムアウトやハングを起こさないこと。

#### `V-12`: コールドスタート（未起動時フォールバックと標準出力ハング防止）

対象は `native_host.rs` の `deliver_scheme_url_with`（`DB-NM-17` 相当の 3 段配送）である。
手順として、`yt-browser` 本体を完全に終了した状態で Chrome または Edge に Native Messaging ホストが対象バイナリを指すよう登録し、拡張機能から `yt-browser で開く` を押す（開発バイナリ直起動の場合は `devUrl` 1420 の Vite サーバーを別起動しておくか同梱ビルドを用いる）。
期待結果として、第 1 段ローカル IPC 不達後に第 2 段 `try_spawn_binary` がアプリを新規起動し、子プロセスへ引き継がれた `Stdio::null()` により Chrome 側の stdout 待機が詰まらず応答が返ること。
アプリ立ち上がり後に渡された URL の動画が読み込まれることも確認する。

### Phase 88〜97（未検証受け入れ項目）

#### `V-13`: チャットポップアップの自動クローズ（仮採番）

対象は `src-tauri/src/chat/popup.rs`、`src-tauri/src/chat/poller.rs`、`src-tauri/src/mpv/manager.rs`、`src/lib/SettingsChatPopupSection.svelte` である（Phase 88、FR-93、仕様決定 DV）。
まず設定画面の「チャットポップアップ」節で `chat.popup_close_on_end`（既定 `on`）を切り替え、あわせて `player.close_on_eof`（既定 `off`）を `on` と `off` の両方で試す。
チャットポップアップを開いた状態でライブ配信終了（またはリプレイ遷移）、アーカイブの EOF 終了、手動クローズ、連続再生と `player_switch` による別動画切替を試し、同じ動画を複数プレイヤーで再生した状態での片側終了とリプレイ末尾到達も確認する。
期待結果として、設定変更が再起動なしで即時反映され、`chat.popup_close_on_end=on` のときはライブ終了時と、同じ動画を再生する別窓が残っていない別動画切替時にポップアップが自動クローズすること。
アーカイブ EOF では `player.close_on_eof=on` の場合だけ再生終了としてポップアップが閉じ、`player.close_on_eof=off` の場合は再生窓が残るためポップアップも開いたまま維持されること。
複数プレイヤーが同動画を再生している間の片側終了、リプレイ末尾到達、別動画切替後も元動画の別窓が残っている場合、および `chat.popup_close_on_end=off` 設定時もポップアップが開いたまま維持されることを確認する。

#### `V-14`: `#ops-import-btn` の OS ダイアログ経由インポートと再同期（仮採番）

対象は `src/lib/SettingsOpsSection.svelte`、`src/lib/library-page.svelte.ts`、`src-tauri/src/commands/system.rs`、`src-tauri/src/db/export.rs` である（Phase 89、FR-94、仕様決定 DX）。
既存データを消さない隔離環境で検証する。
`data_export` で書き出したダンプを複製し、チャンネル、カテゴリ、設定、プレイリストの少なくとも 1 件ずつへ現在の DB と異なる差分を入れる。
さらに保護 4 キー（`ytdlp.po_token`、`ytdlp.path`、`mpv.extra_args`、`setup.deps_shown`）には、隔離環境へ保存した現在値と異なるテスト値をダンプ側へ入れておく。
そのうえで、プレイリストから「ここから連続再生」を開始してプレイリストキューを作り、さらに別動画を一時キューへ追加して両方のキューが存在する状態にする。設定画面の `#ops-import-btn` を押し、OS のファイル選択ダイアログ経由でダンプを取り込んで `handleImported` を発火させる。
期待結果として、画面リロードを行わずに DB サイズ表示、カテゴリ一覧、プレイリストキュー一覧が取り込み内容へ再同期され、取り込みで消えたプレイリストに対応する古いプレイリストキューは破棄され、一時キューは残ること。ローカル保護 4 キーの値がダンプ側の内容で上書きされず維持されることも確認する。

#### `V-15`: 再生開始失敗の原因別エラー通知とログフォルダ起動（仮採番）

対象は `src-tauri/src/mpv/error_diag.rs`、`src-tauri/src/commands/diag.rs`、`src/lib/playback-error-logic.ts`、`src/lib/PlayerCards.svelte` である（Phase 90、FR-95、仕様決定 EA）。
`deno` 無効化（JS チャレンジ解決失敗）、配信開始前、オフライン環境など複数の失敗条件を再現して動画を再生し、通知から `/settings?section=deps` への導線を試す。
「ログフォルダを開く」は `unknown` 系の失敗通知でだけ表示されるため、原因不明の失敗条件を再現して通知上にボタンが表示されることを確認し、そのボタンをクリックして導線を検証する。開発者ツールなどから専用コマンド `diag_open_log_dir` を直接呼び出す確認はコマンド単体の補助確認として扱い、トーストのボタン表示とクリック経路の代替にはしない。
期待結果として、失敗原因に応じた 7 カテゴリの通知が 12 秒表示および手動閉じるボタン（`×`）付きで現れて通知履歴へ記録され、`unknown` 系通知の「ログフォルダを開く」クリックで OS のファイルマネージャがアプリログディレクトリを正しく開くこと。

#### `V-16`: フィード画面のライブ中と配信予定の表示および自動追従（仮採番）

対象は `src-tauri/src/innertube/mod.rs`、`src-tauri/src/db/feed.rs`、`src-tauri/src/metaresolve/mod.rs`、`src/routes/feed/+page.svelte`、`src/lib/feed-page-logic.ts` である（Phase 91、FR-96、仕様決定 EB）。
実際のライブ配信中、配信予定（開始時刻ありと時刻未定）、終了済みアーカイブ、プレミア公開を含むチャンネルを購読し、手動「今すぐ更新」、6 種別フィルタ（`live_now` や `upcoming` を含む）、チャンネル別グループ表示、英語 UI 切替を操作する。
さらに配信開始時刻の前後や配信終了直後の定期再確認を待機し、一覧上の並びと状態変化を観察する。
期待結果として、ライブ中項目がフィード上部に固定配置され、バッジと開始時刻（時刻未定時は専用表記）および 6 種別フィルタと英語 UI が正しく機能し、配信開始と終了に合わせて表示状態が自動追従すること。

#### `V-17`: YouTube Data API v3 キー設定、1 unit 接続テスト、秘匿保護（仮採番）

対象は `src-tauri/src/ytapi/mod.rs`、`src-tauri/src/db/export.rs`、`src-tauri/src/diag.rs`、`src/lib/SettingsDepsSection.svelte` である（Phase 92、FR-97、仕様決定 EC）。
`youtube.api_key` が未設定で状態バッジが「未設定」の状態から開始する。設定画面の「依存コマンド」節で有効な実 API キーを入力し、単一 `<input>` の表示切替、保存差分パネルでの `***` マスク表示を確認してからキーを保存する。
保存後に状態バッジが「未設定」から「有効」へ変わることを確認し、`videos.list` 1 unit 接続テストボタンを実行する。続いてデータエクスポート（`data_export`）と診断情報 zip エクスポート（`diag_export`）を実行して出力ファイルの中身を確認する。
期待結果として、接続テストが成功し、データエクスポート JSON に `youtube.api_key` キー自体が含まれないこと。
診断 zip 内の `settings.json` と残りのファイル、およびアプリログでは、API キーの値が `***` へ伏せ字化されていることを別々に判定する。

#### `V-18`: 公式 API 優先のメタ遅延解決、ライブ待機、単発 4 経路とフォールバック（仮採番）

対象は `src-tauri/src/metaresolve/mod.rs`、`src-tauri/src/livewait/mod.rs`、`src-tauri/src/commands/{feed,livewait,queue,search}.rs` である（Phase 93、FR-98、仕様決定 ED）。
有効な API キーを設定した状態で、メタ未解決動画と放送再確認対象、および予約済みライブ待機項目を用意して定期処理や手動操作（概要欄取得、動画メタ解決、チャンネル解決、ライブ待機追加）を実行する。
次に無効な API キーやクォータ上限状態へ切り替えて同じ操作を試す。
期待結果として、正常時は最大 50 件バッチの `videos.list` 照会、ライブ待機巡回、単発 4 経路で公式 API が優先使用され、無効キーや上限到達時は `InnerTube` と `yt-dlp` へエラー中断なく透過フォールバックすること。

#### `V-19`: 公式 API 優先の `@handle` 購読とプレイリスト取り込み（仮採番）

対象は `src-tauri/src/ytapi/mod.rs`、`src-tauri/src/commands/feed.rs`、`src-tauri/src/commands/library.rs` である（Phase 94、FR-99、仕様決定 EE）。
有効な API キーを設定し、かつ `yt-dlp` を一時的に利用不可にした状態で実在する `@handle` のチャンネル購読、存在しない `@handle` の購読、および標準プレイリスト URL の取り込みを試す。
その後 `yt-dlp` を利用可能な状態へ戻してから、`WL` や `RD` などの個人用または自動生成リストの取り込み、およびクォータ上限到達時の取り込みを実行する。
期待結果として、`yt-dlp` 不在でも実在 `@handle` 購読と標準プレイリスト取り込み（投稿日時補完と非公開項目除外を含む）が成功し、存在しないハンドルは `NotFound` エラーとなること。
`yt-dlp` を戻した後段では、`WL` や `RD` 系およびクォータ上限時に `yt-dlp` へフォールバックすることを確認する。

#### `V-20`: 公式 API 優先のキーワード検索と `video_desc` フィルタ補完（仮採番）

対象は `src-tauri/src/ytapi/mod.rs`、`src-tauri/src/commands/search.rs`、`src-tauri/src/filter/mod.rs`、`src/routes/search/+page.svelte` である（Phase 95、FR-100、仕様決定 EF）。
有効な API キーを設定し、`yt-dlp` を利用不可にした状態でキーワード検索と 10 分以内の「さらに読み込む」を実行する。
あわせて説明文対象（`video_desc`）の NG フィルタを設定して一致動画の除外有無を確かめる。
その後 `yt-dlp` を利用可能な状態へ戻してから、検索枠（`Search`）だけが上限へ達した場合と共通枠（`Shared`）も上限へ達した場合を分けて確認する。
期待結果として、`yt-dlp` 不在でも検索とセッション再利用による追加読み込みが動作し、`video_desc` ルールが評価されること。
検索枠だけが閉じた場合は共通枠で説明文補強を行いつつ `yt-dlp` へ独立フォールバックし、共通枠も閉じた場合は説明文補強なしで検索を継続すること。

#### `V-21`: 取り込み済みプレイリストの差分追記手動同期（仮採番）

対象は `src-tauri/src/commands/library.rs`、`src-tauri/src/db/library.rs`、`src/lib/LibraryPlaylists.svelte`、`src/lib/library-page.svelte.ts` である（Phase 96、FR-101、仕様決定 EG）。
編集可能な標準プレイリストを取り込んだあと、手動で順番を入れ替え、手動で動画を追加し、一部を削除し、連続再生キューも途中位置へ進めた状態を作る。
その状態でリモート側へ新規動画を追加し（または別端末で追加し）、ライブラリ画面の「同期」ボタンを押す。
あわせてローカルで削除したがリモート側には残っている動画がある状態でも同期し、さらに全件削除して空になった状態でも「同期」を実行する。
`WL` や `RD` などのフォールバック対象は別途取り込み、ローカルの並べ替えとローカル手動追加だけを行って同期する。`RD` 系は自動生成ミックスなのでリモート側へ動画を手動追加できず、リモート新規追加の確認は標準プレイリスト側で行う。
視聴 URL 形式の確認には `RD<11文字の動画ID>` または `RDAMVM<11文字の動画ID>` 形式の同期元 ID を使う。実際に yt-dlp へ渡される URL を確認するときは、yt-dlp へ引数をそのまま転送して起動引数を記録する一時的なラッパーを用意して `ytdlp.path` へ指定し、`watch?v=<動画ID>&list=<同期元ID>` が渡ることを確認する。ラッパーの記録では `web.gvs+<token>` などの PO Token 引数を `***` へ伏せ、検証ログへ平文を残さない。確認後は `ytdlp.path` を元の yt-dlp パスまたは未設定へ戻してからラッパーを削除する。
期待結果として、標準プレイリストでは既存のローカル並べ替え順、手動追加項目、連続再生キューの現在位置が壊れず、リモートで新たに追加された動画と、ローカル削除後もリモートへ残っている動画の両方が末尾へ追記されること。
`RD<11文字の動画ID>` または `RDAMVM<11文字の動画ID>` 形式では視聴 URL 形式の同期経路で取得でき、既存項目とローカル手動追加項目が保たれ、リモート取得結果の未登録項目だけが末尾へ追記されること。
全件削除後の空状態からも同期が成功して最終同期日時が更新されること。

#### `V-22`: 一覧画面の横幅と動画タイトル表示（仮採番）

対象は `src/routes/library/+page.svelte`、`src/routes/feed/+page.svelte`、`src/lib/VideoRow.svelte` である（Phase 97、FR-102、仕様決定 EI）。
Windows dev インスタンスでライブラリ画面とフィード画面を開き、広いウィンドウと狭いウィンドウ、および表示密度 `comfortable` / `compact` を切り替えて確認する。
Linux WebKitGTK 環境でも、タイトルの 3 行省略と全文ホバーを確認する。
長い日本語タイトルと空白を含まない長い文字列を持つ動画行をフィード、検索、ライブラリ、再生画面の関連動画パネルで表示する。
期待結果として、ライブラリ画面は最大 1600px までウィンドウ幅へ追従し、フィードの操作ボタンがタイトルとメタ情報の下に並び、購読チャンネル名のホバーテキストがチャンネル名を先頭に表示し、一覧タイトルは関連動画パネル内でも最大 3 行で省略されること。
再生画面の主タイトルは 3 行制限の対象外であること。

#### `V-23`: 連続再生時のウィンドウ位置と大きさおよびフルスクリーンの維持（仮採番）

対象は `src-tauri/src/mpv/player_args.rs`、`src-tauri/src/mpv/mod.rs`、`src-tauri/src/mpv/player.rs`、`src-tauri/src/mpv/player_events.rs` である（Phase 98、FR-103、仕様決定 EJ）。
PiP ウィンドウを手動で別位置へ移動してリサイズした状態から、同じアスペクト比で解像度の異なる動画（例: 1080p から 360p）へ連続再生する。
次に異なるアスペクト比の動画（例: 16:9 から 9:16 縦動画）へ連続再生する操作を、`pip.fit_aspect=off` と `on` の両方で確認する。
続けて PiP ウィンドウをフルスクリーン化した状態で解像度とアスペクト比が異なる動画へ連続再生し、その後にフルスクリーンを解除する。
あわせて、通常ウィンドウ起動（`pip.default=off`）時の初回ウィンドウサイズ、解像度変化時のサイズ維持、および初回ロード失敗時の挙動、ならびに PiP 切替、一括整列（`pip_tile`）、および最大化やフルスクリーン状態からの PiP 化を実行する。
期待結果として、同比率の解像度変化および `pip.fit_aspect=off` ではウィンドウの位置と大きさが完全維持され、`pip.fit_aspect=on` では手動移動した位置を保ったままサイズのみ比率へ追従すること。
フルスクリーン中の連続再生ではフルスクリーンが維持され、解除後に元の PiP 位置と大きさ（比率変化かつ `fit_aspect=on` なら WM 遷移待機後にサイズのみ遅延追従。Linux X11 でもドロップされないこと）へ戻ること。
通常ウィンドウ起動でも解像度変化でウィンドウ寸法が変わらず、初回ロード失敗時に不要な空窓が残留しないこと。
既存の PiP 切替、一括整列、最大化およびフルスクリーンからの PiP 化に退行がないこと。

### 過年度フェーズ再検証（Phase 75: 診断エクスポートと通知履歴）

対象は `src-tauri/src/diag.rs`、`src/lib/SettingsOpsSection.svelte`、`src/lib/SettingsNoticesSection.svelte`、`docs/design.md` §4.21、`docs/implementation-history.md` Phase 75 である（FR-82、FR-83、仕様決定 DG、DH）。
[implementation-history.md](implementation-history.md) の Phase 75 受け入れ項目は旧記載（存在しない `diag-info.json`、DB 同梱、`<mask>`、ffmpeg コマンド列）との矛盾に伴い `[ ]` へ差し戻したため、現行実装基準で再検証を行う。
まず任意設定（`youtube.api_key` や `ytdlp.po_token` 等）を保存し、通知が発生する操作を 1 件以上実行したあと、設定画面から `diag_export` で診断 zip を書き出す。
書き出した zip を展開して中身を確認し、あわせて設定画面の通知履歴一覧を開く。
期待結果として、zip の構成が `README.txt`、`environment.json`、`settings.json`、`logs/yt-browser.log*` の 4 系統（SQLite DB と `mpv-*.log` を含まない）であり、既知パスが `<LOG_DIR>` 等のプレースホルダへ、秘匿設定、ヘッダ、URL クエリ、ユーザー名が `***` へマスクされ、さらに発生した通知が履歴一覧で確認できること。
確認が取れた時点で [implementation-history.md](implementation-history.md) の Phase 75 受け入れ項目を `[x]` へ更新する。

## 検証後の記録と後片付け

1. 検証結果を各項目（`V-01`〜`V-23`（仮採番）および Phase 75 再検証）ごとに `PASS` / `FAIL` / `BLOCKED`（未実施理由）と実行環境（OS やブランチコミット）付きで記録し、必要なフォローは [implementation-plan.md](implementation-plan.md)、[implementation-history.md](implementation-history.md)、または対象 PR コメントへ残す。
2. Windows 実機で `--no-suppress-nm` や開発用レジストリ登録を行った場合は、検証終了後に必ず本番環境の復旧確認を行う。
   確認対象は `HKCU\Software\Classes\yt-browser\shell\open\command`、`NativeMessagingHosts\io.github.tkg_tamagohan.yt_browser`、別起動した Vite サーバーやテスト用 Chromium プロセス、残存 `mpv` プロセスである。
3. PR ベースの運用として、実機検証した環境条件、確認済み範囲、未検証として残した条件を該当 PR コメントと計画書および履歴書の受け入れ欄へ明記する。
