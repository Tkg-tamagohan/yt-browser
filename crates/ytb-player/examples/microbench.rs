//! `ytb-player` ゼロ依存マイクロベンチマークハーネス（`BENCH-OPT-01`）。
//!
//! 追加外部クレートなしで `std::time::Instant`、`std::hint::black_box`、
//! ウォームアップ反復、中央値・p95 算出、JSON 出力を提供する。
//!
//! 実行例:
//! `cargo run --release --locked -p ytb-player --example player_microbench`
//! `cargo run --release --locked -p ytb-player --example player_microbench -- --filter ringbuf`

use std::hint::black_box;
use std::time::Instant;

use serde_json::{json, Value};
use ytb_player::model::RgbaFrame;
use ytb_player::overlay::{ControlBarOverlayCache, ControlBarVisualKey, ControlWidget};
use ytb_player::ringbuf::SpscPcmRingBuffer;
use ytb_player::subtitle::SubtitleRenderer;

struct BenchConfig {
    filter: Option<String>,
    warmup: usize,
    iters: usize,
}

impl BenchConfig {
    fn from_args() -> Self {
        let mut filter = None;
        let mut warmup = 20usize;
        let mut iters = 100usize;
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

fn sample_control_bar_key(
    width: u32,
    height: u32,
    bar_h: u32,
    scale_milli: u32,
    tick: u32,
) -> ControlBarVisualKey {
    ControlBarVisualKey {
        surface_width: width,
        surface_height: height,
        bar_height_px: bar_h,
        scale_milli,
        paused: false,
        is_live: false,
        position_sec: 120 + u64::from(tick % 60),
        duration_sec: Some(3600),
        seek_fill_px: (width / 3) + (tick % 120),
        hover_preview_sec: Some(600 + u64::from(tick % 90)),
        hover_x_px: Some((width / 2) + (tick % 80)),
        sponsor_bands: Vec::new(),
        hover_sponsor_label: None,
        volume_percent: 80,
        muted: false,
        lang: ytb_player::model::OverlayLang::Ja,
        open_popover: None,
        fullscreen: false,
        hovered_widget: Some(ControlWidget::SeekTrack),
        pressed_widget: None,
        seeking: false,
        status_badge: ytb_player::model::PlaybackStatusBadge::None,
    }
}

fn main() {
    let cfg = BenchConfig::from_args();
    let mut results = Vec::new();

    // 1. SpscPcmRingBuffer::pop_frames (ステレオ 48kHz、480 フレーム = 10ms チャンク)
    let ring = SpscPcmRingBuffer::new(48_000 * 2, 2);
    let chunk_frames = 480usize;
    let input_pcm: Vec<f32> = (0..chunk_frames * 2)
        .map(|i| ((i as f32) * 0.01).sin() * 0.5)
        .collect();
    let mut out_pcm = vec![0.0_f32; chunk_frames * 2];
    if let Some(r) = run_bench("ringbuf_pop_frames_480f_stereo", &cfg, 100, || {
        ring.push_samples(black_box(&input_pcm), || false)
            .expect("ringbuf push に成功すること");
        let popped = ring.pop_frames(chunk_frames, |idx, sample| {
            out_pcm[idx] = sample;
        });
        black_box(popped);
        black_box(out_pcm[0]);
    }) {
        results.push(r);
    }

    // 2. BGRA/SDF ラスタライズ（コントロールバー 1080p / 4K）
    let mut cache_1080p = ControlBarOverlayCache::new();
    let mut tick_1080p = 0u32;
    if let Some(r) = run_bench("overlay_control_bar_sdf_1080p", &cfg, 1, || {
        tick_1080p = tick_1080p.wrapping_add(1);
        let key = sample_control_bar_key(1920, 1080, 68, 1000, tick_1080p);
        let rendered = cache_1080p
            .ensure_rendered(black_box(key))
            .expect("1080p コントロールバー描画に成功すること");
        black_box(rendered.rgba.len());
    }) {
        results.push(r);
    }

    let mut cache_4k = ControlBarOverlayCache::new();
    let mut tick_4k = 0u32;
    if let Some(r) = run_bench("overlay_control_bar_sdf_4k", &cfg, 1, || {
        tick_4k = tick_4k.wrapping_add(1);
        let key = sample_control_bar_key(3840, 2160, 136, 2000, tick_4k);
        let rendered = cache_4k
            .ensure_rendered(black_box(key))
            .expect("4K コントロールバー描画に成功すること");
        black_box(rendered.rgba.len());
    }) {
        results.push(r);
    }

    // 3. SubtitleRenderer::wrap_lines および字幕描画
    if let Ok(sub_renderer) = SubtitleRenderer::system_default() {
        let lines = vec![
            "これは日本語と English が混在する長めの字幕折り返しベンチマーク文字列であり、1 行の最大幅を超えて複数行に折り返される想定です。".to_string(),
            "Performance measurement of wrap_lines with mixed Japanese and ASCII characters across long subtitle lines.".to_string(),
        ];
        if let Some(r) = run_bench("subtitle_wrap_lines", &cfg, 50, || {
            let wrapped = sub_renderer.wrap_lines(black_box(&lines), 36.0, 1728.0);
            black_box(wrapped.len());
        }) {
            results.push(r);
        }

        let mut frame = RgbaFrame {
            width: 1920,
            height: 1080,
            pixels: vec![0u8; 1920 * 1080 * 4],
        };
        if let Some(r) = run_bench("subtitle_render_1080p", &cfg, 1, || {
            sub_renderer
                .render(&mut frame, black_box(&lines))
                .expect("字幕描画に成功すること");
            black_box(frame.pixels[0]);
        }) {
            results.push(r);
        }
    }

    let report = json!({
        "crate": "ytb-player",
        "benchmarks": results,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("JSON 出力に成功すること")
    );
}
