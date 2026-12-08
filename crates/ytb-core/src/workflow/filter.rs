//! NG フィルタ・チャンネルブロックの共通ワークフロー（FR-5・FR-9・FR-69）。

use std::sync::Arc;

use crate::db::Db;
use crate::filter::NgMatcher;
use crate::model::{BlockedChannel, Filter, FILTER_KINDS, FILTER_TARGETS};

use super::{run_db, WorkflowError};

/// `filter_add` のパターン最大バイト長。
const MAX_FILTER_PATTERN_LEN: usize = 512;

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

/// `filter_add`（FR-9・FR-69）。target / kind / pattern を検証して登録し、
/// 稼働中の NG 評価器を作り直す。
pub async fn filter_add(
    target: &str,
    kind: &str,
    pattern: &str,
    db: &Db,
    ng: &Arc<NgMatcher>,
) -> Result<Filter, WorkflowError> {
    let target = target.trim().to_string();
    let kind = kind.trim().to_string();
    let pattern = pattern.trim().to_string();
    if !FILTER_TARGETS.contains(&target.as_str()) {
        return Err(WorkflowError::invalid_input(format!(
            "target が不正です: {target}"
        )));
    }
    if !FILTER_KINDS.contains(&kind.as_str()) {
        return Err(WorkflowError::invalid_input(
            "kind は literal / regex / highlight です",
        ));
    }
    if pattern.is_empty() {
        return Err(WorkflowError::invalid_input("pattern が空です"));
    }
    if pattern.len() > MAX_FILTER_PATTERN_LEN {
        return Err(WorkflowError::invalid_input(
            "pattern が長すぎます（512 文字上限）",
        ));
    }
    if kind == "regex" {
        regex::Regex::new(&pattern)
            .map_err(|e| WorkflowError::invalid_input(format!("正規表現が不正です: {e}")))?;
    }
    let db = db.clone();
    let ng = Arc::clone(ng);
    // フィルタ登録と Aho-Corasick / RegexSet の再構築（ng.refresh()）をブロッキング側へ逃がす
    tokio::task::spawn_blocking(move || -> Result<Filter, WorkflowError> {
        let f = db.filter_add(&target, &kind, &pattern)?;
        ng.refresh()?;
        Ok(f)
    })
    .await
    .map_err(|e| WorkflowError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// `filter_remove`。削除して NG 評価器を作り直す。
pub async fn filter_remove(id: i64, db: &Db, ng: &Arc<NgMatcher>) -> Result<(), WorkflowError> {
    let db = db.clone();
    let ng = Arc::clone(ng);
    tokio::task::spawn_blocking(move || -> Result<(), WorkflowError> {
        db.filter_remove(id)?;
        ng.refresh()?;
        Ok(())
    })
    .await
    .map_err(|e| WorkflowError::internal(format!("ワーカーが中断しました: {e}")))?
}

/// `filter_list`。登録済み NG フィルタ一覧を取得する。
pub async fn filter_list(db: &Db) -> Result<Vec<Filter>, WorkflowError> {
    run_db(db, |db| Ok(db.filter_list()?)).await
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

    /// FLT-01: `filter_add`・`filter_list`・`filter_remove` がトリム付きで永続化し `NgMatcher` を即時再構築する。
    #[tokio::test]
    async fn flt_01_add_list_remove_refreshes_ng_matcher() {
        let db = Db::connect_in_memory().unwrap();
        let sink = Arc::new(crate::ports::NoopEventSink);
        let ng = Arc::new(NgMatcher::new(db.clone(), sink));

        let added = filter_add(" chat_text ", " literal ", " スパム語 ", &db, &ng)
            .await
            .expect("filter_add");
        assert_eq!(added.target, "chat_text");
        assert_eq!(added.kind, "literal");
        assert_eq!(added.pattern, "スパム語");
        assert!(ng.get().is_blocked("chat_text", "これはスパム語です"));

        let list = filter_list(&db).await.expect("filter_list");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, added.id);

        filter_remove(added.id, &db, &ng)
            .await
            .expect("filter_remove");
        assert!(filter_list(&db).await.unwrap().is_empty());
        assert!(!ng.get().is_blocked("chat_text", "これはスパム語です"));
    }

    /// FLT-02: 不正な target / kind / 空パターン / 512 バイト超過 / 不正正規表現は `InvalidInput` で拒否する。
    #[tokio::test]
    async fn flt_02_filter_add_validation_errors() {
        let db = Db::connect_in_memory().unwrap();
        let sink = Arc::new(crate::ports::NoopEventSink);
        let ng = Arc::new(NgMatcher::new(db.clone(), sink));

        assert!(matches!(
            filter_add("unknown_target", "literal", "abc", &db, &ng).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            filter_add("chat_text", "glob", "abc", &db, &ng).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            filter_add("chat_text", "literal", "   ", &db, &ng).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        let too_long = "a".repeat(MAX_FILTER_PATTERN_LEN + 1);
        assert!(matches!(
            filter_add("chat_text", "literal", &too_long, &db, &ng).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(matches!(
            filter_add("chat_text", "regex", "[unclosed", &db, &ng).await,
            Err(WorkflowError::InvalidInput(_))
        ));
        assert!(filter_list(&db).await.unwrap().is_empty());
    }

    /// FLT-03: `regex` および `highlight` 種別が登録でき、`NgMatcher` に反映される。
    #[tokio::test]
    async fn flt_03_filter_add_regex_and_highlight() {
        let db = Db::connect_in_memory().unwrap();
        let sink = Arc::new(crate::ports::NoopEventSink);
        let ng = Arc::new(NgMatcher::new(db.clone(), sink));

        let rx = filter_add("chat_author", "regex", "^bot_[0-9]+$", &db, &ng)
            .await
            .expect("regex add");
        assert_eq!(rx.kind, "regex");
        assert!(ng.get().is_blocked("chat_author", "bot_42"));
        assert!(!ng.get().is_blocked("chat_author", "alice"));

        let hl = filter_add("chat_text", "highlight", "重要", &db, &ng)
            .await
            .expect("highlight add");
        assert_eq!(hl.kind, "highlight");
        assert!(ng.get().is_highlighted("chat_text", "重要なお知らせ"));
        assert!(!ng.get().is_blocked("chat_text", "重要なお知らせ"));
    }
}
