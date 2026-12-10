//! プレイヤー起動・動画切替・スクリーンショット保存の共通ワークフロー。

use std::path::{Path, PathBuf};

use crate::db::Db;
use crate::model::{parse_start_seconds, QueueArmItem};
use crate::mpv::{pip_default_enabled, PlayerManager, SETTING_PIP_DEFAULT};
use crate::yt;

use super::{parse_video_id, run_db, WorkflowError};

fn validate_explicit_start(start_sec: Option<f64>) -> Result<Option<f64>, WorkflowError> {
    match start_sec {
        Some(sec) if !sec.is_finite() => Err(WorkflowError::invalid_input(
            "開始位置が有限の数値ではありません",
        )),
        Some(sec) => Ok(Some(sec.max(0.0))),
        None => Ok(None),
    }
}

/// `play_video` の共通ワークフロー。
/// 開始位置の解決順: 明示 `start_sec` > URL の `t=`/`start=` > `resume` 履歴位置 > 0。
/// `pip` 省略時は設定 `pip.default`（未設定は PiP 既定）で解決する。
/// 画質式の解決順: インスタンス別指定 > PiP なら `pip.quality.format` > `quality.format`。
pub async fn play_video(
    video_id: &str,
    resume: bool,
    pip: Option<bool>,
    format: Option<&str>,
    start_sec: Option<f64>,
    players: &PlayerManager,
    db: &Db,
) -> Result<u32, WorkflowError> {
    let id = parse_video_id(video_id)?;
    let explicit_start =
        validate_explicit_start(start_sec)?.or_else(|| parse_start_seconds(video_id));
    let id_db = id.clone();
    let (resolved_start, resolved_pip, global_format, pip_format) = run_db(db, move |db| {
        let start_sec = match explicit_start {
            Some(sec) => sec,
            None if resume => db
                .history_get(&id_db)?
                .filter(|h| !h.completed)
                .map(|h| h.position_sec as f64)
                .unwrap_or(0.0),
            None => 0.0,
        };
        let pip = match pip {
            Some(v) => v,
            None => pip_default_enabled(db.setting_get(SETTING_PIP_DEFAULT)?),
        };
        let global = db.setting_get(yt::SETTING_QUALITY_FORMAT)?;
        let pip_format = if pip {
            db.setting_get(yt::SETTING_PIP_QUALITY_FORMAT)?
        } else {
            None
        };
        Ok((start_sec, pip, global, pip_format))
    })
    .await?;
    let ytdl_format = yt::resolve_launch_format(format, resolved_pip, pip_format, global_format);
    Ok(players
        .play(&id, resolved_start, ytdl_format, resolved_pip)
        .await?)
}

/// `player_switch` の共通ワークフロー。
/// 開始位置の解決順は `play_video` と同じ。
pub async fn player_switch(
    instance_id: u32,
    video_id: &str,
    resume: bool,
    start_sec: Option<f64>,
    players: &PlayerManager,
    db: &Db,
) -> Result<(), WorkflowError> {
    let id = parse_video_id(video_id)?;
    let resolved_start = if let Some(sec) = validate_explicit_start(start_sec)? {
        sec
    } else if let Some(sec) = parse_start_seconds(video_id) {
        sec
    } else if resume {
        let id_db = id.clone();
        run_db(db, move |db| {
            Ok(db
                .history_get(&id_db)?
                .filter(|h| !h.completed)
                .map(|h| h.position_sec as f64)
                .unwrap_or(0.0))
        })
        .await?
    } else {
        0.0
    };
    Ok(players.switch(instance_id, &id, resolved_start).await?)
}

/// `player_screenshot` の共通ワークフロー。
pub async fn player_screenshot(
    instance_id: u32,
    screenshots_dir: &Path,
    players: &PlayerManager,
    db: &Db,
) -> Result<PathBuf, WorkflowError> {
    std::fs::create_dir_all(screenshots_dir).map_err(|e| {
        WorkflowError::internal(format!("スクリーンショット保存先を作成できません: {e}"))
    })?;
    let timestamp = run_db(db, |db| Ok(db.local_timestamp()?)).await?;
    Ok(players
        .screenshot(instance_id, screenshots_dir, &timestamp)
        .await?)
}

/// `player_set_queue` の共通ワークフロー。
/// `items` の `video_id` を正規化してから `PlayerManager::set_queue` へ渡す。
pub async fn player_set_queue(
    instance_id: u32,
    items: Vec<QueueArmItem>,
    loop_all: bool,
    base_seq: Option<u64>,
    players: &PlayerManager,
) -> Result<bool, WorkflowError> {
    let items = items
        .into_iter()
        .map(|i| {
            parse_video_id(&i.video_id).map(|video_id| QueueArmItem {
                uid: i.uid,
                video_id,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(players
        .set_queue(instance_id, items, loop_all, base_seq)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn test_player_manager(db: &Db) -> PlayerManager {
        let http = crate::util::http::HttpClients::new()
            .expect("http clients")
            .standard;
        PlayerManager::new(
            Arc::new(crate::ports::NoopEventSink),
            Arc::new(crate::ports::NoopMonitorProvider),
            db.clone(),
            PathBuf::from("."),
            crate::yt::YtDlpResolver::new(None),
            None,
            None,
            http,
            Arc::new(|_, _, _, _| {}),
            Arc::new(|_| {}),
        )
    }

    /// A-6: `play_video` / `player_switch` が `NaN` / `INFINITY` の `start_sec` を拒否する。
    #[tokio::test]
    async fn reject_non_finite_start_sec() {
        let db = Db::connect_in_memory().unwrap();
        let players = test_player_manager(&db);

        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                play_video("dQw4w9WgXcQ", false, None, None, Some(bad), &players, &db).await,
                Err(WorkflowError::InvalidInput(_))
            ));
            assert!(matches!(
                player_switch(1, "dQw4w9WgXcQ", false, Some(bad), &players, &db).await,
                Err(WorkflowError::InvalidInput(_))
            ));
        }
    }

    #[tokio::test]
    async fn play_video_ytb_player_missing_fails_closed_without_mpv_fallback() {
        let db = Db::connect_in_memory().unwrap();
        db.setting_set(crate::mpv::SETTING_PLAYER_BACKEND, "ytb-player")
            .unwrap();
        let players = test_player_manager(&db).with_worker_resolver(|backend| {
            assert_eq!(backend, crate::mpv::PlayerBackend::YtbPlayer);
            Err(crate::mpv::MpvError::BackendNotFound {
                backend,
                detail: "stub missing".to_string(),
            })
        });

        let err = play_video("dQw4w9WgXcQ", false, None, None, None, &players, &db)
            .await
            .unwrap_err();
        match err {
            WorkflowError::Mpv(ref mpv_err) => {
                assert!(matches!(
                    mpv_err,
                    crate::mpv::MpvError::BackendNotFound {
                        backend: crate::mpv::PlayerBackend::YtbPlayer,
                        ..
                    }
                ));
                assert!(mpv_err.is_backend_startup_error());
            }
            other => panic!("BackendNotFound を期待したが {other:?} を受け取った"),
        }
        assert!(players.list().is_empty());
    }
}
