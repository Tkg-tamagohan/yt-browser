//! プレイヤー起動・動画切替・スクリーンショット保存の共通ワークフロー。

use std::path::{Path, PathBuf};

use crate::db::Db;
use crate::model::{parse_start_seconds, QueueArmItem};
use crate::mpv::PlayerManager;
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

/// `play_video` / `player_switch` の共通開始位置解決。
/// 優先順: 明示 `start_sec` > URL の `t=`/`start=` > `resume` 履歴位置 > 0.0。
pub fn resolve_playback_start_sec(
    video_id: &str,
    resume: bool,
    start_sec: Option<f64>,
    db: &Db,
) -> Result<f64, WorkflowError> {
    let id = parse_video_id(video_id)?;
    let explicit_start =
        validate_explicit_start(start_sec)?.or_else(|| parse_start_seconds(video_id));
    match explicit_start {
        Some(sec) => Ok(sec),
        None if crate::model::MediaId::parse(&id).is_some_and(|m| m.is_live_id()) => Ok(0.0),
        None if resume => Ok(db
            .history_get(&id)?
            .filter(|h| !h.completed)
            .map(|h| h.position_sec as f64)
            .unwrap_or(0.0)),
        None => Ok(0.0),
    }
}

/// `play_video` の共通ワークフロー。
/// 開始位置の解決順: 明示 `start_sec` > URL の `t=`/`start=` > `resume` 履歴位置 > 0。
/// 画質式の解決順: インスタンス別指定 > `quality.format`。
pub async fn play_video(
    video_id: &str,
    resume: bool,
    format: Option<&str>,
    start_sec: Option<f64>,
    players: &PlayerManager,
    db: &Db,
) -> Result<u32, WorkflowError> {
    let id = parse_video_id(video_id)?;
    let video_input = video_id.to_string();
    let (resolved_start, global_format) = run_db(db, move |db| {
        let start_sec = resolve_playback_start_sec(&video_input, resume, start_sec, db)?;
        let global = db.setting_get(yt::SETTING_QUALITY_FORMAT)?;
        Ok((start_sec, global))
    })
    .await?;
    let ytdl_format = yt::resolve_launch_format(format, global_format);
    Ok(players.play(&id, resolved_start, ytdl_format).await?)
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
    let video_input = video_id.to_string();
    let resolved_start = run_db(db, move |db| {
        resolve_playback_start_sec(&video_input, resume, start_sec, db)
    })
    .await?;
    Ok(players.switch(instance_id, &id, resolved_start).await?)
}

/// `player_screenshot` の共通ワークフロー。
pub async fn player_screenshot(
    instance_id: u32,
    screenshots_dir: &Path,
    players: &PlayerManager,
    db: &Db,
) -> Result<PathBuf, WorkflowError> {
    tokio::fs::create_dir_all(screenshots_dir)
        .await
        .map_err(|e| {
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
                play_video("dQw4w9WgXcQ", false, None, Some(bad), &players, &db).await,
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

        let err = play_video("dQw4w9WgXcQ", false, None, None, &players, &db)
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

    #[test]
    fn resolve_playback_start_sec_never_resumes_twitch_live_row() {
        let db = Db::connect_in_memory().unwrap();
        db.history_upsert("tw:live:shroud").unwrap();
        db.with_exclusive_conn(|conn| {
            conn.execute(
                "UPDATE watch_history SET position_sec = 420, completed = 0 WHERE video_id = 'tw:live:shroud'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            resolve_playback_start_sec("tw:live:shroud", true, None, &db).unwrap(),
            0.0
        );
        assert_eq!(
            resolve_playback_start_sec(
                "https://www.twitch.tv/videos/123456789?t=1h2m3s",
                true,
                None,
                &db
            )
            .unwrap(),
            3723.0
        );
    }
}
