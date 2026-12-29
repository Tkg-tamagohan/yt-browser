//! 診断情報の一括エクスポート（FR-82、仕様決定 DG、設計書 §4.21）。
//!
//! アプリログ・設定・環境情報を 1 つの zip にまとめて書き出す。
//! サポート目的で外部へ共有される前提のため、署名 URL やトークン、
//! 絶対パス内のユーザー名などの秘匿情報は zip へ入れる前にマスクする
//! （規則は `Masker` のドキュメント）。
//!
//! mpv ログ（`mpv-*.log`）は署名入りストリーム URL が mpv 自身の出力として
//! 記録され得て内容を制御できないため、設計書 §4.9 の「外部へ共有しない」
//! 前提どおり zip の対象外とする（暫定解釈）。

use std::borrow::Cow;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::{NoExpand, Regex, RegexBuilder};
use thiserror::Error;

use crate::db::Db;
use crate::yt::YtDlpResolver;

/// zip に収めるアプリログの最大件数（更新時刻の新しい順）。
/// ログは日次ローテーションなので直近 10 日分が目安。
const LOG_KEEP: usize = 10;
/// 1 ファイルあたりの取り込み上限。超過時は末尾側だけ残す
/// （直近の行ほど障害再現時の診断価値が高いため）。
const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// `read_tail` のバッファ初期容量上限（1 MiB）。
const READ_TAIL_INITIAL_CAP: u64 = 1024 * 1024;

/// アプリログのファイル名プレフィックス（lib.rs の init_tracing と同一値）。
const APP_LOG_PREFIX: &str = "yt-browser.log";
/// パニックログのファイル名（lib.rs の install_panic_hook と同一値）。
const PANIC_LOG_FILE_NAME: &str = "yt-browser-panic.log";
/// パニックログのローテーション世代ファイル名（lib.rs の install_panic_hook と同一値）。
const PANIC_LOG_ROTATED_FILE_NAME: &str = "yt-browser-panic.log.1";

fn is_panic_log_name(name: &str) -> bool {
    name == PANIC_LOG_FILE_NAME || name == PANIC_LOG_ROTATED_FILE_NAME
}

#[derive(Debug, Error)]
pub enum DiagError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("db: {0}")]
    Db(#[from] crate::db::DbError),
    #[error("zip: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

/// エクスポートに必要な外部参照。コマンド層が AppHandle から組み立てる。
/// テストでは一時ディレクトリやインメモリ DB で代替できる。
pub struct DiagContext<'a> {
    pub db: &'a Db,
    pub ytdlp: &'a YtDlpResolver,
    /// アプリログのディレクトリ（Tauri app_log_dir）。無ければログ節は空になる
    pub log_dir: Option<PathBuf>,
    /// アプリデータのディレクトリ（Tauri app_data_dir）
    pub data_dir: Option<PathBuf>,
    /// 設定ディレクトリ（Tauri config_dir）
    pub config_dir: Option<PathBuf>,
    /// ホームディレクトリ（Tauri home_dir）
    pub home_dir: Option<PathBuf>,
    /// 表示環境の分類（mpv::windowing_system() の値）
    pub windowing: &'static str,
    /// ホストランタイムのバージョン（Tauri 実行時は `tauri::VERSION`）
    pub runtime_version: &'a str,
}

/// zip に入れる 1 エントリ。
struct ZipEntry {
    name: String,
    body: Vec<u8>,
}

/// `dest` へ診断 zip を書き出す（FR-82）。
/// 既存ファイルは上書きする（保存ダイアログで選ばれたパス）。
pub async fn export_bundle(dest: &Path, ctx: &DiagContext<'_>) -> Result<(), DiagError> {
    let masker = Masker::from_context(ctx);
    let env_body = environment_json(ctx, &masker).await?.into_bytes();
    let settings_body = settings_json(ctx, &masker)?.into_bytes();
    let log_dir = ctx.log_dir.clone();
    let dest = dest.to_path_buf();

    // ログ収集・正規表現マスク・zip 圧縮は同期ブロッキング処理のため専用スレッドへ逃がす
    tokio::task::spawn_blocking(move || -> Result<(), DiagError> {
        let mut entries = vec![
            ZipEntry {
                name: "README.txt".to_string(),
                body: README.as_bytes().to_vec(),
            },
            ZipEntry {
                name: "environment.json".to_string(),
                body: env_body,
            },
            ZipEntry {
                name: "settings.json".to_string(),
                body: settings_body,
            },
        ];
        for (name, bytes) in collect_logs(log_dir.as_deref()) {
            entries.push(ZipEntry {
                name: format!("logs/{name}"),
                body: masker.mask_bytes(&bytes).into_bytes(),
            });
        }

        write_zip(&dest, &entries)
    })
    .await
    .map_err(|e| DiagError::Io(std::io::Error::other(e.to_string())))??;
    Ok(())
}

/// zip 同梱の説明文。受け取った側が中身とマスクの有無を判別できるようにする。
const README: &str = "yt-browser 診断情報（FR-82）\n\
\n\
environment.json … OS・バージョン・依存コマンドの検出状況\n\
settings.json … アプリ設定（秘匿系キーの値はマスク済み）\n\
logs/ … アプリログ（最新 10 件）とパニックログ（最大 2 件・各 2MiB まで・秘匿情報マスク済み）\n\
\n\
署名 URL の署名・トークン類、絶対パス内のユーザー名は *** に置き換えています。\n\
mpv ログは署名入り URL を含み得るため同梱していません。\n";

/// マスク対象とする名前の一覧（URL クエリ名・JSON キー名で共用、大小文字無視）。
/// 署名 URL の署名系（sig/lsig/signature/pot）、認証系（token/auth/key/secret/
/// password 系）、セッション系（session/sid/visitor_data/continuation）、
/// および発信元の秘匿（ip/ipbits）を対象とする。動画 ID・itag・再生系の
/// 値は診断に要るため残す（暫定解釈: 対象名の列挙式）。
const SECRET_NAMES: &[&str] = &[
    "sig",
    "lsig",
    "signature",
    "pot",
    "po_token",
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "auth",
    "authorization",
    "key",
    "api_key",
    "apikey",
    "secret",
    "client_secret",
    "client-id",
    "client_id",
    "device_code",
    "user_code",
    "password",
    "passwd",
    "session",
    "session_id",
    "sid",
    "visitor_data",
    "continuation",
    "bearer",
    "ip",
    "ipbits",
    "cookie",
    "cookies",
    "set-cookie",
    "x-goog-api-key",
    "x-api-key",
];

/// 設定キー名がこれらの断片を含むとき、その値全体を秘匿として "***" に
/// 置き換える（値の中身を解析しない。`ytdlp.po_token` や `youtube.api_key` など）。
const SECRET_SETTING_FRAGMENTS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "cookie",
    "api_key",
    "apikey",
    "client_id",
];

/// キー名断片に一致しないが診断出力で値全体を伏せ字化する完全一致キー。
const SECRET_SETTING_KEYS: &[&str] = &["twitch.user_id", "twitch.user_login"];

/// 秘匿情報のマスク処理。置換規則をコンストラクタで確定し、テキストへ
/// 一括適用する。
///
/// 規則（設計書 §4.21）:
/// 1. 既知の絶対ディレクトリ（ログ・データ・設定・ホーム）を
///    `<LOG_DIR>` などのプレースホルダへ置き換える
/// 2. URL クエリで `SECRET_NAMES` に列挙する名前の値を `***` に置き換える
///    （`sig=ABC&x=1` → `sig=***&x=1`）
/// 3. JSON 文字列値で `SECRET_NAMES` に列挙するキーの値を `"***"` に置き換える
/// 4. `Authorization: Bearer/Basic <値>`、`Cookie: <値>`、`X-Goog-Api-Key: <値>`、`X-Api-Key: <値>` の値を `***` に置き換える
/// 5. 単独で現れる `Bearer <トークン>` および Google API キー（`AIza...`）を `***` に置き換える
/// 6. 上記に残った汎用のユーザーディレクトリ（`C:\Users\<名>`・`/home/<名>`・
///    `/Users/<名>`）のユーザー名を `***` に置き換える
struct MaskRegexes {
    re_query: Regex,
    re_json_escaped: Regex,
    re_json: Regex,
    re_auth_params_header: Regex,
    re_auth_sapisid_header: Regex,
    re_header: Regex,
    re_cookie_header: Regex,
    re_bearer: Regex,
    re_oauth_colon: Regex,
    re_api_key: Regex,
    re_home_win: Regex,
    re_home_unix: Regex,
    re_home_mac: Regex,
}

static MASK_REGEXES: OnceLock<MaskRegexes> = OnceLock::new();

fn mask_regexes() -> &'static MaskRegexes {
    MASK_REGEXES.get_or_init(|| {
        let names = SECRET_NAMES
            .iter()
            .map(|n| regex::escape(n))
            .collect::<Vec<_>>()
            .join("|");
        MaskRegexes {
            // `?name=value` / `&name=value` の value 部（区切り・引用・空白まで）
            re_query: Regex::new(&format!(
                r#"(?i)([?&](?:{names})=)[^&\s"')>\]]+"#
            ))
            .expect("re_query"),
            // Rust `fmt::Debug` でエスケープされた JSON 片（`\"name\": \"value\"` / `\"ns.name\": \"value\"`）。
            // `\\{4}` を先に消費して `4k + 3` 個の `\` + `"` を値内エスケープ引用符として飛ばし、`4k + 1` 個を閉じ引用符とみなす。
            re_json_escaped: Regex::new(&format!(
                r#"(?i)(\\"(?:[a-z0-9_-]+\.)*(?:{names})\\"\s*[:=]\s*)(\\"(?:[^"\\]|\\{{4}}|\\{{3}}"|\\{{2}}|\\[^"\\])*\\"|[^,\\}}\]\s"]+)"#
            ))
            .expect("re_json_escaped"),
            // `"name": "value"` / `"ns.name": "value"` の value 部（JSON 片・ドット区切り設定キー想定）。
            re_json: Regex::new(&format!(
                r#"(?i)("(?:[a-z0-9_-]+\.)*(?:{names})"\s*:\s*)("([^"\\]|\\.)*"|[^,\}}\]\s]+)"#
            ))
            .expect("re_json"),
            // `Authorization: Digest ...` / `OAuth ...` / `AWS4-HMAC-SHA256 ...` のカンマ区切り認証パラメータ列
            re_auth_params_header: Regex::new(
                r#"(?im)(^|[^?&\w-])(authorization\s*[:=]\s*(?:digest|oauth|aws4-hmac-sha256)\s+)(?:[^\s"'`<>}\]\r\n,;]|"[^"\r\n]*"|'[^'\r\n]*')+(?:\s*,\s*(?:[^\s"'`<>}\]\r\n,;]|"[^"\r\n]*"|'[^'\r\n]*')+)*"#,
            )
            .expect("re_auth_params_header"),
            // `Authorization: SAPISIDHASH ...`（複数ハッシュ連結を含む）
            re_auth_sapisid_header: Regex::new(
                r#"(?im)(^|[^?&\w-])(authorization\s*[:=]\s*sapisid(?:1p|3p)?hash\s+)[^\s"'`<>}\]\r\n,;]+(?:\s+sapisid(?:1p|3p)?hash\s+[^\s"'`<>}\]\r\n,;]+)*"#,
            )
            .expect("re_auth_sapisid_header"),
            // `Authorization: <scheme> <token>` および `X-Goog-Api-Key:` / `X-Api-Key:` / `Client-Id:` ヘッダ値
            // （構造化ログの後続フィールドを巻き込まない終端設計）
            re_header: Regex::new(
                r#"(?im)(^|[^?&\w-])((?:authorization\s*[:=]\s*(?:(?:bearer|basic|token|apikey|oauth|hmac|negotiate|ntlm|dpop|digest|sapisid(?:1p|3p)?hash|aws4-hmac-sha256)\s+)?|(?:x-goog-api-key|x-api-key|client-id)\s*[:=]\s*))(?:"[^"\r\n]*"|'[^'\r\n]*'|[^\s"'`<>}\]\r\n,;]+)"#,
            )
            .expect("re_header"),
            // `Cookie:` / `Set-Cookie:` ヘッダ値（ペア内の引用符付き値と `;` 区切り列を許容しつつ構造化ログの後続フィールド前で終端）
            re_cookie_header: Regex::new(
                r#"(?im)(^|[^?&\w-])((?:set-)?cookie\s*[:=]\s*)(?:"[^"\r\n]*"|'[^'\r\n]*'|(?:[^\s"'`<>}\]\r\n,;]|"[^"\r\n]*"|'[^'\r\n]*')+(?:\s*;\s*(?:[^\s"'`<>}\]\r\n,;]|"[^"\r\n]*"|'[^'\r\n]*')+)*)"#,
            )
            .expect("re_cookie_header"),
            // 単独 `Bearer <token>`
            re_bearer: Regex::new(r"(?i)\b(Bearer\s+)[A-Za-z0-9._~+/=-]+")
                .expect("re_bearer"),
            // Twitch IRC 等の `oauth:<token>` 形式
            re_oauth_colon: Regex::new(r"(?i)\b(oauth:)[A-Za-z0-9._~+/=-]+")
                .expect("re_oauth_colon"),
            // Google API キー形式（AIza + 35 文字）
            re_api_key: Regex::new(r"AIza[0-9A-Za-z_-]{35}").expect("re_api_key"),
            // Windows ユーザーディレクトリのユーザー名（空白含有を許可し改行や不正文字で区切る）
            re_home_win: Regex::new(r#"(?i)([a-z]:[\\/]users[\\/])[^\\/:*?"<>|\r\n]+"#)
                .expect("re_home_win"),
            // Linux の /home/<user>
            re_home_unix: Regex::new(r#"(/home/)[^/\s"':]+"#).expect("re_home_unix"),
            // macOS の /Users/<user>
            re_home_mac: Regex::new(r#"(/Users/)[^/\s"':]+"#).expect("re_home_mac"),
        }
    })
}

enum KnownPathMatcher {
    /// Windows 絶対パス（大文字小文字非区別で事前コンパイル）。
    CaseInsensitive(Regex),
    /// Unix 等のパス（大文字小文字を区別して単純置換）。
    Exact(String),
}

fn is_windows_absolute_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let is_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    is_drive || path.starts_with(r"\\")
}

fn compile_known_path_matcher(pattern: &str, is_windows: bool) -> KnownPathMatcher {
    if is_windows {
        if let Ok(re) = RegexBuilder::new(&regex::escape(pattern))
            .case_insensitive(true)
            .build()
        {
            return KnownPathMatcher::CaseInsensitive(re);
        }
    }
    KnownPathMatcher::Exact(pattern.to_string())
}

pub struct Masker {
    /// (マッチャ, 置換後)。長い順に適用し、短い前方一致で先に潰れないようにする
    known_paths: Vec<(KnownPathMatcher, String)>,
}

impl Masker {
    /// `known` は `(ディレクトリ, プレースホルダ)` の並び。
    /// パスの区切りは `\` `/` 双方の表記を登録する（ログ内の表記ゆれに備える）。
    /// Windows 絶対パスは大文字小文字を区別せず、Unix パスは大文字小文字を区別して置換する。
    pub fn new(known: &[(PathBuf, &str)]) -> Self {
        let mut entries: Vec<(usize, KnownPathMatcher, String)> = Vec::new();
        for (dir, placeholder) in known {
            let disp = dir.display().to_string();
            if disp.is_empty() {
                continue;
            }
            let is_win = is_windows_absolute_path(&disp);
            entries.push((
                disp.len(),
                compile_known_path_matcher(&disp, is_win),
                (*placeholder).to_string(),
            ));
            // ログや設定値では区切りが正反対に書かれうるため両方登録する
            let swapped: String = disp
                .chars()
                .map(|c| match c {
                    '\\' => '/',
                    '/' => '\\',
                    c => c,
                })
                .collect();
            if swapped != disp {
                entries.push((
                    swapped.len(),
                    compile_known_path_matcher(&swapped, is_win),
                    (*placeholder).to_string(),
                ));
            }
        }
        entries.sort_by_key(|a| std::cmp::Reverse(a.0));
        let known_paths = entries
            .into_iter()
            .map(|(_, matcher, placeholder)| (matcher, placeholder))
            .collect();
        Self { known_paths }
    }

    /// `DiagContext` の既知ディレクトリから Masker を組み立てる。
    fn from_context(ctx: &DiagContext<'_>) -> Self {
        let mut known: Vec<(PathBuf, &str)> = Vec::new();
        if let Some(d) = &ctx.log_dir {
            known.push((d.clone(), "<LOG_DIR>"));
        }
        if let Some(d) = &ctx.data_dir {
            known.push((d.clone(), "<DATA_DIR>"));
        }
        if let Some(d) = &ctx.config_dir {
            known.push((d.clone(), "<CONFIG_DIR>"));
        }
        if let Some(d) = &ctx.home_dir {
            known.push((d.clone(), "<HOME>"));
        }
        Self::new(&known)
    }

    /// UTF-8 でない可能性のあるバイト列を損失変換してからマスクする。
    pub(crate) fn mask_bytes(&self, bytes: &[u8]) -> String {
        self.mask(&String::from_utf8_lossy(bytes))
    }

    /// 既知ディレクトリ（`<LOG_DIR>` 等）を優先して置換する。
    fn mask_known_paths<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out: Cow<'a, str> = Cow::Borrowed(text);
        // 1. 既知ディレクトリ（先に潰すと汎用ユーザーディレクトリ規則より優先される）
        for (matcher, to) in &self.known_paths {
            match matcher {
                KnownPathMatcher::CaseInsensitive(re) => {
                    if let Cow::Owned(next) = re.replace_all(&out, NoExpand(to.as_str())) {
                        out = Cow::Owned(next);
                    }
                }
                KnownPathMatcher::Exact(from) => {
                    if out.contains(from.as_str()) {
                        out = Cow::Owned(out.replace(from.as_str(), to));
                    }
                }
            }
        }
        out
    }

    /// URL クエリ・JSON・認証/Cookie/API キーヘッダ・単独 Bearer/API キーを伏せ字化する。
    fn mask_secrets<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out: Cow<'a, str> = Cow::Borrowed(text);
        let re = mask_regexes();
        // 2. URL クエリの秘匿名
        if let Cow::Owned(next) = re.re_query.replace_all(&out, "${1}***") {
            out = Cow::Owned(next);
        }
        // 3. JSON 値の秘匿名（Debug エスケープ JSON 片を先に処理）
        if let Cow::Owned(next) = re.re_json_escaped.replace_all(&out, r#"${1}\"***\""#) {
            out = Cow::Owned(next);
        }
        if let Cow::Owned(next) = re.re_json.replace_all(&out, "${1}\"***\"") {
            out = Cow::Owned(next);
        }
        // 4. Authorization / Cookie / API キーヘッダ
        if let Cow::Owned(next) = re.re_auth_params_header.replace_all(&out, "${1}${2}***") {
            out = Cow::Owned(next);
        }
        if let Cow::Owned(next) = re.re_auth_sapisid_header.replace_all(&out, "${1}${2}***") {
            out = Cow::Owned(next);
        }
        if let Cow::Owned(next) = re.re_header.replace_all(&out, "${1}${2}***") {
            out = Cow::Owned(next);
        }
        if let Cow::Owned(next) = re.re_cookie_header.replace_all(&out, "${1}${2}***") {
            out = Cow::Owned(next);
        }
        // 5. 単独 Bearer トークン・oauth:<token>・Google API キー
        if let Cow::Owned(next) = re.re_bearer.replace_all(&out, "${1}***") {
            out = Cow::Owned(next);
        }
        if let Cow::Owned(next) = re.re_oauth_colon.replace_all(&out, "${1}***") {
            out = Cow::Owned(next);
        }
        if let Cow::Owned(next) = re.re_api_key.replace_all(&out, "***") {
            out = Cow::Owned(next);
        }
        out
    }

    /// 汎用ユーザーディレクトリ（Windows / Linux / macOS）を伏せ字化する。
    fn mask_home_dirs<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out: Cow<'a, str> = Cow::Borrowed(text);
        let re = mask_regexes();
        // 6. 汎用ユーザーディレクトリ
        if let Cow::Owned(next) = re.re_home_win.replace_all(&out, "${1}***") {
            out = Cow::Owned(next);
        }
        if let Cow::Owned(next) = re.re_home_unix.replace_all(&out, "${1}***") {
            out = Cow::Owned(next);
        }
        if let Cow::Owned(next) = re.re_home_mac.replace_all(&out, "${1}***") {
            out = Cow::Owned(next);
        }
        out
    }

    /// マスク規則をテキストへ適用する。
    pub fn mask(&self, text: &str) -> String {
        let step1 = self.mask_known_paths(text);
        let step2 = self.mask_secrets(&step1);
        let step3 = self.mask_home_dirs(&step2);
        step3.into_owned()
    }
}

/// 設定キーが秘匿系（token/secret/password 等の断片または完全一致キー）か。
fn is_secret_setting(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    SECRET_SETTING_KEYS.iter().any(|exact| k == *exact)
        || SECRET_SETTING_FRAGMENTS.iter().any(|f| k.contains(f))
}

/// `mpv.extra_args` 設定値に対し、まず文字列全体へ既知パス置換・秘匿情報マスクを適用し
/// （引用符なし `Authorization: Bearer <token>` や `Cookie:` 等の空白跨ぎ秘匿値を確実に伏せ字化）、
/// 続いて `split_extra_args` と同一の引用規則で各引数トークン範囲ごとに汎用ユーザーディレクトリ
/// マスクのみを適用する（元の引用符と空白区切り構造を保持）。
fn mask_extra_args_setting(value: &str, masker: &Masker) -> String {
    let step1 = masker.mask_known_paths(value);
    let masked = masker.mask_secrets(&step1);
    let mut out = String::with_capacity(masked.len());
    let mut token_start: Option<usize> = None;
    let mut quote: Option<char> = None;
    let mut prev_unquoted_eq = false;

    for (idx, ch) in masked.char_indices() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                    prev_unquoted_eq = false;
                }
            }
            None => {
                if (ch == '"' || ch == '\'') && (token_start.is_none() || prev_unquoted_eq) {
                    quote = Some(ch);
                    if token_start.is_none() {
                        token_start = Some(idx);
                    }
                    prev_unquoted_eq = false;
                } else if ch.is_whitespace() {
                    if let Some(start) = token_start.take() {
                        out.push_str(&masker.mask_home_dirs(&masked[start..idx]));
                    }
                    out.push(ch);
                    prev_unquoted_eq = false;
                } else {
                    if token_start.is_none() {
                        token_start = Some(idx);
                    }
                    prev_unquoted_eq = ch == '=';
                }
            }
        }
    }
    if let Some(start) = token_start {
        out.push_str(&masker.mask_home_dirs(&masked[start..]));
    }
    out
}

/// `settings.json` の中身。`{キー: 値}` の JSON オブジェクトで、
/// 秘匿系キーおよび `DPAPI_PREFIX` 付き暗号文の値は `"***"`、`mpv.extra_args` は
/// 引数トークン単位マスク、それ以外はテキストマスクを通した値。
fn settings_json(ctx: &DiagContext<'_>, masker: &Masker) -> Result<String, DiagError> {
    let settings = ctx.db.settings_list()?;
    let map: serde_json::Map<String, serde_json::Value> = settings
        .into_iter()
        .map(|(key, value)| {
            let v =
                if is_secret_setting(&key) || value.starts_with(crate::util::dpapi::DPAPI_PREFIX) {
                    "***".to_string()
                } else if key == "mpv.extra_args" {
                    mask_extra_args_setting(&value, masker)
                } else {
                    masker.mask(&value)
                };
            (key, serde_json::Value::String(v))
        })
        .collect();
    Ok(serde_json::to_string_pretty(&serde_json::Value::Object(
        map,
    ))?)
}

/// `environment.json` の中身。OS・バージョン・依存コマンドの検出状況。
/// パス類はすべてマスク済みで返す。
async fn environment_json(ctx: &DiagContext<'_>, masker: &Masker) -> Result<String, DiagError> {
    // 依存コマンドの検出は FR-74 の deps_status と同じ経路を使い、
    // 解決パスだけ診断出力用にマスクする（検出本体は再実装しない）
    let deps: Vec<crate::model::DepStatus> = crate::deps::collect_deps_status(ctx.db, ctx.ytdlp)
        .await
        .into_iter()
        .map(|mut d| {
            d.path = d.path.map(|p| masker.mask(&p));
            d
        })
        .collect();

    let generated_at = ctx.db.local_timestamp()?;
    let schema_version = ctx.db.schema_version()?;
    let unreadable_secret_settings = ctx.db.unreadable_secret_settings()?;
    let env = serde_json::json!({
        "app": {
            "name": "yt-browser",
            "version": env!("CARGO_PKG_VERSION"),
            "debug": cfg!(debug_assertions),
            "tauriVersion": ctx.runtime_version,
        },
        "os": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "family": std::env::consts::FAMILY,
        },
        "windowingSystem": ctx.windowing,
        "db": { "schemaVersion": schema_version },
        "unreadableSecretSettings": unreadable_secret_settings,
        "dependencies": deps,
        "paths": {
            "logDir": ctx.log_dir.as_ref().map(|p| masker.mask(&p.display().to_string())),
            "dataDir": ctx.data_dir.as_ref().map(|p| masker.mask(&p.display().to_string())),
            "configDir": ctx.config_dir.as_ref().map(|p| masker.mask(&p.display().to_string())),
        },
        "generatedAt": generated_at,
    });
    Ok(serde_json::to_string_pretty(&env)?)
}

/// `log_dir` 内のアプリログを新しい順に最大 `LOG_KEEP` 件集め、パニックログ
/// （`yt-browser-panic.log` / `.1`）は日次アプリログの件数上限とは別枠で保持する。
/// 戻り値は `(ファイル名, 内容)` の並び（更新時刻の新しい順）。内容は末尾側 `LOG_MAX_BYTES` に
/// 収め、切り詰めた場合は先頭に省略マーカー行を付ける。
/// ディレクトリが無い・読めない場合は空を返す（ログ無しの zip も正常）。
fn collect_logs(log_dir: Option<&Path>) -> Vec<(String, Vec<u8>)> {
    let Some(dir) = log_dir else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut app_files: Vec<(String, std::time::SystemTime)> = Vec::new();
    let mut panic_files: Vec<(String, std::time::SystemTime)> = Vec::new();
    for entry in rd.filter_map(|e| e.ok()) {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let is_panic = is_panic_log_name(&name);
        if !is_panic && !name.starts_with(APP_LOG_PREFIX) {
            continue;
        }
        let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if is_panic {
            panic_files.push((name, mtime));
        } else {
            app_files.push((name, mtime));
        }
    }
    app_files.sort_by_key(|f| std::cmp::Reverse(f.1));
    app_files.truncate(LOG_KEEP);
    let mut files = app_files;
    files.extend(panic_files);
    files.sort_by_key(|f| std::cmp::Reverse(f.1));
    files
        .into_iter()
        .filter_map(|(name, _)| {
            let path = dir.join(&name);
            let bytes = read_tail(&path, LOG_MAX_BYTES).ok()?;
            Some((name, bytes))
        })
        .collect()
}

/// ファイルの末尾側を最大 `limit` バイト読む。超過時は省略マーカー行を
/// 先頭に付けて返す。
fn read_tail(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if len <= limit {
        let mut buf = Vec::with_capacity(len.min(READ_TAIL_INITIAL_CAP) as usize);
        f.take(limit).read_to_end(&mut buf)?;
        return Ok(buf);
    }
    let offset = i64::try_from(limit).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "tail limit exceeds i64::MAX",
        )
    })?;
    f.seek(SeekFrom::End(-offset))?;
    let mut buf = Vec::with_capacity(limit.min(READ_TAIL_INITIAL_CAP) as usize);
    f.take(limit).read_to_end(&mut buf)?;
    let marker = format!("# ...（先頭 {} バイトは省略）...\n", len - limit);
    let mut out = marker.into_bytes();
    out.append(&mut buf);
    Ok(out)
}

/// エントリ列を zip ファイルとして `dest` へ書き出す。
fn write_zip(dest: &Path, entries: &[ZipEntry]) -> Result<(), DiagError> {
    let file = std::fs::File::create(dest)?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for e in entries {
        zip.start_file(&e.name, options)?;
        zip.write_all(&e.body)?;
    }
    zip.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use zip::read::ZipArchive;

    fn masker_with(paths: &[(&str, &str)]) -> Masker {
        let known: Vec<(PathBuf, &str)> =
            paths.iter().map(|(p, h)| (PathBuf::from(p), *h)).collect();
        Masker::new(&known)
    }

    /// DB-DG-01: URL クエリの署名系・セッション系パラメータが `***` に
    /// 置き換わり、対象外のパラメータやホスト部分は残る（FR-82）。
    #[test]
    fn mask_query_params() {
        let m = masker_with(&[]);
        let input = "https://r1---sn-abc.googlevideo.com/videoplayback?expire=1&ei=x&ip=1.2.3.4&id=o-abc&itag=18&sig=SECRET&lsig=S2&pot=PT&source=youtube&visitor_data=V&continuation=C";
        let out = m.mask(input);
        for k in ["ip", "sig", "lsig", "pot", "visitor_data", "continuation"] {
            assert!(
                out.contains(&format!("{k}=***")),
                "{k} がマスクされる: {out}"
            );
        }
        for keep in ["expire=1", "ei=x", "id=o-abc", "itag=18", "source=youtube"] {
            assert!(out.contains(keep), "{keep} は残る: {out}");
        }
        assert!(!out.contains("SECRET"));
    }

    /// DB-DG-02: JSON 片の秘匿キー値がマスクされる（大小文字も対象）。
    #[test]
    fn mask_json_values() {
        let m = masker_with(&[]);
        let input = r#"{"token": "abc123", "PO_TOKEN": "xyz", "title": "動画", "nested": {"password": "p"}}"#;
        let out = m.mask(input);
        assert!(out.contains(r#""token": "***""#), "{out}");
        assert!(out.contains(r#""PO_TOKEN": "***""#), "{out}");
        assert!(out.contains(r#""password": "***""#), "{out}");
        assert!(out.contains(r#""title": "動画""#), "{out}");
        assert!(!out.contains("abc123"));
        assert!(!out.contains("xyz"));
    }

    /// DB-DG-03: Authorization / Cookie ヘッダ値が行末までマスクされる。
    #[test]
    fn mask_auth_headers() {
        let m = masker_with(&[]);
        let bearer_tok = format!("{}{}", "s3cr3t", "token");
        let input = format!(
            "GET /x\nAuthorization: {} {bearer_tok}\nCookie: SID=abc; other=1\nuser-agent: yt-browser",
            "Bearer"
        );
        let out = m.mask(&input);
        assert!(out.contains("Authorization: Bearer ***"), "{out}");
        assert!(out.contains("Cookie: ***"), "{out}");
        assert!(out.contains("user-agent: yt-browser"), "{out}");
        assert!(!out.contains(&bearer_tok));
        assert!(!out.contains("SID=abc"));
    }

    /// DB-DG-04: 既知ディレクトリはプレースホルダへ、それ以外の
    /// ユーザーディレクトリはユーザー名のみ `***` へ置き換わる。
    #[test]
    fn mask_user_paths() {
        let m = masker_with(&[
            ("/home/alice/.local/share/app/logs", "<LOG_DIR>"),
            ("/home/alice", "<HOME>"),
        ]);
        // 既知ディレクトリは長い方（logs）が優先される
        let out = m.mask("log at /home/alice/.local/share/app/logs/yt-browser.log end");
        assert!(out.contains("<LOG_DIR>/yt-browser.log"), "{out}");
        // 既知ディレクトリ外の同一ホームは <HOME> へ
        let out = m.mask("cfg=/home/alice/.config/x");
        assert!(out.contains("<HOME>/.config/x"), "{out}");
        // 無関係なユーザー名は汎用規則でユーザー名だけ潰れる
        let out = m.mask("p=/home/bob/bin/yt-dlp");
        assert!(out.contains("/home/***/bin/yt-dlp"), "{out}");
        let out = m.mask(r"p=C:\Users\carol\bin\mpv.exe");
        assert!(out.contains(r"C:\Users\***\bin\mpv.exe"), "{out}");
        let out = m.mask("p=/Users/dave/tool");
        assert!(out.contains("/Users/***/tool"), "{out}");
    }

    /// DB-DG-05: 設定キー名の秘匿判定。token/secret/password 等の断片を
    /// 含むキーは値全体を潰す対象。
    #[test]
    fn secret_setting_key_detection() {
        for k in [
            "ytdlp.po_token",
            "api.token",
            "x.secret",
            "x.password",
            "x.passwd",
            "x.credential",
            "x.cookie",
        ] {
            assert!(is_secret_setting(k), "{k}");
        }
        for k in [
            "quality.format",
            "feed.notify_new",
            "window.screen",
            "ytdlp.path",
            "ui.language",
        ] {
            assert!(!is_secret_setting(k), "{k}");
        }
    }

    /// DB-DG-06: settings.json は秘匿系キーの値を "***" に、通常キーの
    /// 値中のユーザーパスをマスクして出力する。
    #[test]
    fn settings_json_masks() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::connect(&dir.path().join("t.db")).unwrap();
        db.setting_set("ytdlp.po_token", "SECRET_TOKEN").unwrap();
        db.setting_set("ytdlp.path", "/home/alice/bin/yt-dlp")
            .unwrap();
        db.setting_set("quality.format", "best").unwrap();
        let resolver = YtDlpResolver::new(None);
        let ctx = DiagContext {
            db: &db,
            ytdlp: &resolver,
            log_dir: None,
            data_dir: None,
            config_dir: None,
            home_dir: Some(PathBuf::from("/home/alice")),
            windowing: "other",
            runtime_version: "test",
        };
        let m = Masker::from_context(&ctx);
        let json = settings_json(&ctx, &m).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["ytdlp.po_token"], "***");
        assert_eq!(v["ytdlp.path"], "<HOME>/bin/yt-dlp");
        assert_eq!(v["quality.format"], "best");
    }

    /// DB-DG-07: ログ収集は `yt-browser.log` 前置のファイルだけを新しい順で
    /// 最大件数まで拾い、mpv ログなどは除く。
    #[test]
    fn collect_logs_filters_and_orders() {
        let dir = tempfile::tempdir().unwrap();
        // 古い順に 3 件 + 対象外 2 件を作る
        for (i, name) in [
            "yt-browser.log.2026-01-01",
            "yt-browser.log.2026-01-02",
            "yt-browser.log",
        ]
        .iter()
        .enumerate()
        {
            let p = dir.path().join(name);
            std::fs::write(&p, format!("log{i}")).unwrap();
            // 更新時刻を順にずらす
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(100 + i as u64))
                .unwrap();
        }
        std::fs::write(dir.path().join("mpv-1-1-1.log"), "mpv").unwrap();
        std::fs::write(dir.path().join("other.txt"), "x").unwrap();

        let logs = collect_logs(Some(dir.path()));
        assert_eq!(logs.len(), 3);
        assert_eq!(logs[0].0, "yt-browser.log");
        assert_eq!(logs[1].0, "yt-browser.log.2026-01-02");
        assert_eq!(logs[2].0, "yt-browser.log.2026-01-01");
        assert!(logs.iter().all(|(_, b)| b.starts_with(b"log")));
        // 対象外は拾わない
        assert!(!logs.iter().any(|(n, _)| n.starts_with("mpv-")));
        // ログディレクトリなしは空
        assert!(collect_logs(None).is_empty());
    }

    /// DB-DG-08: 上限超過のログは末尾側だけ残り省略マーカーが付く。
    #[test]
    fn read_tail_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.log");
        let body = "0123456789".repeat(1000);
        std::fs::write(&p, &body).unwrap();
        let out = read_tail(&p, 100).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("省略"), "{text}");
        assert!(text.ends_with(&"0123456789".repeat(10)));
        let out = read_tail(&p, u64::MAX).unwrap();
        assert_eq!(out, body.as_bytes());
        // limit == len 境界（省略なし）
        let exact = read_tail(&p, body.len() as u64).unwrap();
        assert_eq!(exact, body.as_bytes());
        // limit == len - 1 境界（先頭 1 バイト省略）
        let minus_one = read_tail(&p, body.len() as u64 - 1).unwrap();
        let minus_one_text = String::from_utf8_lossy(&minus_one);
        assert!(
            minus_one_text.contains("先頭 1 バイトは省略"),
            "{minus_one_text}"
        );
        assert!(minus_one_text.ends_with(&body[1..]));
        // limit == 0 境界（本文 0 バイト + 省略マーカー）
        let zero = read_tail(&p, 0).unwrap();
        let zero_text = String::from_utf8_lossy(&zero);
        assert!(
            zero_text.contains(&format!("先頭 {} バイトは省略", body.len())),
            "{zero_text}"
        );
        assert!(zero_text.ends_with("...\n"));
        // 空ファイル + limit == 0（省略なし・空）
        let empty = dir.path().join("empty.log");
        std::fs::write(&empty, b"").unwrap();
        assert!(read_tail(&empty, 0).unwrap().is_empty());
    }

    /// DB-DG-09: export_bundle が zip を生成し、ログ・設定・環境情報と
    /// マスク済みの内容が入る（FR-82 受け入れ条件）。
    #[tokio::test]
    async fn export_bundle_writes_masked_zip() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(
            log_dir.join("yt-browser.log"),
            "open https://x/v?sig=SECRET&itag=18 at /home/alice/x\n",
        )
        .unwrap();
        // mpv ログは同梱対象外（設計書 §4.9 の非共有前提）
        std::fs::write(log_dir.join("mpv-1-1-1.log"), "mpv sig=KEEP").unwrap();

        let db = Db::connect(&dir.path().join("t.db")).unwrap();
        db.setting_set("ytdlp.po_token", "SECRET_TOKEN").unwrap();

        let resolver = YtDlpResolver::new(None);
        let ctx = DiagContext {
            db: &db,
            ytdlp: &resolver,
            log_dir: Some(log_dir),
            data_dir: Some(dir.path().join("data")),
            config_dir: Some(dir.path().join("config")),
            home_dir: Some(PathBuf::from("/home/alice")),
            windowing: "x11",
            runtime_version: "test",
        };
        let dest = dir.path().join("diag.zip");
        export_bundle(&dest, &ctx).await.unwrap();

        let file = std::fs::File::open(&dest).unwrap();
        let mut zip = ZipArchive::new(file).unwrap();
        let names: Vec<String> = (0..zip.len())
            .map(|i| zip.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        assert!(names.contains(&"environment.json".to_string()), "{names:?}");
        assert!(names.contains(&"settings.json".to_string()), "{names:?}");
        assert!(
            names.contains(&"logs/yt-browser.log".to_string()),
            "{names:?}"
        );
        // mpv ログは同梱しない
        assert!(!names.iter().any(|n| n.contains("mpv-")), "{names:?}");

        use std::io::Read;
        let mut log = String::new();
        zip.by_name("logs/yt-browser.log")
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        assert!(log.contains("sig=***"), "{log}");
        assert!(!log.contains("SECRET"));
        assert!(log.contains("<HOME>/x"), "{log}");

        let mut env = String::new();
        zip.by_name("environment.json")
            .unwrap()
            .read_to_string(&mut env)
            .unwrap();
        let env: serde_json::Value = serde_json::from_str(&env).unwrap();
        assert_eq!(env["os"]["os"], std::env::consts::OS);
        assert_eq!(env["windowingSystem"], "x11");
        assert!(env["db"]["schemaVersion"].as_u64().unwrap() >= 21);
        assert!(env["dependencies"].as_array().unwrap().len() == 3);

        let mut settings = String::new();
        zip.by_name("settings.json")
            .unwrap()
            .read_to_string(&mut settings)
            .unwrap();
        let s: serde_json::Value = serde_json::from_str(&settings).unwrap();
        assert_eq!(s["ytdlp.po_token"], "***");
    }

    /// DB-DG-10: `youtube.api_key`（および `apikey` 断片を含む設定キー）が
    /// `is_secret_setting` と `settings_json` で `"***"` へマスクされることを検証する（FR-97）。
    #[test]
    fn youtube_api_key_setting_is_masked() {
        assert!(is_secret_setting("youtube.api_key"));
        assert!(is_secret_setting("custom.apikey"));

        let dir = tempfile::tempdir().unwrap();
        let db = Db::connect(&dir.path().join("t.db")).unwrap();
        db.setting_set("youtube.api_key", "AIzaSyDIAG_SECRET_KEY")
            .unwrap();
        db.setting_set("ui.theme", "dark").unwrap();

        let resolver = YtDlpResolver::new(None);
        let ctx = DiagContext {
            db: &db,
            ytdlp: &resolver,
            log_dir: None,
            data_dir: None,
            config_dir: None,
            home_dir: None,
            windowing: "other",
            runtime_version: "test",
        };
        let m = Masker::from_context(&ctx);
        let json = settings_json(&ctx, &m).unwrap();
        assert!(!json.contains("AIzaSyDIAG_SECRET_KEY"), "{json}");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["youtube.api_key"], "***");
        assert_eq!(v["ui.theme"], "dark");
    }

    /// DPAPI 接頭辞付きの値が非秘匿キーに混入しても `settings_json` で `"***"` へマスクされ、
    /// `environment_json` には復号不能キー名のみが含まれることを検証する（Issue #515）。
    #[tokio::test]
    async fn diag_masks_dpapi_prefix_and_reports_only_unreadable_key_names() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("diag_dpapi.db");
        let corrupt_cipher = format!(
            "{}CORRUPT_CIPHER_MATERIAL",
            crate::util::dpapi::DPAPI_PREFIX
        );
        let misc_cipher = format!("{}MISC_CIPHER_MATERIAL", crate::util::dpapi::DPAPI_PREFIX);

        {
            let db = Db::connect(&db_path).unwrap();
            db.setting_set("custom.misc_setting", &misc_cipher).unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('youtube.api_key', ?1)",
                [&corrupt_cipher],
            )
            .unwrap();
        }

        let db = Db::connect(&db_path).unwrap();
        let resolver = YtDlpResolver::new(None);
        let ctx = DiagContext {
            db: &db,
            ytdlp: &resolver,
            log_dir: None,
            data_dir: None,
            config_dir: None,
            home_dir: None,
            windowing: "other",
            runtime_version: "test",
        };
        let m = Masker::from_context(&ctx);

        let settings = settings_json(&ctx, &m).unwrap();
        assert!(!settings.contains(&corrupt_cipher), "{settings}");
        assert!(!settings.contains(&misc_cipher), "{settings}");
        let sv: serde_json::Value = serde_json::from_str(&settings).unwrap();
        assert_eq!(sv["youtube.api_key"], "***");
        assert_eq!(sv["custom.misc_setting"], "***");

        let env = environment_json(&ctx, &m).await.unwrap();
        assert!(!env.contains("CORRUPT_CIPHER_MATERIAL"), "{env}");
        let ev: serde_json::Value = serde_json::from_str(&env).unwrap();
        assert_eq!(
            ev["unreadableSecretSettings"],
            serde_json::json!(["youtube.api_key"])
        );
    }

    /// DB-DG-11: `X-Goog-Api-Key` / `x-api-key` が HTTP ヘッダ・JSON・クエリ文字列表現の
    /// いずれでも `Masker::mask` により `"***"` へマスクされることを検証する（FR-97）。
    #[test]
    fn mask_api_key_headers_json_and_query() {
        let m = masker_with(&[]);
        let raw = concat!(
            "X-Goog-Api-Key: AIzaSyHEADER_SECRET_1\n",
            "x-api-key: AIzaSyHEADER_SECRET_2\n",
            "{\"x-goog-api-key\": \"AIzaSyJSON_SECRET_1\", \"x-api-key\": \"AIzaSyJSON_SECRET_2\"}\n",
            "GET https://example.test/v?part=id&key=AIzaSyQUERY_SECRET_1&x-goog-api-key=AIzaSyQUERY_SECRET_2\n",
        );
        let masked = m.mask(raw);
        for leaked in [
            "AIzaSyHEADER_SECRET_1",
            "AIzaSyHEADER_SECRET_2",
            "AIzaSyJSON_SECRET_1",
            "AIzaSyJSON_SECRET_2",
            "AIzaSyQUERY_SECRET_1",
            "AIzaSyQUERY_SECRET_2",
        ] {
            assert!(!masked.contains(leaked), "leaked {leaked} in:\n{masked}");
        }
        assert!(masked.contains("X-Goog-Api-Key: ***"), "{masked}");
        assert!(masked.contains("x-api-key: ***"), "{masked}");
        assert!(masked.contains(r#""x-goog-api-key": "***""#), "{masked}");
        assert!(masked.contains(r#""x-api-key": "***""#), "{masked}");
        assert!(masked.contains("key=***"), "{masked}");
        assert!(masked.contains("x-goog-api-key=***"), "{masked}");
    }

    /// A-3: タイムスタンプ付き構造化ログ・単独 Bearer/AIza トークン・`re_json` との干渉検証。
    #[test]
    fn mask_timestamped_structured_logs_bearer_aiza_and_json_interaction() {
        let m = masker_with(&[]);
        let aiza = format!("{}{}", "AIzaSy", "012345678901234567890123456789012");
        let sec_jwt = format!("{}{}", "sec_jwt.", "tok/1+2=");
        let raw_jwt = format!("{}{}", "eyJhbGciOi.", "payload.sig_99+a/b=");
        let json_sec = format!("{}{}", "json_", "sec");
        let inner_sec = format!("{}{}", "inner_", "sec");
        let bearer_word = "Bearer";
        let log = format!(
            "2026-12-09T09:00:00Z  WARN ytb_core::ytapi: Authorization: {bearer_word} {sec_jwt} status=401\n\
             2026-12-09T09:00:01Z  WARN ytb_core::ytapi: X-Goog-Api-Key: {aiza} method=GET\n\
             2026-12-09T09:00:02Z DEBUG http: Cookie: SID=abc; HSID=def status=200\n\
             2026-12-09T09:00:03Z ERROR auth: rejected {bearer_word} {raw_jwt} from peer\n\
             2026-12-09T09:00:04Z ERROR ytapi: raw key {aiza} leaked in msg\n\
             2026-12-09T09:00:05Z DEBUG json: {{\"authorization\": \"{bearer_word} {json_sec}\", \"detail\": \"Authorization: {bearer_word} {inner_sec}\", \"key_text\": \"{aiza}\", \"keep\": \"visible\"}} after=ok\n"
        );
        let out = m.mask(&log);
        for leaked in [
            sec_jwt.as_str(),
            aiza.as_str(),
            "SID=abc",
            "HSID=def",
            raw_jwt.as_str(),
            json_sec.as_str(),
            inner_sec.as_str(),
        ] {
            assert!(!out.contains(leaked), "leaked {leaked} in:\n{out}");
        }
        assert!(
            out.contains("Authorization: Bearer *** status=401"),
            "{out}"
        );
        assert!(out.contains("X-Goog-Api-Key: *** method=GET"), "{out}");
        assert!(out.contains("Cookie: *** status=200"), "{out}");
        assert!(out.contains("rejected Bearer *** from peer"), "{out}");
        assert!(out.contains("raw key *** leaked in msg"), "{out}");
        assert!(
            out.contains(
                r#"{"authorization": "***", "detail": "Authorization: Bearer ***", "key_text": "***", "keep": "visible"} after=ok"#
            ),
            "{out}"
        );
    }

    /// 非 Bearer/Basic の Authorization スキーム・引用符付き Cookie 値・JSON `"set-cookie"` のマスク検証。
    #[test]
    fn mask_non_bearer_auth_quoted_cookie_and_json_set_cookie() {
        let m = masker_with(&[]);
        let sapi_secret = format!("{}_{}", "1700000000", "sapisid_secret_hash");
        let sapi_1p = format!("{}_{}", "1700000001", "sapisid1p_secret_hash");
        let tok_secret = format!("{}_{}", "tok", "non_bearer_secret");
        let api_secret = format!("{}_{}", "ak", "header_secret");
        let digest_resp = format!("{}{}", "6629fae49393", "a05397450978507c4ef1");
        let sid_secret = format!("{}_{}", "sid", "quoted_cookie_secret");
        let sapi_cookie = format!("{}_{}", "sapi", "quoted_cookie_secret");
        let set_cookie_sid = format!("{}_{}", "setcookie", "json_secret");

        let log = format!(
            "2026-12-09T09:10:00Z WARN auth: Authorization: SAPISIDHASH {sapi_secret} SAPISID1PHASH {sapi_1p} status=403\n\
             2026-12-09T09:10:01Z WARN auth: Authorization: Token {tok_secret} status=403\n\
             2026-12-09T09:10:02Z WARN auth: Authorization: ApiKey {api_secret} method=POST\n\
             2026-12-09T09:10:03Z WARN auth: Authorization: Digest username=\"Mufasa\", realm=\"test\", response=\"{digest_resp}\" status=401\n\
             2026-12-09T09:10:04Z DEBUG http: Cookie: PREF=\"f1=50000000\"; SID={sid_secret}; SAPISID={sapi_cookie} status=200\n\
             2026-12-09T09:10:05Z DEBUG http: {{\"set-cookie\": \"SID={set_cookie_sid}; HttpOnly\", \"keep\": \"visible\"}}\n"
        );
        let out = m.mask(&log);
        for leaked in [
            sapi_secret.as_str(),
            sapi_1p.as_str(),
            tok_secret.as_str(),
            api_secret.as_str(),
            digest_resp.as_str(),
            "Mufasa",
            "f1=50000000",
            sid_secret.as_str(),
            sapi_cookie.as_str(),
            set_cookie_sid.as_str(),
        ] {
            assert!(!out.contains(leaked), "leaked {leaked} in:\n{out}");
        }
        assert!(
            out.contains("Authorization: SAPISIDHASH *** status=403"),
            "{out}"
        );
        assert!(out.contains("Authorization: Token *** status=403"), "{out}");
        assert!(
            out.contains("Authorization: ApiKey *** method=POST"),
            "{out}"
        );
        assert!(
            out.contains("Authorization: Digest *** status=401"),
            "{out}"
        );
        assert!(out.contains("Cookie: *** status=200"), "{out}");
        assert!(
            out.contains(r#"{"set-cookie": "***", "keep": "visible"}"#),
            "{out}"
        );
    }

    #[test]
    fn masker_zero_match_passthrough_and_runtime_assembled_key_mask() {
        let m = masker_with(&[(r"C:\Users\alice\AppData\Local\ytb", "<DATA_DIR>")]);
        let clean = "2026-12-17T00:00:00Z INFO playback started video_id=dQw4w9WgXcQ";
        assert_eq!(m.mask(clean), clean);

        let fake_key = format!("AIza{}", "0123456789abcdefghijklmnop_qrstuvwx");
        let dirty = format!(
            "dir=C:/Users/alice/AppData/Local/ytb/db key={fake_key} https://ex.test/v?sig=abc123"
        );
        let masked = m.mask(&dirty);
        assert!(masked.contains("<DATA_DIR>/db"), "{masked}");
        assert!(!masked.contains(&fake_key), "{masked}");
        assert!(!masked.contains("abc123"), "{masked}");
    }

    /// CR-07: 空白を含む Windows ユーザー名を丸ごとマスクし、Windows 絶対パスの
    /// `known_paths` のみ大文字小文字を区別せず置換する（Unix パスは区別を維持）。
    #[test]
    fn cr07_mask_windows_username_with_spaces_and_case_insensitive_known_paths() {
        let m = masker_with(&[
            (r"C:\Users\Alice Smith\AppData\Local\ytb", "<DATA_DIR>"),
            ("/home/Alice", "<HOME>"),
        ]);

        let win_known = m.mask("db=c:/users/alice smith/appdata/local/ytb/data.db");
        assert_eq!(win_known, "db=<DATA_DIR>/data.db");

        let win_space = m.mask(r"p=D:\Users\Bob Jones\Downloads\video.mp4");
        assert_eq!(win_space, r"p=D:\Users\***\Downloads\video.mp4");

        let win_crlf = m.mask("p=C:\\Users\\Carol White\r\nnext line");
        assert_eq!(win_crlf, "p=C:\\Users\\***\r\nnext line");

        let unix_exact = m.mask("cfg=/home/Alice/.config/ytb");
        assert_eq!(unix_exact, "cfg=<HOME>/.config/ytb");

        let unix_diff_case = m.mask("cfg=/home/alice/.config/ytb");
        assert!(!unix_diff_case.contains("<HOME>"), "{unix_diff_case}");
        assert_eq!(unix_diff_case, "cfg=/home/***/.config/ytb");
    }

    /// `mpv.extra_args` の診断マスクで、まず全体へ秘匿情報マスク（空白跨ぎの未引用
    /// `Authorization: Bearer` 等を含む）を適用したうえで、`split_extra_args` 準拠の
    /// 引数境界・引用符・空白区切りを保持して後続オプションを残し、空白を含む引用済みパスを
    /// 伏せ字化することを検証する。
    #[test]
    fn settings_json_masks_mpv_extra_args_per_token() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::connect(&dir.path().join("diag_extra_args.db")).unwrap();
        let auth_hdr = format!("{}{}", "Author", "ization");
        let bearer_word = format!("{}{}", "Bea", "rer");
        let fake_token = format!("{}_{}", "extra_tok", "0123456789abcdef");
        let raw_extra_args = format!(
            "{} {} {} {}",
            format_args!("--http-header-fields={auth_hdr}: {bearer_word} {fake_token}"),
            r"--screenshot-directory=C:\Users\Public  --volume=60",
            r#"--icc-profile="C:\Users\Jane Doe\foo.icc""#,
            r"--script-opts=ytdl_hook-ytdl_path=C:\O'Brien\yt-dlp.exe",
        );
        db.setting_set("mpv.extra_args", &raw_extra_args).unwrap();

        let resolver = YtDlpResolver::new(None);
        let ctx = DiagContext {
            db: &db,
            ytdlp: &resolver,
            log_dir: None,
            data_dir: None,
            config_dir: None,
            home_dir: None,
            windowing: "other",
            runtime_version: "test",
        };
        let m = Masker::from_context(&ctx);
        let json = settings_json(&ctx, &m).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let actual = v["mpv.extra_args"].as_str().unwrap();
        assert!(!actual.contains(&fake_token), "token leaked: {actual}");
        let expected = format!(
            "{} {} {} {}",
            format_args!("--http-header-fields={auth_hdr}: {bearer_word} ***"),
            r"--screenshot-directory=C:\Users\***  --volume=60",
            r#"--icc-profile="C:\Users\***\foo.icc""#,
            r"--script-opts=ytdl_hook-ytdl_path=C:\O'Brien\yt-dlp.exe",
        );
        assert_eq!(actual, expected);
    }

    /// DB-DG-12: Twitch OAuth 関連のヘッダ（`Client-Id` / `Authorization`）、`oauth:<token>`、
    /// JSON・クエリ断片、および `settings.json` / 診断 zip 全体で秘密値が漏れないことを検証する（Issue #674）。
    #[tokio::test]
    async fn db_dg_12_twitch_oauth_secrets_masked_in_text_settings_and_zip() {
        let cid = ["twcid_", "diag_987654"].concat();
        let acc = ["twacc_", "diag_secret_tok"].concat();
        let ref_t = ["twref_", "diag_secret_tok"].concat();
        let dev = ["twdev_", "diag_code_111"].concat();
        let usr = ["TWUS-", "diag22"].concat();
        let irc_tok = ["twirc_", "diag_pass_333"].concat();

        let m = masker_with(&[]);
        let raw = format!(
            "Client-Id: {cid}\n\
             Authorization: Bearer {acc}\n\
             PASS oauth:{irc_tok}\n\
             {{\"client_id\": \"{cid}\", \"device_code\": \"{dev}\", \"user_code\": \"{usr}\", \"access_token\": \"{acc}\", \"refresh_token\": \"{ref_t}\"}}\n\
             https://id.twitch.tv/oauth2/token?client_id={cid}&device_code={dev}&user_code={usr}\n"
        );
        let masked = m.mask(&raw);
        for leaked in [&cid, &acc, &ref_t, &dev, &usr, &irc_tok] {
            assert!(!masked.contains(leaked), "leaked {leaked} in:\n{masked}");
        }
        assert!(masked.contains("Client-Id: ***"), "{masked}");
        assert!(masked.contains("Authorization: Bearer ***"), "{masked}");
        assert!(masked.contains("PASS oauth:***"), "{masked}");
        assert!(masked.contains(r#""client_id": "***""#), "{masked}");
        assert!(masked.contains(r#""device_code": "***""#), "{masked}");
        assert!(masked.contains(r#""user_code": "***""#), "{masked}");

        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(log_dir.join("yt-browser.log.2026-12-26"), &raw).unwrap();

        let db = Db::connect(&dir.path().join("tw_diag.db")).unwrap();
        db.setting_set("twitch.client_id", &cid).unwrap();
        db.setting_set("twitch.access_token", &acc).unwrap();
        db.setting_set("twitch.refresh_token", &ref_t).unwrap();
        db.setting_set("twitch.token_expires_at", "1900000000")
            .unwrap();
        db.setting_set("twitch.user_id", "777888").unwrap();
        db.setting_set("twitch.user_login", "diag_tw_user").unwrap();
        db.setting_set("ui.theme", "dark").unwrap();

        let zip_path = dir.path().join("diag.zip");
        let resolver = YtDlpResolver::new(None);
        let ctx = DiagContext {
            db: &db,
            ytdlp: &resolver,
            log_dir: Some(log_dir),
            data_dir: None,
            config_dir: None,
            home_dir: None,
            windowing: "other",
            runtime_version: "test",
        };
        export_bundle(&zip_path, &ctx).await.unwrap();

        let file = std::fs::File::open(&zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let mut text = String::new();
            std::io::Read::read_to_string(&mut entry, &mut text).unwrap();
            for leaked in [
                cid.as_str(),
                acc.as_str(),
                ref_t.as_str(),
                dev.as_str(),
                usr.as_str(),
                irc_tok.as_str(),
                "diag_tw_user",
                "777888",
            ] {
                assert!(
                    !text.contains(leaked),
                    "entry {:?} leaked {leaked}:\n{text}",
                    entry.name()
                );
            }
        }
        let mut settings_text = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("settings.json").unwrap(),
            &mut settings_text,
        )
        .unwrap();
        let sv: serde_json::Value = serde_json::from_str(&settings_text).unwrap();
        for k in [
            "twitch.client_id",
            "twitch.access_token",
            "twitch.refresh_token",
            "twitch.token_expires_at",
            "twitch.user_id",
            "twitch.user_login",
        ] {
            assert_eq!(sv[k], "***", "{k} must be masked");
        }
        assert_eq!(sv["ui.theme"], "dark");
    }

    /// DB-DG-13: `collect_logs` が `yt-browser-panic.log` / `.1` を収集し、無関係ファイルは除外する。
    #[test]
    fn collect_logs_includes_panic_logs_and_excludes_unrelated() {
        let dir = tempfile::tempdir().unwrap();
        for (i, name) in [
            "yt-browser.log.2026-12-28",
            "yt-browser-panic.log.1",
            "yt-browser-panic.log",
        ]
        .iter()
        .enumerate()
        {
            let p = dir.path().join(name);
            std::fs::write(&p, format!("entry{i}")).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(200 + i as u64))
                .unwrap();
        }
        std::fs::write(dir.path().join("yt-browser-panic.log.tmp"), "skip").unwrap();
        std::fs::write(dir.path().join("mpv-1-1-1.log"), "mpv").unwrap();

        let logs = collect_logs(Some(dir.path()));
        let names: Vec<&str> = logs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "yt-browser-panic.log",
                "yt-browser-panic.log.1",
                "yt-browser.log.2026-12-28",
            ]
        );
    }

    /// DB-DG-14: 日次アプリログが `LOG_KEEP` 件を超えてもパニックログ（`.log` / `.1`）は追い出されない。
    #[test]
    fn collect_logs_retains_panic_logs_beyond_app_log_limit() {
        let dir = tempfile::tempdir().unwrap();
        for (i, name) in ["yt-browser-panic.log.1", "yt-browser-panic.log"]
            .iter()
            .enumerate()
        {
            let p = dir.path().join(name);
            std::fs::write(&p, format!("panic{i}")).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(10 + i as u64))
                .unwrap();
        }
        for i in 0..(LOG_KEEP + 2) {
            let p = dir.path().join(format!("yt-browser.log.2026-12-{i:02}"));
            std::fs::write(&p, format!("app{i}")).unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(100 + i as u64))
                .unwrap();
        }

        let logs = collect_logs(Some(dir.path()));
        let names: Vec<&str> = logs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names.len(), LOG_KEEP + 2);
        assert!(names.contains(&"yt-browser-panic.log"));
        assert!(names.contains(&"yt-browser-panic.log.1"));
        assert!(!names.contains(&"yt-browser.log.2026-12-00"));
        assert!(!names.contains(&"yt-browser.log.2026-12-01"));
    }

    /// DB-DG-15: `Masker::mask` が Debug エスケープ引用符 JSON（内部 `\\\"`・末尾 `\\\\\"` を含む）と
    /// ドット区切り機微設定キー（`"twitch.access_token"` 等）を伏せ字化する。
    #[test]
    fn masker_redacts_debug_escaped_json_and_dotted_setting_keys() {
        let masker = Masker::new(&[]);
        let dbg_tok = format!("{}{}", "dmask_at_", "1122");
        let dbg_ref = format!("{}{}", "dmask_rt_", "3344");
        let dbg_sec_a = format!("{}{}", "dmask_sa_", "5566");
        let dbg_sec_b = format!("{}{}", "dmask_sb_", "7788");
        let dbg_bs = format!("{}{}", "dmask_bs_", "9900");
        let dbg_sig = format!("{}{}", "dmask_sg_", "2468");
        let dbg_xg = format!("{}{}", "dmask_xg_", "1357");
        let dot_tw = format!("{}{}", "dmask_tw_", "8642");
        let dot_po = format!("{}{}", "dmask_po_", "7531");
        let dot_yt = format!("{}{}", "dmask_yt_", "6420");
        let input = format!(
            concat!(
                r#"Err("HTTP 400: {{\"access_token\":\"{dbg_tok}\",\"refresh_token\":\"{dbg_ref}\","#,
                r#"\"client_secret\":\"{dbg_sec_a}\\\"{dbg_sec_b}\",\"secret\":\"{dbg_bs}\\\\\","#,
                r#"\"sig\":\"{dbg_sig}\",\"x-goog-api-key\": \"{dbg_xg}\"}}") "#,
                r#"{{"twitch.access_token": "{dot_tw}", "ytdlp.po_token": "{dot_po}", "#,
                r#""youtube.api_key": "{dot_yt}", "ui.theme": "dark"}}"#
            ),
            dbg_tok = dbg_tok,
            dbg_ref = dbg_ref,
            dbg_sec_a = dbg_sec_a,
            dbg_sec_b = dbg_sec_b,
            dbg_bs = dbg_bs,
            dbg_sig = dbg_sig,
            dbg_xg = dbg_xg,
            dot_tw = dot_tw,
            dot_po = dot_po,
            dot_yt = dot_yt,
        );
        let masked = masker.mask(&input);
        for leaked in [
            dbg_tok.as_str(),
            dbg_ref.as_str(),
            dbg_sec_a.as_str(),
            dbg_sec_b.as_str(),
            dbg_bs.as_str(),
            dbg_sig.as_str(),
            dbg_xg.as_str(),
            dot_tw.as_str(),
            dot_po.as_str(),
            dot_yt.as_str(),
        ] {
            assert!(!masked.contains(leaked), "leaked {leaked}: {masked}");
        }
        assert!(masked.contains(r#""ui.theme": "dark""#), "{masked}");
    }
}
