//! NG フィルタの評価エンジン（設計書 §7、§8 の `filters` テーブル）。
//! 対象（target）ごとに literal は Aho-Corasick の一括マッチ、
//! regex は RegexSet に束ねて評価する。フィルタ変更のたびに `rebuild` で
//! 全件作り直す（件数は少数前提。増分更新はしない）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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

/// target 単位の NG 判定器。`NgMatcher` が Arc で共有し、
/// フィルタ登録・削除のたびに丸ごと差し替える。
#[derive(Debug, Default)]
pub struct Matcher {
    /// target -> literal パターン集合（部分一致・大小文字区別あり）。
    literal: HashMap<String, AhoCorasick>,
    /// target -> regex パターン集合。
    regex: HashMap<String, CompiledRegex>,
    /// target -> highlight パターン集合（FR-69、仕様決定 CT）。
    /// `highlight` 種別は NG と別の目的（除去ではなく強調表示）で使うため、
    /// 専用の照合集合を持つ。照合方式は literal（部分一致）と同じ。
    highlight: HashMap<String, AhoCorasick>,
    /// コンパイルに失敗して除外したパターン（診断用）。
    /// `filter_add` は登録時に regex を検証するため、ここに入るのは
    /// ライブラリ差異などで既存行が再コンパイルに失敗した場合のみ。
    invalid: Vec<String>,
}

impl Matcher {
    pub fn empty() -> Self {
        Self::default()
    }

    /// `filters` 全行から評価器を作り直す。`enabled` の行だけが対象。
    pub fn rebuild(filters: &[Filter]) -> Self {
        let mut literal_pats: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut regex_pats: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut highlight_pats: HashMap<&str, Vec<&str>> = HashMap::new();
        for f in filters.iter().filter(|f| f.enabled) {
            match f.kind.as_str() {
                "literal" => literal_pats
                    .entry(f.target.as_str())
                    .or_default()
                    .push(f.pattern.as_str()),
                "regex" => regex_pats
                    .entry(f.target.as_str())
                    .or_default()
                    .push(f.pattern.as_str()),
                "highlight" => highlight_pats
                    .entry(f.target.as_str())
                    .or_default()
                    .push(f.pattern.as_str()),
                _ => {}
            }
        }
        let mut invalid = Vec::new();
        // literal と highlight は同じ照合方式（Aho-Corasick の部分一致）
        // を使うため、コンパイル手順を共有する
        let build_ac = |pats: HashMap<&str, Vec<&str>>,
                        invalid: &mut Vec<String>|
         -> HashMap<String, AhoCorasick> {
            pats.into_iter()
                .filter_map(|(target, p)| match AhoCorasick::new(&p) {
                    Ok(ac) => Some((target.to_string(), ac)),
                    Err(_) => {
                        invalid.extend(p.into_iter().map(str::to_string));
                        None
                    }
                })
                .collect()
        };
        let literal = build_ac(literal_pats, &mut invalid);
        let highlight = build_ac(highlight_pats, &mut invalid);
        // 通常は RegexSet::new を 1 回だけ試行して二重コンパイルを省き、
        // 失敗時のみ個別 Regex::new で不正行を切り分ける。合算 RegexSet が
        // サイズ上限等で失敗した場合も個別 Regex 評価へフォールバックする。
        let regex = regex_pats
            .into_iter()
            .filter_map(|(target, pats)| {
                compile_regex_target(target, &pats, None, &mut invalid)
                    .map(|compiled| (target.to_string(), compiled))
            })
            .collect();
        Self {
            literal,
            regex,
            highlight,
            invalid,
        }
    }

    /// `target` に対する `text` が NG か。空テキストは常に NG ではない。
    /// literal は部分一致、regex は `is_match`（部分一致）で判定する。
    pub fn is_blocked(&self, target: &str, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        if let Some(ac) = self.literal.get(target) {
            if ac.is_match(text) {
                return true;
            }
        }
        if let Some(set) = self.regex.get(target) {
            if set.is_match(text) {
                return true;
            }
        }
        false
    }

    /// `target` に対する `text` がハイライト対象か（FR-69、仕様決定 CT）。
    /// `is_blocked` と同じ部分一致で判定するが、結果は NG とは独立で、
    /// 同一テキストが両方にマッチし得る（表示上は NG の非表示が優先）。
    /// 空テキストは常にヒットしない。
    pub fn is_highlighted(&self, target: &str, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        if let Some(ac) = self.highlight.get(target) {
            if ac.is_match(text) {
                return true;
            }
        }
        false
    }

    /// 作り直し時にコンパイル失敗で除外したパターン一覧。
    pub fn invalid_patterns(&self) -> &[String] {
        &self.invalid
    }

    fn has_target_ng_rules(&self, target: &str) -> bool {
        self.literal
            .get(target)
            .is_some_and(|ac| ac.patterns_len() > 0)
            || self.regex.get(target).is_some_and(|set| !set.is_empty())
    }

    /// `video_desc` 対象の有効な NG ルール（literal / 非空 regex）が存在するか（FR-100、仕様決定 EF）。
    /// 不正正規表現のみが除外されて空集合となった `RegexSet` と `highlight` 種別は含めない。
    pub fn has_video_desc_rules(&self) -> bool {
        self.has_target_ng_rules("video_desc")
    }

    /// `channel_id` 対象の有効な NG ルールが存在するか。
    pub fn has_channel_id_rules(&self) -> bool {
        self.has_target_ng_rules("channel_id")
    }

    /// `channel_title` 対象の有効な NG ルールが存在するか。
    pub fn has_channel_title_rules(&self) -> bool {
        self.has_target_ng_rules("channel_title")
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
        if self.is_blocked("video_title", title) {
            return true;
        }
        for (target, text) in [
            ("channel_title", channel_title),
            ("channel_id", channel_id),
            ("video_desc", desc),
        ] {
            if let Some(t) = text {
                if self.is_blocked(target, t) {
                    return true;
                }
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
}

impl NgMatcher {
    pub fn new(db: Db, events: Arc<dyn EventSink>) -> Self {
        Self {
            db,
            events,
            current: Mutex::new(Arc::new(Matcher::empty())),
            refresh_lock: Mutex::new(()),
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
        Ok(())
    }

    /// 現在の NG 評価器を共有で取り出す。
    /// フィード・検索・関連動画の表示側フィルタ（動画系 target）と
    /// チャット表示フィルタ（chat_text / chat_author）の双方に使う。
    pub fn get(&self) -> Arc<Matcher> {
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
}
