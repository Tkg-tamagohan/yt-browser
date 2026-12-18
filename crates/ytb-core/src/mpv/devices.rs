//! mpv のオーディオ出力デバイス列挙（FR-32、仕様決定 BA）。
//! `mpv --audio-device=help` の出力行を `{name, description}` へパースする。

use super::{
    resolve_worker_program, socket_timeout_error_for, spawn_error_for, MpvError, PlayerBackend,
};
use crate::model::AudioDevice;
use std::path::Path;
use std::time::Duration;

const AUDIO_DEVICE_TIMEOUT: Duration = Duration::from_secs(5);

/// `mpv --audio-device=help` の出力を `{name, description}` 列へパースする。
/// 形式は ``  'name' (description)  `` の行のみを拾う（バナー行や空行は無視）。
/// description は行末の `(...)` 全体を取る（desc 自身が括弧を含みうるため
/// 最初の `(` でなく最後の対を剥がす）。`'auto'` のような説明なし行も
/// デバイスとして受理する。先頭空白付き以外の行は拾わない。
pub(crate) fn parse_audio_device_list(output: &str) -> Vec<AudioDevice> {
    let mut out = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        // 'name' のペアで始まる行だけがデバイス行
        let Some(rest) = line.strip_prefix('\'') else {
            continue;
        };
        let Some(end) = rest.find('\'') else {
            continue;
        };
        let name = &rest[..end];
        if name.is_empty() {
            continue;
        }
        let desc = rest[end + 1..].trim();
        // description は `(...)` の形のときだけ取る（`(` 始まり `)` 終わり）。
        // desc 内の括弧に対応するため、末尾が ')' の行では最初の '(' から
        // 末尾までをまるごと説明として扱う
        let description = if desc.starts_with('(') && desc.ends_with(')') && desc.len() >= 2 {
            desc[1..desc.len() - 1].to_string()
        } else {
            String::new()
        };
        out.push(AudioDevice {
            name: name.to_string(),
            description,
        });
    }
    out
}

/// `mpv --audio-device=help` を実行してデバイス列を返す。
/// mpv が見つからない場合は MpvError::Spawn、非零終了や出力が空なら空列。
async fn collect_command_stdout(
    mut cmd: tokio::process::Command,
    limit: Duration,
    backend: PlayerBackend,
) -> Result<Option<Vec<u8>>, MpvError> {
    cmd.kill_on_drop(true);
    match tokio::time::timeout(limit, crate::util::job_object::output_in_job(&mut cmd)).await {
        Ok(res) => {
            let output = res.map_err(|e| spawn_error_for(backend, e))?;
            if !output.status.success() {
                return Ok(None);
            }
            Ok(Some(output.stdout))
        }
        Err(_) => {
            tracing::warn!(%backend, "オーディオデバイス列挙がタイムアウト");
            Err(socket_timeout_error_for(backend))
        }
    }
}

pub async fn list_audio_devices() -> Result<Vec<AudioDevice>, MpvError> {
    list_audio_devices_for(PlayerBackend::Mpv).await
}

/// 指定バックエンドの `--audio-device=help` を実行して出力デバイス列を返す。
/// `YtbPlayer` 未検出・起動失敗・タイムアウト時は `mpv` へフォールバックしない。
pub async fn list_audio_devices_for(backend: PlayerBackend) -> Result<Vec<AudioDevice>, MpvError> {
    let program = resolve_worker_program(backend)?;
    list_audio_devices_with_program(&program, backend).await
}

pub(crate) async fn list_audio_devices_with_program(
    program: &Path,
    backend: PlayerBackend,
) -> Result<Vec<AudioDevice>, MpvError> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.arg("--audio-device=help");
    #[cfg(windows)]
    cmd.creation_flags(crate::util::CREATE_NO_WINDOW);
    let Some(stdout) = collect_command_stdout(cmd, AUDIO_DEVICE_TIMEOUT, backend).await? else {
        return Ok(Vec::new());
    };
    // ワーカーは UTF-8 で出力する。壊れたバイト列は lossy で読み、
    // パースできない行は parse 側が捨てる
    Ok(parse_audio_device_list(&String::from_utf8_lossy(&stdout)))
}

#[cfg(test)]
mod tests {
    use super::parse_audio_device_list;

    /// `mpv --audio-device=help` の実出力形（mpv 0.41、Windows/WASAPI）。
    /// `'name' (desc)` 形式で、desc 自身が括弧を含みうる。
    #[test]
    fn audio_device_list_parses_real_output() {
        let out = "mpv v0.41.0-244-gaf9c81fa1 Copyright\n\
                   === audio-device=help ===\n\
                   List of detected audio devices:\n\
                     'auto' (Autoselect device)\n\
                     'wasapi/{518d0545-7f74-4937-8b72-f451bd455d1a}' (MOTIV Mix Virtual Input (Shure Virtual Audio))\n\
                     'wasapi/{5d72021e-7c8c-4fd1-8574-f7c09ba4b4ce}' (ヘッドホン (2- Shure MV7+))\n\
                     'openal' (Default (openal))\n";
        let devs = parse_audio_device_list(out);
        assert_eq!(devs.len(), 4);
        assert_eq!(devs[0].name, "auto");
        assert_eq!(devs[0].description, "Autoselect device");
        assert_eq!(
            devs[1].name,
            "wasapi/{518d0545-7f74-4937-8b72-f451bd455d1a}"
        );
        assert_eq!(
            devs[1].description,
            "MOTIV Mix Virtual Input (Shure Virtual Audio)"
        );
        assert_eq!(devs[2].description, "ヘッドホン (2- Shure MV7+)");
        assert_eq!(devs[3].name, "openal");
    }

    /// 説明なし・壊れた行の取りこぼし（パース不能行は拾わない）。
    #[test]
    fn audio_device_list_skips_malformed() {
        let out = "noise line\n\
                     'bare'\n\
                     'x' (desc\n\
                     '' (empty name)\n\
                     'dev' trailing\n";
        let devs = parse_audio_device_list(out);
        assert_eq!(devs.len(), 3);
        assert_eq!(devs[0].name, "bare");
        assert_eq!(devs[0].description, "");
        // `(desc` は閉じ括弧が無いため description なし（name 自体は拾う）
        assert_eq!(devs[1].name, "x");
        assert_eq!(devs[1].description, "");
        // `trailing` は `(...)` 形でないため description なし
        assert_eq!(devs[2].name, "dev");
        assert_eq!(devs[2].description, "");
    }

    #[tokio::test]
    async fn slow_command_times_out_with_socket_timeout() {
        #[cfg(windows)]
        let cmd = {
            let mut c = tokio::process::Command::new("cmd");
            c.args(["/C", "ping -n 6 127.0.0.1 >NUL"]);
            c.creation_flags(crate::util::CREATE_NO_WINDOW);
            c
        };
        #[cfg(not(windows))]
        let cmd = {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", "sleep 5"]);
            c
        };

        let start = std::time::Instant::now();
        let err = super::collect_command_stdout(
            cmd,
            super::Duration::from_millis(80),
            super::PlayerBackend::Mpv,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, super::MpvError::SocketTimeout));
        assert!(start.elapsed() < super::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn ytb_player_missing_program_returns_backend_spawn() {
        let missing = std::path::Path::new("ytb-player-definitely-missing-binary-for-test");
        let err = super::list_audio_devices_with_program(missing, super::PlayerBackend::YtbPlayer)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            super::MpvError::BackendSpawn {
                backend: super::PlayerBackend::YtbPlayer,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn ytb_player_stub_lists_audio_devices() {
        let dir = tempfile::tempdir().unwrap();
        let data_path = dir.path().join("devices.txt");
        std::fs::write(
            &data_path,
            "List of detected audio devices:\n  'auto' (Autoselect device)\n  'wasapi/{1}' (Headphones (USB))\n",
        )
        .unwrap();

        #[cfg(windows)]
        let stub_path = {
            let p = dir.path().join("ytb-player-stub.cmd");
            std::fs::write(
                &p,
                format!("@echo off\r\ntype \"{}\"\r\n", data_path.display()),
            )
            .unwrap();
            p
        };
        #[cfg(not(windows))]
        let stub_path = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.path().join("ytb-player-stub.sh");
            std::fs::write(&p, format!("#!/bin/sh\ncat \"{}\"\n", data_path.display())).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };

        let devs =
            super::list_audio_devices_with_program(&stub_path, super::PlayerBackend::YtbPlayer)
                .await
                .unwrap();
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].name, "auto");
        assert_eq!(devs[0].description, "Autoselect device");
        assert_eq!(devs[1].name, "wasapi/{1}");
        assert_eq!(devs[1].description, "Headphones (USB)");
    }
}
