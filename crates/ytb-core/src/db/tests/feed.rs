use super::{
    assert_query_plan_uses_index, mk_video, subscribe_ch, subscribe_with, vref, PlanProbe,
};
use crate::db::*;
use crate::model::FeedFilter;

/// 購読解除後も残る videos 行はフィード一覧に出さない（JOIN で除外）。
/// 未読・すべて両モードで確認する。
#[test]
fn feed_list_hides_unsubscribed_channel_videos() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    let entries = [mk_video("v1", ch, Some("2026-10-01 00:00:00"), "video")];
    subscribe_with(&db, ch, "C", None, &entries);
    let all = FeedFilter {
        unread_only: false,
        category_id: None,
        days: None,
        kind: None,
        cursor: None,
        channel_id: None,
        service: None,
    };
    assert_eq!(
        db.feed_list_filtered(&all, true, FEED_LIST_LIMIT, |_| true)
            .unwrap()
            .len(),
        1
    );
    db.channel_delete("UCchan000000000000001").unwrap();
    assert!(db
        .feed_list_filtered(&all, true, FEED_LIST_LIMIT, |_| true)
        .unwrap()
        .is_empty());
    let unread = FeedFilter {
        unread_only: true,
        category_id: None,
        days: None,
        kind: None,
        cursor: None,
        channel_id: None,
        service: None,
    };
    assert!(db
        .feed_list_filtered(&unread, true, FEED_LIST_LIMIT, |_| true)
        .unwrap()
        .is_empty());
}

/// DB-LD-06: ライブラリ登録で先に作ったプレースホルダ行に、
/// 後着の RSS 投入で投稿日・種別・未読を埋める。既存のフィード行は
/// 既読状態を含めて書き換えない。
#[test]
fn feed_ingest_backfills_library_placeholder() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    // 購読チャンネルと、お気に入り登録で先にできた行（published_at NULL）
    subscribe_with(&db, ch, "テストCH", None, &[]);
    let mut v = vref("dQw4w9WgXcQ", "動画A");
    v.channel_id = Some(ch.to_string());
    db.favorite_add(&v).unwrap();

    // RSS で同じ動画が届く: published_at / kind が埋まり未読になる
    let entry = NewVideo {
        title: "動画A",
        channel_title: "テストCH",
        ..mk_video(
            "dQw4w9WgXcQ",
            ch,
            Some("2026-10-07T00:00:00+00:00"),
            "video",
        )
    };
    let out = db
        .feed_ingest(ch, std::slice::from_ref(&entry), None, None)
        .unwrap()
        .unwrap();
    assert_eq!(out.inserted, 1);
    let feed = db
        .feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
        .unwrap();
    let item = feed.iter().find(|i| i.video_id == "dQw4w9WgXcQ").unwrap();
    assert_eq!(
        item.published_at.as_deref(),
        Some("2026-10-07T00:00:00+00:00")
    );
    assert!(!item.is_read);

    // 既読にしても再投入で既読状態は保つ（プレースホルダではないため）
    db.videos_mark_read(&["dQw4w9WgXcQ".to_string()]).unwrap();
    let out = db.feed_ingest(ch, &[entry], None, None).unwrap().unwrap();
    assert_eq!(out.inserted, 0);
    let feed = db
        .feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
        .unwrap();
    let item = feed.iter().find(|i| i.video_id == "dQw4w9WgXcQ").unwrap();
    assert!(item.is_read);

    // 投稿日なしのエントリも最初の投入で ingested=1 となり、
    // 再投入で未読に戻ったり inserted が増えたりしない
    let no_date = NewVideo {
        title: "投稿日なし",
        channel_title: "テストCH",
        ..mk_video("nodate12345", ch, None, "video")
    };
    let out = db
        .feed_ingest(ch, std::slice::from_ref(&no_date), None, None)
        .unwrap()
        .unwrap();
    assert_eq!(out.inserted, 1);
    db.videos_mark_read(&["nodate12345".to_string()]).unwrap();
    let out = db.feed_ingest(ch, &[no_date], None, None).unwrap().unwrap();
    assert_eq!(out.inserted, 0);
    let feed = db
        .feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
        .unwrap();
    let item = feed.iter().find(|i| i.video_id == "nodate12345").unwrap();
    assert!(item.is_read);
    assert_eq!(item.published_at, None);

    // フィードに到達していないプレースホルダ（ingested=0）はフィードに出ない
    let mut pending = vref("pend1234567", "未到達");
    pending.channel_id = Some(ch.to_string());
    db.favorite_add(&pending).unwrap();
    let feed = db
        .feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
        .unwrap();
    assert!(!feed.iter().any(|i| i.video_id == "pend1234567"));
}

/// プレイリスト取り込み等で先に `published_at` が保存された未フィード行（`ingested = 0`）へ
/// 後着の RSS が `published_at = None` で到達しても、既存の `published_at` を消さずに保持する。
#[test]
fn feed_ingest_preserves_existing_published_at_when_rss_omits_it() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    let pl = db.playlist_create("API取込PL").unwrap();
    let mut v = vref("plVid000001", "プレイリスト動画");
    v.channel_id = Some(ch.to_string());
    db.playlist_add_many_with_published(
        pl.id,
        &[PlaylistImportItem {
            video: v,
            published_at: Some("2025-12-20T15:30:00+00:00".to_string()),
        }],
    )
    .unwrap();

    subscribe_with(&db, ch, "テストCH", None, &[]);

    let rss_without_date = NewVideo {
        title: "プレイリスト動画",
        channel_title: "テストCH",
        ..mk_video("plVid000001", ch, None, "video")
    };
    let out = db
        .feed_ingest(ch, &[rss_without_date], None, None)
        .unwrap()
        .unwrap();
    assert_eq!(out.inserted, 1);

    let feed = db
        .feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
        .unwrap();
    let item = feed.iter().find(|i| i.video_id == "plVid000001").unwrap();
    assert_eq!(
        item.published_at.as_deref(),
        Some("2025-12-20T15:30:00+00:00")
    );
}

/// 新規投入の video_id が IngestOutcome.new_video_ids に返り、
/// 再投入では空になる（shorts 判定の対象集合、仕様決定 V）。
#[test]
fn feed_ingest_reports_new_video_ids() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    let entries = [mk_video(
        "vid00000001",
        ch,
        Some("2026-10-08T00:00:00+00:00"),
        "video",
    )];
    let out = subscribe_ch(&db, ch, &entries);
    assert_eq!(out.new_video_ids, vec!["vid00000001".to_string()]);

    let out = db.feed_ingest(ch, &entries, None, None).unwrap().unwrap();
    assert_eq!(out.inserted, 0);
    assert!(out.new_video_ids.is_empty());
}

/// 種別フィルタ（FR-13）。kind='short' の行だけが絞り込まれる。
#[test]
fn feed_list_filtered_by_kind() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    let pub_at = Some("2026-10-08T00:00:00+00:00");
    subscribe_ch(
        &db,
        ch,
        &[
            mk_video("video0000001", ch, pub_at, "video"),
            mk_video("short0000001", ch, pub_at, "short"),
        ],
    );

    let by_kind = |kind: Option<String>| {
        let f = FeedFilter {
            kind,
            ..Default::default()
        };
        db.feed_list_filtered(&f, true, FEED_LIST_LIMIT, |_| true)
            .unwrap()
            .iter()
            .map(|i| i.video_id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(by_kind(None).len(), 2);
    assert_eq!(by_kind(Some("short".to_string())), vec!["short0000001"]);
    assert_eq!(by_kind(Some("video".to_string())), vec!["video0000001"]);
    assert!(by_kind(Some("live".to_string())).is_empty());
}

/// feed.show_shorts=off 相当（show_shorts=false）の呼び出しでは kind='short' の
/// 行が除かれ、true では含まれる（FR-23、仕様決定 AP。明示の short 選択で
/// true へ回す判定はコマンド側）。
#[test]
fn feed_list_filtered_hides_shorts_when_off() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    let pub_at = Some("2026-10-08T00:00:00+00:00");
    subscribe_ch(
        &db,
        ch,
        &[
            mk_video("video0000001", ch, pub_at, "video"),
            mk_video("short0000001", ch, pub_at, "short"),
        ],
    );

    let ids = |show_shorts: bool| {
        db.feed_list_filtered(&FeedFilter::default(), show_shorts, FEED_LIST_LIMIT, |_| {
            true
        })
        .unwrap()
        .iter()
        .map(|i| i.video_id.clone())
        .collect::<Vec<_>>()
    };
    assert_eq!(ids(true).len(), 2);
    assert_eq!(ids(false), vec!["video0000001"]);
}

/// カーソルページング（FR-25、仕様決定 AR）。
/// 並び順は published_at 降順・同時刻は video_id 昇順・NULL は末尾。
/// カーソルは前ページ末尾行を指し、次ページはその行の次から重複なく返る。
#[test]
fn feed_list_filtered_cursor_paging() {
    use crate::model::FeedCursor;
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    subscribe_ch(
        &db,
        ch,
        &[
            mk_video(
                "aaaa0000001",
                ch,
                Some("2026-10-08T00:00:00+00:00"),
                "video",
            ),
            mk_video(
                "bbbb0000001",
                ch,
                Some("2026-10-08T00:00:00+00:00"),
                "video",
            ),
            mk_video(
                "cccc0000001",
                ch,
                Some("2026-10-01T00:00:00+00:00"),
                "video",
            ),
            mk_video("dddd0000001", ch, None, "video"),
        ],
    );

    let page = |cursor: Option<FeedCursor>, limit: usize| {
        let f = FeedFilter {
            cursor,
            ..Default::default()
        };
        db.feed_list_filtered(&f, true, limit, |_| true)
            .unwrap()
            .iter()
            .map(|i| (i.video_id.clone(), i.published_at.clone()))
            .collect::<Vec<_>>()
    };
    let cur = |published_at: Option<&str>, video_id: &str| FeedCursor {
        published_at: published_at.map(str::to_string),
        video_id: video_id.to_string(),
        is_live: false,
    };
    let ids_of =
        |rows: &[(String, Option<String>)]| rows.iter().map(|r| r.0.clone()).collect::<Vec<_>>();

    // 1 ページ目：同時刻は video_id 昇順
    let p1 = page(None, 2);
    assert_eq!(ids_of(&p1), vec!["aaaa0000001", "bbbb0000001"]);

    // 2 ページ目：カーソル行自体は含まれず、NULL 行は末尾
    let p2 = page(
        Some(cur(Some("2026-10-08T00:00:00+00:00"), "bbbb0000001")),
        2,
    );
    assert_eq!(ids_of(&p2), vec!["cccc0000001", "dddd0000001"]);
    assert_eq!(p2[1].1, None);

    // 3 ページ目：NULL 群の中では video_id 昇順で遡る（末尾なら空）
    let p3 = page(Some(cur(None, "dddd0000001")), 2);
    assert!(p3.is_empty());

    // 同時刻の途中行カーソル：次の同時刻行から続く
    let mid = page(
        Some(cur(Some("2026-10-08T00:00:00+00:00"), "aaaa0000001")),
        10,
    );
    assert_eq!(
        ids_of(&mid),
        vec!["bbbb0000001", "cccc0000001", "dddd0000001"]
    );

    // ページをまたいだ全件走査に重複も欠落も無い
    let mut all = ids_of(&p1);
    all.extend(ids_of(&p2));
    let mut sorted = all.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(all.len(), sorted.len());
    assert_eq!(all.len(), 4);
}

/// videos_set_kind は 'video' の行だけ更新し、
/// 判定済みの別種別は上書きしない。
#[test]
fn videos_set_kind_only_upgrades_video() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    let pub_at = Some("2026-10-08T00:00:00+00:00");
    subscribe_ch(
        &db,
        ch,
        &[
            mk_video("video0000001", ch, pub_at, "video"),
            mk_video("live00000001", ch, pub_at, "live"),
        ],
    );

    db.videos_set_kind(
        &["video0000001".to_string(), "live00000001".to_string()],
        "short",
    )
    .unwrap();
    let kind_of = |id: &str| {
        let f = FeedFilter::default();
        db.feed_list_filtered(&f, true, FEED_LIST_LIMIT, |_| true)
            .unwrap()
            .iter()
            .find(|i| i.video_id == id)
            .map(|i| i.kind.clone())
            .unwrap()
    };
    assert_eq!(kind_of("video0000001"), "short");
    assert_eq!(kind_of("live00000001"), "live");
}

/// チャンネル絞り込み（FR-21、仕様決定 AN）。
/// `channel_id` 指定時はそのチャンネルの項目だけが返る。
#[test]
fn feed_list_filtered_by_channel() {
    let db = Db::connect_in_memory().unwrap();
    let ch_a = "UCchan0000000000000a1";
    let ch_b = "UCchan0000000000000b2";
    let pub_at = Some("2026-10-08T00:00:00+00:00");
    for (ch, id) in [(ch_a, "aaaa0000001"), (ch_b, "bbbb0000001")] {
        subscribe_ch(&db, ch, &[mk_video(id, ch, pub_at, "video")]);
    }
    let ids = |f: FeedFilter| {
        db.feed_list_filtered(&f, true, FEED_LIST_LIMIT, |_| true)
            .unwrap()
            .iter()
            .map(|i| i.video_id.clone())
            .collect::<Vec<_>>()
    };
    // 絞り込みなしは両チャンネル
    assert_eq!(ids(FeedFilter::default()).len(), 2);
    // チャンネル指定はそのチャンネルのみ
    let f = FeedFilter {
        channel_id: Some(ch_a.to_string()),
        ..Default::default()
    };
    assert_eq!(ids(f), vec!["aaaa0000001"]);
    // 未読のみと併用しても効く
    db.videos_mark_read(&["aaaa0000001".to_string()]).unwrap();
    let f = FeedFilter {
        channel_id: Some(ch_a.to_string()),
        unread_only: true,
        ..Default::default()
    };
    assert!(ids(f).is_empty());
}

/// バックフィル投入（FR-21、仕様決定 AN）。
/// 新規行は既読・投入済み、`ingested=0` のプレースホルダは
/// 既読のまま確定し、投入済みの既存行は書き換えない。
#[test]
fn feed_backfill_ingest_inserts_read_and_confirms_placeholder() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    subscribe_with(&db, ch, "テストCH", None, &[]);
    // ライブラリ登録のプレースホルダ（is_read=1・ingested=0）
    let mut v = vref("place1234567", "ライブラリ由来");
    v.channel_id = Some(ch.to_string());
    db.favorite_add(&v).unwrap();
    // RSS で投入済みの行。バックフィル対象外として温存されるべき行
    let rss = NewVideo {
        title: "RSS 元タイトル",
        channel_title: "テストCH",
        ..mk_video(
            "rssvid00001",
            ch,
            Some("2026-10-07T00:00:00+00:00"),
            "video",
        )
    };
    db.feed_ingest(ch, std::slice::from_ref(&rss), None, None)
        .unwrap();

    let entry = |id, title, kind| NewVideo {
        title,
        channel_title: "テストCH",
        ..mk_video(id, ch, None, kind)
    };
    // 新規 2 件 + プレースホルダ 1 件 + 投入済み行への重複 1 件
    let n = db
        .feed_backfill_ingest(
            ch,
            &[
                entry("pastvid0001", "過去動画", "video"),
                entry("pastlive001", "アーカイブ", "live"),
                entry("place1234567", "タブでの名前", "video"),
                entry("rssvid00001", "違う名前", "video"),
            ],
        )
        .unwrap()
        .unwrap();
    // 新規 2 + プレースホルダ確定 1。投入済み行の更新はカウント外
    assert_eq!(n, 3);

    let item_of = |id: &str| {
        db.feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
            .unwrap()
            .into_iter()
            .find(|i| i.video_id == id)
    };
    let past = item_of("pastvid0001").unwrap();
    assert!(past.is_read);
    assert_eq!(past.kind, "video");
    assert_eq!(past.published_at, None);
    let live = item_of("pastlive001").unwrap();
    assert_eq!(live.kind, "live");
    // プレースホルダは既読のままメタが埋まって一覧へ出る
    let ph = item_of("place1234567").unwrap();
    assert!(ph.is_read);
    assert_eq!(ph.title, "タブでの名前");
    // 投入済み行はタイトルも投稿日も書き換わらない
    let r = item_of("rssvid00001").unwrap();
    assert_eq!(r.title, "RSS 元タイトル");
    assert_eq!(r.published_at.as_deref(), Some("2026-10-07T00:00:00+00:00"));

    // 未購読チャンネルは None
    assert!(db
        .feed_backfill_ingest("UCabsent00000000000001", &[])
        .unwrap()
        .is_none());
}

/// バックフィル取得済み位置の読み書き（FR-21・FR-55、仕様決定 AN・CF）。
/// `/shorts` タブの位置も `/videos`・`/streams` と独立に保持される。
#[test]
fn channel_backfill_positions_roundtrip() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    subscribe_ch(&db, ch, &[]);
    assert_eq!(db.channel_backfill_positions(ch).unwrap(), (0, 0, 0));
    db.channel_set_backfill_positions(ch, 100, 50, 30).unwrap();
    assert_eq!(db.channel_backfill_positions(ch).unwrap(), (100, 50, 30));
    // 存在しないチャンネルは (0, 0, 0)
    assert_eq!(
        db.channel_backfill_positions("UCabsent00000000000001")
            .unwrap(),
        (0, 0, 0)
    );
}

/// DB-LD-18: /shorts タブからのバックフィル投入（FR-55、仕様決定 CF）。
/// ショート行は kind='short'・既読・投入済みで積まれる（/videos・/streams と
/// 同じ既読投入で、kind だけ取り込み元タブに対応する）。
#[test]
fn feed_backfill_ingest_stores_shorts_as_short_kind() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    subscribe_with(&db, ch, "テストCH", None, &[]);
    let n = db
        .feed_backfill_ingest(
            ch,
            &[NewVideo {
                title: "過去ショート",
                channel_title: "テストCH",
                ..mk_video("short0000001", ch, None, "short")
            }],
        )
        .unwrap()
        .unwrap();
    assert_eq!(n, 1);
    let item = db
        .feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
        .unwrap()
        .into_iter()
        .find(|i| i.video_id == "short0000001")
        .unwrap();
    // 種別フィルタの 'short' で拾える投入となる
    assert_eq!(item.kind, "short");
    assert!(item.is_read);
}

/// 再生中チャンネル解決の第 1 段（FR-12）。
/// 空文字 channel_id の行は「未知」として None を返す。
#[test]
fn video_channel_normalizes_empty() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    subscribe_ch(
        &db,
        ch,
        &[NewVideo {
            title: "v1",
            ..mk_video(
                "video0000001",
                ch,
                Some("2026-10-08T00:00:00+00:00"),
                "video",
            )
        }],
    );
    // channel_id 空文字の行はお気に入り経由の台帳登録で作る
    db.favorite_add(&crate::model::VideoRef {
        video_id: "video0000002".to_string(),
        title: "v2".to_string(),
        channel_id: None,
        channel_title: Some("手動登録".to_string()),
        thumbnail_url: None,
    })
    .unwrap();

    let (cid, ct) = db.video_channel("video0000001").unwrap();
    assert_eq!(cid.as_deref(), Some(ch));
    assert_eq!(ct.as_deref(), Some("CH"));
    let (cid, ct) = db.video_channel("video0000002").unwrap();
    assert!(cid.is_none());
    assert_eq!(ct.as_deref(), Some("手動登録"));
    let (cid, _) = db.video_channel("missing00001").unwrap();
    assert!(cid.is_none());
}

/// DB-LD-23: 自動既読の「再生済み」ルール（FR-64、仕様決定 CO）。
/// `feed_auto_read(played=true, days=0)` は `watch_history` に行がある
/// 未読の投入済み項目だけ既読にし、履歴の無い項目は未読のまま残す。
/// 既に既読の項目と `ingested=0` のプレースホルダには影響しない。
#[test]
fn feed_auto_read_marks_played_items() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    let pub_at = Some("2026-10-08T00:00:00+00:00");
    subscribe_ch(
        &db,
        ch,
        &[
            mk_video("played000001", ch, pub_at, "video"),
            mk_video("unplayed0001", ch, pub_at, "video"),
            mk_video("alreadyread1", ch, pub_at, "video"),
        ],
    );
    // 既読済みの項目と、再生履歴（再生開始で作る行）を持つ未読項目を用意する
    db.videos_mark_read(&["alreadyread1".to_string()]).unwrap();
    db.history_upsert("played000001").unwrap();

    // 再生済みルールだけ有効な適用（日数ルールは無効の 0）
    let n = db.feed_auto_read(true, 0).unwrap();
    assert_eq!(n, 1);

    let is_read = |id: &str| {
        db.feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
            .unwrap()
            .into_iter()
            .find(|i| i.video_id == id)
            .unwrap()
            .is_read
    };
    assert!(is_read("played000001"));
    assert!(!is_read("unplayed0001"));
    assert!(is_read("alreadyread1"));
    // 再適用は冪等（既読しか残っていなければ 0 件）
    assert_eq!(db.feed_auto_read(true, 0).unwrap(), 0);
}

/// DB-LD-24: 自動既読の「N 日経過」ルール（FR-64、仕様決定 CO）。
/// 投稿日時が N 日を経過した未読の投入済み項目だけ既読にし、N 日以内の
/// 項目は未読のまま残す。`published_at` が NULL の項目は `first_seen_at`
/// で判定する（暫定解釈）。`days` が 0 以下のときは適用しない。
#[test]
fn feed_auto_read_marks_aged_items() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCchan000000000000001";
    subscribe_ch(
        &db,
        ch,
        &[
            // 十分昔の投稿日（30 日超は確実に経過）
            mk_video(
                "agedvid00001",
                ch,
                Some("2000-01-01T00:00:00+00:00"),
                "video",
            ),
            // 未来の投稿日（どの時点でも 30 日経過にはならない）
            mk_video(
                "recent000001",
                ch,
                Some("2999-01-01T00:00:00+00:00"),
                "video",
            ),
            // 投稿日なし: first_seen_at（投入時刻）で判定するため経過しない
            mk_video("nodate000001", ch, None, "video"),
        ],
    );

    // days=0（無効）では何も既読にならない
    assert_eq!(db.feed_auto_read(false, 0).unwrap(), 0);

    let n = db.feed_auto_read(false, 30).unwrap();
    assert_eq!(n, 1);

    let is_read = |id: &str| {
        db.feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
            .unwrap()
            .into_iter()
            .find(|i| i.video_id == id)
            .unwrap()
            .is_read
    };
    assert!(is_read("agedvid00001"));
    assert!(!is_read("recent000001"));
    assert!(!is_read("nodate000001"));

    // 経過した項目を含む残りがあっても、同じ日数では新たに既読にならない
    assert_eq!(db.feed_auto_read(false, 30).unwrap(), 0);
}

/// DB-LD-36: `feed_list_filtered` の全 4 分岐 `(unread_only, channel_id.is_some())`
/// について `EXPLAIN QUERY PLAN` を検査し、`SCAN v` 素走査および
/// `USE TEMP B-TREE` が 0 件であること、かつ全分岐で期待どおりの降順結果を返すことを
/// 検証する（F-08）。
#[test]
fn feed_list_filtered_query_plans_avoid_table_scan_and_temp_btree() {
    let db = Db::connect_in_memory().unwrap();
    let cat = db.category_create("技術").unwrap();
    let ch1 = "UCplan000000000000000001";
    let ch2 = "UCplan000000000000000002";
    subscribe_with(
        &db,
        ch1,
        "CH1",
        Some(cat.id),
        &[
            mk_video(
                "planvid0001",
                ch1,
                Some("2026-11-20T10:00:00+00:00"),
                "video",
            ),
            mk_video(
                "planvid0002",
                ch1,
                Some("2026-11-19T10:00:00+00:00"),
                "video",
            ),
        ],
    );
    subscribe_with(
        &db,
        ch2,
        "CH2",
        None,
        &[mk_video(
            "planvid0003",
            ch2,
            Some("2026-11-21T10:00:00+00:00"),
            "video",
        )],
    );
    db.videos_mark_read(&["planvid0002".to_string()]).unwrap();

    // 4 分岐すべての EXPLAIN QUERY PLAN を検査（カテゴリ・カーソル・期間・種別・shorts 除外の有無を含む）
    let cases = [
        (false, None, "idx_videos_feed_pub"),
        (true, None, "idx_videos_unread"),
        (false, Some(ch1), "idx_videos_channel_pub"),
        (true, Some(ch1), "idx_videos_channel_pub"),
    ];
    let filter_variants = [
        PlanProbe {
            category_id: None,
            days: None,
            kind: None,
            show_shorts: 1,
            cur_pub: None,
            cur_vid: None,
        },
        PlanProbe {
            category_id: Some(cat.id),
            days: Some("2026-10-20T00:00:00+00:00"),
            kind: Some("video"),
            show_shorts: 0,
            cur_pub: Some("2026-11-20T10:00:00+00:00"),
            cur_vid: Some("planvid0001"),
        },
    ];
    let assert_plans = |conn: &Connection, stage: &str| {
        for (unread_only, ch, expected_index) in cases {
            for probe in &filter_variants {
                let label = format!(
                    "[{stage}] unread_only={unread_only}, ch={ch:?}, cat={:?}, days={:?}",
                    probe.category_id, probe.days
                );
                assert_query_plan_uses_index(
                    conn,
                    &label,
                    crate::db::feed::feed_list_filtered_sql_with_desc(
                        unread_only,
                        ch.is_some(),
                        probe.days.is_some(),
                        true,
                    ),
                    ch,
                    probe,
                    &[expected_index],
                );
            }
        }
    };
    {
        let conn = db.lock().unwrap();
        // ANALYZE 前（通常運用時・3 行の小規模データでも索引走査が選ばれる）
        assert_plans(&conn, "before_analyze");
    }

    // 実クエリ結果の整合確認（全 4 分岐＋published_at NULL 混在カーソルページング）
    let ids = |unread_only: bool, channel_id: Option<&str>| -> Vec<String> {
        let f = FeedFilter {
            unread_only,
            channel_id: channel_id.map(str::to_string),
            ..FeedFilter::default()
        };
        db.feed_list_filtered(&f, true, FEED_LIST_LIMIT, |_| true)
            .unwrap()
            .into_iter()
            .map(|it| it.video_id)
            .collect()
    };
    assert_eq!(
        ids(false, None),
        ["planvid0003", "planvid0001", "planvid0002"]
    );
    assert_eq!(ids(true, None), ["planvid0003", "planvid0001"]);
    assert_eq!(ids(false, Some(ch1)), ["planvid0001", "planvid0002"]);
    assert_eq!(ids(true, Some(ch1)), ["planvid0001"]);

    // published_at NULL 混在時のカーソル終端確認（ch1 に NULL 行を 2 件追加）
    db.feed_ingest(
        ch1,
        &[
            NewVideo {
                channel_title: "CH1",
                title: "NULL-2",
                ..mk_video("plannull002", ch1, None, "video")
            },
            NewVideo {
                channel_title: "CH1",
                title: "NULL-1",
                ..mk_video("plannull001", ch1, None, "video")
            },
        ],
        None,
        None,
    )
    .unwrap();
    let mut cursor = None;
    let mut paged = Vec::new();
    loop {
        let page = db
            .feed_list_filtered(
                &FeedFilter {
                    unread_only: true,
                    channel_id: Some(ch1.to_string()),
                    cursor: cursor.clone(),
                    ..FeedFilter::default()
                },
                true,
                1,
                |_| true,
            )
            .unwrap();
        if page.is_empty() {
            break;
        }
        let last = page.last().unwrap();
        paged.push(last.video_id.clone());
        cursor = Some(crate::model::FeedCursor {
            published_at: last.published_at.clone(),
            video_id: last.video_id.clone(),
            is_live: last.broadcast_state.as_deref() == Some("live"),
        });
    }
    assert_eq!(paged, ["planvid0001", "plannull001", "plannull002"]);

    // 少数チャンネル（2 チャンネル）＋数百件の videos がある状態で ANALYZE を実行しても、
    // `FROM channels c CROSS JOIN videos v` 型の `SCAN c` 起因 TEMP B-TREE が発生しないことを検証する
    {
        let mut conn = db.lock().unwrap();
        let tx = conn.transaction().unwrap();
        for i in 0..300 {
            let cid = if i < 250 { ch1 } else { ch2 };
            let vid = format!("bulkvid{i:04}");
            let pub_at = format!(
                "2026-{:02}-{:02}T{:02}:00:00+00:00",
                (i % 12) + 1,
                (i % 28) + 1,
                i % 24
            );
            tx.execute(
                "INSERT INTO videos
                   (video_id, channel_id, channel_title, title, published_at, kind, is_read, ingested)
                 VALUES (?1, ?2, 'CH', ?1, ?3, 'video', ?4, 1)",
                rusqlite::params![vid, cid, pub_at, i % 2],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        conn.execute_batch("ANALYZE;").unwrap();
        assert_plans(&conn, "after_analyze");
    }
}

/// CORE-OPT-04: `days` フィルタの境界値（UTC+09:00 / -07:00 / Z / スペース区切りが
/// v28 相当の UTC `+00:00` 正規化後にレンジ走査で正しく包含・除外されること）を検証する。
#[test]
fn feed_days_filter_range_scan_and_utc_normalization_boundaries() {
    let db = Db::connect_in_memory().unwrap();
    let ch = "UCdays00000000000000001";
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let recent_utc = crate::util::iso_utc(now_ms - 12 * 3_600_000);
    let old_utc = crate::util::iso_utc(now_ms - 3 * 86_400_000);
    // Z 終端・+09:00・-07:00・スペース区切りの生表記
    let z_recent = recent_utc.replace("+00:00", "Z");
    let jst_recent = {
        let jst_str = crate::util::iso_utc(now_ms - 10 * 3_600_000 + 9 * 3_600_000);
        jst_str.replace("+00:00", "+09:00")
    };
    let pdt_old = {
        let pdt_str = crate::util::iso_utc(now_ms - 4 * 86_400_000 - 7 * 3_600_000);
        pdt_str.replace("+00:00", "-07:00")
    };
    let space_recent = recent_utc.replace('T', " ").replace("+00:00", "");

    // 旧形式の混在データを直接挿入したあと、v28 SQL を再適用して正規化後クエリを検証する
    subscribe_ch(&db, ch, &[]);
    {
        let conn = db.lock().unwrap();
        for (vid, pub_at) in [
            ("days_z_rec1", z_recent.as_str()),
            ("days_jst_r1", jst_recent.as_str()),
            ("days_spc_r1", space_recent.as_str()),
            ("days_pdt_o1", pdt_old.as_str()),
            ("days_old_u1", old_utc.as_str()),
        ] {
            conn.execute(
                "INSERT INTO videos
                   (video_id, channel_id, channel_title, title, published_at, kind, is_read, ingested)
                 VALUES (?1, ?2, 'CH', ?1, ?3, 'video', 0, 1)",
                rusqlite::params![vid, ch, pub_at],
            )
            .unwrap();
        }
        // NULL published_at は days フィルタで除外されること
        conn.execute(
            "INSERT INTO videos
               (video_id, channel_id, channel_title, title, published_at, kind, is_read, ingested)
             VALUES ('days_null01', ?1, 'CH', 'NULL', NULL, 'video', 0, 1)",
            [ch],
        )
        .unwrap();
        let v28 = crate::db::migrations::MIGRATIONS
            .iter()
            .find(|m| m.version == 28)
            .unwrap();
        conn.execute_batch(v28.sql).unwrap();
    }

    let items = db
        .feed_list_filtered(
            &FeedFilter {
                days: Some(2),
                channel_id: Some(ch.to_string()),
                ..FeedFilter::default()
            },
            true,
            FEED_LIST_LIMIT,
            |_| true,
        )
        .unwrap();
    let got_ids: Vec<&str> = items.iter().map(|i| i.video_id.as_str()).collect();
    assert!(got_ids.contains(&"days_z_rec1"), "{got_ids:?}");
    assert!(got_ids.contains(&"days_jst_r1"), "{got_ids:?}");
    assert!(got_ids.contains(&"days_spc_r1"), "{got_ids:?}");
    assert!(!got_ids.contains(&"days_pdt_o1"), "{got_ids:?}");
    assert!(!got_ids.contains(&"days_old_u1"), "{got_ids:?}");
    assert!(!got_ids.contains(&"days_null01"), "{got_ids:?}");
}

#[test]
fn twitch_streams_sync_places_live_on_top_ends_cleanly_and_filters_by_service() {
    let db = Db::connect_in_memory().unwrap();
    let yt_ch = "UCytmix00000000000000001";
    let tw_ch = "tw:u:37402112";
    subscribe_with(
        &db,
        yt_ch,
        "YT Mix",
        None,
        &[mk_video(
            "ytmixvid001",
            yt_ch,
            Some("2026-12-27T10:00:00+00:00"),
            "video",
        )],
    );
    db.feed_subscribe_with_handle(
        &SubscribeArgs {
            channel_id: tw_ch,
            title: "shroud",
            thumbnail_url: None,
            category_id: None,
            entries: &[],
            etag: None,
            last_modified: None,
        },
        Some("shroud"),
    )
    .unwrap();

    // YouTube RSS と Twitch Helix ポーラー対象が分離されていること
    let yt_targets = db.channel_poll_targets().unwrap();
    assert_eq!(yt_targets.len(), 1);
    assert_eq!(yt_targets[0].channel_id, yt_ch);
    let tw_targets = db.twitch_channel_poll_targets().unwrap();
    assert_eq!(tw_targets.len(), 1);
    assert_eq!(tw_targets[0].broadcaster_id, "37402112");

    // 配信開始 -> 投稿日時が YT 動画より古くても FR-96 で最上部へ配置される
    let out1 = db
        .twitch_sync_streams(
            &[tw_ch.to_string()],
            &[TwitchLiveEntry {
                video_id: "tw:live:shroud",
                channel_id: tw_ch,
                channel_title: "shroud",
                title: "Live Now",
                thumbnail_url: Some(
                    "https://static-cdn.jtvnw.net/previews-ttv/live_user_shroud-640x360.jpg",
                ),
                published_at: Some("2026-12-27T08:00:00+00:00"),
                broadcast_start_ms: Some(1_798_358_400_000),
            }],
            1_798_358_500_000,
        )
        .unwrap();
    assert_eq!(out1.inserted, 1);
    assert!(out1.ended_channel_ids.is_empty());

    let all_items = db
        .feed_list_filtered(&FeedFilter::default(), true, FEED_LIST_LIMIT, |_| true)
        .unwrap();
    assert_eq!(
        all_items
            .iter()
            .map(|i| (i.video_id.as_str(), i.broadcast_state.as_deref()))
            .collect::<Vec<_>>(),
        vec![("tw:live:shroud", Some("live")), ("ytmixvid001", None)]
    );

    // 既読後に同一セッションを再同期しても is_read が保持される
    db.videos_mark_read(&["tw:live:shroud".to_string()])
        .unwrap();
    let out_same = db
        .twitch_sync_streams(
            &[tw_ch.to_string()],
            &[TwitchLiveEntry {
                video_id: "tw:live:shroud",
                channel_id: tw_ch,
                channel_title: "shroud",
                title: "Live Now Renamed",
                thumbnail_url: None,
                published_at: Some("2026-12-27T08:00:00+00:00"),
                broadcast_start_ms: Some(1_798_358_400_000),
            }],
            1_798_358_600_000,
        )
        .unwrap();
    assert_eq!(out_same.inserted, 0);
    assert_eq!(out_same.state_changed, 0);
    let live_after_same = db
        .feed_list_filtered(
            &FeedFilter {
                service: Some("twitch".to_string()),
                ..FeedFilter::default()
            },
            true,
            FEED_LIST_LIMIT,
            |_| true,
        )
        .unwrap();
    assert_eq!(live_after_same.len(), 1);
    assert!(live_after_same[0].is_read);
    assert_eq!(live_after_same[0].title, "Live Now Renamed");

    // 配信終了 -> broadcast_state = 'ended' 化 & ended_channel_ids 通知、アーカイブ VOD 投入
    let out_end = db
        .twitch_sync_streams(&[tw_ch.to_string()], &[], 1_798_360_000_000)
        .unwrap();
    assert_eq!(out_end.state_changed, 1);
    assert_eq!(out_end.ended_channel_ids, vec![tw_ch.to_string()]);
    db.feed_ingest(
        tw_ch,
        &[mk_video(
            "tw:vod:555111",
            tw_ch,
            Some("2026-12-27T09:00:00+00:00"),
            "video",
        )],
        None,
        None,
    )
    .unwrap();

    // service フィルタ（youtube / twitch / 不正値 / None）
    let only_yt = db
        .feed_list_filtered(
            &FeedFilter {
                service: Some("youtube".to_string()),
                ..FeedFilter::default()
            },
            true,
            FEED_LIST_LIMIT,
            |_| true,
        )
        .unwrap();
    assert_eq!(
        only_yt
            .iter()
            .map(|i| i.video_id.as_str())
            .collect::<Vec<_>>(),
        vec!["ytmixvid001"]
    );

    let only_tw = db
        .feed_list_filtered(
            &FeedFilter {
                service: Some("twitch".to_string()),
                ..FeedFilter::default()
            },
            true,
            FEED_LIST_LIMIT,
            |_| true,
        )
        .unwrap();
    assert_eq!(
        only_tw
            .iter()
            .map(|i| (i.video_id.as_str(), i.broadcast_state.as_deref()))
            .collect::<Vec<_>>(),
        vec![("tw:vod:555111", None), ("tw:live:shroud", Some("ended"))]
    );

    let bad_svc = db
        .feed_list_filtered(
            &FeedFilter {
                service: Some("unknown".to_string()),
                ..FeedFilter::default()
            },
            true,
            FEED_LIST_LIMIT,
            |_| true,
        )
        .unwrap();
    assert!(bad_svc.is_empty());
}

#[test]
fn twitch_sync_streams_ends_stale_login_and_ui_filters_channel_with_service() {
    let db = Db::connect_in_memory().unwrap();
    let tw_ch = "tw:u:37402112";
    let yt_ch = "UCytchan0000000000000002";
    subscribe_with(&db, tw_ch, "Shroud", None, &[]);
    subscribe_with(&db, yt_ch, "YT", None, &[]);
    db.feed_ingest(
        yt_ch,
        &[NewVideo {
            video_id: "ytchanvid01",
            channel_id: yt_ch,
            channel_title: "YT",
            title: "YT Video",
            thumbnail_url: None,
            published_at: Some("2026-12-27T01:00:00+00:00"),
            kind: "video",
        }],
        None,
        None,
    )
    .unwrap();

    // 旧 login でライブ開始
    let start_out = db
        .twitch_sync_streams(
            &[tw_ch.to_string()],
            &[crate::db::TwitchLiveEntry {
                video_id: "tw:live:oldshroud",
                channel_id: tw_ch,
                channel_title: "Shroud",
                title: "Before rename",
                thumbnail_url: None,
                published_at: Some("2026-12-27T01:00:00+00:00"),
                broadcast_start_ms: Some(1_766_797_200_000),
            }],
            1_766_797_300_000,
        )
        .unwrap();
    assert_eq!(start_out.inserted, 1);

    // 同一 broadcaster_id のまま login 変更して配信継続: 旧 tw:live:oldshroud は ended 化される
    let rename_out = db
        .twitch_sync_streams(
            &[tw_ch.to_string()],
            &[crate::db::TwitchLiveEntry {
                video_id: "tw:live:newshroud",
                channel_id: tw_ch,
                channel_title: "Shroud",
                title: "After rename",
                thumbnail_url: None,
                published_at: Some("2026-12-27T01:00:00+00:00"),
                broadcast_start_ms: Some(1_766_797_200_000),
            }],
            1_766_797_400_000,
        )
        .unwrap();
    assert_eq!(rename_out.inserted, 1);
    assert_eq!(rename_out.state_changed, 1);
    assert!(rename_out.ended_channel_ids.is_empty());

    // UI 向け経路で channel_id + service (?7 + ?8) を検証
    let tw_rows = db
        .feed_list_filtered_for_ui(
            &FeedFilter {
                channel_id: Some(tw_ch.to_string()),
                service: Some("twitch".to_string()),
                ..FeedFilter::default()
            },
            true,
            FEED_LIST_LIMIT,
            false,
            |_, _| true,
        )
        .unwrap();
    // login 変更時に channels.handle が自動更新される
    assert_eq!(
        db.channel_get(tw_ch).unwrap().unwrap().handle.as_deref(),
        Some("newshroud")
    );
    assert_eq!(
        tw_rows
            .iter()
            .map(|i| (i.video_id.as_str(), i.broadcast_state.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("tw:live:newshroud", Some("live")),
            ("tw:live:oldshroud", Some("ended")),
        ]
    );

    // channel_id と service の不一致は 0 件
    let mismatch = db
        .feed_list_filtered_for_ui(
            &FeedFilter {
                channel_id: Some(tw_ch.to_string()),
                service: Some("youtube".to_string()),
                ..FeedFilter::default()
            },
            true,
            FEED_LIST_LIMIT,
            false,
            |_, _| true,
        )
        .unwrap();
    assert!(mismatch.is_empty());
}

#[test]
fn twitch_subscribe_merges_legacy_login_channel_into_user_id() {
    let db = Db::connect_in_memory().unwrap();
    let cat_id = db.category_create("Streams").unwrap().id;
    let legacy_ch = "tw:l:shroud";
    let new_ch = "tw:u:37402112";

    db.feed_subscribe_with_handle(
        &SubscribeArgs {
            channel_id: legacy_ch,
            title: "Shroud Legacy",
            thumbnail_url: Some("https://static-cdn.jtvnw.net/old.png"),
            category_id: Some(cat_id),
            entries: &[NewVideo {
                video_id: "tw:vod:1001",
                channel_id: legacy_ch,
                channel_title: "Shroud",
                title: "Legacy VOD",
                thumbnail_url: None,
                published_at: Some("2026-12-20T00:00:00+00:00"),
                kind: "video",
            }],
            etag: None,
            last_modified: None,
        },
        Some("shroud"),
    )
    .unwrap();
    db.history_upsert("tw:vod:1001").unwrap();
    db.history_set_channel("tw:vod:1001", Some(legacy_ch), Some("Shroud"), None)
        .unwrap();
    db.blocked_add(legacy_ch, "Shroud Legacy").unwrap();
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "INSERT INTO live_waits (video_id, title, channel_id, registered_ms)
             VALUES (?1, ?2, ?3, 0)",
            rusqlite::params!["tw:live:shroud", "Wait", legacy_ch],
        )
        .unwrap();
        conn.execute(
            "UPDATE channels SET subscribed_at = '2020-01-01 00:00:00' WHERE channel_id = ?1",
            [legacy_ch],
        )
        .unwrap();
        conn.execute(
            "UPDATE videos SET is_read = 1 WHERE video_id = 'tw:vod:1001'",
            [],
        )
        .unwrap();
    }

    // 同一 handle で tw:u:<id> 購読すると旧 tw:l:<login> 行が統合される
    db.feed_subscribe_with_handle(
        &SubscribeArgs {
            channel_id: new_ch,
            title: "Shroud",
            thumbnail_url: None,
            category_id: None,
            entries: &[NewVideo {
                video_id: "tw:vod:1001",
                channel_id: new_ch,
                channel_title: "Shroud",
                title: "Legacy VOD",
                thumbnail_url: None,
                published_at: Some("2026-12-20T00:00:00+00:00"),
                kind: "video",
            }],
            etag: None,
            last_modified: None,
        },
        Some("Shroud"),
    )
    .unwrap();

    assert!(db.channel_get(legacy_ch).unwrap().is_none());
    let merged = db.channel_get(new_ch).unwrap().expect("merged channel");
    assert_eq!(merged.category_id, Some(cat_id));
    assert_eq!(merged.subscribed_at, "2020-01-01 00:00:00");
    assert_eq!(
        merged.thumbnail_url.as_deref(),
        Some("https://static-cdn.jtvnw.net/old.png")
    );
    assert_eq!(merged.handle.as_deref(), Some("shroud"));

    // 既に tw:u:<id> が存在する状態（別カテゴリ付き）でも旧 tw:l:<login> 行を統合し、
    // 既存 tw:u:<id> 側カテゴリを保持しつつ subscribed_at は古い方を維持する
    let cat_id_2 = db.category_create("FPS").unwrap().id;
    let leg2 = "tw:l:summit1g";
    let uid2 = "tw:u:26490481";
    db.feed_subscribe_with_handle(
        &SubscribeArgs {
            channel_id: leg2,
            title: "Summit Legacy",
            thumbnail_url: None,
            category_id: Some(cat_id),
            entries: &[],
            etag: None,
            last_modified: None,
        },
        Some("summit1g"),
    )
    .unwrap();
    db.blocked_add(leg2, "Summit Legacy").unwrap();
    db.blocked_add(uid2, "Summit Existing").unwrap();
    {
        let conn = db.lock().unwrap();
        conn.execute(
            "UPDATE channels SET subscribed_at = '2021-05-01 00:00:00' WHERE channel_id = ?1",
            [leg2],
        )
        .unwrap();
    }
    db.feed_subscribe_with_handle(
        &SubscribeArgs {
            channel_id: uid2,
            title: "summit1g",
            thumbnail_url: None,
            category_id: Some(cat_id_2),
            entries: &[],
            etag: None,
            last_modified: None,
        },
        Some("summit1g"),
    )
    .unwrap();
    assert!(db.channel_get(leg2).unwrap().is_none());
    let merged2 = db.channel_get(uid2).unwrap().expect("merged2");
    assert_eq!(merged2.category_id, Some(cat_id_2));
    assert_eq!(merged2.subscribed_at, "2021-05-01 00:00:00");

    let conn = db.lock().unwrap();
    let v_ch: String = conn
        .query_row(
            "SELECT channel_id FROM videos WHERE video_id = 'tw:vod:1001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let v_read: i64 = conn
        .query_row(
            "SELECT is_read FROM videos WHERE video_id = 'tw:vod:1001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let h_ch: String = conn
        .query_row(
            "SELECT channel_id FROM watch_history WHERE video_id = 'tw:vod:1001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let w_ch: String = conn
        .query_row(
            "SELECT channel_id FROM live_waits WHERE video_id = 'tw:live:shroud'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(v_ch, new_ch);
    assert_eq!(v_read, 1, "existing read state preserved on merge");
    assert_eq!(h_ch, new_ch);
    assert_eq!(w_ch, new_ch);
    let legacy_blocked: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM blocked_channels WHERE channel_id = ?1)",
            [legacy_ch],
            |r| r.get(0),
        )
        .unwrap();
    let new_blocked: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM blocked_channels WHERE channel_id = ?1)",
            [new_ch],
            |r| r.get(0),
        )
        .unwrap();
    let leg2_blocked: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM blocked_channels WHERE channel_id = ?1)",
            [leg2],
            |r| r.get(0),
        )
        .unwrap();
    let uid2_blocked: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM blocked_channels WHERE channel_id = ?1)",
            [uid2],
            |r| r.get(0),
        )
        .unwrap();
    let uid2_blocked_title: String = conn
        .query_row(
            "SELECT title FROM blocked_channels WHERE channel_id = ?1",
            [uid2],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!legacy_blocked, "legacy blocked_channels row removed");
    assert!(new_blocked, "blocked_channels migrated to tw:u:<id>");
    assert!(
        !leg2_blocked,
        "colliding legacy blocked_channels row removed"
    );
    assert!(uid2_blocked, "existing tw:u:<id> blocked_channels row kept");
    assert_eq!(uid2_blocked_title, "Summit Existing");
}
