use super::*;

#[test]
fn search_jsonl_parses_flat_entries() {
    // yt-dlp --flat-playlist の出力形に沿った JSONL
    let input = br#"{"_type":"url","ie_key":"Youtube","id":"dQw4w9WgXcQ","url":"https://www.youtube.com/watch?v=dQw4w9WgXcQ","title":"Never Gonna Give You Up","description":"","duration":213,"channel_id":"UCuAXFkgsw1L7xaCfnd5JJOw","channel":"Rick Astley","view_count":1600000000,"thumbnails":[{"url":"https://i.ytimg.com/vi/dQw4w9WgXcQ/maxres.jpg"}]}
{"_type":"url","ie_key":"Youtube","id":"abc123def45","title":"No Meta Video","uploader":"Some Uploader","uploader_id":"UCuploader00000000000000","duration":60}
"#;
    let out = parse_search_jsonl(input);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].video_id, "dQw4w9WgXcQ");
    assert_eq!(
        out[0].channel_id.as_deref(),
        Some("UCuAXFkgsw1L7xaCfnd5JJOw")
    );
    assert_eq!(out[0].duration_sec, Some(213));
    assert_eq!(out[0].view_count, Some(1_600_000_000));
    assert_eq!(
        out[0].thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/maxres.jpg")
    );
    // thumbnails 欠落時は ytimg 定形 URL にフォールバック
    assert_eq!(
        out[1].channel_id.as_deref(),
        Some("UCuploader00000000000000")
    );
    assert_eq!(out[1].channel_title.as_deref(), Some("Some Uploader"));
    assert_eq!(
        out[1].thumbnail_url.as_deref(),
        Some("https://i.ytimg.com/vi/abc123def45/hqdefault.jpg")
    );
}

/// R-2: uploader_id が @handle（UC 形でない）だけのエントリは channel_id=None にする。
/// ハンドルを UC キーの blocked/channels と比較させないため。
#[test]
fn search_jsonl_rejects_handle_uploader_id() {
    let input = "{\"id\":\"abc123def45\",\"title\":\"Handle Only\",\"uploader\":\"Some Uploader\",\"uploader_id\":\"@SomeHandle\"}\n{\"id\":\"xyz987wvu65\",\"title\":\"UC in uploader_id\",\"uploader_id\":\"UCabcdef0000000000000000\"}\n{\"id\":\"jpn123def45\",\"title\":\"Unicode Handle\",\"uploader_id\":\"@\\u30d2\\u30ab\\u30ad\\u30f3\"}\n".as_bytes();
    let out = parse_search_jsonl(input);
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].channel_id, None);
    // @handle はブロックキーにはしないが、購読参照として uploader_id に残す
    assert_eq!(out[0].uploader_id.as_deref(), Some("@SomeHandle"));
    assert_eq!(out[0].channel_title.as_deref(), Some("Some Uploader"));
    // Unicode ハンドルも購読参照として露出する（parse_channel_ref が受理）
    assert_eq!(out[2].channel_id, None);
    assert_eq!(out[2].uploader_id.as_deref(), Some("@ヒカキン"));
    assert_eq!(
        out[1].channel_id.as_deref(),
        Some("UCabcdef0000000000000000")
    );
}

#[test]
fn search_jsonl_skips_bad_lines() {
    let input = b"not json\n{\"id\":\"abc123def45\",\"title\":\"ok\"}\n{\"no_id\":1}\n";
    let out = parse_search_jsonl(input);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].video_id, "abc123def45");
}

#[test]
fn search_jsonl_deduplicates_duplicate_video_ids_preserving_order() {
    let input = br#"{"id":"vid00000001","title":"First A"}
{"id":"vid00000002","title":"Second B"}
{"id":"vid00000001","title":"Duplicate A"}
{"id":"vid00000003","title":"Third C"}
{"id":"vid00000002","title":"Duplicate B"}
"#;
    let out = parse_search_jsonl(input);
    let ids: Vec<&str> = out.iter().map(|r| r.video_id.as_str()).collect();
    assert_eq!(ids, vec!["vid00000001", "vid00000002", "vid00000003"]);
    assert_eq!(out[0].title, "First A");
    assert_eq!(out[1].title, "Second B");
}

#[test]
fn channel_ref_candidates_orders_and_normalizes() {
    // channel_id 優先、uploader_id は @ を補う、"None" 文字列は空扱い
    let v = serde_json::json!({
        "channel_id": "UCuAXFkgsw1L7xaCfnd5JJOw",
        "uploader_id": "RickAstley",
        "channel_url": "https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw",
    });
    let c = channel_ref_candidates(&v);
    assert_eq!(
        c,
        vec![
            "UCuAXFkgsw1L7xaCfnd5JJOw".to_string(),
            "@RickAstley".to_string(),
            "https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw".to_string()
        ]
    );

    let v = serde_json::json!({
        "channel_id": "None",
        "uploader_id": "@handle1",
    });
    assert_eq!(channel_ref_candidates(&v), vec!["@handle1".to_string()]);

    // uploader_id が UC 形の場合は @ を付けない（実例: yt-dlp が
    // uploader_id に UC ID を返すことがある）
    let v = serde_json::json!({
        "channel_id": "None",
        "uploader_id": "UCuAXFkgsw1L7xaCfnd5JJOw",
        "channel_url": "https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw",
    });
    assert_eq!(
        channel_ref_candidates(&v),
        vec![
            "UCuAXFkgsw1L7xaCfnd5JJOw".to_string(),
            "https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw".to_string()
        ]
    );

    let v = serde_json::json!({
        "channel_id": "",
        "uploader_id": null,
        "channel_url": "https://www.youtube.com/channel/UCabc",
    });
    assert_eq!(
        channel_ref_candidates(&v),
        vec!["https://www.youtube.com/channel/UCabc".to_string()]
    );

    assert!(channel_ref_candidates(&serde_json::json!({})).is_empty());
}

#[test]
fn extract_video_channel_info_extracts_title_and_prefers_channel_over_uploader() {
    let v = serde_json::json!({
        "channel_id": "UCuAXFkgsw1L7xaCfnd5JJOw",
        "channel": "  山歩き  ",
        "uploader": "FallbackUploader",
        "title": "  山頂レポート  ",
    });
    let info = extract_video_channel_info(&v);
    assert_eq!(
        info.candidates,
        vec!["UCuAXFkgsw1L7xaCfnd5JJOw".to_string()]
    );
    assert_eq!(info.channel_title.as_deref(), Some("山歩き"));
    assert_eq!(info.title.as_deref(), Some("山頂レポート"));

    // channel が "None" / 空なら uploader へフォールバックし、両方 "None" なら None
    let v2 = serde_json::json!({
        "channel_id": "UCuAXFkgsw1L7xaCfnd5JJOw",
        "channel": "None",
        "uploader": "UploaderCH",
        "title": "None",
    });
    let info2 = extract_video_channel_info(&v2);
    assert_eq!(info2.channel_title.as_deref(), Some("UploaderCH"));
    assert_eq!(info2.title, None);

    // 参照候補が無くチャンネル名のみ存在する応答でも情報を捨てずに返す
    let name_only = serde_json::json!({
        "channel": "NameOnlyCH",
        "title": "NameOnlyTitle",
    });
    let selected = select_video_channel_info(&name_only).unwrap();
    assert!(selected.candidates.is_empty());
    assert_eq!(selected.channel_title.as_deref(), Some("NameOnlyCH"));
    assert_eq!(selected.title.as_deref(), Some("NameOnlyTitle"));

    // entries[0] に参照候補がある場合はトップレベルの名前のみより優先する
    let entries_with_cand = serde_json::json!({
        "channel": "PlaylistOwner",
        "entries": [{
            "channel_id": "UCuAXFkgsw1L7xaCfnd5JJOw",
            "channel": "VideoCH",
            "title": "VideoTitle"
        }]
    });
    let selected2 = select_video_channel_info(&entries_with_cand).unwrap();
    assert_eq!(
        selected2.candidates,
        vec!["UCuAXFkgsw1L7xaCfnd5JJOw".to_string()]
    );
    assert_eq!(selected2.channel_title.as_deref(), Some("VideoCH"));

    // entries あり＋参照候補なしのときも、entries[0] の動画チャンネル名を返し
    // トップレベルの PlaylistOwner（channel / channel_id / uploader_id）は採用しない
    let entries_name_only = serde_json::json!({
        "channel": "PlaylistOwner",
        "channel_id": "UCowner00000000000000001",
        "uploader_id": "@playlist_owner",
        "title": "PlaylistTitle",
        "entries": [{
            "channel": "VideoCH",
            "title": "VideoTitle"
        }]
    });
    let selected3 = select_video_channel_info(&entries_name_only).unwrap();
    assert!(selected3.candidates.is_empty());
    assert_eq!(selected3.channel_title.as_deref(), Some("VideoCH"));
    assert_eq!(selected3.title.as_deref(), Some("VideoTitle"));

    // entries あり＋entries[0] にチャンネル情報が無いときはトップレベルの
    // PlaylistOwner（channel / channel_id / uploader_id）を動画へ誤帰属させず NoChannelId とする
    let entries_owner_only = serde_json::json!({
        "channel": "PlaylistOwner",
        "channel_id": "UCowner00000000000000001",
        "uploader_id": "@playlist_owner",
        "title": "PlaylistTitle",
        "entries": [{
            "title": "VideoWithoutChannel"
        }]
    });
    assert!(matches!(
        select_video_channel_info(&entries_owner_only),
        Err(YtError::NoChannelId)
    ));

    // 参照候補もチャンネル名も無い空応答は NoChannelId
    assert!(matches!(
        select_video_channel_info(&serde_json::json!({"title": "OnlyTitle"})),
        Err(YtError::NoChannelId)
    ));
}

/// 起動時画質の解決順（実装レベル細目「PiP 画質の解決順」）。
#[test]
fn resolve_launch_format_priority() {
    let global = Some("g".to_string());
    let pip = Some("p".to_string());
    // インスタンス別指定が最優先（PiP でも全体指定でも同じ）
    assert_eq!(
        resolve_launch_format(Some("x"), true, pip.clone(), global.clone()),
        Some("x".to_string())
    );
    // PiP は pip.quality.format が次点。未設定・空文字なら全体既定
    assert_eq!(
        resolve_launch_format(None, true, pip.clone(), global.clone()),
        Some("p".to_string())
    );
    assert_eq!(
        resolve_launch_format(None, true, Some("  ".to_string()), global.clone()),
        Some("g".to_string())
    );
    assert_eq!(
        resolve_launch_format(None, true, None, global.clone()),
        Some("g".to_string())
    );
    // 通常起動は pip.quality.format を見ずに全体既定
    assert_eq!(
        resolve_launch_format(None, false, pip.clone(), global.clone()),
        Some("g".to_string())
    );
    // 空白のインスタンス別指定は未設定扱い
    assert_eq!(
        resolve_launch_format(Some("  "), true, pip.clone(), global.clone()),
        Some("p".to_string())
    );
    // 全部無ければ None（呼び出し側で DEFAULT_YTDL_FORMAT になる）
    assert_eq!(resolve_launch_format(None, true, None, None), None);
}

/// バックフィルのチャンネルタブ応答パース（FR-21、仕様決定 AN）。
/// 配列 `entries` のある応答のみ正常受理（空配列はタブ末尾の 0 件）
#[test]
fn channel_tab_parses_entries() {
    let v = serde_json::json!({
        "id": "UCabc",
        "entries": [
            {"id": "vid1", "title": "T1"},
            {"id": "vid2"},
            {"no_id": true},
        ],
    });
    let items = parse_channel_tab(&v).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].0, "vid1");
    assert_eq!(items[0].1, "T1");
    // title 欠落は空文字
    assert_eq!(items[1].1, "");

    // 明示的な空配列はタブ末尾として正常な 0 件
    let v = serde_json::json!({"entries": []});
    assert_eq!(parse_channel_tab(&v).unwrap().len(), 0);
}

/// entries 欠落・配列でない応答はタブとして解析できていないためエラー
/// （取得成功扱いで位置を据え置く無限再取得を防ぐ）
#[test]
fn channel_tab_rejects_malformed_responses() {
    let no_entries = serde_json::json!({"id": "UCabc", "title": "Channel"});
    assert!(matches!(
        parse_channel_tab(&no_entries),
        Err(YtError::Malformed(_))
    ));
    let non_array = serde_json::json!({"entries": {"_type": "url"}});
    assert!(matches!(
        parse_channel_tab(&non_array),
        Err(YtError::Malformed(_))
    ));
    let null_entries = serde_json::json!({"entries": null});
    assert!(matches!(
        parse_channel_tab(&null_entries),
        Err(YtError::Malformed(_))
    ));
}

/// DB-PO-01: PO Token の `--extractor-args` 構成（FR-86、仕様決定 DK）。
/// 設定値はトリムして `youtube:po_token=<値>` の形で 1 組の
/// `--extractor-args` 引数に載せ、呼び出し側の既存引数と併存できる
/// 追加引数列として返す。トークン値は fixture ではなく仮値で検証する。
#[test]
fn po_token_args_builds_extractor_args() {
    assert_eq!(
        po_token_args(Some("TOKEN_VALUE")),
        vec![
            "--extractor-args".to_string(),
            "youtube:po_token=TOKEN_VALUE".to_string()
        ]
    );
    // 前後空白は削って構成する
    assert_eq!(
        po_token_args(Some("  mweb.gvs+TOKEN_VALUE  ")),
        vec![
            "--extractor-args".to_string(),
            "youtube:po_token=mweb.gvs+TOKEN_VALUE".to_string()
        ]
    );
    // client.context 付きや `;` 以降の併記は値をそのまま埋め込み、
    // yt-dlp 側の引数構文の解釈に委ねる（暫定解釈）
    assert_eq!(
        po_token_extractor_arg(Some("T;visitor_data=V")).as_deref(),
        Some("youtube:po_token=T;visitor_data=V")
    );
}

/// DB-PO-02: PO Token 未設定・空・空白のみでは引数を追加しない
/// （FR-86、仕様決定 DK）。汎用 extractor-args キーを持たないため、
/// 未設定時は yt-dlp 既定の挙動へ委ねる。
#[test]
fn po_token_args_empty_when_unset() {
    assert!(po_token_args(None).is_empty());
    assert!(po_token_args(Some("")).is_empty());
    assert!(po_token_args(Some("   ")).is_empty());
    assert_eq!(po_token_extractor_arg(None), None);
    assert_eq!(po_token_extractor_arg(Some("  ")), None);
}

#[test]
fn resolve_ytdlp_in_path_skips_empty_entries_and_finds_executable_without_spawning() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd_dir = tmp.path().join("cwd");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&cwd_dir).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();

    let bin_name = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    // CWE-427: PATH の空要素で cwd 側のファイルを誤検出しないこと
    let cwd_decoy = cwd_dir.join(bin_name);
    std::fs::write(&cwd_decoy, b"decoy").unwrap();
    let real_bin = bin_dir.join(bin_name);
    std::fs::write(&real_bin, b"real").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cwd_decoy, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&real_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let sep = if cfg!(windows) { ";" } else { ":" };
    let path_str = format!("{sep}{}", bin_dir.display());
    let found = resolve_ytdlp_in_path(
        Some(std::ffi::OsStr::new(&path_str)),
        Some(std::ffi::OsStr::new(".EXE;.CMD;.BAT")),
        Some(&cwd_dir),
    );
    assert_eq!(found, Some(real_bin));

    // 存在しないディレクトリのみなら None
    let missing = tmp.path().join("missing");
    assert_eq!(
        resolve_ytdlp_in_path(
            Some(missing.as_os_str()),
            Some(std::ffi::OsStr::new(".EXE")),
            Some(&cwd_dir),
        ),
        None
    );

    // Windows: CreateProcess 非対応の PATHEXT 拡張子（.VBS 等）は候補から除外すること
    #[cfg(windows)]
    {
        let vbs_dir = tmp.path().join("vbs_only");
        std::fs::create_dir_all(&vbs_dir).unwrap();
        std::fs::write(vbs_dir.join("yt-dlp.vbs"), b"not exe").unwrap();
        assert_eq!(
            resolve_ytdlp_in_path(
                Some(vbs_dir.as_os_str()),
                Some(std::ffi::OsStr::new(".VBS;.EXE")),
                Some(&cwd_dir),
            ),
            None
        );
    }
}
