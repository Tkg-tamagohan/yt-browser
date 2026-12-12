use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub fn host_key() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

pub fn ffmpeg_executable() -> PathBuf {
    let root = std::env::var("FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../.ffmpeg-cache")
                .join(host_key())
                .join("ffmpeg")
        });
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    root.join("bin").join(exe)
}

pub fn run_ffmpeg(args: &[&str], output: &Path) {
    let output = Command::new(ffmpeg_executable())
        .args(["-hide_banner", "-v", "error", "-y"])
        .args(args)
        .arg(output)
        .output()
        .expect("ffmpeg を起動できること");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

pub fn generate_sine(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.25",
            "-ar",
            "48000",
            "-ac",
            "2",
        ],
        path,
    );
}

pub fn generate_color_pattern(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "smptebars=size=64x64:rate=1",
            "-frames:v",
            "1",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
        ],
        path,
    );
}

pub fn generate_mp4_av(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=1.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1.2",
            "-shortest",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ar",
            "48000",
            "-ac",
            "2",
        ],
        path,
    );
}

/// GOP 間隔を長く取り、逆コマ送りで遡及再デコードが必要な素材を作る。
pub fn generate_mp4_av_long_gop(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=1.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1.2",
            "-shortest",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "12",
            "-c:a",
            "aac",
            "-ar",
            "48000",
            "-ac",
            "2",
        ],
        path,
    );
}

/// 音声が映像より短い素材（映像 1.2s / 音声 1.0s）。
/// ab-loop-b に duration（1.2）を設定してもループするかの検証用。
pub fn generate_mp4_short_audio(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=1.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1.0",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "12",
            "-c:a",
            "aac",
            "-ar",
            "48000",
            "-ac",
            "2",
        ],
        path,
    );
}

pub fn generate_webm_video(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=1.0",
            "-c:v",
            "libvpx",
            "-pix_fmt",
            "yuv420p",
            "-b:v",
            "100k",
        ],
        path,
    );
}

pub fn generate_av_mkv(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=10:duration=1.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1.2",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "12",
            "-c:a",
            "aac",
            "-shortest",
        ],
        path,
    );
}

pub fn generate_black_mp4(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:size=96x64:rate=10:duration=1.2",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
        ],
        path,
    );
}

pub fn generate_hdr_input(path: &Path, transfer: &str) {
    let filter = format!(
        "format=yuv420p10le,setparams=color_primaries=bt2020:color_trc={transfer}:colorspace=bt2020nc"
    );
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "gradients=size=64x48:rate=10:duration=0.5:c0=black:c1=white:nb_colors=2:speed=0:x0=0:y0=0:x1=63:y1=0",
            "-vf",
            &filter,
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
        ],
        path,
    );
}

pub fn generate_hdr_brightness_steps(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=0x202020:s=64x48:r=10:d=0.2",
            "-f",
            "lavfi",
            "-i",
            "color=c=white:s=64x48:r=10:d=0.2",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0,format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
        ],
        path,
    );
}

pub fn generate_10bit_input(path: &Path) {
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "gradients=size=64x48:rate=10:duration=0.3:c0=black:c1=white:nb_colors=2:speed=0:x0=0:y0=0:x1=63:y1=0",
            "-vf",
            "format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
        ],
        path,
    );
}

pub fn generate_vp9_clip(path: &Path, width: u32, height: u32) {
    let source = format!("color=c=red:s={width}x{height}:r=30:d=0.4");
    run_ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            &source,
            "-c:v",
            "libvpx-vp9",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "10",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
        ],
        path,
    );
}

pub fn wait_until_timeout(timeout: Duration, mut condition: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("{message}");
}

pub fn wait_until(condition: impl FnMut() -> bool, message: &str) {
    wait_until_timeout(Duration::from_secs(8), condition, message);
}
