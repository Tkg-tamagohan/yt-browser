//! `logic::settings` の単体テスト。

use std::collections::{HashMap, HashSet};

use ytb_core::model::MonitorInfo;

use super::*;

fn sample_monitors() -> Vec<MonitorInfo> {
    vec![
        MonitorInfo {
            name: Some("DISPLAY1".to_string()),
            index: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        },
        MonitorInfo {
            name: Some("DISPLAY2".to_string()),
            index: 1,
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
            primary: false,
        },
    ]
}

/// ST-01: 既定フォーム状態と定数群の件数・初期値を検証する。
#[test]
fn st_01_default_form_state_and_constants() {
    assert_eq!(SPONSOR_CATEGORIES.len(), 9);
    assert_eq!(TONE_MAPPINGS.len(), 10);
    assert_eq!(HWDEC_MODES.len(), 13);
    assert_eq!(DEMUXER_MAX_BYTES_OPTIONS.len(), 7);
    assert_eq!(DEMUXER_MAX_BACK_BYTES_OPTIONS.len(), 6);
    assert_eq!(SETTING_KEYS.len(), 42);

    let def = default_settings_form_state();
    assert_eq!(def.selected, QUALITY_PRESETS[0].format);
    assert_eq!(def.sponsor_actions.len(), 9);
    assert_eq!(
        def.sponsor_actions.get("sponsor").map(String::as_str),
        Some("skip")
    );
    for &cat in &SPONSOR_CATEGORIES[1..] {
        assert_eq!(
            def.sponsor_actions.get(cat).map(String::as_str),
            Some("off")
        );
    }
    assert!(def.sponsor_show_segments);
    assert_eq!(def.wheel_delta, "2");
    assert_eq!(def.pip_geometry, DEFAULT_PIP_GEOMETRY);
    assert_eq!(def.feed_auto_read_days, "0");
    assert_eq!(def.live_wait_action, "play");
    assert!(!def.shortcuts_on);
    assert!(def.chat_close_on_end);
    assert!(def.confirm_unsaved);
    assert!(def.navigate_on_play);
    assert!(def.player_smtc);
    assert_eq!(def.ui_theme, "dark");
    assert_eq!(def.ui_density, "comfortable");
    assert_eq!(def.ui_font_family, "meiryo_ui");
    assert_eq!(def.ui_language, "ja");
    assert_eq!(def.mpv_hwdec, "auto-safe");
    assert_eq!(def.mpv_demuxer_max_bytes, "48MiB");
    assert_eq!(def.mpv_demuxer_max_back_bytes, "16MiB");
}

/// ST-02: DB 生文字列群のパース（カスタム画質・bt.2390 逆引き・不正値フォールバック）を検証する。
#[test]
fn st_02_parse_settings_form_state() {
    let mut vals = HashMap::new();
    vals.insert(
        "quality.format".to_string(),
        Some("bestvideo+bestaudio".to_string()),
    );
    vals.insert("hdr.tone_mapping".to_string(), Some("bt.2390".to_string()));
    vals.insert("hdr.compute_peak".to_string(), Some("yes".to_string()));
    vals.insert("pip.geometry".to_string(), Some("invalid-geo".to_string()));
    vals.insert("mpv.hwdec".to_string(), Some("unknown-mode".to_string()));
    vals.insert("ui.theme".to_string(), Some("LIGHT".to_string()));
    vals.insert("ui.density".to_string(), Some("compact".to_string()));
    vals.insert(
        "ui.font_family".to_string(),
        Some(" BIZ_UDP_GOTHIC ".to_string()),
    );
    vals.insert("ui.language".to_string(), Some("EN".to_string()));
    vals.insert("ui.confirm_unsaved".to_string(), Some("false".to_string()));
    vals.insert(
        "sponsor.categories".to_string(),
        Some("{broken json".to_string()),
    );
    vals.insert(
        "sponsor.show_segments".to_string(),
        Some(" FALSE ".to_string()),
    );
    vals.insert("feed.auto_read_days".to_string(), Some("14".to_string()));
    vals.insert("wheel.volume_delta".to_string(), Some("5".to_string()));

    let parsed = parse_settings_form_state(&vals);
    assert_eq!(parsed.selected, CUSTOM_QUALITY);
    assert_eq!(parsed.custom_format, "bestvideo+bestaudio");
    assert_eq!(parsed.tone_mapping, "bt2390");
    assert_eq!(parsed.compute_peak, "yes");
    // 不正値は既定値を維持する
    assert_eq!(parsed.pip_geometry, DEFAULT_PIP_GEOMETRY);
    assert_eq!(parsed.mpv_hwdec, "auto-safe");
    assert_eq!(parsed.ui_theme, "light");
    assert_eq!(parsed.ui_density, "compact");
    assert_eq!(parsed.ui_font_family, "biz_udp_gothic");
    assert_eq!(parsed.ui_language, "en");
    assert!(!parsed.confirm_unsaved);
    assert!(!parsed.sponsor_show_segments);
    assert_eq!(
        parsed.sponsor_actions.get("sponsor").map(String::as_str),
        Some("skip")
    );
    assert_eq!(parsed.feed_auto_read_days, "14");
    assert_eq!(parsed.wheel_delta, "5");

    // sponsor.show_segments の "0" / "no" も false、未設定は true
    let mut vals_zero = HashMap::new();
    vals_zero.insert("sponsor.show_segments".to_string(), Some("0".to_string()));
    assert!(!parse_settings_form_state(&vals_zero).sponsor_show_segments);
    let mut vals_no = HashMap::new();
    vals_no.insert("sponsor.show_segments".to_string(), Some("no".to_string()));
    assert!(!parse_settings_form_state(&vals_no).sponsor_show_segments);
    assert!(parse_settings_form_state(&HashMap::new()).sponsor_show_segments);
}

/// ST-03: `effective_quality_format` がプリセットとカスタム（トリム）を正しく返す。
#[test]
fn st_03_effective_quality_format() {
    assert_eq!(effective_quality_format("bv*+ba/b", "ignored"), "bv*+ba/b");
    assert_eq!(
        effective_quality_format(CUSTOM_QUALITY, "  bv*[height<=720]+ba  "),
        "bv*[height<=720]+ba"
    );
    assert_eq!(effective_quality_format(CUSTOM_QUALITY, "   "), "");
}

/// ST-04: `diff_settings_form_state` が無変更・各種変更・空カスタムスキップ注記・モニター表示を算出する。
#[test]
fn st_04_diff_settings_form_state_changes_and_monitors() {
    let saved = default_settings_form_state();
    let monitors = sample_monitors();
    assert!(diff_settings_form_state(&saved, &saved, Language::Ja, &monitors).is_empty());

    let mut curr = saved.clone();
    curr.selected = CUSTOM_QUALITY.to_string();
    curr.custom_format = "   ".to_string();
    curr.window_screen = "DISPLAY1".to_string();
    curr.tone_mapping = "bt2446a".to_string();
    curr.sponsor_actions
        .insert("intro".to_string(), "notify".to_string());

    let diff = diff_settings_form_state(&saved, &curr, Language::Ja, &monitors);
    let ids: Vec<&str> = diff.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "quality.format",
            "window.screen",
            "hdr.tone_mapping",
            "sponsor.categories:intro",
        ]
    );
    assert!(diff[0].note.is_some());
    assert!(diff[1].after_text.contains("DISPLAY1"));
    assert!(diff[1].after_text.contains("1920x1080"));
    assert_eq!(diff[2].after_text, "bt.2446a");
}

/// ST-05: 秘匿設定（`ytdlp.po_token` / `youtube.api_key`）の差分表示に平文が露出しない。
#[test]
fn st_05_diff_masks_secret_values() {
    let mut saved = default_settings_form_state();
    let mut curr = saved.clone();
    let secret_a = ["Secret", "Token", "Alpha", "111"].concat();
    let secret_b = ["Secret", "ApiKey", "Beta", "222"].concat();
    curr.po_token = secret_a.clone();
    curr.youtube_api_key = secret_b.clone();

    let diff1 = diff_settings_form_state(&saved, &curr, Language::En, &[]);
    assert_eq!(diff1.len(), 2);
    for item in &diff1 {
        assert!(!item.before_text.contains(&secret_a));
        assert!(!item.after_text.contains(&secret_a));
        assert!(!item.before_text.contains(&secret_b));
        assert!(!item.after_text.contains(&secret_b));
        assert_eq!(item.before_text, "Unset");
        assert_eq!(item.after_text, "***");
    }

    saved.youtube_api_key = secret_b;
    curr.youtube_api_key = ["Secret", "ApiKey", "Gamma", "333"].concat();
    curr.po_token.clear();
    let diff2 = diff_settings_form_state(&saved, &curr, Language::En, &[]);
    assert_eq!(diff2.len(), 1);
    assert_eq!(diff2[0].id, "youtube.api_key");
    assert_eq!(diff2[0].before_text, "***");
    assert_eq!(diff2[0].after_text, "*** (modified)");
}

/// ST-06: `validate_optional_range` の境界値・空欄・不正文字列を検証する。
#[test]
fn st_06_validate_optional_range() {
    assert_eq!(
        validate_optional_range("   ", 0.25, 4.0),
        RangeResult::Ok(String::new())
    );
    assert_eq!(
        validate_optional_range("0.25", 0.25, 4.0),
        RangeResult::Ok("0.25".to_string())
    );
    assert_eq!(
        validate_optional_range(" 4.0 ", 0.25, 4.0),
        RangeResult::Ok("4.0".to_string())
    );
    assert_eq!(
        validate_optional_range("0.24", 0.25, 4.0),
        RangeResult::Invalid("0.24".to_string())
    );
    assert_eq!(
        validate_optional_range("4.1", 0.25, 4.0),
        RangeResult::Invalid("4.1".to_string())
    );
    assert_eq!(
        validate_optional_range("abc", 0.25, 4.0),
        RangeResult::Invalid("abc".to_string())
    );
    assert_eq!(
        validate_optional_range("NaN", 0.25, 4.0),
        RangeResult::Invalid("NaN".to_string())
    );
}

/// ST-07: `validate_auto_read_days` の空欄・0 以上整数・負数・小数・非数を検証する。
#[test]
fn st_07_validate_auto_read_days() {
    assert_eq!(
        validate_auto_read_days(""),
        RangeResult::Ok("0".to_string())
    );
    assert_eq!(
        validate_auto_read_days(" 0 "),
        RangeResult::Ok("0".to_string())
    );
    assert_eq!(
        validate_auto_read_days("30"),
        RangeResult::Ok("30".to_string())
    );
    assert_eq!(
        validate_auto_read_days("-1"),
        RangeResult::Invalid("-1".to_string())
    );
    assert_eq!(
        validate_auto_read_days("1.5"),
        RangeResult::Invalid("1.5".to_string())
    );
    assert_eq!(
        validate_auto_read_days("xyz"),
        RangeResult::Invalid("xyz".to_string())
    );
}

/// ST-08: `validate_wheel_delta` の空欄スキップ・境界 ±100・範囲外・非数を検証する。
#[test]
fn st_08_validate_wheel_delta() {
    assert_eq!(validate_wheel_delta("  "), WheelDeltaResult::Skip);
    assert_eq!(
        validate_wheel_delta("-100"),
        WheelDeltaResult::Ok("-100".to_string())
    );
    assert_eq!(
        validate_wheel_delta("100"),
        WheelDeltaResult::Ok("100".to_string())
    );
    assert_eq!(
        validate_wheel_delta("2.5"),
        WheelDeltaResult::Ok("2.5".to_string())
    );
    assert_eq!(
        validate_wheel_delta("101"),
        WheelDeltaResult::Invalid("101".to_string())
    );
    assert_eq!(
        validate_wheel_delta("-100.5"),
        WheelDeltaResult::Invalid("-100.5".to_string())
    );
    assert_eq!(
        validate_wheel_delta("inf"),
        WheelDeltaResult::Invalid("inf".to_string())
    );
}

/// ST-09: `is_valid_pip_geometry`・`validate_non_negative_int_optional`・`normalize_optional_raw` を検証する。
#[test]
fn st_09_pip_geometry_and_timeout_validation() {
    assert!(is_valid_pip_geometry("480x270"));
    assert!(is_valid_pip_geometry("480x270-40-40"));
    assert!(is_valid_pip_geometry("1280x720+10+20"));
    assert!(!is_valid_pip_geometry("4x4"));
    assert!(!is_valid_pip_geometry("480x270-40"));
    assert!(!is_valid_pip_geometry("abc"));

    assert_eq!(
        validate_non_negative_int_optional(""),
        RangeResult::Ok(String::new())
    );
    assert_eq!(
        validate_non_negative_int_optional("0"),
        RangeResult::Ok("0".to_string())
    );
    assert_eq!(
        validate_non_negative_int_optional("30000"),
        RangeResult::Ok("30000".to_string())
    );
    assert_eq!(
        validate_non_negative_int_optional("-5"),
        RangeResult::Invalid("-5".to_string())
    );
    assert_eq!(normalize_optional_raw("  42  "), "42");
}

/// ST-10: 全保存成功時に全変更項目が `saved_snapshot` に確定され差分 0 になる。
#[test]
fn st_10_execute_settings_save_commits_all_on_success() {
    let mut saved = default_settings_form_state();
    let mut form = saved.clone();
    form.ui_theme = "light".to_string();
    form.ui_density = "compact".to_string();
    form.tone_mapping = "bt2390".to_string();
    form.shortcuts_on = true;

    let mut written = Vec::new();
    let res = execute_settings_save(&mut saved, &form, |k, v| {
        written.push((k, v.to_string()));
        Ok(())
    });

    assert!(res.validation_errors.is_empty());
    assert!(res.failed_writes.is_empty());
    assert!(written.contains(&("hdr.tone_mapping", "bt.2390".to_string())));
    assert!(written.contains(&("ui.shortcuts", "on".to_string())));
    assert!(diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty());
}

/// ST-11: 途中失敗時は成功済み項目だけ `saved_snapshot` へ反映し、失敗項目以降は未保存のまま残す（`onCommitted` 不変条件）。
#[test]
fn st_11_execute_settings_save_partial_failure_keeps_failed_unsaved() {
    let mut saved = default_settings_form_state();
    let mut form = saved.clone();
    form.ui_theme = "light".to_string();
    form.ui_density = "compact".to_string();
    form.ui_language = "en".to_string();

    let res = execute_settings_save(&mut saved, &form, |k, _| {
        if k == "ui.density" {
            Err("db busy".to_string())
        } else {
            Ok(())
        }
    });

    assert_eq!(res.committed_keys, vec!["ui.theme"]);
    assert_eq!(res.failed_writes.len(), 1);
    assert_eq!(res.failed_writes[0].0, "ui.density");
    // 成功済みの ui.theme だけスナップショットへ反映済み
    assert_eq!(saved.ui_theme, "light");
    // 失敗した ui.density と未実行の ui.language は未保存のまま残る
    assert_eq!(saved.ui_density, "comfortable");
    assert_eq!(saved.ui_language, "ja");

    let remaining = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
    let remaining_ids: Vec<&str> = remaining.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(remaining_ids, vec!["ui.density", "ui.language"]);
}

/// ST-12: バリデーション不正項目と有効項目が混在するとき、有効項目のみ保存・コミットし不正項目はエラー報告する。
#[test]
fn st_12_execute_settings_save_mixed_valid_and_invalid() {
    let mut saved = default_settings_form_state();
    let mut form = saved.clone();
    form.initial_speed = "9.9".to_string(); // 範囲外（0.25..4.0）
    form.close_on_eof = true; // 有効

    let res = execute_settings_save(&mut saved, &form, |_k, _v| Ok(()));
    assert_eq!(res.validation_errors, vec!["player.initial_speed: 9.9"]);
    assert_eq!(res.committed_keys, vec!["player.close_on_eof"]);
    assert!(saved.close_on_eof);
    assert_eq!(saved.initial_speed, "");
}

/// P11-TILE-001: `/settings` 保存計画が廃止 3 キーを除外し `pip.geometry` の空欄復元・検証を行う。
#[test]
fn p11_tile_001_settings_save_plan_handles_pip_geometry_and_omits_obsolete_keys() {
    for removed in ["pip.default", "pip.fit_aspect", "pip.quality.format"] {
        assert!(
            !SETTING_KEYS.contains(&removed),
            "廃止キー {removed} が SETTING_KEYS に残っていないこと"
        );
    }
    assert!(SETTING_KEYS.contains(&"pip.geometry"));

    let saved = default_settings_form_state();
    let mut form = saved.clone();
    form.pip_geometry = "640x360+20+20".to_string();
    let plan = build_save_plan(&saved, &form);
    assert!(plan.validation_errors.is_empty());
    assert_eq!(plan.ops.len(), 1);
    assert_eq!(plan.ops[0].db_key, "pip.geometry");
    assert_eq!(plan.ops[0].write_value, "640x360+20+20");

    // 空欄入力は既定値 "480x270-40-40" へ復元保存される
    let mut saved2 = saved.clone();
    saved2.pip_geometry = "640x360+20+20".to_string();
    let mut form2 = saved2.clone();
    form2.pip_geometry = "   ".to_string();
    let plan2 = build_save_plan(&saved2, &form2);
    assert!(plan2.validation_errors.is_empty());
    assert_eq!(plan2.ops[0].db_key, "pip.geometry");
    assert_eq!(plan2.ops[0].write_value, DEFAULT_PIP_GEOMETRY);

    // 旧 DB に廃止 3 キーが残存していてもロード・差分判定・保存計画にエラーや不要差分が出ないこと
    let mut legacy_vals = HashMap::new();
    legacy_vals.insert("pip.default".to_string(), Some("off".to_string()));
    legacy_vals.insert("pip.fit_aspect".to_string(), Some("off".to_string()));
    legacy_vals.insert(
        "pip.quality.format".to_string(),
        Some("bv*[height<=480]+ba/b".to_string()),
    );
    legacy_vals.insert(
        "pip.geometry".to_string(),
        Some("640x360-20-20".to_string()),
    );
    let parsed_legacy = parse_settings_form_state(&legacy_vals);
    assert_eq!(parsed_legacy.pip_geometry, "640x360-20-20");
    let legacy_plan = build_save_plan(&parsed_legacy, &parsed_legacy);
    assert!(legacy_plan.validation_errors.is_empty());
    assert!(legacy_plan.ops.is_empty());
}

/// ST-13: 節検索フィルタが日本語・英語・`extra_labels`・大小無視・0 件・全 21 節を正しく判定する。
#[test]
fn st_13_filter_section_ids() {
    assert_eq!(filter_section_ids("", Language::Ja).len(), 21);
    assert_eq!(filter_section_ids("   ", Language::En).len(), 21);

    let ja_hits = filter_section_ids("画質", Language::Ja);
    assert!(ja_hits.contains(&SettingsSectionId::Quality));
    let geo_hits = filter_section_ids("pip.geometry", Language::Ja);
    assert!(geo_hits.contains(&SettingsSectionId::Window));

    let en_hits = filter_section_ids("TONE MAPPING", Language::En);
    assert!(en_hits.contains(&SettingsSectionId::Hdr));
    assert_eq!(en_hits.len(), 1);

    let extra_hits = filter_section_ids("PO TOKEN", Language::Ja);
    assert!(extra_hits.contains(&SettingsSectionId::Deps));

    let diag_hits = filter_section_ids("deno", Language::Ja);
    assert!(diag_hits.contains(&SettingsSectionId::Diag));

    // Phase 4-8b 追加 6 節の検索確認
    assert!(filter_section_ids("カテゴリ", Language::Ja).contains(&SettingsSectionId::Categories));
    assert!(filter_section_ids("ブロック", Language::Ja).contains(&SettingsSectionId::Blocked));
    assert!(filter_section_ids("NG フィルタ", Language::Ja).contains(&SettingsSectionId::Filters));
    assert!(filter_section_ids("NG ユーザー", Language::Ja).contains(&SettingsSectionId::NgUsers));
    assert!(filter_section_ids("VACUUM", Language::En).contains(&SettingsSectionId::Ops));
    assert!(filter_section_ids("通知履歴", Language::Ja).contains(&SettingsSectionId::Notices));

    // Phase 4-8c 追加 update 節の検索確認
    assert!(filter_section_ids("アプリの更新", Language::Ja).contains(&SettingsSectionId::Update));
    assert!(filter_section_ids("今すぐ確認", Language::Ja).contains(&SettingsSectionId::Update));
    assert!(filter_section_ids("App update", Language::En).contains(&SettingsSectionId::Update));

    assert!(filter_section_ids("zzz_no_such_setting_xyz", Language::Ja).is_empty());
}

/// ST-14: 離脱確認判定と TextInput 可視判定ヘルパを検証する。
#[test]
fn st_14_unsaved_leave_and_input_visibility_helpers() {
    assert!(should_confirm_unsaved_leave(false, true, true, true, false));
    assert!(!should_confirm_unsaved_leave(true, true, true, true, false));
    assert!(!should_confirm_unsaved_leave(
        false, false, true, true, false
    ));
    assert!(!should_confirm_unsaved_leave(
        false, true, false, true, false
    ));
    assert!(!should_confirm_unsaved_leave(false, true, true, true, true));
    assert!(!should_confirm_unsaved_leave(
        false, true, true, false, false
    ));

    assert!(is_settings_section_input_visible(true, true));
    assert!(!is_settings_section_input_visible(false, true));
    assert!(!is_settings_section_input_visible(true, false));

    assert!(is_settings_custom_quality_input_visible(true, true, true));
    assert!(!is_settings_custom_quality_input_visible(true, true, false));
    assert!(!is_settings_custom_quality_input_visible(false, true, true));
}

/// ST-15: `TONE_MAPPINGS` と mpv 値の双方向変換を検証する。
#[test]
fn st_15_tone_mapping_roundtrip() {
    assert_eq!(tone_mapping_to_mpv("bt2390"), "bt.2390");
    assert_eq!(tone_mapping_to_mpv("bt2446a"), "bt.2446a");
    assert_eq!(tone_mapping_to_mpv("hable"), "hable");
    assert_eq!(tone_mapping_from_mpv("bt.2390"), Some("bt2390"));
    assert_eq!(tone_mapping_from_mpv("bt.2446a"), Some("bt2446a"));
    assert_eq!(tone_mapping_from_mpv("bt2390"), Some("bt2390"));
    assert_eq!(tone_mapping_from_mpv("unknown"), None);
}

/// ST-16: 全体画質適用時の個別指定除外（`format_overrides`）と部分失敗後の再適用対象解決を検証する。
#[test]
fn st_16_quality_apply_targets_and_pending_retry() {
    let overrides = HashSet::from([2u32, 4u32]);
    assert_eq!(
        select_quality_apply_targets(&[1, 2, 3, 4, 5], &overrides),
        vec![1, 3, 5]
    );
    // 新規コミットがある場合はその式を優先
    assert_eq!(
        resolve_quality_to_apply(Some("bv*+ba/b"), None, "bv*+ba/b"),
        Some("bv*+ba/b".to_string())
    );
    // 新規コミットなしでも前回部分失敗の pending が現在実効式と一致すれば再適用対象になる
    assert_eq!(
        resolve_quality_to_apply(None, Some("bv*+ba/b"), "bv*+ba/b"),
        Some("bv*+ba/b".to_string())
    );
    // 現在実効式と不一致または空なら再適用しない
    assert_eq!(
        resolve_quality_to_apply(
            None,
            Some("bv*+ba/b"),
            "bv*[height<=1080]+ba/b[height<=1080]"
        ),
        None
    );
    assert_eq!(resolve_quality_to_apply(None, Some("bv*+ba/b"), ""), None);
}

/// ST-17: 非 `/settings` タブ遷移時に未保存離脱モーダルが孤立残留しないことを検証する。
#[test]
fn st_17_unsaved_leave_modal_requires_settings_tab() {
    assert!(is_unsaved_leave_modal_active(true, true));
    assert!(!is_unsaved_leave_modal_active(false, true));
    assert!(!is_unsaved_leave_modal_active(true, false));
    assert!(!is_unsaved_leave_modal_active(false, false));
}

/// ST-18: YouTube Data API 接続テスト結果がテスト時キーと現在入力一致かつ非空のときのみ表示されることを検証する。
#[test]
fn st_18_ytapi_test_result_matches_current_key_only() {
    let key_a = ["Sample", "Key", "Alpha"].concat();
    let key_b = ["Sample", "Key", "Beta"].concat();
    assert!(should_show_ytapi_test_result(
        &key_a,
        &format!("  {key_a}  ")
    ));
    assert!(!should_show_ytapi_test_result(&key_a, &key_b));
    assert!(!should_show_ytapi_test_result(&key_a, ""));
    assert!(!should_show_ytapi_test_result("", ""));
}

/// ST-19: 未初期化・読込中・保存中の設定フォームは編集・保存・接続テスト不可であることを検証する。
#[test]
fn st_19_uninitialized_settings_blocks_edit_and_save() {
    assert!(can_edit_or_save_settings(true, false, false));
    assert!(!can_edit_or_save_settings(false, false, false));
    assert!(!can_edit_or_save_settings(true, true, false));
    assert!(!can_edit_or_save_settings(true, false, true));
}

/// ST-20: 非 `Window` 経路からの離脱モーダル起動時の遅延フォーカス要求・1 回消費・非アクティブ/閉鎖時解除を検証する。
#[test]
fn st_20_unsaved_leave_modal_deferred_focus_lifecycle() {
    let mut st = UnsavedLeaveModalFocusState::default();
    assert!(!st.take_deferred_focus(true));

    // 起動要求 → アクティブ時の初回消費のみ true、2 回目は false
    st.request_deferred_focus();
    assert!(st.needs_focus);
    assert!(st.take_deferred_focus(true));
    assert!(!st.needs_focus);
    assert!(!st.take_deferred_focus(true));

    // モーダルが既に非アクティブ（他タブ遷移等）なら要求を破棄して false
    st.request_deferred_focus();
    assert!(!st.take_deferred_focus(false));
    assert!(!st.needs_focus);

    // 明示的な clear でも解除される
    st.request_deferred_focus();
    st.clear();
    assert!(!st.needs_focus);
    assert!(!st.take_deferred_focus(true));
}

/// ST-21: `ui.font_family` の既定値・正規化・差分検出・保存計画・`apply_committed_field`・節検索を検証する。
#[test]
fn st_21_ui_font_family_parse_diff_save_and_commit() {
    let def = default_settings_form_state();
    assert_eq!(def.ui_font_family, "meiryo_ui");

    // 正規化（未設定・未知値→meiryo_ui、前後空白・大文字許容）
    for (raw_val, expected) in [
        (None, "meiryo_ui"),
        (Some("meiryo_ui"), "meiryo_ui"),
        (Some("biz_udp_gothic"), "biz_udp_gothic"),
        (Some("  BIZ_UDP_GOTHIC  "), "biz_udp_gothic"),
        (Some("system"), "system"),
        (Some(" SYSTEM "), "system"),
        (Some("unknown_font"), "meiryo_ui"),
        (Some(""), "meiryo_ui"),
    ] {
        let mut vals = HashMap::new();
        vals.insert("ui.font_family".to_string(), raw_val.map(str::to_string));
        assert_eq!(parse_settings_form_state(&vals).ui_font_family, expected);
    }

    // 差分検出（日本語・英語）
    let mut saved = default_settings_form_state();
    let mut form = saved.clone();
    form.ui_font_family = "system".to_string();

    let diffs_ja = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
    assert_eq!(diffs_ja.len(), 1);
    assert_eq!(diffs_ja[0].id, "ui.font_family");
    assert_eq!(diffs_ja[0].field_label, "UI フォント");
    assert_eq!(diffs_ja[0].before_text, "Meiryo UI");
    assert_eq!(diffs_ja[0].after_text, "システム既定");

    let diffs_en = diff_settings_form_state(&saved, &form, Language::En, &[]);
    assert_eq!(diffs_en.len(), 1);
    assert_eq!(diffs_en[0].field_label, "UI font");
    assert_eq!(diffs_en[0].before_text, "Meiryo UI");
    assert_eq!(diffs_en[0].after_text, "System default");

    // 保存計画と apply_committed_field
    let plan = build_save_plan(&saved, &form);
    assert!(plan.validation_errors.is_empty());
    assert_eq!(plan.ops.len(), 1);
    assert_eq!(plan.ops[0].db_key, "ui.font_family");
    assert_eq!(plan.ops[0].write_value, "system");
    assert_eq!(
        plan.ops[0].committed,
        CommittedField::UiFontFamily("system".to_string())
    );

    apply_committed_field(&mut saved, &plan.ops[0].committed);
    assert_eq!(saved.ui_font_family, "system");
    assert!(diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty());

    // 節検索で UI 節がヒットする
    assert!(filter_section_ids("UI フォント", Language::Ja).contains(&SettingsSectionId::Ui));
    assert!(filter_section_ids("ui.font_family", Language::En).contains(&SettingsSectionId::Ui));
}

#[test]
fn player_backend_setting_parse_diff_and_save_plan() {
    for (raw_val, expected) in [
        (None, "ytb-player"),
        (Some("mpv"), "mpv"),
        (Some(" MPV "), "mpv"),
        (Some("ytb-player"), "ytb-player"),
        (Some(" YTB-PLAYER "), "ytb-player"),
        (Some("invalid"), "ytb-player"),
        (Some(""), "ytb-player"),
    ] {
        let mut vals = HashMap::new();
        vals.insert("player.backend".to_string(), raw_val.map(str::to_string));
        assert_eq!(parse_settings_form_state(&vals).player_backend, expected);
    }

    let mut saved = default_settings_form_state();
    assert_eq!(saved.player_backend, "ytb-player");
    let mut form = saved.clone();
    form.player_backend = "mpv".to_string();

    let diffs_ja = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
    assert_eq!(diffs_ja.len(), 1);
    assert_eq!(diffs_ja[0].id, "player.backend");

    let plan = build_save_plan(&saved, &form);
    assert!(plan.validation_errors.is_empty());
    assert_eq!(plan.ops.len(), 1);
    assert_eq!(plan.ops[0].db_key, "player.backend");
    assert_eq!(plan.ops[0].write_value, "mpv");
    assert_eq!(
        plan.ops[0].committed,
        CommittedField::PlayerBackend("mpv".to_string())
    );

    apply_committed_field(&mut saved, &plan.ops[0].committed);
    assert_eq!(saved.player_backend, "mpv");
    assert!(diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty());

    assert!(filter_section_ids("player.backend", Language::En).contains(&SettingsSectionId::Player));
}

/// ST-16: `quality.custom_format` の永続保持・プリセット切替後保持・旧 DB 後方互換補完を検証する。
#[test]
fn st_16_quality_custom_format_persistence_and_backcompat() {
    let custom_expr = "bv*[height<=1440]+ba/b";

    // 1. 旧 DB（quality.custom_format 未設定、quality.format がプリセット外）からの自動補完
    let mut legacy = HashMap::new();
    legacy.insert("quality.format".to_string(), Some(custom_expr.to_string()));
    let parsed_legacy = parse_settings_form_state(&legacy);
    assert_eq!(parsed_legacy.selected, CUSTOM_QUALITY);
    assert_eq!(parsed_legacy.custom_format, custom_expr);

    // 2. 旧 DB のカスタム状態からプリセットへ切替保存するとき、quality.custom_format にも退避される
    let mut switched = parsed_legacy.clone();
    switched.selected = QUALITY_PRESETS[0].format.to_string();
    let switch_plan = build_save_plan(&parsed_legacy, &switched);
    assert!(switch_plan
        .ops
        .iter()
        .any(|op| op.db_key == "quality.format" && op.write_value == QUALITY_PRESETS[0].format));
    assert!(switch_plan
        .ops
        .iter()
        .any(|op| op.db_key == "quality.custom_format" && op.write_value == custom_expr));

    // 3. quality.format がプリセットでも quality.custom_format があれば custom_format に復元される
    let mut with_saved_custom = HashMap::new();
    with_saved_custom.insert(
        "quality.format".to_string(),
        Some(QUALITY_PRESETS[0].format.to_string()),
    );
    with_saved_custom.insert(
        "quality.custom_format".to_string(),
        Some(custom_expr.to_string()),
    );
    let parsed = parse_settings_form_state(&with_saved_custom);
    assert_eq!(parsed.selected, QUALITY_PRESETS[0].format);
    assert_eq!(parsed.custom_format, custom_expr);

    // 4. 新規カスタム式保存時に quality.format と quality.custom_format の両方が書き込まれる
    let mut saved = default_settings_form_state();
    let mut form = saved.clone();
    form.selected = CUSTOM_QUALITY.to_string();
    form.custom_format = format!("  {custom_expr}  ");
    let plan = build_save_plan(&saved, &form);
    assert_eq!(plan.ops.len(), 2);
    assert_eq!(plan.ops[0].db_key, "quality.format");
    assert_eq!(plan.ops[0].write_value, custom_expr);
    assert_eq!(plan.ops[1].db_key, "quality.custom_format");
    assert_eq!(plan.ops[1].write_value, custom_expr);
    for op in &plan.ops {
        apply_committed_field(&mut saved, &op.committed);
    }
    assert_eq!(saved.selected, CUSTOM_QUALITY);
    assert_eq!(saved.custom_format, custom_expr);

    // 5. 部分コミット（ops[0]: quality.format のみ成功し ops[1] が中断）でも saved.custom_format が更新され未保存固定化しない
    let mut partial_saved = default_settings_form_state();
    let mut partial_form = partial_saved.clone();
    partial_form.selected = CUSTOM_QUALITY.to_string();
    partial_form.custom_format = custom_expr.to_string();
    let partial_plan = build_save_plan(&partial_saved, &partial_form);
    apply_committed_field(&mut partial_saved, &partial_plan.ops[0].committed);
    assert_eq!(partial_saved.selected, CUSTOM_QUALITY);
    assert_eq!(partial_saved.custom_format, custom_expr);
    assert!(diff_settings_form_state(&partial_saved, &partial_saved, Language::Ja, &[]).is_empty());

    // 6. カスタム入力後にプリセットへ戻して保存するとき、非表示下書きが quality.custom_format を上書きしない
    let saved_preset = parse_settings_form_state(&with_saved_custom);
    let mut draft_abandoned = saved_preset.clone();
    draft_abandoned.custom_format = "draft_should_not_persist".to_string();
    draft_abandoned.selected = QUALITY_PRESETS[1].format.to_string();
    let abandon_plan = build_save_plan(&saved_preset, &draft_abandoned);
    assert_eq!(abandon_plan.ops.len(), 1);
    assert_eq!(abandon_plan.ops[0].db_key, "quality.format");

    // 7. 旧 DB カスタム状態から下書き編集後にプリセットへ切替時は、未確定下書きではなく saved_cf が退避される
    let mut legacy_switched_with_draft = parsed_legacy.clone();
    legacy_switched_with_draft.custom_format = "draft_should_not_persist".to_string();
    legacy_switched_with_draft.selected = QUALITY_PRESETS[0].format.to_string();
    let legacy_plan = build_save_plan(&parsed_legacy, &legacy_switched_with_draft);
    assert!(legacy_plan
        .ops
        .iter()
        .any(|op| op.db_key == "quality.custom_format" && op.write_value == custom_expr));
}

/// ST-22: `SETTINGS_SECTION_DEFS` 全 21 節が 5 大分類へ重複・漏れなく割り当てられる不変テスト。
#[test]
fn st_22_settings_category_partition_covers_all_21_sections() {
    use std::collections::{BTreeMap, BTreeSet};

    assert_eq!(SETTINGS_SECTION_DEFS.len(), 21);
    assert_eq!(SettingsCategory::ALL.len(), 5);

    let mut seen_ids = BTreeSet::new();
    let mut by_category: BTreeMap<SettingsCategory, Vec<SettingsSectionId>> = BTreeMap::new();
    for def in SETTINGS_SECTION_DEFS {
        assert!(
            seen_ids.insert(def.id),
            "duplicate section id in SETTINGS_SECTION_DEFS: {:?}",
            def.id
        );
        by_category
            .entry(def.id.category())
            .or_default()
            .push(def.id);
    }

    assert_eq!(seen_ids.len(), 21);
    assert_eq!(
        by_category
            .get(&SettingsCategory::Playback)
            .map(Vec::as_slice),
        Some(
            &[
                SettingsSectionId::Quality,
                SettingsSectionId::Wheel,
                SettingsSectionId::Player,
                SettingsSectionId::Window,
                SettingsSectionId::Hdr,
                SettingsSectionId::Sponsor,
            ][..]
        )
    );
    assert_eq!(
        by_category
            .get(&SettingsCategory::FeedAndLive)
            .map(Vec::as_slice),
        Some(
            &[
                SettingsSectionId::Feed,
                SettingsSectionId::Categories,
                SettingsSectionId::LiveWait,
            ][..]
        )
    );
    assert_eq!(
        by_category
            .get(&SettingsCategory::DisplayAndControls)
            .map(Vec::as_slice),
        Some(
            &[
                SettingsSectionId::Shortcuts,
                SettingsSectionId::ChatPopup,
                SettingsSectionId::Ui,
            ][..]
        )
    );
    assert_eq!(
        by_category
            .get(&SettingsCategory::Filters)
            .map(Vec::as_slice),
        Some(
            &[
                SettingsSectionId::Blocked,
                SettingsSectionId::Filters,
                SettingsSectionId::NgUsers,
            ][..]
        )
    );
    assert_eq!(
        by_category
            .get(&SettingsCategory::DepsAndData)
            .map(Vec::as_slice),
        Some(
            &[
                SettingsSectionId::Deps,
                SettingsSectionId::Twitch,
                SettingsSectionId::Diag,
                SettingsSectionId::Ops,
                SettingsSectionId::Notices,
                SettingsSectionId::Update,
            ][..]
        )
    );

    let total: usize = SettingsCategory::ALL
        .iter()
        .map(|cat| by_category.get(cat).map_or(0, Vec::len))
        .sum();
    assert_eq!(total, 21);

    for cat in SettingsCategory::ALL {
        let key = cat.label_key();
        assert_ne!(crate::i18n::t(Language::Ja, key), key);
        assert_ne!(crate::i18n::t(Language::En, key), key);
    }
}

/// ST-23: `filter_section_ids_with_category` のカテゴリ単独・AND 結合・全横断検索を検証する。
#[test]
fn st_23_filter_section_ids_with_category_and_query() {
    assert_eq!(
        filter_section_ids_with_category(None, "", Language::Ja).len(),
        21
    );
    assert_eq!(
        filter_section_ids_with_category(Some(SettingsCategory::Playback), "", Language::Ja).len(),
        6
    );
    assert_eq!(
        filter_section_ids_with_category(Some(SettingsCategory::FeedAndLive), "", Language::En)
            .len(),
        3
    );
    assert_eq!(
        filter_section_ids_with_category(
            Some(SettingsCategory::DisplayAndControls),
            "",
            Language::Ja
        )
        .len(),
        3
    );
    assert_eq!(
        filter_section_ids_with_category(Some(SettingsCategory::Filters), "", Language::Ja).len(),
        3
    );
    assert_eq!(
        filter_section_ids_with_category(Some(SettingsCategory::DepsAndData), "", Language::Ja)
            .len(),
        6
    );

    // カテゴリ内一致（AND 結合）
    let playback_quality =
        filter_section_ids_with_category(Some(SettingsCategory::Playback), "画質", Language::Ja);
    assert!(playback_quality.contains(&SettingsSectionId::Quality));
    assert!(playback_quality
        .iter()
        .all(|id| id.category() == SettingsCategory::Playback));

    // 他カテゴリの語句は AND 結合で除外される
    let deps_quality =
        filter_section_ids_with_category(Some(SettingsCategory::DepsAndData), "画質", Language::Ja);
    assert!(deps_quality.is_empty());

    // None（すべて）なら全横断検索
    let all_quality = filter_section_ids_with_category(None, "画質", Language::Ja);
    assert!(all_quality.contains(&SettingsSectionId::Quality));

    let deps_deno =
        filter_section_ids_with_category(Some(SettingsCategory::DepsAndData), "deno", Language::Ja);
    assert_eq!(deps_deno.len(), 2);
    assert!(deps_deno.contains(&SettingsSectionId::Deps));
    assert!(deps_deno.contains(&SettingsSectionId::Diag));

    let ui_font = filter_section_ids_with_category(
        Some(SettingsCategory::DisplayAndControls),
        "ui.font_family",
        Language::En,
    );
    assert_eq!(ui_font.len(), 1);
    assert!(ui_font.contains(&SettingsSectionId::Ui));
}

/// ST-24: `should_show_search_all_categories_action` の 0 件リセット導線表示条件を検証する。
#[test]
fn st_24_should_show_search_all_categories_action_conditions() {
    assert!(should_show_search_all_categories_action(
        Some(SettingsCategory::Playback),
        "deno",
        0
    ));
    assert!(!should_show_search_all_categories_action(
        Some(SettingsCategory::Playback),
        "deno",
        1
    ));
    assert!(!should_show_search_all_categories_action(
        Some(SettingsCategory::Playback),
        "",
        0
    ));
    assert!(!should_show_search_all_categories_action(
        Some(SettingsCategory::Playback),
        "   ",
        0
    ));
    assert!(!should_show_search_all_categories_action(None, "deno", 0));
    assert!(!should_show_search_all_categories_action(None, "", 0));
}

/// ST-25: `settings_effective_width` と `settings_use_sidebar_layout` の `840px` 境界を検証する。
#[test]
fn st_25_settings_effective_width_and_sidebar_breakpoint() {
    // QueuePanel 閉
    assert_eq!(settings_effective_width(839.0, false), 839.0);
    assert!(!settings_use_sidebar_layout(839.0, false));
    assert_eq!(settings_effective_width(840.0, false), 840.0);
    assert!(settings_use_sidebar_layout(840.0, false));
    assert_eq!(settings_effective_width(600.0, false), 600.0);
    assert!(!settings_use_sidebar_layout(600.0, false));
    assert_eq!(settings_effective_width(-10.0, false), 0.0);
    assert!(!settings_use_sidebar_layout(-10.0, false));

    // QueuePanel 開（340px 差し引き）
    assert_eq!(settings_effective_width(1179.0, true), 839.0);
    assert!(!settings_use_sidebar_layout(1179.0, true));
    assert_eq!(settings_effective_width(1180.0, true), 840.0);
    assert!(settings_use_sidebar_layout(1180.0, true));
    assert_eq!(settings_effective_width(600.0, true), 260.0);
    assert!(!settings_use_sidebar_layout(600.0, true));
    assert_eq!(settings_effective_width(200.0, true), 0.0);
    assert!(!settings_use_sidebar_layout(200.0, true));
}

/// ST-26: 差分展開後に手動復元またはスキップ保存で変更 0 件へ戻った際、`diff_expanded` が `false` へ正規化され再編集時に自動展開されないことを検証する。
#[test]
fn st_26_reconcile_settings_diff_expanded_resets_when_changes_empty() {
    let saved = default_settings_form_state();
    let mut form = saved.clone();

    // 1. 変更 → 差分展開 → 手動で保存済み値へ戻す → 再編集しても自動展開しない
    form.navigate_on_play = !saved.navigate_on_play;
    let has_changes_after_edit =
        !diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty();
    assert!(has_changes_after_edit);
    let mut diff_expanded = reconcile_settings_diff_expanded(true, has_changes_after_edit);
    assert!(diff_expanded);

    form.navigate_on_play = saved.navigate_on_play;
    let has_changes_after_revert =
        !diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty();
    assert!(!has_changes_after_revert);
    diff_expanded = reconcile_settings_diff_expanded(diff_expanded, has_changes_after_revert);
    assert!(!diff_expanded);

    form.navigate_on_play = !saved.navigate_on_play;
    let has_changes_after_reedit =
        !diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty();
    assert!(has_changes_after_reedit);
    diff_expanded = reconcile_settings_diff_expanded(diff_expanded, has_changes_after_reedit);
    assert!(!diff_expanded);

    // 2. スキップ保存経路（空の CUSTOM_QUALITY を選択して保存計画作成 → 巻き戻し後に差分 0 件）
    let mut skipped_form = saved.clone();
    skipped_form.selected = CUSTOM_QUALITY.to_string();
    skipped_form.custom_format.clear();
    let skipped_diff = diff_settings_form_state(&saved, &skipped_form, Language::Ja, &[]);
    assert!(!skipped_diff.is_empty());
    let plan = build_save_plan(&saved, &skipped_form);
    assert!(plan.quality_skipped);
    assert!(plan.ops.is_empty());
    skipped_form.selected = saved.selected.clone();
    skipped_form.custom_format = saved.custom_format.clone();
    assert!(diff_settings_form_state(&saved, &skipped_form, Language::Ja, &[]).is_empty());
    assert!(!reconcile_settings_diff_expanded(true, false));
}

/// ST-27: 未保存離脱ガード状態機械（更新ロック・保存中/運用中・経路差・離脱確認条件）を検証する。
#[test]
fn st_27_decide_tab_switch_state_machine() {
    let base = TabSwitchGuardInput {
        origin: TabSwitchOrigin::UserNavBar,
        update_locked: false,
        settings_saving: false,
        settings_ops_busy: false,
        loading_or_uninitialized: false,
        confirm_unsaved: true,
        has_changes: true,
        from_settings: true,
        to_settings: false,
    };

    // 1. 更新適用ロックは経路・タブを問わず最優先で Blocked
    for origin in [TabSwitchOrigin::UserNavBar, TabSwitchOrigin::Programmatic] {
        for from_settings in [false, true] {
            assert_eq!(
                decide_tab_switch(TabSwitchGuardInput {
                    origin,
                    update_locked: true,
                    from_settings,
                    ..base
                }),
                TabSwitchDecision::Blocked
            );
        }
    }

    // 2. /settings から別タブへの保存中・運用処理中は両経路とも Blocked
    for origin in [TabSwitchOrigin::UserNavBar, TabSwitchOrigin::Programmatic] {
        assert_eq!(
            decide_tab_switch(TabSwitchGuardInput {
                origin,
                settings_saving: true,
                ..base
            }),
            TabSwitchDecision::Blocked
        );
        assert_eq!(
            decide_tab_switch(TabSwitchGuardInput {
                origin,
                settings_ops_busy: true,
                ..base
            }),
            TabSwitchDecision::Blocked
        );
    }

    // 3. 非 /settings からの保存中・運用処理中: UserNavBar は Blocked、Programmatic は Switch
    assert_eq!(
        decide_tab_switch(TabSwitchGuardInput {
            origin: TabSwitchOrigin::UserNavBar,
            from_settings: false,
            settings_saving: true,
            ..base
        }),
        TabSwitchDecision::Blocked
    );
    assert_eq!(
        decide_tab_switch(TabSwitchGuardInput {
            origin: TabSwitchOrigin::Programmatic,
            from_settings: false,
            settings_saving: true,
            ..base
        }),
        TabSwitchDecision::Switch
    );
    assert_eq!(
        decide_tab_switch(TabSwitchGuardInput {
            origin: TabSwitchOrigin::Programmatic,
            from_settings: true,
            to_settings: true,
            settings_ops_busy: true,
            ..base
        }),
        TabSwitchDecision::Switch
    );

    // 4. 離脱確認条件（全成立で ConfirmUnsavedLeave、いずれか欠けたら Switch）
    for origin in [TabSwitchOrigin::UserNavBar, TabSwitchOrigin::Programmatic] {
        assert_eq!(
            decide_tab_switch(TabSwitchGuardInput { origin, ..base }),
            TabSwitchDecision::ConfirmUnsavedLeave
        );
        assert_eq!(
            decide_tab_switch(TabSwitchGuardInput {
                origin,
                loading_or_uninitialized: true,
                ..base
            }),
            TabSwitchDecision::Switch
        );
        assert_eq!(
            decide_tab_switch(TabSwitchGuardInput {
                origin,
                confirm_unsaved: false,
                ..base
            }),
            TabSwitchDecision::Switch
        );
        assert_eq!(
            decide_tab_switch(TabSwitchGuardInput {
                origin,
                has_changes: false,
                ..base
            }),
            TabSwitchDecision::Switch
        );
        assert_eq!(
            decide_tab_switch(TabSwitchGuardInput {
                origin,
                to_settings: true,
                ..base
            }),
            TabSwitchDecision::Switch
        );
        assert_eq!(
            decide_tab_switch(TabSwitchGuardInput {
                origin,
                from_settings: false,
                ..base
            }),
            TabSwitchDecision::Switch
        );
    }
}

/// ST-28: `deno.path` の登録・読込・差分検出・保存計画・クリア保存・節検索を検証する。
#[test]
fn st_28_deno_path_load_diff_save_clear_and_section_search() {
    assert!(SETTING_KEYS.contains(&ytb_core::yt::SETTING_DENO_PATH));

    // 1. 節検索で `deno.path` / `deno` が `SettingsSectionId::Deps` にヒットする
    for query in ["deno.path", "deno", "deno のパス"] {
        let hits = filter_section_ids(query, Language::Ja);
        assert!(
            hits.contains(&SettingsSectionId::Deps),
            "Ja query={query} hits={hits:?}"
        );
    }
    let en_hits = filter_section_ids("deno path", Language::En);
    assert!(en_hits.contains(&SettingsSectionId::Deps));

    // 2. DB 値の読込とトリム正規化
    let mut raw = HashMap::new();
    raw.insert(
        ytb_core::yt::SETTING_DENO_PATH.to_string(),
        Some(r"  C:\tools\deno.exe  ".to_string()),
    );
    let mut saved = parse_settings_form_state(&raw);
    assert_eq!(saved.deno_path, r"C:\tools\deno.exe");

    // 3. 値変更で未保存差分と保存計画が生成され、逐次コミットで saved へ確定する
    let mut form = saved.clone();
    form.deno_path = r"  C:\custom\deno.exe  ".to_string();
    let diff = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].id, ytb_core::yt::SETTING_DENO_PATH);
    assert_eq!(diff[0].before_text, r"C:\tools\deno.exe");
    assert_eq!(diff[0].after_text, r"C:\custom\deno.exe");

    let mut written = Vec::new();
    let exec = execute_settings_save(&mut saved, &form, |k, v| {
        written.push((k, v.to_string()));
        Ok(())
    });
    assert!(exec.failed_writes.is_empty());
    assert_eq!(
        written,
        vec![(
            ytb_core::yt::SETTING_DENO_PATH,
            r"C:\custom\deno.exe".to_string()
        )]
    );
    assert_eq!(saved.deno_path, r"C:\custom\deno.exe");

    // 4. クリア操作（空文字列）でも差分検出・空文字書込・コミットが機能する
    form.deno_path.clear();
    let clear_diff = diff_settings_form_state(&saved, &form, Language::En, &[]);
    assert_eq!(clear_diff.len(), 1);
    assert_eq!(clear_diff[0].id, ytb_core::yt::SETTING_DENO_PATH);
    assert_eq!(clear_diff[0].before_text, r"C:\custom\deno.exe");

    written.clear();
    let clear_exec = execute_settings_save(&mut saved, &form, |k, v| {
        written.push((k, v.to_string()));
        Ok(())
    });
    assert!(clear_exec.failed_writes.is_empty());
    assert_eq!(
        written,
        vec![(ytb_core::yt::SETTING_DENO_PATH, String::new())]
    );
    assert_eq!(saved.deno_path, "");
    assert!(diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty());
}

/// ST-SMTC: `player.smtc` の既定オン・off 系解釈・差分・保存・検索キーワードを検証する（Issue #514）。
#[test]
fn st_player_smtc_load_diff_save_and_search() {
    assert!(SETTING_KEYS.contains(&ytb_core::mpv::SETTING_PLAYER_SMTC));

    for (raw_val, expected) in [
        (None, true),
        (Some("on"), true),
        (Some("yes"), true),
        (Some("off"), false),
        (Some("false"), false),
        (Some("0"), false),
        (Some(" NO "), false),
    ] {
        let mut vals = HashMap::new();
        vals.insert(
            ytb_core::mpv::SETTING_PLAYER_SMTC.to_string(),
            raw_val.map(str::to_string),
        );
        assert_eq!(parse_settings_form_state(&vals).player_smtc, expected);
    }

    let mut saved = default_settings_form_state();
    assert!(saved.player_smtc);
    let mut form = saved.clone();
    form.player_smtc = false;

    let diffs = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].id, ytb_core::mpv::SETTING_PLAYER_SMTC);

    let plan = build_save_plan(&saved, &form);
    assert!(plan.validation_errors.is_empty());
    assert_eq!(plan.ops.len(), 1);
    assert_eq!(plan.ops[0].db_key, ytb_core::mpv::SETTING_PLAYER_SMTC);
    assert_eq!(plan.ops[0].write_value, "off");
    assert_eq!(plan.ops[0].committed, CommittedField::PlayerSmtc(false));

    apply_committed_field(&mut saved, &plan.ops[0].committed);
    assert!(!saved.player_smtc);
    assert!(diff_settings_form_state(&saved, &form, Language::Ja, &[]).is_empty());

    assert!(filter_section_ids("smtc", Language::Ja).contains(&SettingsSectionId::Player));
    assert!(filter_section_ids("player.smtc", Language::En).contains(&SettingsSectionId::Player));
}

/// ST-UNREADABLE-01: `partition_loaded_secret_states` が `Unreadable` を空文字扱いで分離し、
/// 復号不能キー集合にキー名のみを記録して値や暗号文断片を保持しない。
#[test]
fn st_unreadable_01_partition_separates_unreadable_without_secret_leak() {
    use ytb_core::db::export::ENCRYPTED_LOCAL_SETTINGS;
    use ytb_core::db::SecretSettingState;

    assert_eq!(SETTING_KEYS.len(), 42);
    for &key in ENCRYPTED_LOCAL_SETTINGS {
        assert!(SETTING_KEYS.contains(&key));
    }

    let (values, unreadable) = partition_loaded_secret_states([
        (
            ytb_core::yt::SETTING_PO_TOKEN,
            SecretSettingState::Unreadable,
        ),
        (
            ytb_core::ytapi::SETTING_YOUTUBE_API_KEY,
            SecretSettingState::Present("dummy-api-key".to_string()),
        ),
        (ytb_core::yt::SETTING_YTDLP_PATH, SecretSettingState::Unset),
        ("ui.theme", SecretSettingState::Present("light".to_string())),
    ]);

    assert_eq!(
        unreadable,
        BTreeSet::from([ytb_core::yt::SETTING_PO_TOKEN.to_string()])
    );
    assert_eq!(values.get(ytb_core::yt::SETTING_PO_TOKEN), Some(&None));
    assert_eq!(
        values
            .get(ytb_core::ytapi::SETTING_YOUTUBE_API_KEY)
            .and_then(|v| v.as_deref()),
        Some("dummy-api-key")
    );
    assert_eq!(values.get(ytb_core::yt::SETTING_YTDLP_PATH), Some(&None));

    let form = parse_settings_form_state(&values);
    assert!(form.po_token.is_empty());
    assert_eq!(form.youtube_api_key, "dummy-api-key");
    assert_eq!(form.ui_theme, "light");
    assert!(form.player_smtc);

    // 両機微キーが Unreadable の場合でもフォームは空文字・既定値に保たれる
    let (both_values, both_unreadable) = partition_loaded_secret_states([
        (
            ytb_core::yt::SETTING_PO_TOKEN,
            SecretSettingState::Unreadable,
        ),
        (
            ytb_core::ytapi::SETTING_YOUTUBE_API_KEY,
            SecretSettingState::Unreadable,
        ),
    ]);
    assert_eq!(both_unreadable.len(), 2);
    assert!(both_unreadable.contains(ytb_core::yt::SETTING_PO_TOKEN));
    assert!(both_unreadable.contains(ytb_core::ytapi::SETTING_YOUTUBE_API_KEY));
    let both_form = parse_settings_form_state(&both_values);
    assert!(both_form.po_token.is_empty());
    assert!(both_form.youtube_api_key.is_empty());
    assert!(both_form.player_smtc);
}

/// ST-UNREADABLE-02: `Unreadable` 中に他設定を保存しても暗号文キーへの書込 op が生成されず、
/// 新値入力時のみ対象キーへ書込 op が生成される（`i18n` 4 キー対称確認を含む）。
#[test]
fn st_unreadable_02_save_other_settings_preserves_ciphertext_and_i18n_keys() {
    use ytb_core::db::SecretSettingState;

    let (values, unreadable) = partition_loaded_secret_states([
        (
            ytb_core::yt::SETTING_PO_TOKEN,
            SecretSettingState::Unreadable,
        ),
        (
            ytb_core::ytapi::SETTING_YOUTUBE_API_KEY,
            SecretSettingState::Unreadable,
        ),
    ]);
    assert_eq!(unreadable.len(), 2);

    let saved = parse_settings_form_state(&values);
    let mut form = saved.clone();
    form.ui_theme = "light".to_string();
    form.player_smtc = false;

    let diffs = diff_settings_form_state(&saved, &form, Language::Ja, &[]);
    assert!(!diffs.iter().any(|d| d.id == ytb_core::yt::SETTING_PO_TOKEN));
    assert!(!diffs
        .iter()
        .any(|d| d.id == ytb_core::ytapi::SETTING_YOUTUBE_API_KEY));

    let plan = build_save_plan(&saved, &form);
    assert!(plan.validation_errors.is_empty());
    assert!(plan.ops.iter().any(|op| op.db_key == "ui.theme"));
    assert!(plan
        .ops
        .iter()
        .any(|op| op.db_key == ytb_core::mpv::SETTING_PLAYER_SMTC && op.write_value == "off"));
    assert!(!plan
        .ops
        .iter()
        .any(|op| op.db_key == ytb_core::yt::SETTING_PO_TOKEN));
    assert!(!plan
        .ops
        .iter()
        .any(|op| op.db_key == ytb_core::ytapi::SETTING_YOUTUBE_API_KEY));

    // 新値を入力したキーのみ保存計画へ含まれ、もう一方の暗号文は温存される
    form.po_token = "new-po-token".to_string();
    let plan_new = build_save_plan(&saved, &form);
    assert!(plan_new.ops.iter().any(|op| {
        op.db_key == ytb_core::yt::SETTING_PO_TOKEN
            && op.committed == CommittedField::PoToken("new-po-token".to_string())
    }));
    assert!(!plan_new
        .ops
        .iter()
        .any(|op| op.db_key == ytb_core::ytapi::SETTING_YOUTUBE_API_KEY));

    for key in [
        "settings.deps.secretUnreadable.desc",
        "settings.deps.secretUnreadable.discard",
        "settings.deps.secretDiscarded",
        "settings.deps.secretDiscardFailed",
    ] {
        for lang in [Language::Ja, Language::En] {
            let text = t(lang, key);
            assert!(
                !text.is_empty() && text != key,
                "i18n 未定義: {lang:?} {key}"
            );
        }
    }
}

/// ST-UNREADABLE-03: 破棄操作ガードが対象キー・復号不能状態・二重送信・不変条件 #13 排他を強制する。
#[test]
fn st_unreadable_03_discard_guard_enforces_key_and_concurrency_rules() {
    assert_eq!(SETTING_KEYS.len(), 42);

    let ok_guard = DiscardSecretGuard {
        initialized: true,
        loading: false,
        saving: false,
        ops_busy: false,
        ops_dialog_open: false,
    };
    let mut unreadable = BTreeSet::from([
        ytb_core::yt::SETTING_PO_TOKEN.to_string(),
        ytb_core::mpv::SETTING_PLAYER_SMTC.to_string(),
    ]);
    let mut discarding = BTreeSet::new();

    assert!(can_discard_unreadable_secret(
        ytb_core::yt::SETTING_PO_TOKEN,
        ok_guard,
        &unreadable,
        &discarding
    ));
    // 非機微キー（player.smtc や ui.theme 等）は集合にあっても破棄不可
    assert!(!can_discard_unreadable_secret(
        ytb_core::mpv::SETTING_PLAYER_SMTC,
        ok_guard,
        &unreadable,
        &discarding
    ));
    assert!(!can_discard_unreadable_secret(
        "ui.theme",
        ok_guard,
        &unreadable,
        &discarding
    ));
    // Unreadable でない機微キーは破棄不可
    assert!(!can_discard_unreadable_secret(
        ytb_core::ytapi::SETTING_YOUTUBE_API_KEY,
        ok_guard,
        &unreadable,
        &discarding
    ));
    // すでに破棄処理中なら二重送信不可
    discarding.insert(ytb_core::yt::SETTING_PO_TOKEN.to_string());
    assert!(!can_discard_unreadable_secret(
        ytb_core::yt::SETTING_PO_TOKEN,
        ok_guard,
        &unreadable,
        &discarding
    ));
    discarding.clear();

    // 不変条件 #13 排他フラグ
    for blocked in [
        DiscardSecretGuard {
            initialized: false,
            ..ok_guard
        },
        DiscardSecretGuard {
            loading: true,
            ..ok_guard
        },
        DiscardSecretGuard {
            saving: true,
            ..ok_guard
        },
        DiscardSecretGuard {
            ops_busy: true,
            ..ok_guard
        },
        DiscardSecretGuard {
            ops_dialog_open: true,
            ..ok_guard
        },
    ] {
        assert!(!can_discard_unreadable_secret(
            ytb_core::yt::SETTING_PO_TOKEN,
            blocked,
            &unreadable,
            &discarding
        ));
    }

    unreadable.clear();
    assert!(!can_discard_unreadable_secret(
        ytb_core::yt::SETTING_PO_TOKEN,
        ok_guard,
        &unreadable,
        &discarding
    ));
}

/// D3D12VA-06: `d3d12va` / `d3d12va-copy` が選択肢・読込・差分で往復できることを検証する。
#[test]
fn d3d12va_06_hwdec_modes_roundtrip() {
    let d3d11_copy_idx = HWDEC_MODES
        .iter()
        .position(|&m| m == "d3d11va-copy")
        .expect("d3d11va-copy が存在すること");
    assert_eq!(HWDEC_MODES[d3d11_copy_idx + 1], "d3d12va");
    assert_eq!(HWDEC_MODES[d3d11_copy_idx + 2], "d3d12va-copy");

    let saved = default_settings_form_state();
    let monitors = sample_monitors();
    for (raw, expected) in [(" d3d12va ", "d3d12va"), ("d3d12va-copy", "d3d12va-copy")] {
        let mut vals = HashMap::new();
        vals.insert("mpv.hwdec".to_string(), Some(raw.to_string()));
        let parsed = parse_settings_form_state(&vals);
        assert_eq!(parsed.mpv_hwdec, expected);

        let diff = diff_settings_form_state(&saved, &parsed, Language::Ja, &monitors);
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].id, "mpv.hwdec");
        assert_eq!(diff[0].after_text, expected);
    }
}

/// ST-TWITCH-01: `twitch.client_id` の差分伏せ字化・節検索・Twitch トークン `Unreadable` 破棄ガード・日英 i18n 対称性を検証する（Issue #674）。
#[test]
fn st_twitch_01_diff_mask_search_and_unreadable_discard_guard() {
    use ytb_core::db::SecretSettingState;
    use ytb_core::twitch::auth::{
        SETTING_TWITCH_ACCESS_TOKEN, SETTING_TWITCH_CLIENT_ID, SETTING_TWITCH_REFRESH_TOKEN,
    };

    // 1. 差分表示で twitch.client_id の平文が露出しないこと
    let saved = default_settings_form_state();
    let mut form = saved.clone();
    let cid = ["tw_ui_", "cid_secret_01"].concat();
    form.twitch_client_id = cid.clone();
    let diff = diff_settings_form_state(&saved, &form, Language::En, &[]);
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].id, SETTING_TWITCH_CLIENT_ID);
    assert_eq!(
        diff[0].section_label,
        t(Language::En, "settings.twitch.title")
    );
    assert_eq!(diff[0].before_text, "Unset");
    assert_eq!(diff[0].after_text, "***");
    assert!(!diff[0].after_text.contains(&cid));

    // 2. 節検索で Twitch セクションにヒットすること
    assert!(filter_section_ids("twitch", Language::Ja).contains(&SettingsSectionId::Twitch));
    assert!(filter_section_ids("oauth", Language::En).contains(&SettingsSectionId::Twitch));

    // 3. twitch.access_token / twitch.refresh_token が Unreadable 集合に入り、他設定保存計画に混入しないこと
    let (values, unreadable) = partition_loaded_secret_states([
        (SETTING_TWITCH_ACCESS_TOKEN, SecretSettingState::Unreadable),
        (SETTING_TWITCH_REFRESH_TOKEN, SecretSettingState::Unreadable),
        (
            SETTING_TWITCH_CLIENT_ID,
            SecretSettingState::Present(cid.clone()),
        ),
    ]);
    assert_eq!(unreadable.len(), 2);
    assert!(unreadable.contains(SETTING_TWITCH_ACCESS_TOKEN));
    assert!(unreadable.contains(SETTING_TWITCH_REFRESH_TOKEN));

    let loaded = parse_settings_form_state(&values);
    assert_eq!(loaded.twitch_client_id, cid);
    let mut edited = loaded.clone();
    edited.ui_theme = "light".to_string();
    let plan = build_save_plan(&loaded, &edited);
    assert!(plan.ops.iter().any(|op| op.db_key == "ui.theme"));
    assert!(!plan
        .ops
        .iter()
        .any(|op| op.db_key == SETTING_TWITCH_ACCESS_TOKEN));
    assert!(!plan
        .ops
        .iter()
        .any(|op| op.db_key == SETTING_TWITCH_REFRESH_TOKEN));

    let ok_guard = DiscardSecretGuard {
        initialized: true,
        loading: false,
        saving: false,
        ops_busy: false,
        ops_dialog_open: false,
    };
    let discarding = BTreeSet::new();
    assert!(can_discard_unreadable_secret(
        SETTING_TWITCH_ACCESS_TOKEN,
        ok_guard,
        &unreadable,
        &discarding
    ));
    assert!(can_discard_unreadable_secret(
        SETTING_TWITCH_REFRESH_TOKEN,
        ok_guard,
        &unreadable,
        &discarding
    ));

    // 4. 新規 Twitch i18n キーが日英双方に存在すること
    for key in [
        "settings.twitch.title",
        "settings.twitch.desc",
        "settings.twitch.clientId",
        "settings.twitch.clientId.placeholder",
        "settings.twitch.clientId.desc",
        "settings.twitch.clientId.missing",
        "settings.twitch.clientId.unsaved",
        "settings.twitch.status.label",
        "settings.twitch.status.disconnected",
        "settings.twitch.status.connected",
        "settings.twitch.status.connectedAnon",
        "settings.twitch.status.unreadable",
        "settings.twitch.login",
        "settings.twitch.starting",
        "settings.twitch.cancel",
        "settings.twitch.signOut",
        "settings.twitch.signingOut",
        "settings.twitch.codeLabel",
        "settings.twitch.copyCode",
        "settings.twitch.copied",
        "settings.twitch.openBrowser",
        "settings.twitch.polling",
        "settings.twitch.loginOk",
        "settings.twitch.loginCancelled",
        "settings.twitch.loginFailed",
        "settings.twitch.codeCopied",
        "settings.twitch.openFailed",
        "settings.twitch.signedOut",
        "settings.twitch.signOutRevokeWarn",
        "settings.twitch.signOutFailed",
        "settings.twitch.unreadableKeyLabel",
    ] {
        for lang in [Language::Ja, Language::En] {
            let text = t(lang, key);
            assert!(
                !text.is_empty() && text != key,
                "i18n 未定義: {lang:?} {key}"
            );
        }
    }
}
