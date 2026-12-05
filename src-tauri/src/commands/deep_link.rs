//! deep link 系の Tauri コマンド（FR-17、仕様決定 AC）。
//! 受信と保留の実体は `ytb_core::deep_link` にある。

use std::sync::Arc;

use tauri::State;

use crate::error::UiError;
use ytb_core::deep_link::{OpenUrlItem, PendingOpenUrls};

/// 保留中の open URL を取り出して空にする。フロントの初期化時に 1 回呼ぶ。
/// 呼び出しで `ready` が立ち、以後の URL はバッファへ積まず emit だけで届ける。
/// フロントは listen 完了後に呼ぶこと（先に ready が立つと、リスナー不在の
/// 間に届いた URL がイベントだけでは届かず失われる）。
#[tauri::command]
pub fn take_open_urls(
    pending: State<'_, Arc<PendingOpenUrls>>,
) -> Result<Vec<OpenUrlItem>, UiError> {
    Ok(pending.drain())
}
