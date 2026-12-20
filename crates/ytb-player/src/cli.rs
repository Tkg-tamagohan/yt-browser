use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::hdr::ToneMapping;
use crate::model::HwDecodeMode;
use crate::session::SidSelection;
use crate::window::parse_geometry;
use crate::ytdl::YtdlOptions;

/// CLI の実行モード。
#[derive(Debug)]
pub enum CliMode {
    Version,
    RenderFrame { input: PathBuf, output: PathBuf },
    AudioDeviceHelp,
    Player(Box<PlayerOptions>),
}

/// プレイヤー起動オプション。
#[derive(Debug)]
pub struct PlayerOptions {
    pub ipc_server: PathBuf,
    pub keep_open: bool,
    pub volume: f64,
    pub speed: f64,
    pub audio_device: String,
    pub force_window: bool,
    pub title: String,
    pub screen_index: Option<usize>,
    pub ontop: bool,
    pub border: bool,
    pub geometry: Option<String>,
    pub tone_mapping: ToneMapping,
    pub hdr_compute_peak: bool,
    pub hwdec: HwDecodeMode,
    pub demuxer_max_bytes: Option<u64>,
    pub demuxer_max_back_bytes: Option<u64>,
    pub wheel_volume_delta: f64,
    pub sid: SidSelection,
    pub smtc: bool,
    pub log_file: Option<PathBuf>,
    pub ytdl_options: YtdlOptions,
}

/// mpv 互換プレイヤー起動オプションの別名。
pub type CliOptions = PlayerOptions;

/// mpv 互換起動引数のうち現行実装が使う範囲を解釈する。
/// 未知引数は警告して無視する。
pub fn parse_args(args: &[String]) -> Result<CliMode, String> {
    if args.len() == 1
        || args
            .iter()
            .skip(1)
            .any(|arg| matches!(arg.as_str(), "--version" | "-V" | "-v"))
    {
        return Ok(CliMode::Version);
    }
    if args.len() == 4 && args[1] == "--render-frame" {
        return Ok(CliMode::RenderFrame {
            input: PathBuf::from(&args[2]),
            output: PathBuf::from(&args[3]),
        });
    }
    if args.iter().skip(1).any(|arg| arg == "--audio-device=help") {
        return Ok(CliMode::AudioDeviceHelp);
    }

    let mut ipc_server = None;
    let mut keep_open = false;
    let mut volume = 100.0;
    let mut speed = 1.0;
    let mut audio_device = "auto".to_string();
    let mut force_window = false;
    let mut title = "ytb-player".to_string();
    let mut screen_index = None;
    let mut ontop = true;
    let mut border = false;
    let mut geometry = None;
    let mut tone_mapping = ToneMapping::Clip;
    let mut hdr_compute_peak = false;
    let mut hwdec = HwDecodeMode::No;
    let mut demuxer_max_bytes = None;
    let mut demuxer_max_back_bytes = None;
    let mut wheel_volume_delta = 5.0;
    let mut sid = SidSelection::No;
    let mut smtc = true;
    let mut log_file = None;
    let mut ytdl_enabled = false;
    let mut ytdl_format = String::new();
    let mut ytdl_path = "yt-dlp".to_string();
    let mut ytdl_raw_options = Vec::new();
    let mut lavf_options = BTreeMap::new();
    for arg in args.iter().skip(1) {
        if let Some(value) = arg.strip_prefix("--input-ipc-server=") {
            ipc_server = Some(PathBuf::from(value));
        } else if let Some(value) = arg.strip_prefix("--keep-open=") {
            keep_open = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--volume=") {
            volume = parse_finite(value, "--volume")?.clamp(0.0, crate::model::MAX_VOLUME_PERCENT);
        } else if let Some(value) = arg.strip_prefix("--speed=") {
            speed = parse_finite(value, "--speed")?;
        } else if let Some(value) = arg.strip_prefix("--audio-device=") {
            audio_device = value.to_string();
        } else if let Some(value) = arg.strip_prefix("--force-window=") {
            force_window = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--title=") {
            title = value.to_string();
        } else if let Some(value) = arg.strip_prefix("--screen=") {
            screen_index = value.parse::<usize>().ok();
        } else if let Some(value) = arg.strip_prefix("--ontop=") {
            ontop = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--border=") {
            border = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--geometry=") {
            if parse_geometry(value).is_err() {
                return Err(format!("invalid --geometry value: {value}"));
            }
            geometry = (!value.is_empty()).then(|| value.to_string());
        } else if let Some(value) = arg.strip_prefix("--ytdl=") {
            ytdl_enabled = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--ytdl-format=") {
            ytdl_format = value.to_string();
        } else if let Some(value) = arg.strip_prefix("--script-opts=") {
            // `split_script_opts` が引用符を除去済みのエントリを返すため二重剥離しない
            for entry in split_script_opts(value) {
                if let Some(path) = entry.strip_prefix("ytdl_hook-ytdl_path=") {
                    if !path.is_empty() {
                        ytdl_path = path.to_string();
                    }
                } else if let Some(delta) = entry.strip_prefix("wheel-volume_delta=") {
                    if let Ok(delta) = delta.parse::<f64>() {
                        if delta.is_finite() {
                            wheel_volume_delta = delta.clamp(1.0, 20.0);
                        }
                    }
                }
            }
        } else if let Some(value) = arg.strip_prefix("--demuxer-max-bytes=") {
            demuxer_max_bytes = Some(parse_size_bytes(value, "--demuxer-max-bytes")?);
        } else if let Some(value) = arg.strip_prefix("--demuxer-max-back-bytes=") {
            demuxer_max_back_bytes = Some(parse_size_bytes(value, "--demuxer-max-back-bytes")?);
        } else if let Some(value) = arg.strip_prefix("--log-file=") {
            if value.is_empty() {
                return Err("--log-file must not be empty".to_string());
            }
            log_file = Some(PathBuf::from(value));
        } else if let Some(value) = arg.strip_prefix("--ytdl-raw-options=") {
            ytdl_raw_options.push(value.to_string());
        } else if let Some(value) = arg.strip_prefix("--tone-mapping=") {
            let Some(parsed) = ToneMapping::parse(value) else {
                return Err(format!("invalid --tone-mapping value: {value}"));
            };
            tone_mapping = parsed;
        } else if let Some(value) = arg.strip_prefix("--hdr-compute-peak=") {
            hdr_compute_peak = parse_yes(value);
        } else if let Some(value) = arg.strip_prefix("--hwdec=") {
            let Some(parsed) = HwDecodeMode::parse(value) else {
                return Err(format!("invalid --hwdec value: {value}"));
            };
            hwdec = parsed;
        } else if let Some(value) = arg.strip_prefix("--sid=") {
            let Some(parsed) = SidSelection::parse(value) else {
                return Err(format!("invalid --sid value: {value}"));
            };
            sid = parsed;
        } else if let Some(value) = arg.strip_prefix("--smtc=") {
            smtc = match value {
                "yes" => true,
                "no" => false,
                _ => return Err(format!("invalid --smtc value: {value}")),
            };
        } else if let Some(value) = arg.strip_prefix("--stream-lavf-o-append=") {
            for entry in split_mpv_csv(value) {
                if let Some((name, option_value)) = entry.split_once('=') {
                    if !name.is_empty() {
                        lavf_options.insert(name.to_string(), option_value.to_string());
                    }
                }
            }
        } else if is_known_compat_argument(arg) {
            // 個別に解釈しない既知の互換引数は警告せず無視する。
        } else {
            eprintln!(
                "warning: unknown mpv-compatible argument ignored: {}",
                redact_cli_argument_value(arg)
            );
        }
    }
    let Some(ipc_server) = ipc_server else {
        return Err("missing --input-ipc-server=<path>".to_string());
    };
    Ok(CliMode::Player(Box::new(PlayerOptions {
        ipc_server,
        keep_open,
        volume,
        speed,
        audio_device,
        force_window,
        title,
        screen_index,
        ontop,
        border,
        geometry,
        tone_mapping,
        hdr_compute_peak,
        hwdec,
        demuxer_max_bytes,
        demuxer_max_back_bytes,
        wheel_volume_delta,
        sid,
        smtc,
        log_file,
        ytdl_options: YtdlOptions {
            enabled: ytdl_enabled,
            executable: ytdl_path,
            format_expression: ytdl_format,
            raw_options: ytdl_raw_options,
            lavf_options,
        },
    })))
}

/// `--script-opts=` の値をカンマ区切りエントリ列へ分割する。
/// 引用開始はエントリ先頭または未引用の最初の `=` 直後の `"`/`'` のみとし、
/// 未引用値途中の `'` はリテラル保持する。引用符外の `\,` / `\\` は
/// `split_mpv_list` と同様にエスケープ文字としてリテラル採用し、その他の `\` はそのまま保持する。
fn split_script_opts(input: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut seen_eq = false;
    let mut after_first_eq = false;
    let mut characters = input.chars().peekable();
    while let Some(ch) = characters.next() {
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        let can_open_quote = current.is_empty() || after_first_eq;
        after_first_eq = false;
        if (ch == '"' || ch == '\'') && can_open_quote {
            quote = Some(ch);
            continue;
        }
        if ch == '\\' {
            if let Some(escaped) = characters.next_if(|c| matches!(c, ',' | '\\')) {
                current.push(escaped);
            } else {
                current.push(ch);
            }
        } else if ch == ',' {
            items.push(std::mem::take(&mut current));
            seen_eq = false;
        } else {
            if ch == '=' && !seen_eq {
                seen_eq = true;
                after_first_eq = true;
            }
            current.push(ch);
        }
    }
    items.push(current);
    items
}

fn split_mpv_csv(value: &str) -> Vec<String> {
    let mut output = Vec::new();
    let mut current = String::new();
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\' {
            if let Some(escaped) = characters.next_if(|c| matches!(c, ',' | '\\')) {
                current.push(escaped);
            } else {
                current.push(character);
            }
        } else if character == ',' {
            output.push(std::mem::take(&mut current));
        } else {
            current.push(character);
        }
    }
    output.push(current);
    output
}

fn parse_size_bytes(value: &str, name: &str) -> Result<u64, String> {
    let invalid = || format!("{name} must be a byte size: {value}");
    let split_at = value
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(value.len());
    if split_at == 0 {
        return Err(invalid());
    }
    let number = value[..split_at].parse::<u64>().map_err(|_| invalid())?;
    let multiplier = match &value[split_at..] {
        "" | "B" => 1_u64,
        "K" | "KiB" => 1024,
        "M" | "MiB" => 1024_u64.pow(2),
        "G" | "GiB" => 1024_u64.pow(3),
        _ => return Err(invalid()),
    };
    number.checked_mul(multiplier).ok_or_else(invalid)
}

fn redact_cli_argument_value(arg: &str) -> String {
    match arg.split_once('=') {
        Some((key, _)) => format!("{key}=<redacted>"),
        None => arg.to_string(),
    }
}

fn parse_finite(value: &str, name: &str) -> Result<f64, String> {
    let parsed = value
        .parse::<f64>()
        .map_err(|_| format!("{name} must be a finite number"))?;
    if parsed.is_finite() {
        Ok(parsed)
    } else {
        Err(format!("{name} must be a finite number"))
    }
}

fn parse_yes(value: &str) -> bool {
    matches!(value, "yes" | "true" | "1")
}

fn is_known_compat_argument(arg: &str) -> bool {
    arg == "--idle=yes"
        || arg == "--ytdl=yes"
        || arg.starts_with("--ytdl-format=")
        || arg == "--hr-seek=yes"
        || arg == "--cache=yes"
        || arg.starts_with("--hwdec=")
        || arg == "--auto-window-resize=no"
        || arg == "--force-window=yes"
        || arg.starts_with("--title=")
        || arg.starts_with("--stream-lavf-o-append=")
        || arg.starts_with("--log-file=")
        || arg.starts_with("--demuxer-max-bytes=")
        || arg.starts_with("--demuxer-max-back-bytes=")
        || arg == "--load-stats-overlay"
        || arg.starts_with("--load-stats-overlay=")
        || arg.starts_with("--script-opts=")
        || arg.starts_with("--ytdl-raw-options=")
        || arg.starts_with("--script=")
        || arg.starts_with("--screen=")
        || arg.starts_with("--ontop=")
        || arg.starts_with("--border=")
        || arg.starts_with("--geometry=")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_device_help_takes_priority() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--audio-device=help".to_string(),
            "--input-ipc-server=x".to_string(),
        ])
        .unwrap();
        assert!(matches!(mode, CliMode::AudioDeviceHelp));
    }

    #[test]
    fn player_requires_ipc_server() {
        let err = parse_args(&["ytb-player".to_string(), "--idle=yes".to_string()]).unwrap_err();
        assert!(err.contains("--input-ipc-server"));
    }

    #[test]
    fn p8_hw_000_startup_hwdec_arg_is_parsed() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=pipe".to_string(),
            "--hwdec=auto-copy".to_string(),
        ])
        .unwrap();
        let CliMode::Player(options) = mode else {
            panic!("player mode");
        };
        assert_eq!(options.hwdec, crate::model::HwDecodeMode::AutoCopy);
    }

    #[test]
    fn d3d12va_02_startup_hwdec_args_are_parsed() {
        for (arg, expected) in [
            ("--hwdec=d3d12va", HwDecodeMode::D3d12va),
            ("--hwdec=d3d12va-copy", HwDecodeMode::D3d12vaCopy),
        ] {
            let mode = parse_args(&[
                "ytb-player".to_string(),
                "--input-ipc-server=pipe".to_string(),
                arg.to_string(),
            ])
            .unwrap();
            let CliMode::Player(options) = mode else {
                panic!("player mode");
            };
            assert_eq!(options.hwdec, expected);
        }
    }

    #[test]
    fn p7_hdr_001_startup_hdr_args_are_parsed() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--tone-mapping=hable".to_string(),
            "--hdr-compute-peak=yes".to_string(),
        ])
        .unwrap();
        let CliMode::Player(options) = mode else {
            panic!("player mode になること");
        };
        assert_eq!(options.tone_mapping, ToneMapping::Hable);
        assert!(options.hdr_compute_peak);
    }

    #[test]
    fn p9c_hdr_000_all_tone_mapping_cli_values_are_parsed() {
        for tone_mapping in ToneMapping::ALL {
            let mode = parse_args(&[
                "ytb-player".to_string(),
                "--input-ipc-server=x".to_string(),
                format!("--tone-mapping={}", tone_mapping.as_mpv_name()),
            ])
            .unwrap();
            let CliMode::Player(options) = mode else {
                panic!("player mode になること");
            };
            assert_eq!(options.tone_mapping, tone_mapping);
        }
    }

    #[test]
    fn p6_geo_002_startup_window_args_are_parsed() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--screen=1".to_string(),
            "--ontop=yes".to_string(),
            "--border=no".to_string(),
            "--geometry=480x270-40-40".to_string(),
        ])
        .unwrap();
        let CliMode::Player(options) = mode else {
            panic!("player mode になること");
        };
        assert_eq!(options.screen_index, Some(1));
        assert!(options.ontop);
        assert!(!options.border);
        assert_eq!(options.geometry.as_deref(), Some("480x270-40-40"));
    }

    #[test]
    fn p3_ytdl_003_yt_browser_arguments_are_forwarded_to_resolver_state() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--ytdl=yes".to_string(),
            "--ytdl-format=bestvideo[height<=720]+bestaudio/best".to_string(),
            "--script-opts=ytdl_hook-ytdl_path=C:\\tools\\yt-dlp.exe".to_string(),
            "--ytdl-raw-options=extractor-args=youtube:po_token=TOKEN_VALUE".to_string(),
            "--stream-lavf-o-append=timeout=5000000".to_string(),
        ])
        .unwrap();
        let CliMode::Player(options) = mode else {
            panic!("player mode になること");
        };
        assert!(options.ytdl_options.enabled);
        assert_eq!(options.ytdl_options.executable, "C:\\tools\\yt-dlp.exe");
        assert_eq!(
            options.ytdl_options.format_expression,
            "bestvideo[height<=720]+bestaudio/best"
        );
        assert_eq!(
            options.ytdl_options.raw_options,
            vec!["extractor-args=youtube:po_token=TOKEN_VALUE".to_string()]
        );
        assert_eq!(
            options.ytdl_options.lavf_options.get("timeout"),
            Some(&"5000000".to_string())
        );
    }

    #[test]
    fn p9_cli_001_version_flag_wins_at_any_position() {
        for flag in ["--version", "-V", "-v"] {
            let mode = parse_args(&[
                "ytb-player".to_string(),
                "--input-ipc-server=x".to_string(),
                flag.to_string(),
                "--hwdec=invalid".to_string(),
            ])
            .unwrap();
            assert!(matches!(mode, CliMode::Version));
        }
    }

    #[test]
    fn p9_cli_002_yt_browser_startup_options_are_parsed() {
        let mode = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--hwdec=auto-safe".to_string(),
            "--demuxer-max-bytes=48MiB".to_string(),
            "--demuxer-max-back-bytes=16MiB".to_string(),
            "--load-stats-overlay=no".to_string(),
            "--script-opts=ytdl_hook-ytdl_path=yt-dlp,wheel-volume_delta=25".to_string(),
            "--log-file=C:\\logs\\ytb-player.log".to_string(),
        ])
        .unwrap();
        let CliMode::Player(options) = mode else {
            panic!("player mode になること");
        };
        assert_eq!(options.hwdec, HwDecodeMode::AutoSafe);
        assert_eq!(options.demuxer_max_bytes, Some(48 * 1024 * 1024));
        assert_eq!(options.demuxer_max_back_bytes, Some(16 * 1024 * 1024));
        assert_eq!(options.wheel_volume_delta, 20.0);
        assert_eq!(
            options.log_file,
            Some(PathBuf::from("C:\\logs\\ytb-player.log"))
        );
    }

    #[test]
    fn p9_cli_003_size_suffixes_and_invalid_values() {
        assert_eq!(parse_size_bytes("123", "x"), Ok(123));
        assert_eq!(parse_size_bytes("2B", "x"), Ok(2));
        assert_eq!(parse_size_bytes("2K", "x"), Ok(2048));
        assert_eq!(parse_size_bytes("2KiB", "x"), Ok(2048));
        assert_eq!(parse_size_bytes("3M", "x"), Ok(3 * 1024 * 1024));
        assert_eq!(parse_size_bytes("3MiB", "x"), Ok(3 * 1024 * 1024));
        assert_eq!(parse_size_bytes("2G", "x"), Ok(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_size_bytes("2GiB", "x"), Ok(2 * 1024 * 1024 * 1024));
        assert!(parse_size_bytes("1KB", "x").is_err());
        assert!(parse_size_bytes("abc", "x").is_err());
    }

    #[test]
    fn p9_sec_cli_001_unknown_argument_value_is_redacted() {
        assert_eq!(
            redact_cli_argument_value("--proxy-auth=user:password"),
            "--proxy-auth=<redacted>"
        );
        assert_eq!(redact_cli_argument_value("--idle=yes"), "--idle=<redacted>");
        assert_eq!(redact_cli_argument_value("--idle"), "--idle");
    }

    #[test]
    fn cli_sid_defaults_to_no_and_parses_supported_values() {
        let CliMode::Player(default_opts) =
            parse_args(&["ytb-player".to_string(), "--input-ipc-server=x".to_string()]).unwrap()
        else {
            panic!("player mode になること");
        };
        assert_eq!(default_opts.sid, SidSelection::No);

        for (arg, expected) in [
            ("--sid=no", SidSelection::No),
            ("--sid=auto", SidSelection::Auto),
            ("--sid=2", SidSelection::Track(2)),
        ] {
            let CliMode::Player(opts) = parse_args(&[
                "ytb-player".to_string(),
                "--input-ipc-server=x".to_string(),
                arg.to_string(),
            ])
            .unwrap() else {
                panic!("player mode になること");
            };
            assert_eq!(opts.sid, expected);
        }

        // 複数指定時は後勝ち上書きされること
        let CliMode::Player(overridden) = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--sid=no".to_string(),
            "--sid=auto".to_string(),
        ])
        .unwrap() else {
            panic!("player mode になること");
        };
        assert_eq!(overridden.sid, SidSelection::Auto);

        for invalid in ["--sid=0", "--sid=invalid", "--sid="] {
            assert!(
                parse_args(&[
                    "ytb-player".to_string(),
                    "--input-ipc-server=x".to_string(),
                    invalid.to_string(),
                ])
                .is_err(),
                "{invalid} はエラーになること"
            );
        }
    }

    #[test]
    fn cli_smtc_defaults_to_yes_and_parses_yes_no_or_rejects_invalid() {
        let CliMode::Player(default_opts) =
            parse_args(&["ytb-player".to_string(), "--input-ipc-server=x".to_string()]).unwrap()
        else {
            panic!("player mode になること");
        };
        assert!(default_opts.smtc);

        for (arg, expected) in [("--smtc=yes", true), ("--smtc=no", false)] {
            let CliMode::Player(opts) = parse_args(&[
                "ytb-player".to_string(),
                "--input-ipc-server=x".to_string(),
                arg.to_string(),
            ])
            .unwrap() else {
                panic!("player mode になること");
            };
            assert_eq!(opts.smtc, expected);
        }

        // 複数指定時は後勝ち上書きされること。
        let CliMode::Player(overridden) = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--smtc=no".to_string(),
            "--smtc=yes".to_string(),
        ])
        .unwrap() else {
            panic!("player mode になること");
        };
        assert!(overridden.smtc);

        for invalid in [
            "--smtc=true",
            "--smtc=false",
            "--smtc=1",
            "--smtc=invalid",
            "--smtc=",
        ] {
            assert!(
                parse_args(&[
                    "ytb-player".to_string(),
                    "--input-ipc-server=x".to_string(),
                    invalid.to_string(),
                ])
                .is_err(),
                "{invalid} はエラーになること"
            );
        }
    }

    #[test]
    fn pr10_cli_volume_clamps_to_max_volume_percent_and_rejects_non_finite() {
        let CliMode::Player(high) = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--volume=250".to_string(),
        ])
        .expect("high volume should clamp") else {
            panic!("player mode になること");
        };
        assert_eq!(high.volume, crate::model::MAX_VOLUME_PERCENT);

        let CliMode::Player(low) = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            "--volume=-20".to_string(),
        ])
        .expect("negative volume should clamp") else {
            panic!("player mode になること");
        };
        assert_eq!(low.volume, 0.0);

        for invalid in ["--volume=NaN", "--volume=inf", "--volume=-inf"] {
            assert!(
                parse_args(&[
                    "ytb-player".to_string(),
                    "--input-ipc-server=x".to_string(),
                    invalid.to_string(),
                ])
                .is_err(),
                "{invalid} は拒否されること"
            );
        }
    }

    /// CR-05: 引用符付きカンマ・UNC・単一引用符・末尾バックスラッシュを含む
    /// `ytdl_hook-ytdl_path` が後続エントリと干渉せず往復復元され、二重剥離しないことを検証する。
    #[test]
    fn cr05_script_opts_roundtrips_quoted_comma_and_unc_ytdl_path() {
        for (raw, expected_path, expected_delta) in [
            (
                r#"--script-opts=ytdl_hook-ytdl_path="C:\a,b\yt-dlp.exe",wheel-volume_delta=12"#,
                r"C:\a,b\yt-dlp.exe",
                12.0,
            ),
            (
                r#"--script-opts=ytdl_hook-ytdl_path="\\server\share\yt-dlp.exe",wheel-volume_delta=7"#,
                r"\\server\share\yt-dlp.exe",
                7.0,
            ),
            (
                r#"--script-opts=ytdl_hook-ytdl_path="C:\O'Brien\yt-dlp.exe",wheel-volume_delta=5"#,
                r"C:\O'Brien\yt-dlp.exe",
                5.0,
            ),
            (
                r#"--script-opts=ytdl_hook-ytdl_path="C:\tools\",wheel-volume_delta=6"#,
                r"C:\tools\",
                6.0,
            ),
            (
                r#"--script-opts=ytdl_hook-ytdl_path="'quoted'",wheel-volume_delta=8"#,
                "'quoted'",
                8.0,
            ),
            (
                r#"--script-opts=ytdl_hook-ytdl_path=C:\O'Brien\yt-dlp.exe,wheel-volume_delta=9"#,
                r"C:\O'Brien\yt-dlp.exe",
                9.0,
            ),
            (
                r#"--script-opts=ytdl_hook-ytdl_path="C:\a,b\O'Brien\yt-dlp.exe",wheel-volume_delta=12"#,
                r"C:\a,b\O'Brien\yt-dlp.exe",
                12.0,
            ),
            (
                r#"--script-opts=ytdl_hook-ytdl_path=C:\tools\a\,b\yt-dlp.exe,wheel-volume_delta=13"#,
                r"C:\tools\a,b\yt-dlp.exe",
                13.0,
            ),
            (
                r#"--script-opts=ytdl_hook-ytdl_path=C:\tools\a='b',wheel-volume_delta=11"#,
                r"C:\tools\a='b'",
                11.0,
            ),
        ] {
            let CliMode::Player(options) = parse_args(&[
                "ytb-player".to_string(),
                "--input-ipc-server=x".to_string(),
                raw.to_string(),
            ])
            .unwrap() else {
                panic!("player mode になること");
            };
            assert_eq!(options.ytdl_options.executable, expected_path, "{raw}");
            assert_eq!(options.wheel_volume_delta, expected_delta, "{raw}");
        }

        // 標準 `--script-opts` の後に追加引数として渡された未引用アポストロフィ入りパスで上書きできること
        let CliMode::Player(overridden) = parse_args(&[
            "ytb-player".to_string(),
            "--input-ipc-server=x".to_string(),
            r#"--script-opts=ytdl_hook-ytdl_path="C:\standard\yt-dlp.exe",wheel-volume_delta=10"#
                .to_string(),
            r#"--script-opts=ytdl_hook-ytdl_path=C:\O'Brien\yt-dlp.exe"#.to_string(),
        ])
        .unwrap() else {
            panic!("player mode になること");
        };
        assert_eq!(overridden.ytdl_options.executable, r"C:\O'Brien\yt-dlp.exe");
        assert_eq!(overridden.wheel_volume_delta, 10.0);
    }
}
