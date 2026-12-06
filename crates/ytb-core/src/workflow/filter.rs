//! チャンネルブロックの共通ワークフロー（FR-5）。

use crate::db::Db;
use crate::model::BlockedChannel;

use super::{run_db, WorkflowError};

/// `block_channel`（FR-5）。検索・関連・フィードの全一覧から除外される。
pub async fn block_channel(channel_id: &str, title: &str, db: &Db) -> Result<(), WorkflowError> {
    let channel_id = channel_id.trim().to_string();
    if channel_id.is_empty() {
        return Err(WorkflowError::invalid_input("channel_id が空です"));
    }
    let title = title.trim().to_string();
    run_db(db, move |db| {
        db.blocked_add(&channel_id, &title)?;
        Ok(())
    })
    .await
}

/// `unblock_channel`（FR-5）。ブロック一覧から解除する。
pub async fn unblock_channel(channel_id: &str, db: &Db) -> Result<(), WorkflowError> {
    let channel_id = channel_id.trim().to_string();
    run_db(db, move |db| {
        db.blocked_remove(&channel_id)?;
        Ok(())
    })
    .await
}

/// ブロック中チャンネル一覧を取得する。
pub async fn blocked_channels(db: &Db) -> Result<Vec<BlockedChannel>, WorkflowError> {
    run_db(db, |db| Ok(db.blocked_list()?)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WFF-01: チャンネルブロックの登録・一覧・解除（前後空白トリムと解除冪等性）。
    #[tokio::test]
    async fn wff_01_block_list_and_unblock_channel() {
        let db = Db::connect_in_memory().unwrap();

        block_channel(" UC123456 ", "  ノイズch  ", &db)
            .await
            .unwrap();
        let list = blocked_channels(&db).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].channel_id, "UC123456");
        assert_eq!(list[0].title, "ノイズch");

        unblock_channel(" UC123456 ", &db).await.unwrap();
        unblock_channel("UC123456", &db).await.unwrap();
        assert!(blocked_channels(&db).await.unwrap().is_empty());
    }

    /// WFF-02: 空または空白のみの `channel_id` は入力エラーとする。
    #[tokio::test]
    async fn wff_02_block_channel_rejects_empty_channel_id() {
        let db = Db::connect_in_memory().unwrap();
        for bad in ["", "   ", "\t\n"] {
            assert!(
                matches!(
                    block_channel(bad, "title", &db).await,
                    Err(WorkflowError::InvalidInput(_))
                ),
                "expected invalid input for {bad:?}"
            );
        }
    }
}
