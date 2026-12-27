//! チャンネル購読管理・カテゴリ・フィード一覧・既読・更新・バックフィルの共通ワークフロー
//! （FR-9・FR-13・FR-20・FR-21・FR-23・FR-25・FR-55・FR-63・FR-96）。
//!
//! `subscribe_channel`・`playing_channel` は既存 `workflow::channel` を継続利用する。

pub use crate::db::FeedEnterSnapshot;
use crate::db::{Db, NewVideo, FEED_LIST_LIMIT};
use crate::feed::{feed_show_shorts_enabled, FeedPoller, SETTING_FEED_SHOW_SHORTS};
use crate::filter::NgMatcher;
use crate::metaresolve::MetaResolver;
use crate::model::{BackfillOutcome, Category, Channel, FeedFilter, FeedItem};
use crate::yt::{self, YtDlpResolver};

use super::{run_db, WorkflowError};

/// バックフィルの 1 回あたりのタブ別取得件数。
pub const BACKFILL_BATCH: u32 = 100;

/// バックフィルの取り込み対象タブ `(タブ名, videos.kind)` の一覧。
/// 並びは `channel_backfill_positions` の戻り値 `(videos, streams, shorts)` と同一順。
pub const BACKFILL_TABS: &[(&str, &str)] = &[
    ("videos", "video"),
    ("streams", "live"),
    ("shorts", "short"),
];

/// `unsubscribe_channel`。購読解除し、そのチャンネルの未読を既読化する。
pub async fn unsubscribe_channel(channel_id: &str, db: &Db) -> Result<(), WorkflowError> {
    let channel_id = channel_id.to_string();
    run_db(db, move |db| {
        db.channel_delete(&channel_id)?;
        Ok(())
    })
    .await
}

/// 購読チャンネル一覧を取得する。
pub async fn list_channels(db: &Db) -> Result<Vec<Channel>, WorkflowError> {
    run_db(db, |db| Ok(db.channel_list()?)).await
}

/// チャンネルのカテゴリ割り当て（`None` で未分類に戻す）。
pub async fn set_channel_category(
    channel_id: &str,
    category_id: Option<i64>,
    db: &Db,
) -> Result<(), WorkflowError> {
    let channel_id = channel_id.to_string();
    run_db(db, move |db| {
        db.channel_set_category(&channel_id, category_id)?;
        Ok(())
    })
    .await
}

/// カテゴリ一覧を取得する。
pub async fn list_categories(db: &Db) -> Result<Vec<Category>, WorkflowError> {
    run_db(db, |db| Ok(db.category_list()?)).await
}

/// カテゴリを新規作成する（前後空白トリム・空拒否）。
pub async fn create_category(name: &str, db: &Db) -> Result<Category, WorkflowError> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(WorkflowError::invalid_input("カテゴリ名が空です"));
    }
    run_db(db, move |db| Ok(db.category_create(&name)?)).await
}

/// `category_reorder`（FR-63）。`category_ids` が現在のカテゴリ全件と同一集合のときのみ並べ替える。
pub async fn category_reorder(category_ids: &[i64], db: &Db) -> Result<(), WorkflowError> {
    let ids = category_ids.to_vec();
    run_db(db, move |db| {
        db.category_reorder(&ids)?;
        Ok(())
    })
    .await
}

/// `list_feed`。`feed.show_shorts` の解釈・`NgMatcher` の NG 除外・`FEED_LIST_LIMIT` を適用して返す。
/// UI 向け経路（`feed_list_filtered_for_ui`）を使い、`video_desc` NG ルールがあるときのみ
/// 説明文をゼロコピー借用で評価して `FeedItem.description = None` で返却する（CORE-OPT-01）。
pub async fn list_feed(
    filter: FeedFilter,
    db: &Db,
    ng: &NgMatcher,
) -> Result<Vec<FeedItem>, WorkflowError> {
    let matcher = ng.get();
    let need_desc = matcher.has_video_desc_rules();
    run_db(db, move |db| {
        // feed.show_shorts が off のとき「すべて」「video」選択は short を除く。
        // kind で short を明示した選択は設定に関わらず表示する。
        let show_shorts = feed_show_shorts_enabled(db.setting_get(SETTING_FEED_SHOW_SHORTS)?)
            || filter.kind.as_deref() == Some("short");
        Ok(db.feed_list_filtered_for_ui(
            &filter,
            show_shorts,
            FEED_LIST_LIMIT,
            need_desc,
            |i, desc| {
                !matcher.is_video_ng(
                    &i.title,
                    i.channel_title.as_deref(),
                    Some(&i.channel_id),
                    desc,
                )
            },
        )?)
    })
    .await
}

fn feed_enter_snapshot_with_matcher(
    filter: &FeedFilter,
    db: &Db,
    matcher: &crate::filter::Matcher,
) -> Result<FeedEnterSnapshot, WorkflowError> {
    let need_desc = matcher.has_video_desc_rules();
    let show_shorts = feed_show_shorts_enabled(db.setting_get(SETTING_FEED_SHOW_SHORTS)?)
        || filter.kind.as_deref() == Some("short");
    Ok(db.feed_enter_snapshot(
        filter,
        show_shorts,
        FEED_LIST_LIMIT,
        need_desc,
        |i, desc| {
            !matcher.is_video_ng(
                &i.title,
                i.channel_title.as_deref(),
                Some(&i.channel_id),
                desc,
            )
        },
    )?)
}

/// ブロッキングスレッド上から直接呼べる同期版 `feed_enter_snapshot`。
/// UI からのタブ遷移クリティカルパスで `rt.spawn` の中間ホップを省くために使う。
pub fn feed_enter_snapshot_sync(
    filter: &FeedFilter,
    db: &Db,
    ng: &NgMatcher,
) -> Result<FeedEnterSnapshot, WorkflowError> {
    let matcher = ng.get();
    feed_enter_snapshot_with_matcher(filter, db, &matcher)
}

/// `/feed` 画面遷移時にフィード一覧・チャンネル/カテゴリメタ・ビデオ操作状態（お気に入り・
/// プレイリスト・あとで見る）を単一 WAL スナップショット（`with_read_tx`）で一括取得する
/// （CORE-OPT-02・GPUI-OPT-07）。
pub async fn feed_enter_snapshot(
    filter: FeedFilter,
    db: &Db,
    ng: &NgMatcher,
) -> Result<FeedEnterSnapshot, WorkflowError> {
    let matcher = ng.get();
    run_db(db, move |db| {
        feed_enter_snapshot_with_matcher(&filter, db, &matcher)
    })
    .await
}

/// `mark_read`。`all: Some(true)` で一括既読、それ以外は `video_ids` を個別既読にする。
pub async fn mark_read(
    video_ids: Option<Vec<String>>,
    all: Option<bool>,
    db: &Db,
) -> Result<u64, WorkflowError> {
    run_db(db, move |db| {
        if all == Some(true) {
            return Ok(db.videos_mark_all_read()?);
        }
        let ids = video_ids.unwrap_or_default();
        db.videos_mark_read(&ids)?;
        Ok(ids.len() as u64)
    })
    .await
}

/// 手動の即時更新。全チャンネル（または指定チャンネル）の次回予定を現在に戻し、
/// メタ遅延解決・ライブ状態再確認ワーカーも手動トリガーで起床させる（FR-96）。
pub fn feed_refresh(channel_id: Option<&str>, poller: &FeedPoller, meta_resolver: &MetaResolver) {
    poller.force_refresh(channel_id);
    meta_resolver.wake_manual();
}

/// `feed_backfill`（FR-21・FR-55）。購読チャンネルの `/videos`・`/streams`・`/shorts` タブを
/// yt-dlp flat-playlist で遡り、各タブ 100 件ずつ既読・投入済みで積む。
/// 取得済み位置は `channels` のタブ別カラムに保持し、再呼び出しで続きを遡る。
/// 一部タブの取得失敗は `errors` と `feed://status` に記録して他タブの結果を維持する。
pub async fn feed_backfill(
    channel_id: &str,
    db: &Db,
    resolver: &YtDlpResolver,
    poller: &FeedPoller,
    meta_resolver: &MetaResolver,
) -> Result<BackfillOutcome, WorkflowError> {
    let channel_id = channel_id.trim().to_string();
    if crate::model::ChannelKey::parse(&channel_id)
        .is_some_and(|k| k.service() != crate::model::ServiceKind::YouTube)
        || channel_id.starts_with("tw:")
    {
        return Err(WorkflowError::invalid_input(
            "YouTube 以外のチャンネルの過去動画取得は未対応です",
        ));
    }
    let cid_init = channel_id.clone();
    let (ch, (videos_pos, streams_pos, shorts_pos), po_token) = run_db(db, move |db| {
        let ch = db
            .channel_get(&cid_init)?
            .ok_or_else(|| WorkflowError::invalid_input("購読していないチャンネルです"))?;
        let positions = db.channel_backfill_positions(&cid_init)?;
        let po_token = yt::po_token_setting(db);
        Ok((ch, positions, po_token))
    })
    .await?;

    let path = resolver.resolve(db).await.ok_or(yt::YtError::NotFound)?;
    let js_runtime = resolver.js_runtime_deno(db).await;
    let max_pos = i64::from(u32::MAX);
    let mut positions = [
        videos_pos.clamp(0, max_pos),
        streams_pos.clamp(0, max_pos),
        shorts_pos.clamp(0, max_pos),
    ];
    poller.emit_status(
        Some(&channel_id),
        "info",
        format!("{} の過去動画を取得しています", ch.title),
    );

    let fetch_tab = |i: usize| {
        let pos = positions[i];
        let (tab, kind) = BACKFILL_TABS[i];
        let path = path.clone();
        let channel_id = channel_id.clone();
        let po_token = po_token.clone();
        let js_runtime = js_runtime.clone();
        async move {
            if pos >= max_pos {
                return None;
            }
            let start = pos.saturating_add(1).min(max_pos) as u32;
            let end = pos.saturating_add(i64::from(BACKFILL_BATCH)).min(max_pos) as u32;
            let res = yt::channel_tab_entries(
                &path,
                &channel_id,
                tab,
                start,
                end,
                po_token.as_deref(),
                js_runtime.as_deref(),
            )
            .await;
            Some((i, tab, kind, res))
        }
    };
    let (r0, r1, r2) = tokio::join!(fetch_tab(0), fetch_tab(1), fetch_tab(2));

    let mut next_positions = positions;
    let mut errors = Vec::new();
    let mut tab_batches = Vec::new();
    for (i, tab, kind, res) in [r0, r1, r2].into_iter().flatten() {
        match res {
            Ok(entries) => {
                let fetched = entries.len() as i64;
                next_positions[i] = positions[i].saturating_add(fetched).min(max_pos);
                tab_batches.push((kind, entries));
            }
            Err(e) => {
                let msg = format!("{tab} タブ: {e}");
                poller.emit_status(Some(&channel_id), "warn", msg.clone());
                errors.push(msg);
            }
        }
    }

    let cid_commit = channel_id.clone();
    let ch_title = ch.title.clone();
    let committed = run_db(db, move |db| {
        let total_items: usize = tab_batches.iter().map(|(_, entries)| entries.len()).sum();
        let mut items = Vec::with_capacity(total_items);
        for (kind_str, entries) in &tab_batches {
            for (id, title, thumb) in entries {
                items.push(NewVideo {
                    video_id: id,
                    channel_id: &cid_commit,
                    channel_title: &ch_title,
                    title,
                    thumbnail_url: thumb.as_deref(),
                    published_at: None,
                    kind: kind_str,
                });
            }
        }
        Ok(db.feed_backfill_commit(
            &cid_commit,
            &items,
            (next_positions[0], next_positions[1], next_positions[2]),
        )?)
    })
    .await?;

    let inserted = match committed {
        Some(n) => {
            positions = next_positions;
            n
        }
        None => 0,
    };

    if inserted > 0 {
        meta_resolver.wake_now();
    }

    Ok(BackfillOutcome {
        inserted,
        videos_pos: positions[0],
        streams_pos: positions[1],
        shorts_pos: positions[2],
        errors,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::db::SubscribeArgs;
    use crate::innertube::InnerTube;
    use crate::model::FeedStatus;
    use crate::ports::{EventSink, NoopEventSink, NoopNotifier};
    use crate::util::http::HttpClients;
    use crate::yt::SETTING_YTDLP_PATH;
    use crate::ytapi::YtApi;

    use super::*;

    struct CapturingEvents {
        events: Mutex<Vec<Arc<crate::ports::AppEvent>>>,
    }

    impl CapturingEvents {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
            }
        }

        fn snapshot(&self) -> Vec<Arc<crate::ports::AppEvent>> {
            crate::util::lock(&self.events).clone()
        }
    }

    impl EventSink for CapturingEvents {
        fn emit(&self, event: Arc<crate::ports::AppEvent>) {
            crate::util::lock(&self.events).push(event);
        }
    }

    fn test_meta_resolver(db: &Db) -> Arc<MetaResolver> {
        let ytapi = Arc::new(YtApi::new(None));
        let tube = Arc::new(InnerTube::with_test_urls(
            "http://127.0.0.1:9/watch".to_string(),
            "http://127.0.0.1:9/api".to_string(),
            Duration::from_millis(100),
        ));
        MetaResolver::new_test_no_net(db.clone(), ytapi, tube)
    }

    fn test_poller_with_events(db: &Db, events: Arc<dyn EventSink>) -> Arc<FeedPoller> {
        let http = HttpClients::new().expect("test HttpClients");
        FeedPoller::new(
            db.clone(),
            events,
            Arc::new(NoopNotifier),
            Arc::new(|| {}),
            http,
        )
    }

    fn seed_channel_with_videos(db: &Db, ch_id: &str, title: &str, entries: &[NewVideo<'_>]) {
        db.feed_subscribe(&SubscribeArgs {
            channel_id: ch_id,
            title,
            thumbnail_url: None,
            category_id: None,
            entries,
            etag: None,
            last_modified: None,
        })
        .unwrap();
    }

    /// WFD-01: カテゴリ作成・並べ替え・チャンネル一覧・カテゴリ割当・購読解除。
    #[tokio::test]
    async fn wfd_01_categories_and_channels_crud() {
        let db = Db::connect_in_memory().unwrap();

        // 空文字や空白のみのカテゴリ名は拒否される
        for bad in ["", "   ", "\t\n"] {
            assert!(matches!(
                create_category(bad, &db).await,
                Err(WorkflowError::InvalidInput(_))
            ));
        }

        let cat_a = create_category("  音楽  ", &db).await.unwrap();
        let cat_b = create_category("技術", &db).await.unwrap();
        assert_eq!(cat_a.name, "音楽");
        assert_eq!(cat_b.name, "技術");

        category_reorder(&[cat_b.id, cat_a.id], &db).await.unwrap();
        let cats = list_categories(&db).await.unwrap();
        assert_eq!(
            cats.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![cat_b.id, cat_a.id]
        );

        seed_channel_with_videos(&db, "UCtest000000000000000001", "テストCH", &[]);
        set_channel_category("UCtest000000000000000001", Some(cat_a.id), &db)
            .await
            .unwrap();
        let chs = list_channels(&db).await.unwrap();
        assert_eq!(chs.len(), 1);
        assert_eq!(chs[0].category_id, Some(cat_a.id));

        set_channel_category("UCtest000000000000000001", None, &db)
            .await
            .unwrap();
        let chs = list_channels(&db).await.unwrap();
        assert_eq!(chs[0].category_id, None);

        unsubscribe_channel("UCtest000000000000000001", &db)
            .await
            .unwrap();
        assert!(list_channels(&db).await.unwrap().is_empty());
    }

    /// WFD-02: `list_feed` は `feed.show_shorts` と `NgMatcher` NG 除外を適用し、
    /// 明示的 `kind: Some("short")` は設定に関わらず表示する。
    #[tokio::test]
    async fn wfd_02_list_feed_respects_show_shorts_and_ng_filter() {
        let db = Db::connect_in_memory().unwrap();
        seed_channel_with_videos(
            &db,
            "UCfeed000000000000000001",
            "通常CH",
            &[
                NewVideo {
                    video_id: "vidKeep0001",
                    channel_id: "UCfeed000000000000000001",
                    channel_title: "通常CH",
                    title: "通常の動画",
                    thumbnail_url: None,
                    published_at: Some("2026-12-01T10:00:00+00:00"),
                    kind: "video",
                },
                NewVideo {
                    video_id: "vidNg000002",
                    channel_id: "UCfeed000000000000000001",
                    channel_title: "通常CH",
                    title: "ネタバレ動画",
                    thumbnail_url: None,
                    published_at: Some("2026-12-01T11:00:00+00:00"),
                    kind: "video",
                },
                NewVideo {
                    video_id: "vidShort003",
                    channel_id: "UCfeed000000000000000001",
                    channel_title: "通常CH",
                    title: "ショート動画",
                    thumbnail_url: None,
                    published_at: Some("2026-12-01T12:00:00+00:00"),
                    kind: "short",
                },
            ],
        );

        db.filter_add("video_title", "literal", "ネタバレ").unwrap();
        let ng = NgMatcher::new(db.clone(), Arc::new(NoopEventSink));
        ng.refresh().unwrap();

        // 既定 (feed.show_shorts = off): short と NG タイトルを除外
        let items = list_feed(
            FeedFilter {
                unread_only: true,
                category_id: None,
                days: None,
                kind: None,
                cursor: None,
                channel_id: None,
                service: None,
            },
            &db,
            &ng,
        )
        .await
        .unwrap();
        assert_eq!(
            items
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["vidKeep0001"]
        );

        // 明示的 kind = "short" は feed.show_shorts = off でも表示する
        let shorts = list_feed(
            FeedFilter {
                unread_only: true,
                category_id: None,
                days: None,
                kind: Some("short".to_string()),
                cursor: None,
                channel_id: None,
                service: None,
            },
            &db,
            &ng,
        )
        .await
        .unwrap();
        assert_eq!(
            shorts
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["vidShort003"]
        );

        // feed.show_shorts = on なら両方返る（NG 動画は除外されたまま）
        db.setting_set(SETTING_FEED_SHOW_SHORTS, "on").unwrap();
        let all_visible = list_feed(
            FeedFilter {
                unread_only: true,
                category_id: None,
                days: None,
                kind: None,
                cursor: None,
                channel_id: None,
                service: None,
            },
            &db,
            &ng,
        )
        .await
        .unwrap();
        assert_eq!(
            all_visible
                .iter()
                .map(|i| i.video_id.as_str())
                .collect::<Vec<_>>(),
            vec!["vidShort003", "vidKeep0001"]
        );
    }

    /// WFD-03: `mark_read` の個別既読・一括既読と `feed_refresh` の起動。
    #[tokio::test]
    async fn wfd_03_mark_read_and_feed_refresh() {
        let db = Db::connect_in_memory().unwrap();
        let ng = NgMatcher::new(db.clone(), Arc::new(NoopEventSink));
        seed_channel_with_videos(
            &db,
            "UCread000000000000000001",
            "既読CH",
            &[
                NewVideo {
                    video_id: "vidRead0001",
                    channel_id: "UCread000000000000000001",
                    channel_title: "既読CH",
                    title: "動画1",
                    thumbnail_url: None,
                    published_at: Some("2026-12-01T10:00:00+00:00"),
                    kind: "video",
                },
                NewVideo {
                    video_id: "vidRead0002",
                    channel_id: "UCread000000000000000001",
                    channel_title: "既読CH",
                    title: "動画2",
                    thumbnail_url: None,
                    published_at: Some("2026-12-01T11:00:00+00:00"),
                    kind: "video",
                },
            ],
        );

        let count = mark_read(Some(vec!["vidRead0001".to_string()]), None, &db)
            .await
            .unwrap();
        assert_eq!(count, 1);

        let unread = list_feed(
            FeedFilter {
                unread_only: true,
                category_id: None,
                days: None,
                kind: None,
                cursor: None,
                channel_id: None,
                service: None,
            },
            &db,
            &ng,
        )
        .await
        .unwrap();
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].video_id, "vidRead0002");

        let marked_all = mark_read(None, Some(true), &db).await.unwrap();
        assert_eq!(marked_all, 1);

        let unread_after = list_feed(
            FeedFilter {
                unread_only: true,
                category_id: None,
                days: None,
                kind: None,
                cursor: None,
                channel_id: None,
                service: None,
            },
            &db,
            &ng,
        )
        .await
        .unwrap();
        assert!(unread_after.is_empty());

        let poller = FeedPoller::new_test(db.clone());
        let meta = test_meta_resolver(&db);
        feed_refresh(Some("UCread000000000000000001"), &poller, &meta);
        feed_refresh(None, &poller, &meta);
    }

    /// WFD-04: `feed_backfill` は未購読チャンネルを拒否し、
    /// 一部タブ失敗時でも他タブの取り込み・位置永続化・`feed://status` 通知を継続する。
    #[tokio::test]
    async fn wfd_04_feed_backfill_partial_error_persists_positions_and_emits_status() {
        let db = Db::connect_in_memory().unwrap();
        let events = Arc::new(CapturingEvents::new());
        let poller = test_poller_with_events(&db, events.clone());
        let meta = test_meta_resolver(&db);
        let resolver = YtDlpResolver::new(None);

        // 未購読チャンネルは InvalidInput
        assert!(matches!(
            feed_backfill("UCmissing000000000000001", &db, &resolver, &poller, &meta).await,
            Err(WorkflowError::InvalidInput(_))
        ));

        let ch_id = "UCbackfill00000000000001";
        seed_channel_with_videos(&db, ch_id, "過去動画CH", &[]);

        // /videos と /shorts は成功し、/streams は失敗する偽 yt-dlp（--dump-single-json 形式）を用意
        let tmp = tempfile::tempdir().unwrap();
        let script_path = if cfg!(windows) {
            let p = tmp.path().join("fake-ytdlp.cmd");
            let body = concat!(
                "@echo off\r\n",
                "set \"URL=%~1\"\r\n",
                "echo %URL% | findstr /C:\"/streams\" >nul\r\n",
                "if %ERRORLEVEL%==0 (\r\n",
                "  echo streams unavailable 1>&2\r\n",
                "  exit /b 1\r\n",
                ")\r\n",
                "echo %URL% | findstr /C:\"/shorts\" >nul\r\n",
                "if %ERRORLEVEL%==0 (\r\n",
                "  echo {\"entries\":[{\"id\":\"bfShort0001\",\"title\":\"PastShort\"}]}\r\n",
                "  exit /b 0\r\n",
                ")\r\n",
                "echo {\"entries\":[{\"id\":\"bfVideo0001\",\"title\":\"PastVideo1\"},{\"id\":\"bfVideo0002\",\"title\":\"PastVideo2\"}]}\r\n",
                "exit /b 0\r\n",
            );
            std::fs::write(&p, body).unwrap();
            p
        } else {
            let p = tmp.path().join("fake-ytdlp.sh");
            let body = concat!(
                "#!/bin/sh\n",
                "case \"$1\" in\n",
                "  */streams) echo 'streams unavailable' >&2; exit 1 ;;\n",
                "  */shorts) printf '%s\\n' '{\"entries\":[{\"id\":\"bfShort0001\",\"title\":\"PastShort\"}]}' ;;\n",
                "  *) printf '%s\\n' '{\"entries\":[{\"id\":\"bfVideo0001\",\"title\":\"PastVideo1\"},{\"id\":\"bfVideo0002\",\"title\":\"PastVideo2\"}]}' ;;\n",
                "esac\n",
            );
            std::fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&p, perms).unwrap();
            }
            p
        };
        db.setting_set(SETTING_YTDLP_PATH, script_path.to_str().unwrap())
            .unwrap();

        let outcome = feed_backfill(ch_id, &db, &resolver, &poller, &meta)
            .await
            .unwrap();
        assert_eq!(outcome.inserted, 3);
        assert_eq!(outcome.videos_pos, 2);
        assert_eq!(outcome.streams_pos, 0);
        assert_eq!(outcome.shorts_pos, 1);
        assert_eq!(outcome.errors.len(), 1);
        assert!(outcome.errors[0].contains("streams"));

        // DB 側の位置永続化を確認
        assert_eq!(db.channel_backfill_positions(ch_id).unwrap(), (2, 0, 1));

        // 取り込み分は既読（is_read = true）で格納されている
        let ng = NgMatcher::new(db.clone(), Arc::new(NoopEventSink));
        db.setting_set(SETTING_FEED_SHOW_SHORTS, "on").unwrap();
        let all = list_feed(
            FeedFilter {
                unread_only: false,
                category_id: None,
                days: None,
                kind: None,
                cursor: None,
                channel_id: Some(ch_id.to_string()),
                service: None,
            },
            &db,
            &ng,
        )
        .await
        .unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.iter().all(|i| i.is_read));

        // feed://status に開始 info と失敗 warn が送出されている
        let captured = events.snapshot();
        let statuses: Vec<&FeedStatus> = captured
            .iter()
            .filter_map(|ev| match ev.as_ref() {
                crate::ports::AppEvent::FeedStatus(st) => Some(st),
                _ => None,
            })
            .collect();
        assert!(statuses.iter().any(|s| s.level == "info"));
        assert!(statuses
            .iter()
            .any(|s| s.level == "warn" && s.message.contains("streams")));
    }

    /// A-7 / CORE-OPT-08: 負のバックフィル位置は 0 に丸めて実行し、3 タブ並列取得中に
    /// 購読解除された場合は単一 Tx 内のチャンネル存在再確認で全タブ投入と位置更新を一括破棄することを検証する。
    #[tokio::test]
    async fn wfd_05_feed_backfill_clamps_negative_pos_and_breaks_on_unsubscribe() {
        let db = Db::connect_in_memory().unwrap();
        let events = Arc::new(CapturingEvents::new());
        let poller = test_poller_with_events(&db, events);
        let meta = test_meta_resolver(&db);
        let resolver = YtDlpResolver::new(None);

        let ch_id = "UCbackfillUn000000000001";
        seed_channel_with_videos(&db, ch_id, "解除テストCH", &[]);
        // 不正な負値が残っていたケースを模擬
        db.channel_set_backfill_positions(ch_id, -5, 0, 0).unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let streams_started_flag = tmp.path().join("streams_started.flag");
        let unsub_flag = tmp.path().join("unsub.flag");
        let shorts_ran_flag = tmp.path().join("shorts_ran.flag");
        let range_log = tmp.path().join("range.txt");

        let script_path = if cfg!(windows) {
            let p = tmp.path().join("fake-ytdlp-unsub.cmd");
            let body = format!(
                "@echo off\r\n\
                set \"URL=%~1\"\r\n\
                set \"START=%~4\"\r\n\
                set \"END=%~6\"\r\n\
                echo %URL% | findstr /C:\"/shorts\" >nul\r\n\
                if %ERRORLEVEL%==0 (\r\n\
                  echo ran > \"{}\"\r\n\
                  echo {{\"entries\":[]}}\r\n\
                  exit /b 0\r\n\
                )\r\n\
                echo %URL% | findstr /C:\"/streams\" >nul\r\n\
                if %ERRORLEVEL%==0 (\r\n\
                  echo started > \"{}\"\r\n\
                  for /L %%i in (1,1,100) do (\r\n\
                    if exist \"{}\" goto unsub_ready\r\n\
                    ping -n 1 -w 20 127.0.0.1 >nul\r\n\
                  )\r\n\
                  :unsub_ready\r\n\
                  echo {{\"entries\":[{{\"id\":\"bfStrm00001\",\"title\":\"Stream1\"}}]}}\r\n\
                  exit /b 0\r\n\
                )\r\n\
                echo %START%:%END% > \"{}\"\r\n\
                echo {{\"entries\":[{{\"id\":\"bfVid000001\",\"title\":\"V1\"}},{{\"id\":\"bfVid000002\",\"title\":\"V2\"}}]}}\r\n\
                exit /b 0\r\n",
                shorts_ran_flag.display(),
                streams_started_flag.display(),
                unsub_flag.display(),
                range_log.display(),
            );
            std::fs::write(&p, body).unwrap();
            p
        } else {
            let p = tmp.path().join("fake-ytdlp-unsub.sh");
            let body = format!(
                "#!/bin/sh\n\
                case \"$1\" in\n\
                  */shorts) echo ran > '{}'; printf '%s\\n' '{{\"entries\":[]}}'; exit 0 ;;\n\
                  */streams)\n\
                    echo started > '{}'\n\
                    i=0\n\
                    while [ ! -f '{}' ] && [ $i -lt 100 ]; do sleep 0.02; i=$((i+1)); done\n\
                    printf '%s\\n' '{{\"entries\":[{{\"id\":\"bfStrm00001\",\"title\":\"Stream1\"}}]}}'\n\
                    exit 0 ;;\n\
                esac\n\
                printf '%s:%s' \"$4\" \"$6\" > '{}'\n\
                printf '%s\\n' '{{\"entries\":[{{\"id\":\"bfVid000001\",\"title\":\"V1\"}},{{\"id\":\"bfVid000002\",\"title\":\"V2\"}}]}}'\n",
                shorts_ran_flag.display(),
                streams_started_flag.display(),
                unsub_flag.display(),
                range_log.display(),
            );
            std::fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&p, perms).unwrap();
            }
            p
        };
        db.setting_set(SETTING_YTDLP_PATH, script_path.to_str().unwrap())
            .unwrap();

        let db_unsub = db.clone();
        let streams_started_bg = streams_started_flag.clone();
        let unsub_bg = unsub_flag.clone();
        let unsub_task = tokio::spawn(async move {
            for _ in 0..200 {
                if streams_started_bg.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let _ = db_unsub.channel_delete(ch_id);
            let _ = std::fs::write(&unsub_bg, b"1");
        });

        let outcome = feed_backfill(ch_id, &db, &resolver, &poller, &meta)
            .await
            .unwrap();
        unsub_task.await.unwrap();

        assert_eq!(outcome.inserted, 0);
        assert_eq!(outcome.videos_pos, 0);
        assert_eq!(outcome.streams_pos, 0);
        assert_eq!(outcome.shorts_pos, 0);
        assert!(outcome.errors.is_empty());
        assert!(
            shorts_ran_flag.exists(),
            "並列バックフィル時は 3 タブが同時実行される"
        );
        // 負の位置 -5 が 0 にクランプされて 1:100 で呼ばれたこと
        let passed_range = std::fs::read_to_string(&range_log).unwrap();
        assert_eq!(passed_range.trim(), "1:100");
        assert!(db.channel_get(ch_id).unwrap().is_none());
        assert!(db.video_meta_lookup("bfVid000001").unwrap().is_none());
        assert!(db.video_meta_lookup("bfVid000002").unwrap().is_none());
        assert!(db.video_meta_lookup("bfStrm00001").unwrap().is_none());
    }

    /// A-7: `u32::MAX` 付近での飽和加算および `i64::MAX` / `u32::MAX` 時のスキップでオーバーフロー・負値折り返ししないことを検証する。
    #[tokio::test]
    async fn wfd_06_feed_backfill_saturates_and_skips_at_u32_max() {
        let db = Db::connect_in_memory().unwrap();
        let events = Arc::new(CapturingEvents::new());
        let poller = test_poller_with_events(&db, events);
        let meta = test_meta_resolver(&db);
        let resolver = YtDlpResolver::new(None);

        let ch_id = "UCbackfillMax00000000001";
        seed_channel_with_videos(&db, ch_id, "上限テストCH", &[]);
        let max_pos = i64::from(u32::MAX);
        // videos は u32::MAX - 1（1:4294967295 のみ実行）、streams は i64::MAX（スキップ）、shorts は u32::MAX（スキップ）
        db.channel_set_backfill_positions(ch_id, max_pos - 1, i64::MAX, max_pos)
            .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let log_path = tmp.path().join("calls.txt");
        let script_path = if cfg!(windows) {
            let p = tmp.path().join("fake-ytdlp-max.cmd");
            let body = format!(
                "@echo off\r\n\
                echo %~1 %~4:%~6 >> \"{}\"\r\n\
                echo {{\"entries\":[{{\"id\":\"bfMaxVid001\",\"title\":\"Max1\"}},{{\"id\":\"bfMaxVid002\",\"title\":\"Max2\"}}]}}\r\n",
                log_path.display()
            );
            std::fs::write(&p, body).unwrap();
            p
        } else {
            let p = tmp.path().join("fake-ytdlp-max.sh");
            let body = format!(
                "#!/bin/sh\n\
                printf '%s %s:%s\\n' \"$1\" \"$4\" \"$6\" >> '{}'\n\
                printf '%s\\n' '{{\"entries\":[{{\"id\":\"bfMaxVid001\",\"title\":\"Max1\"}},{{\"id\":\"bfMaxVid002\",\"title\":\"Max2\"}}]}}'\n",
                log_path.display()
            );
            std::fs::write(&p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&p, perms).unwrap();
            }
            p
        };
        db.setting_set(SETTING_YTDLP_PATH, script_path.to_str().unwrap())
            .unwrap();

        let outcome = feed_backfill(ch_id, &db, &resolver, &poller, &meta)
            .await
            .unwrap();
        assert_eq!(outcome.inserted, 2);
        assert_eq!(outcome.videos_pos, max_pos);
        assert_eq!(outcome.streams_pos, max_pos);
        assert_eq!(outcome.shorts_pos, max_pos);
        assert!(outcome.errors.is_empty());
        assert_eq!(
            db.channel_backfill_positions(ch_id).unwrap(),
            (max_pos, max_pos, max_pos)
        );

        let calls = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<_> = calls.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "u32::MAX 到達タブはスキップすべき: {lines:?}"
        );
        assert!(
            lines[0].contains("/videos")
                && lines[0].trim().ends_with(&format!("{max_pos}:{max_pos}")),
            "unexpected call line: {}",
            lines[0]
        );
    }

    #[tokio::test]
    async fn wfd_07_feed_enter_snapshot_and_ui_desc_zero_copy_filter() {
        let db = Db::connect_in_memory().unwrap();
        let events = Arc::new(CapturingEvents::new());
        let ng = NgMatcher::new(db.clone(), events as Arc<dyn EventSink>);

        let cat = db.category_create("技術").unwrap();
        let ch_id = "UCSnapChannel00000000001";
        seed_channel_with_videos(
            &db,
            ch_id,
            "スナップショットCH",
            &[
                NewVideo {
                    video_id: "snapVid0001",
                    channel_id: ch_id,
                    channel_title: "スナップショットCH",
                    title: "通常動画",
                    thumbnail_url: None,
                    published_at: Some("2025-05-02T00:00:00Z"),
                    kind: "video",
                },
                NewVideo {
                    video_id: "snapVid0002",
                    channel_id: ch_id,
                    channel_title: "スナップショットCH",
                    title: "スポンサー動画",
                    thumbnail_url: None,
                    published_at: Some("2025-05-01T00:00:00Z"),
                    kind: "video",
                },
            ],
        );
        db.channel_set_category(ch_id, Some(cat.id)).unwrap();
        db.videos_set_description("snapVid0001", "普通の説明文")
            .unwrap();
        db.videos_set_description("snapVid0002", "PR 提供あり")
            .unwrap();

        let vref = crate::model::VideoRef {
            video_id: "snapVid0001".to_string(),
            title: "通常動画".to_string(),
            channel_id: Some(ch_id.to_string()),
            channel_title: Some("スナップショットCH".to_string()),
            thumbnail_url: None,
        };
        db.favorite_add(&vref).unwrap();
        db.watch_later_add(&vref).unwrap();
        let pl = db.playlist_create("あとで再生").unwrap();
        db.playlist_add(pl.id, &vref).unwrap();

        // 1. video_desc NG ルールなし: need_desc == false 経路で全件返り description は None
        ng.refresh().unwrap();
        let snap1 = feed_enter_snapshot(FeedFilter::default(), &db, &ng)
            .await
            .unwrap();
        assert_eq!(snap1.items.len(), 2);
        assert!(snap1.items.iter().all(|it| it.description.is_none()));
        assert_eq!(snap1.channels.len(), 1);
        assert_eq!(snap1.channels[0].category_id, Some(cat.id));
        assert_eq!(snap1.categories.len(), 1);
        assert_eq!(snap1.categories[0].name, "技術");
        assert!(snap1.fav_ids.contains("snapVid0001"));
        assert!(snap1.watch_later_ids.contains("snapVid0001"));
        assert_eq!(snap1.playlists.len(), 1);
        assert_eq!(snap1.playlists[0].item_count, 1);

        // 2. video_desc NG ルールあり: need_desc == true 借用評価で除外されつつ description は None
        db.filter_add("video_desc", "literal", "提供あり").unwrap();
        ng.refresh().unwrap();
        let snap2 = feed_enter_snapshot(FeedFilter::default(), &db, &ng)
            .await
            .unwrap();
        assert_eq!(snap2.items.len(), 1);
        assert_eq!(snap2.items[0].video_id, "snapVid0001");
        assert!(snap2.items[0].description.is_none());

        // 同期版 feed_enter_snapshot_sync も非同期版と同一結果を返すこと
        let snap2_sync = feed_enter_snapshot_sync(&FeedFilter::default(), &db, &ng).unwrap();
        assert_eq!(snap2_sync.items, snap2.items);
        assert_eq!(snap2_sync.channels, snap2.channels);
        assert_eq!(snap2_sync.categories, snap2.categories);
        assert_eq!(snap2_sync.fav_ids, snap2.fav_ids);
        assert_eq!(snap2_sync.watch_later_ids, snap2.watch_later_ids);
        assert_eq!(snap2_sync.playlists, snap2.playlists);

        // list_feed も同じ UI 向け経路で一貫動作すること
        let items = list_feed(FeedFilter::default(), &db, &ng).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].video_id, "snapVid0001");
        assert!(items[0].description.is_none());
    }

    #[tokio::test]
    async fn feed_backfill_rejects_twitch_channel_keys_without_spawning_ytdlp() {
        let tmp = tempfile::tempdir().unwrap();
        let flag = tmp.path().join("ytdlp_ran.flag");
        let fake = tmp.path().join(if cfg!(windows) {
            "fake_ytdlp.cmd"
        } else {
            "fake_ytdlp.sh"
        });
        let script = if cfg!(windows) {
            format!(
                "@echo off\r\necho ran > \"{}\"\r\nexit /b 1\r\n",
                flag.display()
            )
        } else {
            format!("#!/bin/sh\necho ran > '{}'\nexit 1\n", flag.display())
        };
        std::fs::write(&fake, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake, perms).unwrap();
        }

        let db = Db::connect_in_memory().unwrap();
        db.setting_set(crate::yt::SETTING_YTDLP_PATH, fake.to_str().unwrap())
            .unwrap();
        let resolver = YtDlpResolver::new(None);
        let poller = FeedPoller::new_test(db.clone());
        let meta = test_meta_resolver(&db);

        for tw_ch in ["tw:u:37402112", "tw:l:shroud"] {
            let err = feed_backfill(tw_ch, &db, &resolver, &poller, &meta)
                .await
                .unwrap_err();
            assert!(matches!(err, WorkflowError::InvalidInput(_)));
        }
        assert!(
            !flag.exists(),
            "Twitch チャンネルで yt-dlp が起動されてはならない"
        );
    }
}
