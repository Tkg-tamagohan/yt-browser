use super::vref;
use crate::db::*;
use crate::model::{
    Category, ExportChannel, ExportDump, ExportPlaylistItem, ExportSetting, EXPORT_FORMAT_VERSION,
};

/// 購読・カテゴリ・設定・プレイリストを一式入れた DB を作る共通準備。
fn seed(db: &Db) -> (Category, i64) {
    let cat = db.category_create("音楽").unwrap();
    db.feed_subscribe(&SubscribeArgs {
        channel_id: "UCchan000000000000000001",
        title: "テストCH",
        thumbnail_url: Some("https://example.com/ch.jpg"),
        category_id: Some(cat.id),
        entries: &[],
        etag: Some("\"etag-1\""),
        last_modified: Some("Wed, 01 Jan 2026 00:00:00 GMT"),
    })
    .unwrap();
    db.setting_set("feed.show_shorts", "off").unwrap();
    db.setting_set("player.volume", "80").unwrap();
    let pl = db.playlist_create("夜の選曲").unwrap();
    db.playlist_add_many(pl.id, &[vref("aaaaaaaaaa1", "A"), vref("bbbbbbbbbb2", "B")])
        .unwrap();
    (cat, pl.id)
}

/// DB-LD-25: エクスポート/インポートの往復（FR-62、仕様決定 CM）。
/// `export_dump` が 4 テーブルを全列で吐き、別 DB への `import_dump` で
/// 同じ内容が復元される（プレイリスト項目と表示メタの補完を含む）。
#[test]
fn export_import_roundtrip() {
    let db = Db::connect_in_memory().unwrap();
    let (cat, pl_id) = seed(&db);

    let dump = db.export_dump().unwrap();
    assert_eq!(dump.version, EXPORT_FORMAT_VERSION);
    assert_eq!(dump.channels.len(), 1);
    assert_eq!(dump.channels[0].category_id, Some(cat.id));
    assert_eq!(dump.channels[0].rss_etag.as_deref(), Some("\"etag-1\""));
    assert_eq!(dump.categories.len(), 1);
    assert_eq!(dump.settings.len(), 2);
    assert_eq!(dump.playlists.len(), 1);
    assert_eq!(dump.playlists[0].items.len(), 2);
    assert_eq!(dump.playlists[0].items[0].video_id, "aaaaaaaaaa1");
    assert_eq!(
        dump.playlists[0].items[0].title.as_deref(),
        Some("A"),
        "項目は videos 台帳の表示メタを保持する"
    );

    // 別 DB へ復元する
    let dst = Db::connect_in_memory().unwrap();
    dst.import_dump(&dump).unwrap();
    let ch = dst
        .channel_get("UCchan000000000000000001")
        .unwrap()
        .unwrap();
    assert_eq!(ch.title, "テストCH");
    assert_eq!(ch.category_id, Some(cat.id));
    assert_eq!(dst.category_list().unwrap()[0].name, "音楽");
    assert_eq!(
        dst.setting_get("player.volume").unwrap().as_deref(),
        Some("80")
    );
    let lists = dst.playlist_list().unwrap();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].name, "夜の選曲");
    assert_eq!(lists[0].item_count, 2);
    let items = dst.playlist_items(pl_id).unwrap();
    assert_eq!(
        items
            .iter()
            .map(|i| i.video_id.as_str())
            .collect::<Vec<_>>(),
        ["aaaaaaaaaa1", "bbbbbbbbbb2"]
    );
    // 復元先に無かった動画も台帳メタが補完されて一覧で見える
    assert_eq!(items[0].title, "A");
    // JSON 直列化を経た往復でも同じ結果になる
    let json = serde_json::to_string(&dump).unwrap();
    let parsed: ExportDump = serde_json::from_str(&json).unwrap();
    let dst2 = Db::connect_in_memory().unwrap();
    dst2.import_dump(&parsed).unwrap();
    assert_eq!(dst2.channel_list().unwrap().len(), 1);
    assert_eq!(dst2.playlist_list().unwrap()[0].item_count, 2);
}

/// DB-LD-26: インポートは対象テーブルをダンプ内容で置き換える
/// （FR-62、仕様決定 CM）。ダンプに無い行は消え、既存のチャンネル/
/// カテゴリ/設定/プレイリストはダンプ側へ揃う。形式版の不一致や
/// 参照切れのダンプは `Import` エラーで DB を変更しない。
#[test]
fn import_replaces_target_tables_and_rejects_invalid() {
    let db = Db::connect_in_memory().unwrap();
    let (cat, _pl) = seed(&db);
    // 「ダンプした時点」の状態を先に保存する
    let mut dump = db.export_dump().unwrap();
    // ダンプ後に増えた分は置き換えで消える側のデータ
    db.category_create("不要カテゴリ").unwrap();
    db.setting_set("obsolete.key", "x").unwrap();
    db.playlist_create("不要リスト").unwrap();

    // ダンプ側を書き換えて「過去の状態」を模する
    dump.channels[0].category_id = None;
    dump.settings.retain(|s| s.key != "player.volume");
    dump.settings.push(ExportSetting {
        key: "feed.auto_read_days".to_string(),
        value: "7".to_string(),
    });
    dump.playlists[0].name = "改名済み".to_string();
    dump.playlists.truncate(1);
    db.import_dump(&dump).unwrap();

    // ダンプに無い行は消える
    assert_eq!(db.category_list().unwrap().len(), 1);
    assert_eq!(db.category_list().unwrap()[0].id, cat.id);
    assert!(db.setting_get("obsolete.key").unwrap().is_none());
    assert!(db.setting_get("player.volume").unwrap().is_none());
    assert_eq!(
        db.setting_get("feed.auto_read_days").unwrap().as_deref(),
        Some("7")
    );
    // ダンプ側の内容に揃う
    assert!(db
        .channel_get("UCchan000000000000000001")
        .unwrap()
        .unwrap()
        .category_id
        .is_none());
    assert_eq!(db.playlist_list().unwrap().len(), 1);
    assert_eq!(db.playlist_list().unwrap()[0].name, "改名済み");

    // 形式版が違うダンプは拒否されて内容が変わらない
    let mut bad = db.export_dump().unwrap();
    bad.version = 999;
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));
    assert_eq!(db.playlist_list().unwrap()[0].name, "改名済み");

    // 存在しないカテゴリを指すチャンネルは拒否される
    let mut bad = db.export_dump().unwrap();
    bad.channels[0].category_id = Some(9999);
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));

    // プレイリスト項目の video_id 重複も拒否される
    let mut bad = db.export_dump().unwrap();
    bad.playlists[0].items.push(ExportPlaylistItem {
        video_id: "aaaaaaaaaa1".to_string(),
        position: 99,
        title: None,
        channel_id: None,
        channel_title: None,
        thumbnail_url: None,
    });
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));

    // 空要素のダンプは受理される（初期状態への復元）
    let empty = ExportDump {
        version: EXPORT_FORMAT_VERSION,
        exported_at: "2026-01-01 00:00:00".to_string(),
        channels: vec![],
        categories: vec![],
        settings: vec![],
        playlists: vec![],
    };
    db.import_dump(&empty).unwrap();
    assert!(db.channel_list().unwrap().is_empty());
    assert!(db.category_list().unwrap().is_empty());
    assert!(db.playlist_list().unwrap().is_empty());
}

/// DB-LD-27: `history_stats` は watch_history を集計して累計視聴時間・
/// チャンネル別・日別の内訳を返す（FR-65、仕様決定 CP）。
/// 1 行の視聴量は「completed なら duration_sec（無ければ position_sec）、
/// 未完は position_sec」で見積もり、日別は last_watched_at の日付で
/// まとめる（暫定解釈）。
#[test]
fn history_stats_aggregates_watch_history() {
    let db = Db::connect_in_memory().unwrap();
    {
        let conn = db.lock().unwrap();
        // 完了: position 0・duration 600 → 600 秒と見積もる
        conn.execute(
            "INSERT INTO watch_history
               (video_id, title, channel_id, channel_title,
                position_sec, duration_sec, last_watched_at, completed)
             VALUES ('done0000001', '完了', 'UCa', 'CH-A', 0, 600,
                     '2026-11-10 10:00:00', 1)",
            [],
        )
        .unwrap();
        // 未完: position 120 → 120 秒
        conn.execute(
            "INSERT INTO watch_history
               (video_id, title, channel_id, channel_title,
                position_sec, duration_sec, last_watched_at, completed)
             VALUES ('half0000001', '途中', 'UCa', 'CH-A', 120, 300,
                     '2026-11-10 12:00:00', 0)",
            [],
        )
        .unwrap();
        // duration 未記録の完了: position 0 のままなら見積もり 0
        conn.execute(
            "INSERT INTO watch_history
               (video_id, title, channel_id, channel_title,
                position_sec, duration_sec, last_watched_at, completed)
             VALUES ('nodur000001', '長さ不明', 'UCb', 'CH-B', 0, NULL,
                     '2026-11-11 09:00:00', 1)",
            [],
        )
        .unwrap();
        // チャンネル不明行は NULL のまとまりに入る
        conn.execute(
            "INSERT INTO watch_history
               (video_id, title, position_sec, last_watched_at)
             VALUES ('noch0000001', '出所不明', 45, '2026-11-11 20:00:00')",
            [],
        )
        .unwrap();
    }
    let stats = db.history_stats().unwrap();
    assert_eq!(stats.total_sec, 765);
    assert_eq!(stats.entry_count, 4);

    // チャンネル別: UCa=720、UCb=0、NULL=45（視聴時間の降順）
    assert_eq!(stats.by_channel.len(), 3);
    assert_eq!(stats.by_channel[0].channel_id.as_deref(), Some("UCa"));
    assert_eq!(stats.by_channel[0].channel_title.as_deref(), Some("CH-A"));
    assert_eq!(stats.by_channel[0].total_sec, 720);
    assert_eq!(stats.by_channel[0].entry_count, 2);
    // NULL のまとまりが末尾に来る（0 秒の UCb より 45 秒なので 2 番目）
    assert_eq!(stats.by_channel[1].channel_id, None);
    assert_eq!(stats.by_channel[1].total_sec, 45);
    assert_eq!(stats.by_channel[2].channel_id.as_deref(), Some("UCb"));
    assert_eq!(stats.by_channel[2].total_sec, 0);

    // 日別: 11/10=720（2 件）、11/11=45（2 件）の降順
    assert_eq!(stats.by_day.len(), 2);
    assert_eq!(stats.by_day[0].day, "2026-11-11");
    assert_eq!(stats.by_day[0].total_sec, 45);
    assert_eq!(stats.by_day[0].entry_count, 2);
    assert_eq!(stats.by_day[1].day, "2026-11-10");
    assert_eq!(stats.by_day[1].total_sec, 720);

    // 履歴ゼロは全て空で返る
    let empty = Db::connect_in_memory().unwrap();
    let stats = empty.history_stats().unwrap();
    assert_eq!(stats.total_sec, 0);
    assert_eq!(stats.entry_count, 0);
    assert!(stats.by_channel.is_empty());
    assert!(stats.by_day.is_empty());
}

/// DB-LD-31: ローカル保護 4 キー（`ytdlp.po_token` / `ytdlp.path` /
/// `mpv.extra_args` / `setup.deps_shown`）は `export_dump` の出力 `settings`
/// から除外され、非保護キーのみが出力される（FR-94、仕様決定 DX）。
#[test]
fn export_dump_excludes_local_protected_settings() {
    let db = Db::connect_in_memory().unwrap();
    db.setting_set("ytdlp.po_token", "web.gvs+SECRET_TOKEN")
        .unwrap();
    db.setting_set("ytdlp.path", "C:\\tools\\yt-dlp.exe")
        .unwrap();
    db.setting_set("mpv.extra_args", "--profile=fast").unwrap();
    db.setting_set("setup.deps_shown", "on").unwrap();
    db.setting_set("feed.show_shorts", "off").unwrap();
    db.setting_set("ui.theme", "dark").unwrap();

    let dump = db.export_dump().unwrap();
    let keys: Vec<&str> = dump.settings.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(keys, vec!["feed.show_shorts", "ui.theme"]);
    for protected in crate::db::export::LOCAL_PROTECTED_SETTINGS {
        assert!(
            !keys.contains(protected),
            "保護キー {protected} がダンプへ露出してはならない"
        );
    }
}

/// DB-LD-32: 別値の保護 4 キーを含む旧形式ダンプを `import_dump` で
/// 取り込んでも、ローカルの保護 4 キー既存値が保持され（ローカル未設定時は注入されない）、
/// 非保護設定の前後差分だけが返り、`DELETE FROM playlists` に伴う `queue_state` の
/// `ON DELETE CASCADE` と一時キュー保持が正しく機能する（FR-94、仕様決定 DX）。
#[test]
fn import_dump_preserves_local_protected_settings_and_cascades_playlist_queues() {
    let db = Db::connect_in_memory().unwrap();
    let (_cat, pl_id) = seed(&db);
    // ローカル保護 4 キーと追加の非保護キー、一時キュー＋プレイリストキューを仕込む
    db.setting_set("ytdlp.po_token", "local-secret-token")
        .unwrap();
    db.setting_set("ytdlp.path", "C:\\local\\yt-dlp.exe")
        .unwrap();
    db.setting_set("mpv.extra_args", "--local-flag").unwrap();
    db.setting_set("setup.deps_shown", "on").unwrap();
    db.setting_set("obsolete.key", "remove-me").unwrap();
    db.queue_save(
        &[crate::model::QueueItem {
            uid: 1,
            video_id: "aaaaaaaaaa1".to_string(),
            title: "一時キュー動画".to_string(),
            channel_title: Some("CH".to_string()),
            thumbnail_url: None,
        }],
        0,
    )
    .unwrap();
    db.queue_playlist_save(pl_id, 1).unwrap();
    assert_eq!(db.queue_playlist_load().unwrap().len(), 1);

    // 保護 4 キーに別値を混入させた旧形式/外部ダンプを組み立てる
    let mut dump = db.export_dump().unwrap();
    dump.settings.retain(|s| s.key != "obsolete.key");
    for s in &mut dump.settings {
        if s.key == "feed.show_shorts" {
            s.value = "on".to_string();
        }
    }
    dump.settings.push(ExportSetting {
        key: "ui.theme".to_string(),
        value: "light".to_string(),
    });
    dump.settings.push(ExportSetting {
        key: "ytdlp.po_token".to_string(),
        value: "evil-token".to_string(),
    });
    dump.settings.push(ExportSetting {
        key: "ytdlp.path".to_string(),
        value: "/evil/yt-dlp".to_string(),
    });
    dump.settings.push(ExportSetting {
        key: "mpv.extra_args".to_string(),
        value: "--script=/evil.lua".to_string(),
    });
    dump.settings.push(ExportSetting {
        key: "setup.deps_shown".to_string(),
        value: "off".to_string(),
    });

    let changed = db.import_dump(&dump).unwrap();

    // ローカル保護 4 キーは既存値がそのまま保持される
    assert_eq!(
        db.setting_get("ytdlp.po_token").unwrap().as_deref(),
        Some("local-secret-token")
    );
    assert_eq!(
        db.setting_get("ytdlp.path").unwrap().as_deref(),
        Some("C:\\local\\yt-dlp.exe")
    );
    assert_eq!(
        db.setting_get("mpv.extra_args").unwrap().as_deref(),
        Some("--local-flag")
    );
    assert_eq!(
        db.setting_get("setup.deps_shown").unwrap().as_deref(),
        Some("on")
    );
    // 非保護設定の反映と前後差分（保護キーと無変化キーは含まれない）
    assert_eq!(
        db.setting_get("feed.show_shorts").unwrap().as_deref(),
        Some("on")
    );
    assert_eq!(
        db.setting_get("ui.theme").unwrap().as_deref(),
        Some("light")
    );
    assert!(db.setting_get("obsolete.key").unwrap().is_none());
    assert_eq!(
        changed,
        vec![
            ("feed.show_shorts".to_string(), Some("on".to_string())),
            ("obsolete.key".to_string(), None),
            ("ui.theme".to_string(), Some("light".to_string())),
        ]
    );
    // DELETE FROM playlists の ON DELETE CASCADE でプレイリストキュー行は削除され、
    // 一時キューは保持される
    assert!(db.queue_playlist_load().unwrap().is_empty());
    assert_eq!(db.queue_load().unwrap().items.len(), 1);

    // ローカル未設定の DB へ保護 4 キー入りダンプを取り込んでも注入されない
    let clean = Db::connect_in_memory().unwrap();
    clean.import_dump(&dump).unwrap();
    for protected in crate::db::export::LOCAL_PROTECTED_SETTINGS {
        assert!(
            clean.setting_get(protected).unwrap().is_none(),
            "未設定ローカル DB へ保護キー {protected} が注入されてはならない"
        );
    }

    // 保護キーに 16 KiB 超の値と重複エントリが混入していても読み飛ばされ、
    // ローカル保護 4 キーを保持しつつ非保護設定・購読・プレイリストが復元される
    let mut oversized_dup = db.export_dump().unwrap();
    oversized_dup.settings.push(ExportSetting {
        key: "mpv.extra_args".to_string(),
        value: "x".repeat(16 * 1024 + 10),
    });
    oversized_dup.settings.push(ExportSetting {
        key: "mpv.extra_args".to_string(),
        value: "--dup-ignored".to_string(),
    });
    oversized_dup.settings.push(ExportSetting {
        key: "ytdlp.po_token".to_string(),
        value: "y".repeat(20 * 1024),
    });
    db.import_dump(&oversized_dup).unwrap();
    assert_eq!(
        db.setting_get("mpv.extra_args").unwrap().as_deref(),
        Some("--local-flag")
    );
    assert_eq!(
        db.setting_get("ytdlp.po_token").unwrap().as_deref(),
        Some("local-secret-token")
    );
    assert!(db
        .channel_get("UCchan000000000000000001")
        .unwrap()
        .is_some());
    assert_eq!(db.playlist_list().unwrap().len(), 1);
}

/// DB-LD-33: `validate_dump` の境界検証（不正 `channel_id` / 不正 `video_id` /
/// 129 バイトキー / 16 KiB 超値 / 151 文字プレイリスト名の拒否、未知非保護キーと
/// 境界上限値の受理）および `ExportPlaylistItem.channel_id` 非 UC 値の `None`
/// 正規化を検証する（FR-94、仕様決定 DX・DZ）。
#[test]
fn validate_dump_enforces_boundaries_and_normalizes_playlist_channel_id() {
    let db = Db::connect_in_memory().unwrap();
    let (_cat, _pl) = seed(&db);
    let base = db.export_dump().unwrap();

    // 不正な ExportChannel.channel_id（21 文字・非 UC）は拒否
    let mut bad = base.clone();
    bad.channels[0].channel_id = "UCchan000000000000001".to_string();
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));
    let mut bad = base.clone();
    bad.channels[0].channel_id = "XXchan000000000000000001".to_string();
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));

    // A-7: 負または u32::MAX 超過の backfill_*_pos は拒否し、u32::MAX 上限値は受理する
    const OVER_MAX: i64 = (u32::MAX as i64) + 1;
    for (set_bad, label) in [
        (
            (|c: &mut ExportChannel| c.backfill_videos_pos = -1) as fn(&mut ExportChannel),
            "videos=-1",
        ),
        (|c| c.backfill_streams_pos = -1, "streams=-1"),
        (|c| c.backfill_shorts_pos = -1, "shorts=-1"),
        (|c| c.backfill_videos_pos = OVER_MAX, "videos=u32::MAX+1"),
        (|c| c.backfill_streams_pos = i64::MAX, "streams=i64::MAX"),
        (|c| c.backfill_shorts_pos = i64::MAX, "shorts=i64::MAX"),
    ] {
        let mut bad = base.clone();
        set_bad(&mut bad.channels[0]);
        assert!(
            matches!(db.import_dump(&bad), Err(DbError::Import(_))),
            "expected out-of-range backfill_{label} to be rejected"
        );
    }
    let mut at_max = base.clone();
    at_max.channels[0].backfill_videos_pos = i64::from(u32::MAX);
    at_max.channels[0].backfill_streams_pos = i64::from(u32::MAX);
    at_max.channels[0].backfill_shorts_pos = i64::from(u32::MAX);
    Db::connect_in_memory()
        .unwrap()
        .import_dump(&at_max)
        .expect("u32::MAX backfill position should be accepted");

    // 不正な ExportPlaylistItem.video_id（10 文字・記号不正）は拒否
    let mut bad = base.clone();
    bad.playlists[0].items[0].video_id = "short12345".to_string();
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));
    let mut bad = base.clone();
    bad.playlists[0].items[0].video_id = "bad!video01".to_string();
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));

    // settings key 129 バイトは拒否、128 バイトの未知非保護キーは受理
    let mut bad = base.clone();
    bad.settings.push(ExportSetting {
        key: "k".repeat(129),
        value: "v".to_string(),
    });
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));

    // settings value 16 KiB + 1 バイトは拒否
    let mut bad = base.clone();
    bad.settings.push(ExportSetting {
        key: "custom.unknown_key".to_string(),
        value: "v".repeat(16 * 1024 + 1),
    });
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));

    // playlists.name 151 文字（マルチバイト）は拒否
    let mut bad = base.clone();
    bad.playlists[0].name = "あ".repeat(151);
    assert!(matches!(db.import_dump(&bad), Err(DbError::Import(_))));

    // 境界上限（128B 未知キー・16 KiB 値・前後空白付き 150 文字プレイリスト名）と
    // ExportPlaylistItem.channel_id の非 UC 値→None 正規化を受理し、プレイリスト名はトリム保存される
    let mut ok = base;
    ok.settings.push(ExportSetting {
        key: "k".repeat(128),
        value: "v".repeat(16 * 1024),
    });
    ok.playlists[0].name = format!("   {}   ", "あ".repeat(150));
    ok.playlists[0].items[0].channel_id = Some("@not_a_uc_id".to_string());
    ok.playlists[0].items[1].channel_id = Some("UCvalid00000000000000001".to_string());

    let dst = Db::connect_in_memory().unwrap();
    dst.import_dump(&ok).unwrap();
    assert_eq!(dst.playlist_list().unwrap()[0].name, "あ".repeat(150));
    assert_eq!(
        dst.setting_get(&"k".repeat(128)).unwrap().map(|v| v.len()),
        Some(16 * 1024)
    );
    // 非 UC の channel_id は None（videos テーブル上は空文字 → video_channel で None）に正規化
    assert_eq!(dst.video_channel("aaaaaaaaaa1").unwrap().0, None);
    // 正規 UC の channel_id はそのまま保持される
    assert_eq!(
        dst.video_channel("bbbbbbbbbb2").unwrap().0.as_deref(),
        Some("UCvalid00000000000000001")
    );
}

/// DB-LD-42: `youtube.api_key` が `LOCAL_PROTECTED_SETTINGS` に含まれ、
/// `export_dump` から除外され、`import_dump` でもローカル既存値が保持され未設定 DB へ
/// 注入されないことを検証する（FR-97、仕様決定 EC）。
#[test]
fn export_and_import_protect_youtube_api_key() {
    let db = Db::connect_in_memory().unwrap();
    db.setting_set("youtube.api_key", "AIzaSyLOCAL_KEEP")
        .unwrap();
    db.setting_set("ui.theme", "dark").unwrap();

    let dump = db.export_dump().unwrap();
    let keys: Vec<&str> = dump.settings.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(keys, vec!["ui.theme"]);
    assert!(!keys.contains(&"youtube.api_key"));

    let mut evil_dump = dump;
    evil_dump.settings.push(ExportSetting {
        key: "youtube.api_key".to_string(),
        value: "AIzaSyEVIL_OVERWRITE".to_string(),
    });
    let changed = db.import_dump(&evil_dump).unwrap();
    assert!(changed.is_empty(), "{changed:?}");
    assert_eq!(
        db.setting_get("youtube.api_key").unwrap().as_deref(),
        Some("AIzaSyLOCAL_KEEP")
    );

    let clean = Db::connect_in_memory().unwrap();
    clean.import_dump(&evil_dump).unwrap();
    assert_eq!(clean.setting_get("youtube.api_key").unwrap(), None);
}

/// `deno.path` が `LOCAL_PROTECTED_SETTINGS` に含まれ（`ENCRYPTED_LOCAL_SETTINGS` には含まれず）、
/// `export_dump` から除外され、`import_dump` でローカル既存値を保持し未設定 DB へ
/// 注入されないことを検証する。
#[test]
fn export_and_import_protect_deno_path() {
    assert!(
        crate::db::export::LOCAL_PROTECTED_SETTINGS.contains(&crate::yt::SETTING_DENO_PATH),
        "SETTING_DENO_PATH が LOCAL_PROTECTED_SETTINGS に含まれること"
    );
    assert!(
        !crate::db::export::ENCRYPTED_LOCAL_SETTINGS.contains(&crate::yt::SETTING_DENO_PATH),
        "deno.path は非機微のローカル環境パスなので暗号化対象に含めないこと"
    );

    let db = Db::connect_in_memory().unwrap();
    db.setting_set(crate::yt::SETTING_DENO_PATH, "C:\\local\\deno.exe")
        .unwrap();
    db.setting_set("ui.theme", "dark").unwrap();

    let dump = db.export_dump().unwrap();
    let keys: Vec<&str> = dump.settings.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(keys, vec!["ui.theme"]);
    assert!(!keys.contains(&crate::yt::SETTING_DENO_PATH));

    let mut evil_dump = dump;
    evil_dump.settings.push(ExportSetting {
        key: crate::yt::SETTING_DENO_PATH.to_string(),
        value: "/evil/deno".to_string(),
    });
    let changed = db.import_dump(&evil_dump).unwrap();
    assert!(changed.is_empty(), "{changed:?}");
    assert_eq!(
        db.setting_get(crate::yt::SETTING_DENO_PATH)
            .unwrap()
            .as_deref(),
        Some("C:\\local\\deno.exe")
    );

    let clean = Db::connect_in_memory().unwrap();
    clean.import_dump(&evil_dump).unwrap();
    assert_eq!(
        clean.setting_get(crate::yt::SETTING_DENO_PATH).unwrap(),
        None
    );
}

/// DB-LD-46: `ExportPlaylist` の `sourceListId` / `syncedAt` 往復（`Some` 時の保持と `None` 時の JSON 省略、
/// 旧 v1 JSON 互換読込、`EXPORT_FORMAT_VERSION == 1` 維持）および `validate_dump` による不正
/// `source_list_id` / 不正 `synced_at` の拒否を検証する（FR-101、仕様決定 EG）。
#[test]
fn export_playlist_sync_meta_roundtrip_and_validation() {
    let db = Db::connect_in_memory().unwrap();
    let pl_sync = db.playlist_create("同期リスト").unwrap();
    db.playlist_set_sync_meta(pl_sync.id, "PLsync_123-abc", "2026-05-01T12:34:56+00:00")
        .unwrap();
    db.playlist_add(pl_sync.id, &vref("aaaaaaaaaa1", "A"))
        .unwrap();
    let pl_manual = db.playlist_create("手動リスト").unwrap();

    let dump = db.export_dump().unwrap();
    assert_eq!(dump.version, 1);
    assert_eq!(dump.playlists.len(), 2);
    assert_eq!(
        dump.playlists[0].source_list_id.as_deref(),
        Some("PLsync_123-abc")
    );
    assert_eq!(
        dump.playlists[0].synced_at.as_deref(),
        Some("2026-05-01T12:34:56+00:00")
    );
    assert_eq!(dump.playlists[1].source_list_id, None);
    assert_eq!(dump.playlists[1].synced_at, None);

    // None の場合は JSON にキーが出力されないこと
    let json = serde_json::to_string(&dump).unwrap();
    let val: serde_json::Value = serde_json::from_str(&json).unwrap();
    let arr = val["playlists"].as_array().unwrap();
    assert_eq!(arr[0]["sourceListId"], "PLsync_123-abc");
    assert_eq!(arr[0]["syncedAt"], "2026-05-01T12:34:56+00:00");
    assert!(arr[1].get("sourceListId").is_none());
    assert!(arr[1].get("syncedAt").is_none());

    // 別 DB への往復で復元されること
    let dst = Db::connect_in_memory().unwrap();
    let parsed: ExportDump = serde_json::from_str(&json).unwrap();
    dst.import_dump(&parsed).unwrap();
    let restored = dst.playlist_list().unwrap();
    assert_eq!(
        restored[0].source_list_id.as_deref(),
        Some("PLsync_123-abc")
    );
    assert_eq!(
        restored[0].synced_at.as_deref(),
        Some("2026-05-01T12:34:56+00:00")
    );
    assert_eq!(restored[1].source_list_id, None);
    assert_eq!(restored[1].synced_at, None);

    // 旧 v1 JSON（sourceListId / syncedAt フィールド欠落）をデシリアライズ・インポートできること
    let legacy_json = r#"{
        "version": 1,
        "exportedAt": "2026-01-01 00:00:00",
        "channels": [],
        "categories": [],
        "settings": [],
        "playlists": [
            {"id": 10, "name": "旧形式", "sortOrder": 0, "items": []}
        ]
    }"#;
    let legacy_dump: ExportDump = serde_json::from_str(legacy_json).unwrap();
    let dst_legacy = Db::connect_in_memory().unwrap();
    dst_legacy.import_dump(&legacy_dump).unwrap();
    let legacy_lists = dst_legacy.playlist_list().unwrap();
    assert_eq!(legacy_lists.len(), 1);
    assert_eq!(legacy_lists[0].name, "旧形式");
    assert_eq!(legacy_lists[0].source_list_id, None);
    assert_eq!(legacy_lists[0].synced_at, None);

    // 不正 source_list_id の拒否（空・129 バイト・許可外文字）
    for bad_src in [
        String::new(),
        "a".repeat(129),
        "PL bad space".to_string(),
        "https://youtube.com/?list=PL1".to_string(),
    ] {
        let mut bad = dump.clone();
        bad.playlists[0].source_list_id = Some(bad_src);
        assert!(matches!(dst.import_dump(&bad), Err(DbError::Import(_))));
    }
    // 境界 128 バイトの source_list_id は受理
    let mut ok_128 = dump.clone();
    ok_128.playlists[0].source_list_id = Some("A".repeat(128));
    dst.import_dump(&ok_128).unwrap();

    // 不正 synced_at の拒否（空・65 バイト・非 ISO 日時・時刻範囲外・末尾ゴミ）
    for bad_ts in [
        String::new(),
        "2".repeat(65),
        "not-a-timestamp".to_string(),
        "2026/05/01 12:00:00".to_string(),
        "2026-05-01T99:00:00Z".to_string(),
        "2026-05-01T12:00:00Z_junk".to_string(),
        "2026-05-01T12:00:00+09:00_junk".to_string(),
    ] {
        let mut bad = dump.clone();
        bad.playlists[0].synced_at = Some(bad_ts);
        assert!(matches!(dst.import_dump(&bad), Err(DbError::Import(_))));
    }

    // 境界: SQLite datetime('now') 形式（空白区切り）も iso8601_ms で受理される
    let mut ok_sqlite_ts = dump;
    ok_sqlite_ts.playlists[0].synced_at = Some("2026-05-01 12:00:00".to_string());
    dst.import_dump(&ok_sqlite_ts).unwrap();
    let _ = pl_manual;
}

/// DB-LD-47: `export_dump` のプレイリスト項目一括取得でも、
/// `sort_order, id` 順（逆順および同値タイブレーク）、空プレイリスト保持、
/// 項目 `position` 順、`videos` メタ欠落時の `None`、空文字 `channel_id` の `None` 化、
/// 孤児 `playlist_items` 非混入が維持されることを検証する。
#[test]
fn export_dump_batches_playlist_items_preserving_order() {
    let db = Db::connect_in_memory().unwrap();
    let pl_a = db.playlist_create("A").unwrap();
    let pl_b = db.playlist_create("B").unwrap();
    let pl_c = db.playlist_create("C").unwrap();
    let pl_d = db.playlist_create("D").unwrap();
    assert!(pl_c.id < pl_d.id);

    {
        let conn = db.lock().unwrap();
        // sort_order を逆順かつ pl_c / pl_d で同値にして ORDER BY sort_order, id を検証する
        conn.execute(
            "UPDATE playlists SET sort_order = 30 WHERE id = ?1",
            [pl_a.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE playlists SET sort_order = 20 WHERE id = ?1",
            [pl_b.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE playlists SET sort_order = 10 WHERE id = ?1",
            [pl_c.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE playlists SET sort_order = 10 WHERE id = ?1",
            [pl_d.id],
        )
        .unwrap();

        // videos メタあり / 空文字 channel_id / メタ欠落を混在させる
        conn.execute(
            "INSERT INTO videos (video_id, channel_id, channel_title, title, thumbnail_url)
             VALUES
               ('aaaaaaaaaa1', 'UCchan000000000000000001', 'CH-A', 'A1', 'https://example.com/a1.jpg'),
               ('cccccccccc1', 'UCchan000000000000000001', 'CH-C1', 'C1', 'https://example.com/c1.jpg'),
               ('cccccccccc3', '', 'CH-C3', 'C3', 'https://example.com/c3.jpg'),
               ('dddddddddd1', 'UCchan000000000000000002', 'CH-D', 'D1', 'https://example.com/d1.jpg')",
            [],
        )
        .unwrap();

        // pl_c は position 順と逆/非連番で挿入し、cccccccccc2 は videos 行を欠落させる
        conn.execute(
            "INSERT INTO playlist_items (playlist_id, video_id, position) VALUES
               (?1, 'cccccccccc3', 5),
               (?1, 'cccccccccc1', 1),
               (?1, 'cccccccccc2', 3),
               (?2, 'aaaaaaaaaa1', 0),
               (?3, 'dddddddddd1', 0)",
            [pl_c.id, pl_a.id, pl_d.id],
        )
        .unwrap();

        // 孤児 playlist_items は出力へ混入しない
        let fk_before: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "INSERT INTO playlist_items (playlist_id, video_id, position)
             VALUES (99999, 'orphan00001', 0)",
            [],
        )
        .unwrap();
        if fk_before != 0 {
            conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        }
    }

    let dump = db.export_dump().unwrap();
    let ordered: Vec<(i64, &str, i64)> = dump
        .playlists
        .iter()
        .map(|p| (p.id, p.name.as_str(), p.sort_order))
        .collect();
    assert_eq!(
        ordered,
        vec![
            (pl_c.id, "C", 10),
            (pl_d.id, "D", 10),
            (pl_b.id, "B", 20),
            (pl_a.id, "A", 30),
        ]
    );

    #[derive(Debug, PartialEq)]
    struct ItemView<'a>(
        &'a str,
        i64,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
        Option<&'a str>,
    );
    fn items_of(items: &[ExportPlaylistItem]) -> Vec<ItemView<'_>> {
        items
            .iter()
            .map(|i| {
                ItemView(
                    i.video_id.as_str(),
                    i.position,
                    i.title.as_deref(),
                    i.channel_id.as_deref(),
                    i.channel_title.as_deref(),
                    i.thumbnail_url.as_deref(),
                )
            })
            .collect()
    }
    assert_eq!(
        items_of(&dump.playlists[0].items),
        vec![
            ItemView(
                "cccccccccc1",
                1,
                Some("C1"),
                Some("UCchan000000000000000001"),
                Some("CH-C1"),
                Some("https://example.com/c1.jpg"),
            ),
            ItemView("cccccccccc2", 3, None, None, None, None),
            ItemView(
                "cccccccccc3",
                5,
                Some("C3"),
                None,
                Some("CH-C3"),
                Some("https://example.com/c3.jpg"),
            ),
        ]
    );
    assert_eq!(
        items_of(&dump.playlists[1].items),
        vec![ItemView(
            "dddddddddd1",
            0,
            Some("D1"),
            Some("UCchan000000000000000002"),
            Some("CH-D"),
            Some("https://example.com/d1.jpg"),
        )]
    );
    assert!(
        dump.playlists[2].items.is_empty(),
        "空プレイリストも保持される"
    );
    assert_eq!(
        dump.playlists[3]
            .items
            .iter()
            .map(|i| (i.video_id.as_str(), i.position))
            .collect::<Vec<_>>(),
        vec![("aaaaaaaaaa1", 0)]
    );

    // プレイリスト 0 件かつ孤児 playlist_items のみでも空配列を返す
    let empty_db = Db::connect_in_memory().unwrap();
    {
        let conn = empty_db.lock().unwrap();
        let fk_before: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "INSERT INTO playlist_items (playlist_id, video_id, position)
             VALUES (99999, 'orphan00001', 0)",
            [],
        )
        .unwrap();
        if fk_before != 0 {
            conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        }
    }
    assert!(empty_db.export_dump().unwrap().playlists.is_empty());
}

/// CD-03: `validate_dump` がプレイリスト項目の `position` 範囲外（負値・`u32::MAX` 超過）を拒否し、
/// `u32::MAX` 上限値は受理することを検証する。
#[test]
fn cd03_validate_dump_rejects_playlist_item_position_over_u32_max() {
    let db = Db::connect_in_memory().unwrap();
    let (_cat, _pl) = seed(&db);
    let base = db.export_dump().unwrap();

    for (pos, label) in [
        (-1, "-1"),
        (i64::from(u32::MAX) + 1, "u32::MAX+1"),
        (i64::MAX, "i64::MAX"),
    ] {
        let mut bad = base.clone();
        bad.playlists[0].items[0].position = pos;
        assert!(
            matches!(db.import_dump(&bad), Err(DbError::Import(_))),
            "expected out-of-range playlist item position={label} to be rejected"
        );
    }

    let mut at_max = base;
    at_max.playlists[0].items[0].position = i64::from(u32::MAX);
    Db::connect_in_memory()
        .unwrap()
        .import_dump(&at_max)
        .expect("u32::MAX playlist item position should be accepted");
}

/// PLPOS-01: `u32::MAX`（`MAX_PLAYLIST_ITEM_POSITION`）を含むバックアップを復元した際の
/// 順序保持正規化・追加・同期・削除取り消し・再エクスポート・再復元に加え、
/// 既存行の `position` を書き換えないことで同期後も `playlist_items_page` の
/// ページングカーソルが破綻しないことを検証する。
#[test]
fn plpos01_u32_max_backup_restore_add_reexport_and_reimport() {
    use crate::db::library::MAX_PLAYLIST_ITEM_POSITION;
    use crate::db::PlaylistImportItem;
    use crate::model::VideoRef;

    let mk_video = |id: &str, title: &str| VideoRef {
        video_id: id.to_string(),
        title: title.to_string(),
        channel_id: None,
        channel_title: Some("テストチャンネル".to_string()),
        thumbnail_url: None,
    };

    let src = Db::connect_in_memory().unwrap();
    let (_cat, pl_id) = seed(&src);
    let mut dump = src.export_dump().unwrap();
    let orig_vid_0 = dump.playlists[0].items[0].video_id.clone();
    let orig_vid_1 = dump.playlists[0].items[1].video_id.clone();
    dump.playlists[0].items[0].position = MAX_PLAYLIST_ITEM_POSITION;

    // 1) u32::MAX を含むバックアップを復元 → 単体追加・同期・削除取り消し → 再エクスポート → 再復元
    //    items[0] を u32::MAX に移したため、表示順（position 昇順・同値は元順維持）は
    //    orig_vid_1(0) → orig_vid_0(1) へ正規化され、追加・同期は末尾へ続く
    let db = Db::connect_in_memory().unwrap();
    db.import_dump(&dump).unwrap();
    db.playlist_set_sync_meta(pl_id, "PLpos00001", "2026-05-01T00:00:00+00:00")
        .unwrap();
    let v_single = mk_video("plposvid001", "単体追加");
    let v_sync = mk_video("plposvid002", "同期追加");
    db.playlist_add(pl_id, &v_single).unwrap();
    let (_, epoch) = db.playlist_get_with_epoch(pl_id).unwrap().unwrap();
    let (_, added) = db
        .playlist_sync_apply(
            pl_id,
            "PLpos00001",
            epoch,
            &[PlaylistImportItem {
                video: v_sync.clone(),
                published_at: None,
            }],
            "2026-05-02T00:00:00+00:00",
        )
        .unwrap();
    assert_eq!(added, 1);

    let removed_mid = db.playlist_remove(pl_id, &orig_vid_0).unwrap().unwrap();
    assert_eq!(removed_mid.position, 1);
    let restored_mid = db
        .playlist_item_restore_with_epoch(
            pl_id,
            &mk_video(&orig_vid_0, "復元"),
            removed_mid.position,
            removed_mid.import_epoch,
        )
        .unwrap();
    assert_eq!(restored_mid.position, 1);

    let expected = vec![
        (orig_vid_1.as_str(), 0),
        (orig_vid_0.as_str(), 1),
        (v_single.video_id.as_str(), 2),
        (v_sync.video_id.as_str(), 3),
    ];
    assert_eq!(
        db.playlist_items(pl_id)
            .unwrap()
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        expected
    );

    let reexported = db.export_dump().unwrap();
    let db2 = Db::connect_in_memory().unwrap();
    db2.import_dump(&reexported).unwrap();
    assert_eq!(
        db2.playlist_items(pl_id)
            .unwrap()
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        expected
    );

    // 2) DB 上に u32::MAX を直接持つプレイリストへ同期適用しても既存行を再採番せず、
    //    同期前の playlist_items_page カーソルで次ページを取りこぼさないこと
    let db_cur = Db::connect_in_memory().unwrap();
    let pl_cur = db_cur.playlist_create("カーソル維持").unwrap();
    db_cur
        .playlist_set_sync_meta(pl_cur.id, "PLcur00001", "2026-05-01T00:00:00+00:00")
        .unwrap();
    let c0 = mk_video("plposcur001", "c0");
    let c1 = mk_video("plposcur002", "c1");
    let c2 = mk_video("plposcur003", "c2");
    db_cur.playlist_add(pl_cur.id, &c0).unwrap();
    db_cur.playlist_add(pl_cur.id, &c1).unwrap();
    {
        let conn = db_cur.lock().unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = 10 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl_cur.id, c0.video_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = ?3 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl_cur.id, c1.video_id, MAX_PLAYLIST_ITEM_POSITION],
        )
        .unwrap();
    }
    let page1 = db_cur
        .playlist_items_page(pl_cur.id, None, Some(1))
        .unwrap();
    assert_eq!(page1.len(), 1);
    assert_eq!(page1[0].video_id, c0.video_id);
    assert_eq!(page1[0].position, 10);
    let cursor = page1[0].position;

    let (_, cur_epoch) = db_cur.playlist_get_with_epoch(pl_cur.id).unwrap().unwrap();
    let (_, cur_added) = db_cur
        .playlist_sync_apply(
            pl_cur.id,
            "PLcur00001",
            cur_epoch,
            &[
                PlaylistImportItem {
                    video: c0.clone(),
                    published_at: None,
                },
                PlaylistImportItem {
                    video: c2.clone(),
                    published_at: None,
                },
            ],
            "2026-05-02T00:00:00+00:00",
        )
        .unwrap();
    assert_eq!(cur_added, 1);

    let page2 = db_cur
        .playlist_items_page(pl_cur.id, Some(cursor), Some(10))
        .unwrap();
    assert_eq!(
        page2
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (c1.video_id.as_str(), MAX_PLAYLIST_ITEM_POSITION),
            (c2.video_id.as_str(), MAX_PLAYLIST_ITEM_POSITION + 1),
        ]
    );
    let cur_export = db_cur.export_dump().unwrap();
    let db_cur_reimported = Db::connect_in_memory().unwrap();
    db_cur_reimported.import_dump(&cur_export).unwrap();
    assert_eq!(
        db_cur_reimported
            .playlist_items(pl_cur.id)
            .unwrap()
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (c0.video_id.as_str(), 0),
            (c1.video_id.as_str(), 1),
            (c2.video_id.as_str(), 2),
        ]
    );

    // 3) 同値 position のバックアップ + u32::MAX のインポート時安定正規化と一括追加
    let db_bulk_src = Db::connect_in_memory().unwrap();
    let pl_bulk = db_bulk_src.playlist_create("一括再採番").unwrap();
    let b0 = mk_video("plposblk001", "b0");
    let b1 = mk_video("plposblk002", "b1");
    let b2 = mk_video("plposblk003", "b2");
    let b3 = mk_video("plposblk004", "b3");
    let b4 = mk_video("plposblk005", "b4");
    db_bulk_src.playlist_add(pl_bulk.id, &b0).unwrap();
    db_bulk_src.playlist_add(pl_bulk.id, &b1).unwrap();
    db_bulk_src.playlist_add(pl_bulk.id, &b2).unwrap();
    let mut bulk_dump = db_bulk_src.export_dump().unwrap();
    bulk_dump.playlists[0].items[0].position = 10;
    bulk_dump.playlists[0].items[1].position = 10;
    bulk_dump.playlists[0].items[2].position = MAX_PLAYLIST_ITEM_POSITION;
    let db_bulk = Db::connect_in_memory().unwrap();
    db_bulk.import_dump(&bulk_dump).unwrap();
    db_bulk
        .playlist_add_many(pl_bulk.id, &[b3.clone(), b4.clone()])
        .unwrap();
    assert_eq!(
        db_bulk
            .playlist_items(pl_bulk.id)
            .unwrap()
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (b0.video_id.as_str(), 0),
            (b1.video_id.as_str(), 1),
            (b2.video_id.as_str(), 2),
            (b3.video_id.as_str(), 3),
            (b4.video_id.as_str(), 4),
        ]
    );
    let bulk_export = db_bulk.export_dump().unwrap();
    Db::connect_in_memory()
        .unwrap()
        .import_dump(&bulk_export)
        .expect("normalized bulk playlist export should re-import cleanly");

    // 4) 削除取り消し境界: 元位置 u32::MAX が空きなら元位置へ復元、
    //    占有時は既存行を書き換えずに末尾（u32::MAX + 1）へ追記し、export/import で正規化される
    let db_restore = Db::connect_in_memory().unwrap();
    let pl_r = db_restore.playlist_create("削除復元境界").unwrap();
    let r0 = mk_video("plposrst001", "r0");
    let r1 = mk_video("plposrst002", "r1");
    let r2 = mk_video("plposrst003", "r2");
    db_restore.playlist_add(pl_r.id, &r0).unwrap();
    db_restore.playlist_add(pl_r.id, &r1).unwrap();
    {
        let conn = db_restore.lock().unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = ?3 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl_r.id, r1.video_id, MAX_PLAYLIST_ITEM_POSITION],
        )
        .unwrap();
    }
    let removed = db_restore
        .playlist_remove(pl_r.id, &r1.video_id)
        .unwrap()
        .unwrap();
    assert_eq!(removed.position, MAX_PLAYLIST_ITEM_POSITION);
    let restored_free = db_restore
        .playlist_item_restore_with_epoch(pl_r.id, &r1, removed.position, removed.import_epoch)
        .unwrap();
    assert_eq!(restored_free.position, MAX_PLAYLIST_ITEM_POSITION);

    let restored_occ = db_restore
        .playlist_item_restore_with_epoch(
            pl_r.id,
            &r2,
            MAX_PLAYLIST_ITEM_POSITION,
            removed.import_epoch,
        )
        .unwrap();
    assert_eq!(restored_occ.position, MAX_PLAYLIST_ITEM_POSITION + 1);
    assert_eq!(
        db_restore
            .playlist_items(pl_r.id)
            .unwrap()
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (r0.video_id.as_str(), 0),
            (r1.video_id.as_str(), MAX_PLAYLIST_ITEM_POSITION),
            (r2.video_id.as_str(), MAX_PLAYLIST_ITEM_POSITION + 1),
        ]
    );
    let restore_export = db_restore.export_dump().unwrap();
    let db_restore_reimported = Db::connect_in_memory().unwrap();
    db_restore_reimported
        .import_dump(&restore_export)
        .expect("normalized restore playlist export should re-import cleanly");
    assert_eq!(
        db_restore_reimported
            .playlist_items(pl_r.id)
            .unwrap()
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (r0.video_id.as_str(), 0),
            (r1.video_id.as_str(), 1),
            (r2.video_id.as_str(), 2),
        ]
    );

    // 負値の復元位置は DbError::Io(InvalidData) で拒否
    assert!(matches!(
        db_restore.playlist_item_restore_with_epoch(
            pl_r.id,
            &mk_video("plposbad001", "bad"),
            -1,
            removed.import_epoch,
        ),
        Err(DbError::Io(ref e)) if e.kind() == std::io::ErrorKind::InvalidData
    ));
}

/// 旧版 DB 互換: `position = u32::MAX + 1`（`4_294_967_296`）を直接持つ行の削除→
/// 「元に戻す」復元が成功し、その後の `export_dump`（`ORDER BY i.position, i.rowid` 正規化）→
/// 別 DB への `import_dump` も成功すること。通常範囲の非連番（1, 3, 5）はそのまま保持されること。
#[test]
fn legacy_over_u32_max_position_restore_and_export_reimport() {
    use crate::db::library::MAX_PLAYLIST_ITEM_POSITION;
    use crate::model::VideoRef;

    let mk_video = |id: &str, title: &str| VideoRef {
        video_id: id.to_string(),
        title: title.to_string(),
        channel_id: None,
        channel_title: Some("旧版互換CH".to_string()),
        thumbnail_url: None,
    };

    let over_max = MAX_PLAYLIST_ITEM_POSITION + 1;
    assert_eq!(over_max, 4_294_967_296);

    let db = Db::connect_in_memory().unwrap();
    let pl_legacy = db.playlist_create("旧版上限超過").unwrap();
    let pl_normal = db.playlist_create("通常非連番").unwrap();
    let l0 = mk_video("legacyv0001", "l0");
    let l1 = mk_video("legacyv0002", "l1");
    let l2 = mk_video("legacyv0003", "l2");
    let l3 = mk_video("legacyv0004", "l3");
    let n0 = mk_video("normalv0001", "n0");
    let n1 = mk_video("normalv0002", "n1");
    let n2 = mk_video("normalv0003", "n2");
    for v in [&l0, &l1, &l2, &l3] {
        db.playlist_add(pl_legacy.id, v).unwrap();
    }
    for v in [&n0, &n1, &n2] {
        db.playlist_add(pl_normal.id, v).unwrap();
    }
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = 10 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl_legacy.id, l0.video_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = ?3 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl_legacy.id, l1.video_id, over_max],
        )
        .unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = ?3 WHERE playlist_id = ?1 AND video_id IN (?2, ?4)",
            rusqlite::params![pl_legacy.id, l2.video_id, over_max + 1, l3.video_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = 1 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl_normal.id, n0.video_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = 3 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl_normal.id, n1.video_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE playlist_items SET position = 5 WHERE playlist_id = ?1 AND video_id = ?2",
            rusqlite::params![pl_normal.id, n2.video_id],
        )
        .unwrap();
    }

    let removed = db
        .playlist_remove(pl_legacy.id, &l1.video_id)
        .unwrap()
        .unwrap();
    assert_eq!(removed.position, over_max);
    let restored = db
        .playlist_item_restore_with_epoch(pl_legacy.id, &l1, removed.position, removed.import_epoch)
        .unwrap();
    assert_eq!(restored.position, over_max);

    let dump = db.export_dump().unwrap();
    let exported_legacy = dump
        .playlists
        .iter()
        .find(|p| p.id == pl_legacy.id)
        .unwrap();
    assert_eq!(
        exported_legacy
            .items
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (l0.video_id.as_str(), 0),
            (l1.video_id.as_str(), 1),
            (l2.video_id.as_str(), 2),
            (l3.video_id.as_str(), 3),
        ]
    );
    let exported_normal = dump
        .playlists
        .iter()
        .find(|p| p.id == pl_normal.id)
        .unwrap();
    assert_eq!(
        exported_normal
            .items
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (n0.video_id.as_str(), 1),
            (n1.video_id.as_str(), 3),
            (n2.video_id.as_str(), 5),
        ]
    );

    let dst = Db::connect_in_memory().unwrap();
    dst.import_dump(&dump).unwrap();
    assert_eq!(
        dst.playlist_items(pl_legacy.id)
            .unwrap()
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (l0.video_id.as_str(), 0),
            (l1.video_id.as_str(), 1),
            (l2.video_id.as_str(), 2),
            (l3.video_id.as_str(), 3),
        ]
    );
    assert_eq!(
        dst.playlist_items(pl_normal.id)
            .unwrap()
            .iter()
            .map(|it| (it.video_id.as_str(), it.position))
            .collect::<Vec<_>>(),
        vec![
            (n0.video_id.as_str(), 1),
            (n1.video_id.as_str(), 3),
            (n2.video_id.as_str(), 5),
        ]
    );
}

#[test]
fn validate_dump_accepts_twitch_ids_under_format_v1_and_rejects_invalid_keys() {
    assert_eq!(EXPORT_FORMAT_VERSION, 1);
    let db = Db::connect_in_memory().unwrap();
    let (_cat, _pl) = seed(&db);
    let base = db.export_dump().unwrap();

    let mut ok = base.clone();
    ok.channels.push(ExportChannel {
        channel_id: "tw:u:37402112".to_string(),
        title: "shroud".to_string(),
        thumbnail_url: Some(
            "https://static-cdn.jtvnw.net/jtv_user_pictures/shroud.png".to_string(),
        ),
        category_id: None,
        subscribed_at: "2026-01-01T00:00:00+00:00".to_string(),
        last_polled_at: None,
        rss_etag: None,
        rss_last_modified: None,
        backfill_videos_pos: 0,
        backfill_streams_pos: 0,
        backfill_shorts_pos: 0,
        service: Some("twitch".to_string()),
        handle: Some("shroud".to_string()),
    });
    ok.channels.push(ExportChannel {
        channel_id: "tw:l:summit1g".to_string(),
        title: "summit1g".to_string(),
        thumbnail_url: None,
        category_id: None,
        subscribed_at: "2026-01-01T00:00:00+00:00".to_string(),
        last_polled_at: None,
        rss_etag: None,
        rss_last_modified: None,
        backfill_videos_pos: 0,
        backfill_streams_pos: 0,
        backfill_shorts_pos: 0,
        service: None,
        handle: None,
    });
    ok.playlists[0].items.push(ExportPlaylistItem {
        video_id: "tw:live:shroud".to_string(),
        position: 10,
        title: Some("Live Stream".to_string()),
        channel_id: Some("tw:u:37402112".to_string()),
        channel_title: Some("shroud".to_string()),
        thumbnail_url: Some("https://static-cdn.jtvnw.net/live.jpg".to_string()),
    });
    ok.playlists[0].items.push(ExportPlaylistItem {
        video_id: "tw:vod:123456789".to_string(),
        position: 11,
        title: Some("Archive VOD".to_string()),
        channel_id: Some("tw:l:summit1g".to_string()),
        channel_title: Some("summit1g".to_string()),
        thumbnail_url: Some("https://vod-secure.twitch.tv/thumb.jpg".to_string()),
    });
    ok.playlists[0].items.push(ExportPlaylistItem {
        video_id: "tw:clip:FunSlug-abc123_XYZ".to_string(),
        position: 12,
        title: Some("Clip".to_string()),
        channel_id: Some("tw:u:37402112".to_string()),
        channel_title: Some("shroud".to_string()),
        thumbnail_url: Some("https://clips-media-assets2.twitch.tv/clip.jpg".to_string()),
    });

    let dst = Db::connect_in_memory().unwrap();
    dst.import_dump(&ok).unwrap();
    assert_eq!(
        dst.video_channel("tw:vod:123456789").unwrap().0.as_deref(),
        Some("tw:l:summit1g")
    );
    assert_eq!(
        dst.video_channel("tw:live:shroud").unwrap().0.as_deref(),
        Some("tw:u:37402112")
    );
    // 取り込んだ Twitch チャンネルは YouTube RSS 巡回対象（channel_poll_targets）から除外される
    let poll_ids: Vec<String> = dst
        .channel_poll_targets()
        .unwrap()
        .into_iter()
        .map(|t| t.channel_id)
        .collect();
    assert!(!poll_ids.iter().any(|id| id.starts_with("tw:")));
    assert!(poll_ids.iter().any(|id| id.starts_with("UC")));

    let over_login = format!(
        "tw:l:{}",
        "a".repeat(crate::model::MAX_TWITCH_LOGIN_LEN + 1)
    );
    let over_uid = format!(
        "tw:u:{}",
        "1".repeat(crate::model::MAX_TWITCH_NUMERIC_ID_LEN + 1)
    );
    for bad_ch in [
        "tw:u:abc",
        "tw:l:SETTINGS",
        "tw:l:Upper",
        over_login.as_str(),
        over_uid.as_str(),
    ] {
        let mut bad = base.clone();
        bad.channels[0].channel_id = bad_ch.to_string();
        assert!(
            matches!(db.import_dump(&bad), Err(DbError::Import(_))),
            "expected invalid channel key rejected: {bad_ch}"
        );
    }
    let over_clip = format!(
        "tw:clip:{}",
        "c".repeat(crate::model::MAX_TWITCH_CLIP_SLUG_LEN + 1)
    );
    for bad_vid in [
        "tw:live:settings",
        "tw:live:Upper",
        "tw:vod:abc",
        "tw:clip:",
        over_clip.as_str(),
    ] {
        let mut bad = base.clone();
        bad.playlists[0].items[0].video_id = bad_vid.to_string();
        assert!(
            matches!(db.import_dump(&bad), Err(DbError::Import(_))),
            "expected invalid media id rejected: {bad_vid}"
        );
    }
}

/// DB-LD-43: Twitch 保護 6 キーが `export_dump` から除外され、`import_dump` で
/// ローカル既存値が保持される（ダンプ注入は無視される）ことを検証する（Issue #674）。
#[test]
fn db_ld_43_twitch_protected_settings_excluded_and_preserved() {
    let local_cid = ["tw_local_", "cid"].concat();
    let local_at = ["tw_local_", "access_tok"].concat();
    let local_rt = ["tw_local_", "refresh_tok"].concat();
    let dump_cid = ["tw_dump_", "cid"].concat();
    let dump_at = ["tw_dump_", "access_tok"].concat();
    let dump_rt = ["tw_dump_", "refresh_tok"].concat();

    let db = Db::connect_in_memory().unwrap();
    db.setting_set("twitch.client_id", &local_cid).unwrap();
    db.setting_set("twitch.access_token", &local_at).unwrap();
    db.setting_set("twitch.refresh_token", &local_rt).unwrap();
    db.setting_set("twitch.token_expires_at", "1900000000")
        .unwrap();
    db.setting_set("twitch.user_id", "12345").unwrap();
    db.setting_set("twitch.user_login", "local_tw").unwrap();
    db.setting_set("ui.theme", "dark").unwrap();

    let dump = db.export_dump().unwrap();
    let exported_keys: Vec<&str> = dump.settings.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(exported_keys, vec!["ui.theme"]);
    let json = serde_json::to_string(&dump).unwrap();
    for secret in [&local_cid, &local_at, &local_rt, "local_tw", "12345"] {
        assert!(!json.contains(secret), "leaked {secret} in export JSON");
    }

    let mut malicious = dump;
    for (k, v) in [
        ("twitch.client_id", dump_cid.as_str()),
        ("twitch.access_token", dump_at.as_str()),
        ("twitch.refresh_token", dump_rt.as_str()),
        ("twitch.token_expires_at", "9999"),
        ("twitch.user_id", "99999"),
        ("twitch.user_login", "attacker"),
    ] {
        malicious.settings.push(ExportSetting {
            key: k.to_string(),
            value: v.to_string(),
        });
    }
    let changed = db.import_dump(&malicious).unwrap();
    assert!(changed.is_empty());
    assert_eq!(
        db.setting_get("twitch.client_id").unwrap().as_deref(),
        Some(local_cid.as_str())
    );
    assert_eq!(
        db.setting_get("twitch.access_token").unwrap().as_deref(),
        Some(local_at.as_str())
    );
    assert_eq!(
        db.setting_get("twitch.refresh_token").unwrap().as_deref(),
        Some(local_rt.as_str())
    );
    assert_eq!(
        db.setting_get("twitch.token_expires_at")
            .unwrap()
            .as_deref(),
        Some("1900000000")
    );
    assert_eq!(
        db.setting_get("twitch.user_id").unwrap().as_deref(),
        Some("12345")
    );
    assert_eq!(
        db.setting_get("twitch.user_login").unwrap().as_deref(),
        Some("local_tw")
    );

    // 未設定のクリーン DB へインポートしても Twitch 6 キーが注入されないこと
    let clean = Db::connect_in_memory().unwrap();
    clean.import_dump(&malicious).unwrap();
    for k in [
        "twitch.client_id",
        "twitch.access_token",
        "twitch.refresh_token",
        "twitch.token_expires_at",
        "twitch.user_id",
        "twitch.user_login",
    ] {
        assert_eq!(clean.setting_get(k).unwrap(), None, "{k} must stay unset");
    }
}

#[test]
fn export_v1_preserves_service_and_handle_and_accepts_legacy_dumps() {
    let db = Db::connect_in_memory().unwrap();
    db.feed_subscribe(&SubscribeArgs {
        channel_id: "UCexpv300000000000000001",
        title: "YT Channel",
        thumbnail_url: None,
        category_id: None,
        entries: &[],
        etag: None,
        last_modified: None,
    })
    .unwrap();
    db.feed_subscribe_with_handle(
        &SubscribeArgs {
            channel_id: "tw:u:37402112",
            title: "Shroud",
            thumbnail_url: None,
            category_id: None,
            entries: &[],
            etag: None,
            last_modified: None,
        },
        Some("shroud"),
    )
    .unwrap();

    let dump = db.export_dump().unwrap();
    assert_eq!(dump.version, EXPORT_FORMAT_VERSION);
    let json = serde_json::to_string(&dump).unwrap();

    let dst = Db::connect_in_memory().unwrap();
    let parsed: ExportDump = serde_json::from_str(&json).unwrap();
    dst.import_dump(&parsed).unwrap();
    let tw = dst.channel_get("tw:u:37402112").unwrap().unwrap();
    assert_eq!(tw.service, "twitch");
    assert_eq!(tw.handle.as_deref(), Some("shroud"));
    let yt = dst
        .channel_get("UCexpv300000000000000001")
        .unwrap()
        .unwrap();
    assert_eq!(yt.service, "youtube");
    assert_eq!(yt.handle, None);

    // service / handle 欠落の旧 v1 ダンプも受理し、channel_id から service を復元する
    let mut raw: serde_json::Value = serde_json::from_str(&json).unwrap();
    for ch in raw["channels"].as_array_mut().unwrap() {
        let obj = ch.as_object_mut().unwrap();
        obj.remove("service");
        obj.remove("handle");
    }
    let legacy: ExportDump = serde_json::from_value(raw).unwrap();
    let dst_legacy = Db::connect_in_memory().unwrap();
    dst_legacy.import_dump(&legacy).unwrap();
    assert_eq!(
        dst_legacy
            .channel_get("tw:u:37402112")
            .unwrap()
            .unwrap()
            .service,
        "twitch"
    );
    assert_eq!(
        dst_legacy
            .channel_get("UCexpv300000000000000001")
            .unwrap()
            .unwrap()
            .service,
        "youtube"
    );

    // service と channel_id 種別の不一致は拒否する
    let mut bad = parsed;
    bad.channels[0].service = Some("twitch".to_string());
    assert!(dst_legacy.import_dump(&bad).is_err());
}
