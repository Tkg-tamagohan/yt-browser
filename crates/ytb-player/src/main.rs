use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;

use tracing_subscriber::fmt::MakeWriter;
use ytb_player::cli::{parse_args, CliMode, PlayerOptions};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = match parse_args(&args) {
        Ok(mode) => mode,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("usage: ytb-player [--render-frame <input.mp4> <output.png>] [--input-ipc-server=<path>]");
            std::process::exit(2);
        }
    };
    match mode {
        CliMode::Version => {
            println!("ytb-player {}", ytb_player::engine_version());
        }
        CliMode::RenderFrame { input, output } => {
            let result = ytb_player::ffmpeg::decode_first_yuv420_frame(&input)
                .and_then(|frame| ytb_player::render::render_yuv420_offscreen(&frame))
                .and_then(|frame| ytb_player::render::write_png(&frame, &output));
            match result {
                Ok(()) => println!("wrote {}", output.display()),
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            }
        }
        CliMode::AudioDeviceHelp => {
            print!("{}", ytb_player::audio::audio_device_help());
        }
        CliMode::Player(options) => {
            let mut av_log_guard = match initialize_logging(&options) {
                Ok(guard) => guard,
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            };
            let exit_code = if options.force_window {
                run_windowed_player(*options)
            } else {
                run_ipc_only_player(*options)
            };
            ytb_player::model::perf_stages::flush_summary_if_enabled();
            // std::process::exit は Drop を呼ばないため明示的に av_log 転送を停止・ドレインする。
            av_log_guard.shutdown();
            std::process::exit(exit_code);
        }
    }
}

fn run_ipc_only_player(options: PlayerOptions) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tokio runtime を構築できません: {error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let sink = ytb_player::audio::select_audio_sink_deferred();
        let session = ytb_player::session::PlayerSession::new_with_ytdl(
            sink,
            options.keep_open,
            options.volume,
            options.speed,
            options.audio_device.clone(),
            options.ytdl_options.clone(),
        );
        session.configure_hdr_options(options.tone_mapping, options.hdr_compute_peak);
        session.configure_hwdec(options.hwdec);
        session.configure_sid(options.sid);
        session.configure_cache_options(
            options.demuxer_max_bytes,
            options.demuxer_max_back_bytes,
            options.wheel_volume_delta,
        );
        session
            .window_link()
            .configure_window_control(ytb_player::window::WindowControlState {
                fullscreen: false,
                maximized: false,
                ontop: options.ontop,
                border: options.border,
                geometry: options.geometry.clone(),
            });
        session.window_link().set_smtc_enabled(options.smtc);
        session.start_position_notifier();
        match ytb_player::ipc::run_ipc_server(&options.ipc_server, session).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        }
    })
}

fn run_windowed_player(options: PlayerOptions) -> i32 {
    let sink = ytb_player::audio::select_audio_sink_deferred();
    let session = ytb_player::session::PlayerSession::new_with_ytdl(
        sink,
        options.keep_open,
        options.volume,
        options.speed,
        options.audio_device.clone(),
        options.ytdl_options.clone(),
    );
    session.configure_hdr_options(options.tone_mapping, options.hdr_compute_peak);
    session.configure_hwdec(options.hwdec);
    session.configure_sid(options.sid);
    session.configure_cache_options(
        options.demuxer_max_bytes,
        options.demuxer_max_back_bytes,
        options.wheel_volume_delta,
    );
    session
        .window_link()
        .configure_window_control(ytb_player::window::WindowControlState {
            fullscreen: false,
            maximized: false,
            ontop: options.ontop,
            border: options.border,
            geometry: options.geometry.clone(),
        });
    let window_link = session.window_link();
    window_link.set_smtc_enabled(options.smtc);
    window_link.set_window_mode(true);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tokio runtime を構築できません: {error}");
            return 1;
        }
    };
    let endpoint = options.ipc_server.clone();
    let server_session = std::sync::Arc::clone(&session);
    let server_thread = thread::spawn(move || {
        runtime.block_on(async move {
            server_session.start_position_notifier();
            let shutdown_session = std::sync::Arc::clone(&server_session);
            match ytb_player::ipc::run_ipc_server(&endpoint, server_session).await {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{error}");
                    shutdown_session.request_shutdown();
                    1
                }
            }
        })
    });
    let window_result =
        ytb_player::window::run_player_window(window_link, options.title, options.screen_index);
    session.request_shutdown();
    let server_exit = server_thread.join().unwrap_or(1);
    if let Err(error) = window_result {
        eprintln!("{error}");
        return 1;
    }
    server_exit
}

fn build_default_env_filter_spec(
    perf_enabled: bool,
    av_log_level: ytb_player::ffmpeg::FfmpegLogLevel,
) -> String {
    let av_directive = av_log_level.tracing_directive();
    if perf_enabled {
        format!(
            "warn,ytb_player::ffmpeg=info,ytb_player::ffmpeg::av_log={av_directive},yb_av_sync=info,yb_perf_player_stages=info"
        )
    } else {
        format!(
            "warn,ytb_player::ffmpeg=info,ytb_player::ffmpeg::av_log={av_directive},yb_av_sync=info"
        )
    }
}

fn initialize_logging(options: &PlayerOptions) -> io::Result<ytb_player::ffmpeg::AvLogGuard> {
    let av_log_level = ytb_player::ffmpeg::ffmpeg_log_level_from_env();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        let default_spec =
            build_default_env_filter_spec(ytb_player::model::perf_stages::enabled(), av_log_level);
        tracing_subscriber::EnvFilter::new(default_spec)
    });
    if let Some(path) = &options.log_file {
        let file = open_log_file(path)?;
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(SharedLogWriter::new(file))
            .with_ansi(false)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
    Ok(ytb_player::ffmpeg::install_av_log_bridge(av_log_level))
}

fn open_log_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

struct SharedLogWriter {
    file: Arc<Mutex<File>>,
}

impl SharedLogWriter {
    fn new(file: File) -> Self {
        Self {
            file: Arc::new(Mutex::new(file)),
        }
    }
}

impl<'a> MakeWriter<'a> for SharedLogWriter {
    type Writer = SharedLogWriterGuard;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriterGuard {
            file: Arc::clone(&self.file),
        }
    }
}

struct SharedLogWriterGuard {
    file: Arc<Mutex<File>>,
}

impl Write for SharedLogWriterGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file
            .lock()
            .map_err(|_| io::Error::other("log file lock poisoned"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file
            .lock()
            .map_err(|_| io::Error::other("log file lock poisoned"))?
            .flush()
    }
}

#[cfg(test)]
mod tests {
    use super::build_default_env_filter_spec;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::Layer;
    use ytb_player::ffmpeg::FfmpegLogLevel;

    struct CountLayer(Arc<AtomicUsize>);

    impl<S: tracing::Subscriber> Layer<S> for CountLayer {
        fn on_event(
            &self,
            _event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn count_av_log_events_for_filter(spec: &str) -> usize {
        let count = Arc::new(AtomicUsize::new(0));
        let filter = tracing_subscriber::EnvFilter::try_new(spec).unwrap();
        let subscriber =
            tracing_subscriber::registry().with(CountLayer(Arc::clone(&count)).with_filter(filter));
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "ytb_player::ffmpeg::av_log", "debug");
            tracing::info!(target: "ytb_player::ffmpeg::av_log", "info");
            tracing::warn!(target: "ytb_player::ffmpeg::av_log", "warn");
            tracing::error!(target: "ytb_player::ffmpeg::av_log", "error");
        });
        count.load(Ordering::Relaxed)
    }

    #[test]
    fn i599_default_env_filter_tracks_av_log_level() {
        let warn_spec = build_default_env_filter_spec(false, FfmpegLogLevel::WARNING);
        assert_eq!(
            warn_spec,
            "warn,ytb_player::ffmpeg=info,ytb_player::ffmpeg::av_log=warn,yb_av_sync=info"
        );
        let perf_spec = build_default_env_filter_spec(true, FfmpegLogLevel::WARNING);
        assert_eq!(
            perf_spec,
            "warn,ytb_player::ffmpeg=info,ytb_player::ffmpeg::av_log=warn,yb_av_sync=info,yb_perf_player_stages=info"
        );
        assert_eq!(count_av_log_events_for_filter(&warn_spec), 2);
        assert_eq!(count_av_log_events_for_filter(&perf_spec), 2);
        {
            let count = Arc::new(AtomicUsize::new(0));
            let filter = tracing_subscriber::EnvFilter::try_new(&warn_spec).unwrap();
            let subscriber = tracing_subscriber::registry()
                .with(CountLayer(Arc::clone(&count)).with_filter(filter));
            tracing::subscriber::with_default(subscriber, || {
                tracing::debug!(target: "yb_av_sync", "debug");
                tracing::info!(target: "yb_av_sync", "info");
                tracing::warn!(target: "yb_av_sync", "warn");
                tracing::error!(target: "yb_av_sync", "error");
            });
            assert_eq!(
                count.load(Ordering::Relaxed),
                3,
                "yb_av_sync は既定ログフィルタで info 以上が出力されること"
            );
        }
        assert_eq!(
            count_av_log_events_for_filter(
                "warn,ytb_player::ffmpeg=info,ytb_player::ffmpeg::av_log=debug"
            ),
            4
        );
        assert_eq!(
            count_av_log_events_for_filter(
                "warn,ytb_player::ffmpeg=info,ytb_player::ffmpeg::av_log=info"
            ),
            3
        );
        assert_eq!(
            count_av_log_events_for_filter(
                "warn,ytb_player::ffmpeg=info,ytb_player::ffmpeg::av_log=error"
            ),
            1
        );
        assert_eq!(
            count_av_log_events_for_filter(
                "warn,ytb_player::ffmpeg=info,ytb_player::ffmpeg::av_log=off"
            ),
            0
        );
    }
}
