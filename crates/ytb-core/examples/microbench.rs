//! `ytb-core` ゼロ依存マイクロベンチマークハーネス（`BENCH-OPT-01`）。
//!
//! 追加外部クレートなしで `std::time::Instant`、`std::hint::black_box`、
//! ウォームアップ反復、中央値・p95 算出、JSON 出力を提供する。
//!
//! 実行例:
//! `cargo run --release --locked -p ytb-core --example core_microbench`
//! `cargo run --release --locked -p ytb-core --example core_microbench -- --filter matcher --iters 500`

use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use ytb_core::db::{Db, NewVideo, SubscribeArgs};
use ytb_core::diag::Masker;
use ytb_core::feed::parse_atom;
use ytb_core::filter::Matcher;
use ytb_core::model::{FeedFilter, Filter, VideoRef};

struct BenchConfig {
    filter: Option<String>,
    warmup: usize,
    iters: usize,
}

impl BenchConfig {
    fn from_args() -> Self {
        let mut filter = None;
        let mut warmup = 30usize;
        let mut iters = 200usize;
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--filter" => filter = args.next(),
                "--warmup" => {
                    if let Some(v) = args.next().and_then(|s| s.parse::<usize>().ok()) {
                        warmup = v;
                    }
                }
                "--iters" => {
                    if let Some(v) = args.next().and_then(|s| s.parse::<usize>().ok()) {
                        iters = v.max(1);
                    }
                }
                _ => {}
            }
        }
        Self {
            filter,
            warmup,
            iters,
        }
    }

    fn matches(&self, name: &str) -> bool {
        self.filter.as_deref().is_none_or(|sub| name.contains(sub))
    }
}

fn percentile_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn run_bench<F>(name: &str, cfg: &BenchConfig, inner_batch: usize, mut f: F) -> Option<Value>
where
    F: FnMut(),
{
    if !cfg.matches(name) {
        return None;
    }
    let batch = inner_batch.max(1);
    for _ in 0..cfg.warmup {
        for _ in 0..batch {
            f();
        }
    }
    let mut samples = Vec::with_capacity(cfg.iters);
    for _ in 0..cfg.iters {
        let t0 = Instant::now();
        for _ in 0..batch {
            f();
        }
        let elapsed_ns = t0.elapsed().as_nanos() as u64;
        samples.push(elapsed_ns / (batch as u64));
    }
    samples.sort_unstable();
    let median_ns = percentile_ns(&samples, 0.50);
    let p95_ns = percentile_ns(&samples, 0.95);
    let min_ns = *samples.first().unwrap_or(&0);
    let max_ns = *samples.last().unwrap_or(&0);
    let ops_per_sec = if median_ns > 0 {
        (1_000_000_000.0 / median_ns as f64).round()
    } else {
        0.0
    };
    Some(json!({
        "name": name,
        "warmup": cfg.warmup,
        "iters": cfg.iters,
        "inner_batch": batch,
        "median_ns": median_ns,
        "p95_ns": p95_ns,
        "min_ns": min_ns,
        "max_ns": max_ns,
        "ops_per_sec": ops_per_sec,
    }))
}

fn build_sample_matcher() -> Matcher {
    let rules = vec![
        Filter {
            id: 1,
            kind: "literal".into(),
            target: "video_title".into(),
            pattern: "ネタバレ".into(),
            enabled: true,
            created_at: "2026-12-01T00:00:00Z".into(),
        },
        Filter {
            id: 2,
            kind: "literal".into(),
            target: "video_title".into(),
            pattern: "切り抜き".into(),
            enabled: true,
            created_at: "2026-12-01T00:00:00Z".into(),
        },
        Filter {
            id: 3,
            kind: "regex".into(),
            target: "video_title".into(),
            pattern: r"(?i)part\s*\d{3,}".into(),
            enabled: true,
            created_at: "2026-12-01T00:00:00Z".into(),
        },
        Filter {
            id: 4,
            kind: "literal".into(),
            target: "channel_title".into(),
            pattern: "スパム公式".into(),
            enabled: true,
            created_at: "2026-12-01T00:00:00Z".into(),
        },
        Filter {
            id: 5,
            kind: "literal".into(),
            target: "video_desc".into(),
            pattern: "PR案件".into(),
            enabled: true,
            created_at: "2026-12-01T00:00:00Z".into(),
        },
    ];
    Matcher::rebuild(&rules)
}

fn build_sample_atom_xml() -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns:media="http://search.yahoo.com/mrss/" xmlns="http://www.w3.org/2005/Atom">
  <yt:channelId>UC_x5XG1OV2P6uZZ5FSM9Ttw</yt:channelId>
  <title>Sample Tech Channel</title>
"#,
    );
    for i in 0..15 {
        xml.push_str(&format!(
            r#"  <entry>
    <id>yt:video:vidBench{i:04}</id>
    <yt:videoId>vidBench{i:04}</yt:videoId>
    <yt:channelId>UC_x5XG1OV2P6uZZ5FSM9Ttw</yt:channelId>
    <title>ベンチマーク動画 #{i} - Rust パフォーマンス解析と最適化手法</title>
    <published>2026-12-0{:01}T12:00:00+00:00</published>
    <author><name>Sample Tech Channel</name></author>
    <media:group>
      <media:thumbnail url="https://i.ytimg.com/vi/vidBench{i:04}/hqdefault.jpg" width="480" height="360"/>
      <media:description>動画 #{i} の説明文サンプル。タイムスタンプ 00:00 導入 / 05:30 解説。</media:description>
    </media:group>
  </entry>
"#,
            (i % 9) + 1
        ));
    }
    xml.push_str("</feed>\n");
    xml
}

struct TempDbGuard {
    path: PathBuf,
}

impl Drop for TempDbGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let wal = PathBuf::from(format!("{}-wal", self.path.display()));
        let shm = PathBuf::from(format!("{}-shm", self.path.display()));
        let _ = std::fs::remove_file(wal);
        let _ = std::fs::remove_file(shm);
    }
}

fn build_seeded_db() -> (TempDbGuard, Db) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let path = std::env::temp_dir().join(format!(
        "yb-core-microbench-{}-{nonce}.sqlite3",
        std::process::id()
    ));
    let db = Db::connect(&path).expect("microbench DB を開けること");
    for ch in 0..10 {
        let ch_id = format!("UCbenchChannel{ch:010}");
        let ch_title = format!("Bench Channel {ch}");
        let mut vids = Vec::with_capacity(50);
        let mut owned = Vec::with_capacity(50);
        for v in 0..50 {
            let idx = ch * 50 + v;
            owned.push((
                format!("vidB{idx:07}"),
                format!("Bench Video Title #{idx} Rust Optimization"),
                format!("https://i.ytimg.com/vi/vidB{idx:07}/hqdefault.jpg"),
                format!(
                    "2026-12-{:02}T{:02}:{:02}:00+00:00",
                    (v % 15) + 1,
                    v % 24,
                    idx % 60
                ),
            ));
        }
        for (vid, title, thumb, published) in &owned {
            vids.push(NewVideo {
                video_id: vid,
                channel_id: &ch_id,
                channel_title: &ch_title,
                title,
                thumbnail_url: Some(thumb),
                published_at: Some(published),
                kind: "video",
            });
        }
        db.feed_subscribe(&SubscribeArgs {
            channel_id: &ch_id,
            title: &ch_title,
            thumbnail_url: None,
            category_id: None,
            entries: &vids,
            etag: None,
            last_modified: None,
        })
        .expect("microbench フィード投入に成功すること");
    }
    (TempDbGuard { path }, db)
}

fn build_seeded_export_db() -> (TempDbGuard, Db) {
    let (guard, db) = build_seeded_db();
    for pl_idx in 0..100 {
        let pl = db
            .playlist_create(&format!("Bench Playlist {pl_idx:03}"))
            .expect("microbench プレイリスト作成に成功すること");
        let items: Vec<VideoRef> = (0..20)
            .map(|item_idx| {
                let vid_idx = (pl_idx * 20 + item_idx) % 500;
                let ch_idx = vid_idx / 50;
                VideoRef {
                    video_id: format!("vidB{vid_idx:07}"),
                    title: format!("Bench Video Title #{vid_idx} Rust Optimization"),
                    channel_id: Some(format!("UCbenchChannel{ch_idx:010}")),
                    channel_title: Some(format!("Bench Channel {ch_idx}")),
                    thumbnail_url: Some(format!(
                        "https://i.ytimg.com/vi/vidB{vid_idx:07}/hqdefault.jpg"
                    )),
                }
            })
            .collect();
        db.playlist_add_many(pl.id, &items)
            .expect("microbench プレイリスト項目投入に成功すること");
    }
    (guard, db)
}

fn parse_ipc_line_baseline(line: &str) -> Option<(u64, String, Value)> {
    let v = serde_json::from_str::<Value>(line).ok()?;
    let Value::Object(mut map) = v else {
        return None;
    };
    if let Some(req_id) = map.get("request_id").and_then(Value::as_u64) {
        let data = map.remove("data").unwrap_or(Value::Null);
        return Some((req_id, "response".to_string(), data));
    }
    match map.get("event").and_then(Value::as_str) {
        Some("property-change") => {
            let id = map.get("id").and_then(Value::as_u64).unwrap_or(0);
            let name = match map.remove("name") {
                Some(Value::String(s)) => s,
                _ => String::new(),
            };
            let data = map.remove("data").unwrap_or(Value::Null);
            Some((id, name, data))
        }
        Some(name) => Some((0, name.to_string(), Value::Object(map))),
        None => None,
    }
}

fn main() {
    let cfg = BenchConfig::from_args();
    let mut results = Vec::new();

    // 1. Matcher::is_video_ng (非ヒット / ヒット)
    let matcher = build_sample_matcher();
    if let Some(r) = run_bench("matcher_is_video_ng_miss", &cfg, 100, || {
        let hit = matcher.is_video_ng(
            black_box("通常の技術解説動画 - Rust 1.90 の新機能と実測ベンチマーク"),
            black_box(Some("Tech Talk Channel")),
            black_box(Some("UC_x5XG1OV2P6uZZ5FSM9Ttw")),
            black_box(Some("詳細なベンチマーク結果と計測条件の解説です。")),
        );
        black_box(hit);
    }) {
        results.push(r);
    }
    if let Some(r) = run_bench("matcher_is_video_ng_hit", &cfg, 100, || {
        let hit = matcher.is_video_ng(
            black_box("【切り抜き】昨日の配信ハイライトまとめ"),
            black_box(Some("Clips Channel")),
            black_box(Some("UC1234567890123456789012")),
            black_box(None),
        );
        black_box(hit);
    }) {
        results.push(r);
    }

    // 2. Db::feed_list_filtered (500 件フィード走査 + NG 述語評価)
    if cfg.matches("db_feed_list_filtered") {
        let (_guard, db) = build_seeded_db();
        let filter = FeedFilter::default();
        if let Some(r) = run_bench("db_feed_list_filtered", &cfg, 1, || {
            let items = db
                .feed_list_filtered(black_box(&filter), true, 500, |item| {
                    !matcher.is_video_ng(
                        &item.title,
                        item.channel_title.as_deref(),
                        Some(&item.channel_id),
                        item.description.as_deref(),
                    )
                })
                .expect("feed_list_filtered に成功すること");
            black_box(items.len());
        }) {
            results.push(r);
        }
    }

    // 3. feed::parse_atom (15 エントリ Atom XML)
    let atom_xml = build_sample_atom_xml();
    if let Some(r) = run_bench("feed_parse_atom_15entries", &cfg, 10, || {
        let parsed = parse_atom(black_box(&atom_xml)).expect("parse_atom に成功すること");
        black_box(parsed.entries.len());
    }) {
        results.push(r);
    }

    // 4. diag::Masker::mask (シークレット含みログ + 通常ログ)
    let masker = Masker::new(&[
        (
            PathBuf::from(r"C:\Users\alice\AppData\Roaming\yt-browser"),
            "<DATA_DIR>",
        ),
        (
            PathBuf::from(r"C:\Users\alice\AppData\Local\Temp"),
            "<TEMP_DIR>",
        ),
    ]);
    let dummy_key = format!("{}{}", "AIzaSy", "BenchKey".repeat(4));
    let dummy_token = format!("{}{}", "BenchTokenValue", "1234567890");
    let sample_log = format!(
        "2026-12-17T00:00:00Z INFO req=https://www.googleapis.com/youtube/v3/videos?id=abc&key={dummy_key}\n\
         2026-12-17T00:00:01Z DEBUG header Authorization: Bearer {dummy_token} path=C:\\Users\\alice\\AppData\\Roaming\\yt-browser\\db.sqlite3\n\
         2026-12-17T00:00:02Z INFO normal playback tick frame=1200 pts=20.000\n"
    );
    if let Some(r) = run_bench("diag_masker_mask", &cfg, 20, || {
        let masked = masker.mask(black_box(&sample_log));
        black_box(masked.len());
    }) {
        results.push(r);
    }

    // 5. IPC JSON 行デシリアライズ
    let ipc_lines = [
        r#"{"event":"property-change","id":1,"name":"time-pos","data":123.456789}"#,
        r#"{"event":"property-change","id":2,"name":"pause","data":false}"#,
        r#"{"request_id":42,"error":"success","data":{"width":3840,"height":2160}}"#,
        r#"{"event":"file-loaded"}"#,
    ];
    if let Some(r) = run_bench("ipc_line_deserialize", &cfg, 100, || {
        for line in &ipc_lines {
            black_box(parse_ipc_line_baseline(black_box(line)));
        }
    }) {
        results.push(r);
    }

    // 6. Db::export_dump (100 プレイリスト × 20 項目)
    if cfg.matches("db_export_dump_100pl") {
        let (_guard, db) = build_seeded_export_db();
        if let Some(r) = run_bench("db_export_dump_100pl", &cfg, 1, || {
            let dump = db.export_dump().expect("export_dump に成功すること");
            black_box(dump);
        }) {
            results.push(r);
        }
    }

    let report = json!({
        "crate": "ytb-core",
        "benchmarks": results,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("JSON 出力に成功すること")
    );
}
