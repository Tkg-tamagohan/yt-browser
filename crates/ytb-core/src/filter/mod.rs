//! NG フィルタの評価エンジン（設計書 §7、§8 の `filters` テーブル）。
//! 対象（target）ごとに literal は Aho-Corasick の一括マッチ、
//! regex は RegexSet に束ねて評価する。フィルタ変更のたびに `rebuild` で
//! 全件作り直す（件数は少数前提。増分更新はしない）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use aho_corasick::AhoCorasick;
use regex::RegexSet;

use crate::db::{Db, DbError};
use crate::model::{ChatStatus, Filter};
use crate::ports::{emit_event, EventSink};
use crate::util::lock;

/// コンパイル済み正規表現群。通常は `RegexSet` へ束ねるが、合算サイズ上限等で
/// `RegexSet::new` が失敗した場合も個別 `Regex` 評価へフォールバックして無警告無効化を防ぐ。
#[derive(Debug)]
enum CompiledRegex {
    Set(RegexSet),
    Individual(Vec<regex::Regex>),
}

impl CompiledRegex {
    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Set(set) => set.is_match(text),
            Self::Individual(regexes) => regexes.iter().any(|re| re.is_match(text)),
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            Self::Set(set) => set.is_empty(),
            Self::Individual(regexes) => regexes.is_empty(),
        }
    }
}

fn compile_regex_target(
    target: &str,
    pats: &[&str],
    set_size_limit: Option<usize>,
    invalid: &mut Vec<String>,
) -> Option<CompiledRegex> {
    let build_set = |patterns: &[&str]| -> Result<RegexSet, regex::Error> {
        match set_size_limit {
            Some(limit) => regex::RegexSetBuilder::new(patterns)
                .size_limit(limit)
                .build(),
            None => RegexSet::new(patterns),
        }
    };
    if let Ok(set) = build_set(pats) {
        return (!set.is_empty()).then_some(CompiledRegex::Set(set));
    }
    let mut good_pats: Vec<&str> = Vec::with_capacity(pats.len());
    let mut good_regexes: Vec<regex::Regex> = Vec::with_capacity(pats.len());
    for &p in pats {
        match regex::Regex::new(p) {
            Ok(re) => {
                good_pats.push(p);
                good_regexes.push(re);
            }
            Err(_) => invalid.push(p.to_string()),
        }
    }
    if good_regexes.is_empty() {
        return None;
    }
    match build_set(&good_pats) {
        Ok(set) if !set.is_empty() => Some(CompiledRegex::Set(set)),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(
                target,
                error = %e,
                count = good_regexes.len(),
                "RegexSet 構築に失敗したため個別正規表現評価へフォールバックします"
            );
            Some(CompiledRegex::Individual(good_regexes))
        }
    }
}

/// フィルタ対象の固定 6 ターゲット索引（CORE-OPT-13）。
/// 文字列ハッシュ検索（`HashMap<String, ...>`）を廃し、固定長配列の直接索引で評価する。
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetIdx {
    VideoTitle = 0,
    VideoDesc = 1,
    ChannelTitle = 2,
    ChannelId = 3,
    ChatText = 4,
    ChatAuthor = 5,
}

impl TargetIdx {
    const COUNT: usize = 6;
    const ALL: [Self; Self::COUNT] = [
        Self::VideoTitle,
        Self::VideoDesc,
        Self::ChannelTitle,
        Self::ChannelId,
        Self::ChatText,
        Self::ChatAuthor,
    ];

    #[inline]
    fn from_str(target: &str) -> Option<Self> {
        match target {
            "video_title" => Some(Self::VideoTitle),
            "video_desc" => Some(Self::VideoDesc),
            "channel_title" => Some(Self::ChannelTitle),
            "channel_id" => Some(Self::ChannelId),
            "chat_text" => Some(Self::ChatText),
            "chat_author" => Some(Self::ChatAuthor),
            _ => None,
        }
    }

    #[inline]
    fn as_str(self) -> &'static str {
        match self {
            Self::VideoTitle => "video_title",
            Self::VideoDesc => "video_desc",
            Self::ChannelTitle => "channel_title",
            Self::ChannelId => "channel_id",
            Self::ChatText => "chat_text",
            Self::ChatAuthor => "chat_author",
        }
    }
}

/// target 単位の NG 判定器。`NgMatcher` が Arc で共有し、
/// フィルタ登録・削除のたびに丸ごと差し替える。
#[derive(Debug)]
pub struct Matcher {
    /// target -> literal パターン集合（部分一致・大小文字区別あり）。
    literal: [Option<AhoCorasick>; TargetIdx::COUNT],
    /// target -> regex パターン集合。
    regex: [Option<CompiledRegex>; TargetIdx::COUNT],
    /// target -> highlight パターン集合（FR-69、仕様決定 CT）。
    /// `highlight` 種別は NG と別の目的（除去ではなく強調表示）で使うため、
    /// 専用の照合集合を持つ。照合方式は literal（部分一致）と同じ。
    highlight: [Option<AhoCorasick>; TargetIdx::COUNT],
    /// 全 6 ターゲットの literal / regex / highlight がすべて空なら `true`（O(1) 高速早期リターン用）。
    is_empty: bool,
    /// コンパイルに失敗して除外したパターン（診断用）。
    /// `filter_add` は登録時に regex を検証するため、ここに入るのは
    /// ライブラリ差異などで既存行が再コンパイルに失敗した場合のみ。
    invalid: Vec<String>,
}

impl Default for Matcher {
    fn default() -> Self {
        Self {
            literal: std::array::from_fn(|_| None),
            regex: std::array::from_fn(|_| None),
            highlight: std::array::from_fn(|_| None),
            is_empty: true,
            invalid: Vec::new(),
        }
    }
}

impl Matcher {
    pub fn empty() -> Self {
        Self::default()
    }

    /// いずれのターゲットにも有効なルールが 1 件も存在しないか。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.is_empty
    }

    /// `filters` 全行から評価器を作り直す。`enabled` の行だけが対象。
    pub fn rebuild(filters: &[Filter]) -> Self {
        let mut literal_pats: [Vec<&str>; TargetIdx::COUNT] = std::array::from_fn(|_| Vec::new());
        let mut regex_pats: [Vec<&str>; TargetIdx::COUNT] = std::array::from_fn(|_| Vec::new());
        let mut highlight_pats: [Vec<&str>; TargetIdx::COUNT] = std::array::from_fn(|_| Vec::new());
        for f in filters.iter().filter(|f| f.enabled) {
            let Some(idx) = TargetIdx::from_str(f.target.as_str()) else {
                continue;
            };
            let slot = idx as usize;
            match f.kind.as_str() {
                "literal" => literal_pats[slot].push(f.pattern.as_str()),
                "regex" => regex_pats[slot].push(f.pattern.as_str()),
                "highlight" => highlight_pats[slot].push(f.pattern.as_str()),
                _ => {}
            }
        }
        let mut invalid = Vec::new();
        // literal と highlight は同じ照合方式（Aho-Corasick の部分一致）
        // を使うため、コンパイル手順を共有する
        let build_ac = |pats: [Vec<&str>; TargetIdx::COUNT],
                        invalid: &mut Vec<String>|
         -> [Option<AhoCorasick>; TargetIdx::COUNT] {
            let mut out: [Option<AhoCorasick>; TargetIdx::COUNT] = std::array::from_fn(|_| None);
            for (slot, p) in pats.into_iter().enumerate() {
                if p.is_empty() {
                    continue;
                }
                match AhoCorasick::new(&p) {
                    Ok(ac) if ac.patterns_len() > 0 => out[slot] = Some(ac),
                    Ok(_) => {}
                    Err(_) => invalid.extend(p.into_iter().map(str::to_string)),
                }
            }
            out
        };
        let literal = build_ac(literal_pats, &mut invalid);
        let highlight = build_ac(highlight_pats, &mut invalid);
        // 通常は RegexSet::new を 1 回だけ試行して二重コンパイルを省き、
        // 失敗時のみ個別 Regex::new で不正行を切り分ける。合算 RegexSet が
        // サイズ上限等で失敗した場合も個別 Regex 評価へフォールバックする。
        let mut regex: [Option<CompiledRegex>; TargetIdx::COUNT] = std::array::from_fn(|_| None);
        for (idx, pats) in TargetIdx::ALL.into_iter().zip(regex_pats) {
            if pats.is_empty() {
                continue;
            }
            regex[idx as usize] = compile_regex_target(idx.as_str(), &pats, None, &mut invalid);
        }
        let is_empty = literal.iter().all(Option::is_none)
            && regex.iter().all(Option::is_none)
            && highlight.iter().all(Option::is_none);
        Self {
            literal,
            regex,
            highlight,
            is_empty,
            invalid,
        }
    }

    #[inline]
    fn is_blocked_idx(&self, idx: TargetIdx, text: &str) -> bool {
        if self.is_empty || text.is_empty() {
            return false;
        }
        let slot = idx as usize;
        if let Some(ac) = &self.literal[slot] {
            if ac.is_match(text) {
                return true;
            }
        }
        if let Some(set) = &self.regex[slot] {
            if set.is_match(text) {
                return true;
            }
        }
        false
    }

    /// `target` に対する `text` が NG か。空テキストと未知ターゲットは常に NG ではない。
    /// literal は部分一致、regex は `is_match`（部分一致）で判定する。
    pub fn is_blocked(&self, target: &str, text: &str) -> bool {
        if self.is_empty || text.is_empty() {
            return false;
        }
        let Some(idx) = TargetIdx::from_str(target) else {
            return false;
        };
        self.is_blocked_idx(idx, text)
    }

    /// `target` に対する `text` がハイライト対象か（FR-69、仕様決定 CT）。
    /// `is_blocked` と同じ部分一致で判定するが、結果は NG とは独立で、
    /// 同一テキストが両方にマッチし得る（表示上は NG の非表示が優先）。
    /// 空テキストと未知ターゲットは常にヒットしない。
    pub fn is_highlighted(&self, target: &str, text: &str) -> bool {
        if self.is_empty || text.is_empty() {
            return false;
        }
        let Some(idx) = TargetIdx::from_str(target) else {
            return false;
        };
        self.highlight[idx as usize]
            .as_ref()
            .is_some_and(|ac| ac.is_match(text))
    }

    /// 作り直し時にコンパイル失敗で除外したパターン一覧。
    pub fn invalid_patterns(&self) -> &[String] {
        &self.invalid
    }

    #[inline]
    fn has_target_ng_rules(&self, idx: TargetIdx) -> bool {
        if self.is_empty {
            return false;
        }
        let slot = idx as usize;
        self.literal[slot]
            .as_ref()
            .is_some_and(|ac| ac.patterns_len() > 0)
            || self.regex[slot].as_ref().is_some_and(|set| !set.is_empty())
    }

    /// `video_desc` 対象の有効な NG ルール（literal / 非空 regex）が存在するか（FR-100、仕様決定 EF）。
    /// 不正正規表現のみが除外されて空集合となった `RegexSet` と `highlight` 種別は含めない。
    pub fn has_video_desc_rules(&self) -> bool {
        self.has_target_ng_rules(TargetIdx::VideoDesc)
    }

    /// `channel_id` 対象の有効な NG ルールが存在するか。
    pub fn has_channel_id_rules(&self) -> bool {
        self.has_target_ng_rules(TargetIdx::ChannelId)
    }

    /// `channel_title` 対象の有効な NG ルールが存在するか。
    pub fn has_channel_title_rules(&self) -> bool {
        self.has_target_ng_rules(TargetIdx::ChannelTitle)
    }

    /// 動画系 target の NG 判定（FR-9・FR-85、仕様決定 DJ）。一覧の表示経路
    /// （フィード・検索・関連動画）で `is_video_ng` に渡せる値を評価する。
    /// `desc` は `videos.description` の遅延解決済み説明文（v22 以降）で、
    /// 説明文を持たない経路（検索・関連動画）と未解決の行は None を渡す。
    /// None・空文字は `video_desc` の評価対象にしない（暫定解釈:
    /// 説明文が取れていない項目を未評価で残す）。
    pub fn is_video_ng(
        &self,
        title: &str,
        channel_title: Option<&str>,
        channel_id: Option<&str>,
        desc: Option<&str>,
    ) -> bool {
        if self.is_empty {
            return false;
        }
        if self.is_blocked_idx(TargetIdx::VideoTitle, title) {
            return true;
        }
        if let Some(t) = channel_title {
            if self.is_blocked_idx(TargetIdx::ChannelTitle, t) {
                return true;
            }
        }
        if let Some(t) = channel_id {
            if self.is_blocked_idx(TargetIdx::ChannelId, t) {
                return true;
            }
        }
        if let Some(t) = desc {
            if self.is_blocked_idx(TargetIdx::VideoDesc, t) {
                return true;
            }
        }
        false
    }
}

/// 稼働中の NG 評価器の共有所有。`tauri::State` に `Arc` で載せる。
/// chat 表示だけでなくフィード・検索・関連動画の動画系 NG 判定もここを
/// 経由するため、所有者は chat モジュールではなくこのモジュールに置く
/// （chat 以外のコマンドが chat モジュールへ依存しないようにする）。
pub struct NgMatcher {
    db: Db,
    events: Arc<dyn EventSink>,
    /// 現在の NG 評価器。filter 変更のたびに丸ごと差し替える。
    current: Mutex<Arc<Matcher>>,
    /// `refresh` の直列化用。一覧取得から差し替えまでを 1 つの
    /// 排他区間にし、並行する更新で古いマッチャが後勝ちするのを防ぐ。
    refresh_lock: Mutex<()>,
    /// 初回非同期 `refresh()` 完了済みを高速判定するフラグ（Acquire/Release）。
    ready_flag: AtomicBool,
    /// 初回非同期 `refresh()` 完了まで `get()` を待機させるバリア。
    init_ready: (Mutex<bool>, Condvar),
}

/// 初回非同期 `ng.refresh()` の完了バリアを確実に解放する RAII ガード。
/// 初期化タスクがエラー・パニック・キャンセルで終了しても `get()` が永久待機しないことを保証する。
pub struct NgInitGuard {
    ng: Arc<NgMatcher>,
}

impl Drop for NgInitGuard {
    fn drop(&mut self) {
        self.ng.mark_ready();
    }
}

impl NgMatcher {
    pub fn new(db: Db, events: Arc<dyn EventSink>) -> Self {
        Self {
            db,
            events,
            current: Mutex::new(Arc::new(Matcher::empty())),
            refresh_lock: Mutex::new(()),
            ready_flag: AtomicBool::new(true),
            init_ready: (Mutex::new(true), Condvar::new()),
        }
    }

    /// 初回 `refresh()` をバックグラウンドで実行するための `NgMatcher` と RAII 完了ガードを生成する。
    /// `refresh()` 完了（またはガード解放）前に `get()` が呼ばれた場合は完了まで待機し、
    /// 起動直後の `deep_link` や `/feed` で NG ルール未適用表示が起きることを防ぐ。
    pub fn new_for_async_refresh(db: Db, events: Arc<dyn EventSink>) -> (Arc<Self>, NgInitGuard) {
        let ng = Arc::new(Self {
            db,
            events,
            current: Mutex::new(Arc::new(Matcher::empty())),
            refresh_lock: Mutex::new(()),
            ready_flag: AtomicBool::new(false),
            init_ready: (Mutex::new(false), Condvar::new()),
        });
        let guard = NgInitGuard {
            ng: Arc::clone(&ng),
        };
        (ng, guard)
    }

    fn mark_ready(&self) {
        let (ready_lock, cvar) = &self.init_ready;
        let mut ready = lock(ready_lock);
        if !*ready {
            *ready = true;
            self.ready_flag.store(true, Ordering::Release);
            cvar.notify_all();
        }
    }

    fn wait_until_ready(&self) {
        let (ready_lock, cvar) = &self.init_ready;
        let mut ready = lock(ready_lock);
        while !*ready {
            ready = match cvar.wait(ready) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }

    /// `filters` テーブルの現在値で NG 評価器を作り直す。
    /// 起動時と `filter_add` / `filter_remove` の直後に呼ぶ。
    pub fn refresh(&self) -> Result<(), DbError> {
        let _serialize = lock(&self.refresh_lock);
        let rows = self.db.filter_list()?;
        let m = Matcher::rebuild(&rows);
        if !m.invalid_patterns().is_empty() {
            // 不正パターン除外の警告は `chat://status`（video_id なしの全体通知）
            // で届ける既存の IPC 契約をそのまま維持する
            emit_event(
                self.events.as_ref(),
                "chat://status",
                &ChatStatus {
                    video_id: None,
                    level: "warn".to_string(),
                    message: format!(
                        "コンパイルに失敗したフィルタを除外しました（{} 件）",
                        m.invalid_patterns().len()
                    ),
                },
            );
        }
        *lock(&self.current) = Arc::new(m);
        self.mark_ready();
        Ok(())
    }

    /// 現在の NG 評価器を共有で取り出す。
    /// フィード・検索・関連動画の表示側フィルタ（動画系 target）と
    /// チャット表示フィルタ（chat_text / chat_author）の双方に使う。
    pub fn get(&self) -> Arc<Matcher> {
        if !self.ready_flag.load(Ordering::Acquire) {
            self.wait_until_ready();
        }
        lock(&self.current).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(target: &str, kind: &str, pattern: &str) -> Filter {
        Filter {
            id: 0,
            target: target.into(),
            kind: kind.into(),
            pattern: pattern.into(),
            enabled: true,
            created_at: String::new(),
        }
    }

    /// FT-01: literal パターンは登録 target にだけ部分一致でヒットする。
    #[test]
    fn literal_matches_only_its_target() {
        let m = Matcher::rebuild(&[f("chat_text", "literal", "売れ筋")]);
        assert!(m.is_blocked("chat_text", "この売れ筋商品が"));
        assert!(!m.is_blocked("chat_text", "普通の発言"));
        // 別 target には掛からない
        assert!(!m.is_blocked("chat_author", "売れ筋"));
    }

    /// FT-02: regex パターンは部分一致でヒットする。
    #[test]
    fn regex_matches() {
        let m = Matcher::rebuild(&[f("chat_text", "regex", r"^\d{3}-\d{4}$")]);
        assert!(m.is_blocked("chat_text", "123-4567"));
        assert!(!m.is_blocked("chat_text", "1234567"));
    }

    /// FT-03: 無効化行は評価対象から外れる。
    #[test]
    fn disabled_filter_is_ignored() {
        let mut row = f("chat_text", "literal", "NG");
        row.enabled = false;
        let m = Matcher::rebuild(&[row]);
        assert!(!m.is_blocked("chat_text", "NG ワード"));
    }

    /// FT-04: コンパイル失敗の既存行は rebuild 時に除外され、
    /// 他のパターンの評価を妨げない。
    #[test]
    fn invalid_regex_is_dropped_not_fatal() {
        let m = Matcher::rebuild(&[
            f("chat_text", "regex", "(unclosed"),
            f("chat_text", "regex", "ok[0-9]+"),
        ]);
        assert!(m.is_blocked("chat_text", "ok123"));
        assert_eq!(m.invalid_patterns(), &["(unclosed".to_string()]);
    }

    /// FT-05: 空テキスト・空パターン集合はヒットしない。
    #[test]
    fn empty_inputs_never_match() {
        let m = Matcher::rebuild(&[f("chat_text", "literal", "NG")]);
        assert!(!m.is_blocked("chat_text", ""));
        assert!(!Matcher::empty().is_blocked("chat_text", "NG"));
    }

    /// FT-06: 動画系 target は is_video_ng で評価される（FR-9）。
    /// 取れないフィールド（None）は判定対象から外れる。
    #[test]
    fn video_targets_match() {
        let m = Matcher::rebuild(&[
            f("video_title", "literal", "切り抜き"),
            f("channel_title", "regex", r"公式$"),
            f("channel_id", "literal", "UCbad"),
        ]);
        assert!(m.is_video_ng("【切り抜き】雑談", None, None, None));
        assert!(m.is_video_ng("通常タイトル", Some("公式チャンネル公式"), None, None));
        assert!(m.is_video_ng("通常タイトル", None, Some("UCbad123"), None));
        assert!(!m.is_video_ng("通常タイトル", Some("個人勢"), Some("UCgood"), None));
        assert!(!m.is_video_ng("通常タイトル", None, None, None));
    }

    /// FT-07: highlight 種別は NG とは別の照合集合で評価され、
    /// `is_highlighted` が部分一致でヒットする。NG 判定（`is_blocked`）へは
    /// 影響しない（FR-69、仕様決定 CT）。
    #[test]
    fn highlight_matches_independently_of_ng() {
        let m = Matcher::rebuild(&[
            f("chat_text", "highlight", "初見"),
            f("chat_text", "literal", "売れ筋"),
        ]);
        // highlight パターンは is_highlighted のみヒット
        assert!(m.is_highlighted("chat_text", "初見です"));
        assert!(!m.is_blocked("chat_text", "初見です"));
        // literal パターンは is_blocked のみヒット
        assert!(m.is_blocked("chat_text", "売れ筋商品"));
        assert!(!m.is_highlighted("chat_text", "売れ筋商品"));
        // どちらにもマッチしない
        assert!(!m.is_highlighted("chat_text", "普通の発言"));
        // 別 target には掛からない
        assert!(!m.is_highlighted("chat_author", "初見"));
    }

    /// FT-08: 無効化された highlight 行は評価対象から外れ、
    /// 空テキスト・空集合はヒットしない（FR-69、仕様決定 CT）。
    #[test]
    fn highlight_disabled_and_empty_never_match() {
        let mut row = f("chat_text", "highlight", "初見");
        row.enabled = false;
        let m = Matcher::rebuild(&[row]);
        assert!(!m.is_highlighted("chat_text", "初見です"));
        let m = Matcher::rebuild(&[f("chat_text", "highlight", "初見")]);
        assert!(!m.is_highlighted("chat_text", ""));
        assert!(!Matcher::empty().is_highlighted("chat_text", "初見です"));
    }

    /// FT-09: `video_desc` は渡された説明文へ literal / regex の
    /// 部分一致で評価される（FR-85、仕様決定 DJ）。説明文の無い経路
    /// （None）と空文字・未解決の行は NG にしない（暫定解釈）。
    #[test]
    fn video_desc_matches_when_present() {
        let m = Matcher::rebuild(&[
            f("video_desc", "literal", "提供"),
            f("video_desc", "regex", r"https?://example\.com"),
        ]);
        assert!(m.is_video_ng(
            "通常タイトル",
            Some("個人勢"),
            Some("UCgood"),
            Some("本編は提供込み\nhttps://example.com/x")
        ));
        // 説明文だけがマッチしても NG（他フィールドは無関係）
        assert!(m.is_video_ng("無害", None, None, Some("提供: テスト")));
        // 説明文がパターンに合わなければ NG ではない
        assert!(!m.is_video_ng("無害", None, None, Some("関係ない説明文")));
        // None（説明文を持たない経路・未解決行）と空文字は評価しない
        assert!(!m.is_video_ng("無害", None, None, None));
        assert!(!m.is_video_ng("無害", None, None, Some("")));
    }

    #[test]
    fn has_video_desc_rules_checks_literal_and_nonempty_regex_only() {
        assert!(!Matcher::empty().has_video_desc_rules());
        assert!(!Matcher::empty().has_channel_id_rules());
        assert!(!Matcher::empty().has_channel_title_rules());

        // 他 target・無効化行・highlight 行・不正 regex のみ（空 RegexSet）は false
        let mut disabled = f("video_desc", "literal", "スポンサー");
        disabled.enabled = false;
        let only_non_ng = Matcher::rebuild(&[
            f("video_title", "literal", "切り抜き"),
            disabled,
            f("video_desc", "highlight", "注目"),
            f("video_desc", "regex", "(unclosed"),
        ]);
        assert!(!only_non_ng.has_video_desc_rules());
        assert!(!only_non_ng.has_channel_id_rules());
        assert!(!only_non_ng.has_channel_title_rules());

        // 有効な literal / regex は true
        let lit = Matcher::rebuild(&[f("video_desc", "literal", "提供")]);
        assert!(lit.has_video_desc_rules());

        let reg = Matcher::rebuild(&[
            f("video_desc", "regex", "(unclosed"),
            f("video_desc", "regex", r"https?://example\.com"),
            f("channel_id", "literal", "UCbad0000000000000000001"),
            f("channel_title", "regex", r"公式$"),
        ]);
        assert!(reg.has_video_desc_rules());
        assert!(reg.has_channel_id_rules());
        assert!(reg.has_channel_title_rules());
    }

    /// B-8 / E-10 回帰テスト: 合算 `RegexSet` 構築がサイズ上限超過等で失敗しても、
    /// 有効な正規表現を全無効化せず個別 `Regex` 評価へフォールバックして正しく判定することを検証する。
    #[test]
    fn regex_set_fallback_preserves_valid_patterns_on_size_limit_error() {
        let mut invalid = Vec::new();
        let pats = ["(unclosed", r"alpha\d+", r"beta\d+"];
        // 小さな size_limit で RegexSet 構築を失敗させ、個別 Regex フォールバックを発火させる
        let compiled = compile_regex_target("chat_text", &pats, Some(64), &mut invalid)
            .expect("valid patterns must fall back instead of being dropped");
        assert!(matches!(compiled, CompiledRegex::Individual(_)));
        assert!(!compiled.is_empty());
        assert!(compiled.is_match("alpha42"));
        assert!(compiled.is_match("beta99"));
        assert!(!compiled.is_match("gamma1"));
        assert_eq!(invalid, vec!["(unclosed".to_string()]);
    }

    #[test]
    fn unknown_target_is_ignored_and_empty_fast_path_works() {
        let empty = Matcher::empty();
        assert!(empty.is_empty());
        assert!(!empty.is_blocked("video_title", "anything"));
        assert!(!empty.is_highlighted("chat_text", "anything"));
        assert!(!empty.is_video_ng("t", Some("c"), Some("UC1"), Some("d")));

        // 未知ターゲット・無効化ルール・不正正規表現のみの構成は is_empty == true
        let mut disabled = f("video_title", "literal", "spam");
        disabled.enabled = false;
        let m = Matcher::rebuild(&[
            f("unknown_target", "literal", "spam"),
            f("unknown_target", "highlight", "vip"),
            f("video_title", "regex", "(broken"),
            disabled,
        ]);
        assert!(m.is_empty());
        assert!(!m.is_blocked("unknown_target", "spam"));
        assert!(!m.is_highlighted("unknown_target", "vip"));
        assert_eq!(m.invalid_patterns(), &["(broken".to_string()]);

        // 有効ルールが 1 件でもあれば is_empty == false かつ未知ターゲットは非マッチ
        let m2 = Matcher::rebuild(&[f("chat_text", "literal", "ng")]);
        assert!(!m2.is_empty());
        assert!(m2.is_blocked("chat_text", "ng word"));
        assert!(!m2.is_blocked("unknown_target", "ng word"));
        assert!(!m2.is_highlighted("unknown_target", "ng word"));
    }

    /// GPUI-OPT-01: `new_for_async_refresh` で生成した `NgMatcher` は初回 `refresh()` 完了まで
    /// `get()` をブロックし、起動直後の評価で NG ルール未適用表示が起きないことを検証する。
    #[test]
    fn async_refresh_barrier_blocks_get_until_refresh_applies_rules() {
        use crate::ports::NoopEventSink;
        use std::sync::mpsc;
        use std::time::Duration;

        let db = Db::connect_in_memory().expect("in-memory db");
        db.filter_add("video_title", "literal", "NG_STARTUP_WORD")
            .expect("add filter");
        let (ng, guard) = NgMatcher::new_for_async_refresh(db, Arc::new(NoopEventSink));

        let (tx, rx) = mpsc::channel();
        let ng_reader = Arc::clone(&ng);
        let reader_thread = std::thread::spawn(move || {
            let matcher = ng_reader.get();
            let blocked = matcher.is_blocked("video_title", "hello NG_STARTUP_WORD world");
            let _ = tx.send(blocked);
        });

        // refresh 完了前は get() がまだ戻らないこと
        assert!(
            rx.recv_timeout(Duration::from_millis(40)).is_err(),
            "get() must block until initial refresh completes"
        );

        // バックグラウンド refresh 完了後に NG ルールが適用された状態で返ること
        {
            let _guard = guard;
            ng.refresh().expect("refresh");
        }
        let blocked = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader must unblock after refresh");
        assert!(blocked, "initial NG rule must be applied on first get()");
        reader_thread.join().expect("reader thread join");
    }

    /// GPUI-OPT-01: 初期化タスクが `refresh()` 完了前に `NgInitGuard` を解放しても
    /// デッドロックせず待機スレッドが起床することを検証する。
    #[test]
    fn async_refresh_guard_drop_unblocks_waiters_without_deadlock() {
        use crate::ports::NoopEventSink;
        use std::sync::mpsc;
        use std::time::Duration;

        let db = Db::connect_in_memory().expect("in-memory db");
        let (ng, guard) = NgMatcher::new_for_async_refresh(db, Arc::new(NoopEventSink));

        let (tx, rx) = mpsc::channel();
        let ng_reader = Arc::clone(&ng);
        let reader_thread = std::thread::spawn(move || {
            let matcher = ng_reader.get();
            let _ = tx.send(matcher.is_empty());
        });

        drop(guard);
        let is_empty = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader must unblock when guard drops");
        assert!(is_empty);
        reader_thread.join().expect("reader thread join");
    }
}
