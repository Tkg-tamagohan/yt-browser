//! 検索画面 `/search` のページング・バッファ・ブロック除外の純粋ロジック（`src/lib/search-page-logic.ts` 準拠）。

use std::collections::HashSet;

use ytb_core::model::{SearchPage, SearchResult};

/// 検索の 1 ページあたり表示件数（`src/lib/search-page-logic.ts` と同一）。
pub const SEARCH_PAGE: usize = 20;
/// バックエンド `search` の累積件数上限（`SEARCH_COUNT_MAX` に合わせる）。
pub const SEARCH_MAX: usize = 500;

/// `/search` 画面の表示中結果・未表示バッファ・継続判定状態。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchPaginationState {
    pub results: Vec<SearchResult>,
    pub pending: Vec<SearchResult>,
    pub shown_limit: usize,
    pub backend_has_more: bool,
    pub has_more: bool,
}

/// 空の検索ページング状態を返す。
pub fn empty_search_pagination() -> SearchPaginationState {
    SearchPaginationState::default()
}

/// 現在の表示件数・`pending`・`shown_limit`・`backend_has_more` から「さらに読み込む」表示可否を算出する。
pub fn compute_search_has_more(
    results_len: usize,
    pending_len: usize,
    shown_limit: usize,
    backend_has_more: bool,
    max: usize,
) -> bool {
    results_len < max && (pending_len > 0 || (backend_has_more && shown_limit < max))
}

fn dedupe_search_items(items: Vec<SearchResult>) -> Vec<SearchResult> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.video_id.clone()) {
            out.push(item);
        }
    }
    out
}

/// 初回検索応答を適用する（既定 `SEARCH_PAGE` / `SEARCH_MAX` 使用）。
pub fn apply_initial_search(page: SearchPage) -> SearchPaginationState {
    apply_initial_search_with(page, SEARCH_PAGE, SEARCH_MAX)
}

/// ページサイズ・上限を指定して初回検索応答を適用する。
pub fn apply_initial_search_with(
    page: SearchPage,
    page_size: usize,
    max: usize,
) -> SearchPaginationState {
    let mut unique = dedupe_search_items(page.items);
    let cap = page_size.min(max);
    let pending = if unique.len() > cap {
        unique.split_off(cap)
    } else {
        Vec::new()
    };
    let results = unique;
    let shown_limit = page_size.min(max);
    let has_more = compute_search_has_more(
        results.len(),
        pending.len(),
        shown_limit,
        page.has_more,
        max,
    );
    SearchPaginationState {
        results,
        pending,
        shown_limit,
        backend_has_more: page.has_more,
        has_more,
    }
}

/// 「さらに読み込む」時にバックエンド再取得が必要かを判定する（既定 `SEARCH_PAGE` / `SEARCH_MAX` 使用）。
pub fn should_fetch_more_from_backend(state: &SearchPaginationState) -> bool {
    should_fetch_more_from_backend_with(state, SEARCH_PAGE, SEARCH_MAX)
}

/// ページサイズ・上限を指定してバックエンド再取得要否を判定する。
pub fn should_fetch_more_from_backend_with(
    state: &SearchPaginationState,
    page_size: usize,
    max: usize,
) -> bool {
    if state.results.len() >= max {
        return false;
    }
    if state.pending.len() >= page_size {
        return false;
    }
    state.backend_has_more && state.shown_limit < max
}

/// 次回バックエンド要求時に渡す累積 `count` を算出する（既定 `SEARCH_PAGE` / `SEARCH_MAX` 使用）。
pub fn next_search_count(state: &SearchPaginationState) -> usize {
    next_search_count_with(state, SEARCH_PAGE, SEARCH_MAX)
}

/// ページサイズ・上限を指定して次回累積 `count` を算出する。
pub fn next_search_count_with(
    state: &SearchPaginationState,
    page_size: usize,
    max: usize,
) -> usize {
    state.shown_limit.saturating_add(page_size).min(max)
}

/// バックエンド通信を行わずに `pending` バッファのみから次ページ分を追記する（既定 `SEARCH_PAGE` / `SEARCH_MAX` 使用）。
pub fn consume_pending_only(state: &SearchPaginationState) -> SearchPaginationState {
    consume_pending_only_with(state, SEARCH_PAGE, SEARCH_MAX)
}

/// ページサイズ・上限を指定して `pending` バッファのみから次ページ分を追記する。
pub fn consume_pending_only_with(
    state: &SearchPaginationState,
    page_size: usize,
    max: usize,
) -> SearchPaginationState {
    let remaining_cap = max.saturating_sub(state.results.len());
    let take = page_size.min(remaining_cap).min(state.pending.len());
    let mut results = Vec::with_capacity(state.results.len() + take);
    results.extend(state.results.iter().cloned());
    results.extend(state.pending[..take].iter().cloned());
    let pending = state.pending[take..].to_vec();
    let has_more = compute_search_has_more(
        results.len(),
        pending.len(),
        state.shown_limit,
        state.backend_has_more,
        max,
    );
    SearchPaginationState {
        results,
        pending,
        shown_limit: state.shown_limit,
        backend_has_more: state.backend_has_more,
        has_more,
    }
}

/// バックエンド再取得の結果を既存結果・`pending` と重複排除して追記する（既定 `SEARCH_PAGE` / `SEARCH_MAX` 使用）。
pub fn apply_load_more_search(
    state: &SearchPaginationState,
    page: SearchPage,
    requested_count: usize,
) -> SearchPaginationState {
    apply_load_more_search_with(state, page, requested_count, SEARCH_PAGE, SEARCH_MAX)
}

/// ページサイズ・上限を指定してバックエンド再取得の結果を追記する。
pub fn apply_load_more_search_with(
    state: &SearchPaginationState,
    page: SearchPage,
    requested_count: usize,
    page_size: usize,
    max: usize,
) -> SearchPaginationState {
    let mut seen =
        HashSet::with_capacity(state.results.len() + state.pending.len() + page.items.len());
    for r in &state.results {
        seen.insert(r.video_id.clone());
    }
    for p in &state.pending {
        seen.insert(p.video_id.clone());
    }

    let mut combined = Vec::with_capacity(state.pending.len() + page.items.len());
    combined.extend(state.pending.iter().cloned());
    for item in page.items {
        if seen.insert(item.video_id.clone()) {
            combined.push(item);
        }
    }

    let remaining_cap = max.saturating_sub(state.results.len());
    let take = page_size.min(remaining_cap).min(combined.len());
    let mut results = Vec::with_capacity(state.results.len() + take);
    results.extend(state.results.iter().cloned());
    let pending = combined.split_off(take);
    results.extend(combined);
    let shown_limit = requested_count.min(max);
    let has_more = compute_search_has_more(
        results.len(),
        pending.len(),
        shown_limit,
        page.has_more,
        max,
    );

    SearchPaginationState {
        results,
        pending,
        shown_limit,
        backend_has_more: page.has_more,
        has_more,
    }
}

/// チャンネルブロック時に表示済み一覧と `pending` バッファの双方から該当チャンネルを除外する。
pub fn remove_blocked_channel_from_search(
    state: &SearchPaginationState,
    channel_id: &str,
) -> SearchPaginationState {
    remove_blocked_channel_from_search_with(state, channel_id, SEARCH_MAX)
}

/// 上限を指定して表示済み一覧と `pending` バッファの双方からブロック対象チャンネルを除外する。
pub fn remove_blocked_channel_from_search_with(
    state: &SearchPaginationState,
    channel_id: &str,
    max: usize,
) -> SearchPaginationState {
    let results: Vec<SearchResult> = state
        .results
        .iter()
        .filter(|x| x.channel_id.as_deref() != Some(channel_id))
        .cloned()
        .collect();
    let pending: Vec<SearchResult> = state
        .pending
        .iter()
        .filter(|x| x.channel_id.as_deref() != Some(channel_id))
        .cloned()
        .collect();
    let has_more = compute_search_has_more(
        results.len(),
        pending.len(),
        state.shown_limit,
        state.backend_has_more,
        max,
    );
    SearchPaginationState {
        results,
        pending,
        shown_limit: state.shown_limit,
        backend_has_more: state.backend_has_more,
        has_more,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, channel_id: &str) -> SearchResult {
        SearchResult {
            video_id: id.to_string(),
            title: format!("Title {id}"),
            channel_id: Some(channel_id.to_string()),
            uploader_id: None,
            channel_title: Some("Channel".to_string()),
            duration_sec: Some(60),
            view_count: Some(100),
            thumbnail_url: None,
        }
    }

    /// SR-01: 要求数 20 件未満の応答でも `backend_has_more=true` なら `has_more` を維持し、終端応答で閉じる。
    #[test]
    fn sr_01_apply_initial_search_and_has_more_continuation() {
        let s1 = apply_initial_search(SearchPage {
            items: vec![
                item("v1", "UC0000000000000000000001"),
                item("v2", "UC0000000000000000000001"),
            ],
            has_more: true,
        });
        let ids1: Vec<&str> = s1.results.iter().map(|r| r.video_id.as_str()).collect();
        assert_eq!(ids1, vec!["v1", "v2"]);
        assert!(s1.has_more);
        assert!(should_fetch_more_from_backend(&s1));
        assert_eq!(next_search_count(&s1), 40);

        let s2 = apply_load_more_search(
            &s1,
            SearchPage {
                items: vec![
                    item("v1", "UC0000000000000000000001"),
                    item("v2", "UC0000000000000000000001"),
                    item("v3", "UC0000000000000000000001"),
                ],
                has_more: false,
            },
            40,
        );
        let ids2: Vec<&str> = s2.results.iter().map(|r| r.video_id.as_str()).collect();
        assert_eq!(ids2, vec!["v1", "v2", "v3"]);
        assert!(s2.pending.is_empty());
        assert!(!s2.has_more);
        assert!(!should_fetch_more_from_backend(&s2));
    }

    /// SR-02: 公式 API から `yt-dlp` へ切り替わり重複が部分的でも 1 回の追記は 20 件、総計は `SEARCH_MAX` で打ち切る。
    #[test]
    fn sr_02_backend_switch_partial_overlap_and_search_max_bound() {
        let api40: Vec<SearchResult> = (0..40)
            .map(|i| item(&format!("api_{i}"), "UC0000000000000000000001"))
            .collect();
        let initial = apply_initial_search(SearchPage {
            items: api40[..SEARCH_PAGE].to_vec(),
            has_more: true,
        });
        let after40 = apply_load_more_search(
            &initial,
            SearchPage {
                items: api40.clone(),
                has_more: true,
            },
            40,
        );
        assert_eq!(after40.results.len(), 40);

        // yt-dlp が 60 件を返し、先頭 25 件のみ重複し 35 件が新規候補になるケース
        let mut yt60 = api40[..25].to_vec();
        yt60.extend((0..35).map(|i| item(&format!("yt_{i}"), "UC0000000000000000000001")));
        let req60 = next_search_count(&after40);
        assert_eq!(req60, 60);
        let after60 = apply_load_more_search(
            &after40,
            SearchPage {
                items: yt60,
                has_more: true,
            },
            req60,
        );
        assert_eq!(after60.results.len(), 60);
        assert_eq!(after60.pending.len(), 15);
        assert!(after60.has_more);

        // 残り枠が 10 件（490 件表示済み）の状態で 25 件新規候補が来ても 500 件で打ち切る
        let base490: Vec<SearchResult> = (0..490)
            .map(|i| item(&format!("b_{i}"), "UC0000000000000000000001"))
            .collect();
        let state490 = SearchPaginationState {
            results: base490.clone(),
            pending: Vec::new(),
            shown_limit: 480,
            backend_has_more: true,
            has_more: true,
        };
        let mut mixed = base490[..475].to_vec();
        mixed.extend((0..25).map(|i| item(&format!("extra_{i}"), "UC0000000000000000000001")));
        let next500 = apply_load_more_search(
            &state490,
            SearchPage {
                items: mixed,
                has_more: true,
            },
            SEARCH_MAX,
        );
        assert_eq!(next500.results.len(), SEARCH_MAX);
        assert!(!next500.has_more);
        assert!(!should_fetch_more_from_backend(&next500));
    }

    /// SR-03: `pending` が 20 件以上あるときは通信せず 20 件ずつ消費し、枯渇後に終了する。
    #[test]
    fn sr_03_pending_buffer_consumption_without_backend() {
        let state = SearchPaginationState {
            results: (0..20)
                .map(|i| item(&format!("r_{i}"), "UC0000000000000000000001"))
                .collect(),
            pending: (0..25)
                .map(|i| item(&format!("p_{i}"), "UC0000000000000000000001"))
                .collect(),
            shown_limit: 40,
            backend_has_more: false,
            has_more: true,
        };
        assert!(!should_fetch_more_from_backend(&state));

        let step1 = consume_pending_only(&state);
        assert_eq!(step1.results.len(), 40);
        assert_eq!(step1.pending.len(), 5);
        assert!(step1.has_more);
        assert!(!should_fetch_more_from_backend(&step1));

        let step2 = consume_pending_only(&step1);
        assert_eq!(step2.results.len(), 45);
        assert!(step2.pending.is_empty());
        assert!(!step2.has_more);
    }

    /// SR-04: チャンネルブロック時は表示済み結果と `pending` バッファ双方から除外し、`backend_has_more` 継続を保つ。
    #[test]
    fn sr_04_remove_blocked_channel_from_results_and_pending() {
        let state = SearchPaginationState {
            results: vec![item("r1", "UCbad"), item("r2", "UCgood")],
            pending: vec![item("p1", "UCbad")],
            shown_limit: 20,
            backend_has_more: false,
            has_more: true,
        };
        let updated = remove_blocked_channel_from_search(&state, "UCbad");
        let ids: Vec<&str> = updated
            .results
            .iter()
            .map(|r| r.video_id.as_str())
            .collect();
        assert_eq!(ids, vec!["r2"]);
        assert!(updated.pending.is_empty());
        assert!(!updated.has_more);

        // 全表示行がブロックで 0 件になっても backend_has_more=true かつ shown_limit < SEARCH_MAX なら継続可能
        let all_blocked = SearchPaginationState {
            results: vec![item("r1", "UCbad")],
            pending: Vec::new(),
            shown_limit: 20,
            backend_has_more: true,
            has_more: true,
        };
        let after_all_blocked = remove_blocked_channel_from_search(&all_blocked, "UCbad");
        assert!(after_all_blocked.results.is_empty());
        assert!(after_all_blocked.has_more);
        assert!(should_fetch_more_from_backend(&after_all_blocked));
    }
}
