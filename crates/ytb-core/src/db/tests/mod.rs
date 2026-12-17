mod bookmark;
mod channels;
mod ddl;
mod export;
mod feed;
mod feed_broadcast;
mod filters;
mod history;
mod library;
mod livewait;
mod maintenance;
mod metaresolve;
mod migrations;
mod queue;
mod read_conn;
mod settings;

use crate::db::{Connection, Db, IngestOutcome, NewVideo, SubscribeArgs};

fn vref(video_id: &str, title: &str) -> crate::model::VideoRef {
    crate::model::VideoRef {
        video_id: video_id.to_string(),
        title: title.to_string(),
        channel_id: Some("UCchan000000000000001".to_string()),
        channel_title: Some("テストCH".to_string()),
        thumbnail_url: Some("https://i.ytimg.com/vi/x.jpg".to_string()),
    }
}

fn mk_video<'a>(
    video_id: &'a str,
    channel_id: &'a str,
    published_at: Option<&'a str>,
    kind: &'a str,
) -> NewVideo<'a> {
    NewVideo {
        video_id,
        channel_id,
        channel_title: "CH",
        title: video_id,
        thumbnail_url: None,
        published_at,
        kind,
    }
}

fn subscribe_with(
    db: &Db,
    channel_id: &str,
    title: &str,
    category_id: Option<i64>,
    entries: &[NewVideo<'_>],
) -> IngestOutcome {
    db.feed_subscribe(&SubscribeArgs {
        channel_id,
        title,
        thumbnail_url: None,
        category_id,
        entries,
        etag: None,
        last_modified: None,
    })
    .unwrap()
}

fn subscribe_ch(db: &Db, channel_id: &str, entries: &[NewVideo<'_>]) -> IngestOutcome {
    subscribe_with(db, channel_id, "CH", None, entries)
}

struct PlanProbe<'a> {
    category_id: Option<i64>,
    days: Option<&'a str>,
    kind: Option<&'a str>,
    show_shorts: i64,
    cur_pub: Option<&'a str>,
    cur_vid: Option<&'a str>,
}

fn assert_query_plan_uses_index(
    conn: &Connection,
    label: &str,
    inner_sql: &str,
    ch: Option<&str>,
    probe: &PlanProbe<'_>,
    expected_indexes: &[&str],
) {
    let sql = format!("EXPLAIN QUERY PLAN {inner_sql}");
    let mut stmt = conn.prepare(&sql).unwrap();
    let details: Vec<String> = match ch {
        Some(cid) => stmt
            .query_map(
                rusqlite::params![
                    probe.category_id,
                    probe.days,
                    probe.kind,
                    probe.show_shorts,
                    probe.cur_pub,
                    probe.cur_vid,
                    cid,
                ],
                |r| r.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap(),
        None => stmt
            .query_map(
                rusqlite::params![
                    probe.category_id,
                    probe.days,
                    probe.kind,
                    probe.show_shorts,
                    probe.cur_pub,
                    probe.cur_vid,
                ],
                |r| r.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap(),
    };
    let joined = details.join(" | ");
    assert!(
        !details.iter().any(|d| d.contains("USE TEMP B-TREE")),
        "{label} で USE TEMP B-TREE が発生: {joined}"
    );
    assert!(
        !details
            .iter()
            .any(|d| { d == "SCAN v" || (d.starts_with("SCAN v ") && !d.contains("USING ")) }),
        "{label} で素の SCAN v が発生: {joined}"
    );
    assert!(
        details
            .iter()
            .any(|d| expected_indexes.iter().any(|idx| d.contains(idx))),
        "{label} で期待索引 {expected_indexes:?} が未使用: {joined}"
    );
    if probe.days.is_some() {
        assert!(
            details
                .iter()
                .any(|d| d.contains("SEARCH v USING INDEX") && d.contains("published_at>?")),
            "{label} で days レンジ走査 (published_at>?) が未使用: {joined}"
        );
    }
}

/// P2A-02: `Db::wait_lock_release_briefly` がロック未保持時は即時 true、
/// ロック保持中はタイムアウトで false を返すことを検証する。
#[test]
fn p2a_02_wait_lock_release_briefly() {
    let db = Db::connect_in_memory().unwrap();
    assert!(db.wait_lock_release_briefly(std::time::Duration::from_millis(50)));

    let guard = db.lock().unwrap();
    assert!(!db.wait_lock_release_briefly(std::time::Duration::from_millis(15)));
    drop(guard);

    assert!(db.wait_lock_release_briefly(std::time::Duration::from_millis(50)));
}
