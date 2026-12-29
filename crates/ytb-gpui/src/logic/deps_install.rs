//! 管理下 `yt-dlp` / `deno` 導入 UI の純粋状態ロジック（GPUI 非依存・単体テスト対象）。

use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use ytb_core::deps::managed::{
    InstallCancel, ManagedInstallError, ManagedInstallEvent, ManagedInstallPhase, ManagedTool,
};

/// 導入イベント用有界チャネル容量。
/// `Phase` は上限に余裕を残して確実配送し、高頻度の `Progress` は単一スロットへ上書き合流する。
pub const INSTALL_EVENT_CHANNEL_CAPACITY: usize = 64;

const MAX_ERROR_MESSAGE_CHARS: usize = 240;

/// UI 表示向けのエラー分類。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedInstallErrorKind {
    ReplaceBusy,
    Cancelled,
    AlreadyInProgress,
    ChecksumMismatch,
    NetworkOrHttp,
    UnsupportedPlatform,
    InvalidPayload,
    Other,
}

impl ManagedInstallErrorKind {
    /// `ManagedInstallError` を表示分類へ写像する。
    pub fn from_error(err: &ManagedInstallError) -> Self {
        match err {
            ManagedInstallError::ReplaceBusy { .. } => Self::ReplaceBusy,
            ManagedInstallError::Cancelled => Self::Cancelled,
            ManagedInstallError::AlreadyInProgress(_) => Self::AlreadyInProgress,
            ManagedInstallError::ChecksumMismatch { .. } => Self::ChecksumMismatch,
            ManagedInstallError::DisallowedUrl(_)
            | ManagedInstallError::TooManyRedirects(_)
            | ManagedInstallError::MissingRedirectLocation
            | ManagedInstallError::Http(_)
            | ManagedInstallError::HttpStatus(_)
            | ManagedInstallError::ResponseTooLarge { .. } => Self::NetworkOrHttp,
            ManagedInstallError::UnsupportedPlatform(_) => Self::UnsupportedPlatform,
            ManagedInstallError::InvalidChecksum(_)
            | ManagedInstallError::ChecksumMissing(_)
            | ManagedInstallError::InvalidArchive(_)
            | ManagedInstallError::UnsafeArchiveEntry(_)
            | ManagedInstallError::UnexpectedArchiveEntry(_)
            | ManagedInstallError::MissingArchiveEntry(_)
            | ManagedInstallError::ExtractedTooLarge { .. } => Self::InvalidPayload,
            ManagedInstallError::Io(_) => Self::Other,
        }
    }

    /// 分類に対応する i18n キーを返す。
    pub fn i18n_key(self) -> &'static str {
        match self {
            Self::ReplaceBusy => "deps.install.error.replaceBusy",
            Self::Cancelled => "deps.install.cancelled",
            Self::AlreadyInProgress => "deps.install.error.alreadyInProgress",
            Self::ChecksumMismatch => "deps.install.error.checksumMismatch",
            Self::NetworkOrHttp => "deps.install.error.network",
            Self::UnsupportedPlatform => "deps.install.error.unsupportedPlatform",
            Self::InvalidPayload => "deps.install.error.invalidPayload",
            Self::Other => "deps.install.error.other",
        }
    }
}

/// ツール単位の導入 UI 状態。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolInstallState {
    #[default]
    Idle,
    Running {
        phase: ManagedInstallPhase,
        downloaded: u64,
        total: Option<u64>,
        cancel_requested: bool,
    },
    Failed {
        kind: ManagedInstallErrorKind,
        message: String,
    },
}

/// `yt-dlp` / `deno` の管理導入状態と排他ガード。
///
/// 同一ツールだけでなくツール間の同時導入も 1 件に制限し、ボタン連打や帯域競合を防ぐ。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DepsInstallState {
    yt_dlp: ToolInstallState,
    deno: ToolInstallState,
}

impl DepsInstallState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tool_state(&self, tool: ManagedTool) -> &ToolInstallState {
        match tool {
            ManagedTool::YtDlp => &self.yt_dlp,
            ManagedTool::Deno => &self.deno,
        }
    }

    fn tool_state_mut(&mut self, tool: ManagedTool) -> &mut ToolInstallState {
        match tool {
            ManagedTool::YtDlp => &mut self.yt_dlp,
            ManagedTool::Deno => &mut self.deno,
        }
    }

    pub fn is_running(&self, tool: ManagedTool) -> bool {
        matches!(self.tool_state(tool), ToolInstallState::Running { .. })
    }

    pub fn is_any_running(&self) -> bool {
        self.active_tool().is_some()
    }

    pub fn active_tool(&self) -> Option<ManagedTool> {
        if matches!(self.yt_dlp, ToolInstallState::Running { .. }) {
            Some(ManagedTool::YtDlp)
        } else if matches!(self.deno, ToolInstallState::Running { .. }) {
            Some(ManagedTool::Deno)
        } else {
            None
        }
    }

    pub fn can_start(&self, _tool: ManagedTool) -> bool {
        !self.is_any_running()
    }

    #[cfg(test)]
    pub fn is_cancel_requested(&self, tool: ManagedTool) -> bool {
        matches!(
            self.tool_state(tool),
            ToolInstallState::Running {
                cancel_requested: true,
                ..
            }
        )
    }

    /// 導入を開始できる場合のみ `Running` へ遷移し `true` を返す。
    pub fn begin(&mut self, tool: ManagedTool) -> bool {
        if !self.can_start(tool) {
            return false;
        }
        *self.tool_state_mut(tool) = ToolInstallState::Running {
            phase: ManagedInstallPhase::FetchingChecksum,
            downloaded: 0,
            total: None,
            cancel_requested: false,
        };
        true
    }

    /// 受信したイベントを実行中ツールへ反映する。待機中または別ツールの遅延イベントは無視する。
    pub fn apply_event(&mut self, event: &ManagedInstallEvent) {
        match event {
            ManagedInstallEvent::Phase { tool, phase } => {
                if let ToolInstallState::Running { phase: cur, .. } = self.tool_state_mut(*tool) {
                    *cur = *phase;
                }
            }
            ManagedInstallEvent::Progress {
                tool,
                downloaded,
                total,
            } => {
                if let ToolInstallState::Running {
                    downloaded: cur_dl,
                    total: cur_total,
                    ..
                } = self.tool_state_mut(*tool)
                {
                    *cur_dl = *downloaded;
                    *cur_total = *total;
                }
            }
            ManagedInstallEvent::Completed { tool, .. } => {
                self.finish_ok(*tool);
            }
            ManagedInstallEvent::Failed { tool, error } => {
                if matches!(self.tool_state(*tool), ToolInstallState::Running { .. }) {
                    self.finish_err(*tool, ManagedInstallErrorKind::Other, error);
                }
            }
        }
    }

    /// キャンセル要求を記録する。実行中かつ未要求の場合のみ `true` を返す。
    pub fn request_cancel(&mut self, tool: ManagedTool) -> bool {
        if let ToolInstallState::Running {
            cancel_requested, ..
        } = self.tool_state_mut(tool)
        {
            if !*cancel_requested {
                *cancel_requested = true;
                return true;
            }
        }
        false
    }

    /// 導入成功後に待機状態へ戻す（直前のエラー表示も消去する）。
    pub fn finish_ok(&mut self, tool: ManagedTool) {
        *self.tool_state_mut(tool) = ToolInstallState::Idle;
    }

    /// 導入失敗・キャンセルを反映する。キャンセル時は赤い失敗表示を残さず待機状態へ戻す。
    pub fn finish_err(&mut self, tool: ManagedTool, kind: ManagedInstallErrorKind, raw_msg: &str) {
        if kind == ManagedInstallErrorKind::Cancelled {
            *self.tool_state_mut(tool) = ToolInstallState::Idle;
        } else {
            *self.tool_state_mut(tool) = ToolInstallState::Failed {
                kind,
                message: sanitize_error_message(raw_msg),
            };
        }
    }
}

/// 導入段階に対応する i18n キーを返す。
pub fn phase_label_key(phase: ManagedInstallPhase) -> &'static str {
    match phase {
        ManagedInstallPhase::FetchingChecksum => "deps.install.phase.checksum",
        ManagedInstallPhase::Downloading => "deps.install.phase.downloading",
        ManagedInstallPhase::Verifying => "deps.install.phase.verifying",
        ManagedInstallPhase::Extracting => "deps.install.phase.extracting",
        ManagedInstallPhase::Installing => "deps.install.phase.installing",
    }
}

/// ダウンロード進捗を人間可読な MiB 表記へ整形する。
pub fn format_download_progress(downloaded: u64, total: Option<u64>) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    let dl = downloaded as f64 / MIB;
    match total {
        Some(tot) if tot > 0 => format!("{dl:.1} / {:.1} MiB", tot as f64 / MIB),
        _ => format!("{dl:.1} MiB"),
    }
}

/// `DepStatus.name` から対応する `ManagedTool` を引く。
pub fn managed_tool_for_dep_name(name: &str) -> Option<ManagedTool> {
    match name {
        "yt-dlp" => Some(ManagedTool::YtDlp),
        "deno" => Some(ManagedTool::Deno),
        _ => None,
    }
}

/// エラー表示文字列から URL の認証情報・クエリ・フラグメントを除去し、長さを制限する。
pub fn sanitize_error_message(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = find_http_scheme(rest) {
        out.push_str(&rest[..pos]);
        let after_scheme_start = &rest[pos..];
        let scheme_len = if after_scheme_start.starts_with("https://") {
            "https://".len()
        } else {
            "http://".len()
        };
        let url_end = after_scheme_start
            .find(is_url_delimiter)
            .unwrap_or(after_scheme_start.len());
        let url = &after_scheme_start[..url_end];
        let after_scheme = &url[scheme_len..];
        // クエリ・フラグメントより前の authority 部分に `@` があれば認証情報を伏せる
        let path_or_query_start = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..path_or_query_start];
        let host = match authority.rfind('@') {
            Some(at) => &authority[at + 1..],
            None => authority,
        };
        let rest_url = &after_scheme[path_or_query_start..];
        let sanitized_path = match rest_url.find(['?', '#']) {
            Some(qf) => &rest_url[..qf],
            None => rest_url,
        };
        out.push_str(&url[..scheme_len]);
        out.push_str(host);
        out.push_str(sanitized_path);
        rest = &after_scheme_start[url_end..];
    }
    out.push_str(rest);

    let trimmed = out.trim();
    if trimmed.chars().count() > MAX_ERROR_MESSAGE_CHARS {
        let mut s: String = trimmed.chars().take(MAX_ERROR_MESSAGE_CHARS).collect();
        s.push_str("...");
        s
    } else {
        trimmed.to_string()
    }
}

fn find_http_scheme(text: &str) -> Option<usize> {
    let https = text.find("https://");
    let http = text.find("http://");
    match (https, http) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn is_url_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            ')' | '）' | ']' | '}' | '"' | '\'' | '>' | '、' | '。' | '」' | '』' | ','
        )
}

/// 上位解決元により管理ディレクトリが遮蔽されている理由。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ManagedToolOverride {
    #[default]
    None,
    /// 設定キー（`ytdlp.path` / `deno.path`）による明示パス指定。
    Setting(&'static str),
    /// 同梱バイナリ（`yt-dlp`）の優先。
    Bundled,
}

impl ManagedToolOverride {
    pub fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// 各管理ツールに対する上位解決元の遮蔽状態。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ManagedToolOverrides {
    pub yt_dlp: ManagedToolOverride,
    pub deno: ManagedToolOverride,
}

impl ManagedToolOverrides {
    pub fn for_tool(self, tool: ManagedTool) -> ManagedToolOverride {
        match tool {
            ManagedTool::YtDlp => self.yt_dlp,
            ManagedTool::Deno => self.deno,
        }
    }
}

/// 明示パス設定が `managed_bin_dir` 内の管理ツール実体を遮蔽しているか判定する。
pub fn setting_overrides_managed(
    tool: ManagedTool,
    setting: Option<&str>,
    managed_bin_dir: &Path,
) -> bool {
    let Some(trimmed) = setting.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    !is_managed_tool_path(tool, Path::new(trimmed), managed_bin_dir)
}

/// 候補パスが `managed_bin_dir` 内の対象管理ツール実体と一致するかを判定する。
///
/// 文字列前方一致やディレクトリ配下判定ではなく、`tool.installed_path(managed_bin_dir)` と
/// パス要素単位で正規化後の完全一致を比較し、別名ファイルや任意子孫、`..` による脱出、相対パスを拒否する。
pub fn is_managed_tool_path(tool: ManagedTool, candidate: &Path, managed_bin_dir: &Path) -> bool {
    let expected = tool.installed_path(managed_bin_dir);
    is_managed_tool_path_str(
        &candidate.to_string_lossy(),
        &expected.to_string_lossy(),
        cfg!(windows),
    )
}

fn is_managed_tool_path_str(candidate: &str, expected: &str, windows_rules: bool) -> bool {
    let Some((c_root, c_parts)) = normalize_lexical(candidate, windows_rules) else {
        return false;
    };
    let Some((e_root, e_parts)) = normalize_lexical(expected, windows_rules) else {
        return false;
    };
    if c_root.is_empty() || e_root.is_empty() {
        return false;
    }
    if windows_rules && (c_root == "\\" || e_root == "\\") {
        return false;
    }
    c_root == e_root && !e_parts.is_empty() && c_parts == e_parts
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn normalize_lexical(raw: &str, windows_rules: bool) -> Option<(String, Vec<String>)> {
    if raw.is_empty() {
        return None;
    }
    if windows_rules {
        normalize_windows_lexical(raw)
    } else {
        normalize_posix_lexical(raw)
    }
}

fn normalize_windows_lexical(raw: &str) -> Option<(String, Vec<String>)> {
    let replaced = raw.replace('/', "\\");
    let s = if let Some(unc) = strip_ascii_prefix_ignore_case(&replaced, r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = replaced.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        replaced
    };

    let bytes = s.as_bytes();
    let (root, remainder) = if let Some(rest) = s.strip_prefix(r"\\") {
        let mut iter = rest.splitn(3, '\\');
        let server = iter.next().filter(|v| !v.is_empty())?;
        let share = iter.next().filter(|v| !v.is_empty())?;
        let tail = iter.next().unwrap_or("");
        (
            format!(r"\\{}\{}", server.to_lowercase(), share.to_lowercase()),
            tail,
        )
    } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        // `C:foo` のようなドライブ相対パスは誤認を避けるため拒否する
        if bytes.len() < 3 || bytes[2] != b'\\' {
            return None;
        }
        (
            format!("{}:\\", (bytes[0] as char).to_ascii_lowercase()),
            &s[3..],
        )
    } else if let Some(tail) = s.strip_prefix('\\') {
        ("\\".to_string(), tail)
    } else {
        (String::new(), s.as_str())
    };

    let mut parts = Vec::new();
    for seg in remainder.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop()?;
            continue;
        }
        parts.push(seg.to_lowercase());
    }
    Some((root, parts))
}

fn normalize_posix_lexical(raw: &str) -> Option<(String, Vec<String>)> {
    let (root, remainder) = if let Some(tail) = raw.strip_prefix('/') {
        ("/".to_string(), tail)
    } else {
        (String::new(), raw)
    };
    let mut parts = Vec::new();
    for seg in remainder.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            parts.pop()?;
            continue;
        }
        parts.push(seg.to_string());
    }
    Some((root, parts))
}

#[derive(Default)]
struct ProgressSlot {
    latest: Option<ManagedInstallEvent>,
    queued: bool,
}

/// 導入イベント送出側。`Phase` は有界チャネルへそのまま送り、`Progress` は単一スロットへ合流する。
/// 受信側が破棄されていた場合は `cancel` を発火して背景タスクを停止させる。
pub struct InstallEventProducer {
    tx: mpsc::Sender<ManagedInstallEvent>,
    progress: Arc<Mutex<ProgressSlot>>,
    cancel: InstallCancel,
}

impl InstallEventProducer {
    pub fn send(&self, event: ManagedInstallEvent) {
        match event {
            ManagedInstallEvent::Phase { .. } => {
                if let Err(mpsc::error::TrySendError::Closed(_)) = self.tx.try_send(event) {
                    self.cancel.cancel();
                }
            }
            ManagedInstallEvent::Progress { .. } => {
                let should_wake = {
                    let mut slot = self.progress.lock().unwrap_or_else(|e| e.into_inner());
                    slot.latest = Some(event.clone());
                    if slot.queued {
                        false
                    } else {
                        slot.queued = true;
                        true
                    }
                };
                if should_wake {
                    if let Err(err) = self.tx.try_send(event) {
                        let mut slot = self.progress.lock().unwrap_or_else(|e| e.into_inner());
                        slot.queued = false;
                        if matches!(err, mpsc::error::TrySendError::Closed(_)) {
                            self.cancel.cancel();
                        }
                    }
                } else if self.tx.is_closed() {
                    self.cancel.cancel();
                }
            }
            ManagedInstallEvent::Completed { .. } | ManagedInstallEvent::Failed { .. } => {
                // 完了・失敗はタスク戻り値の型付き Result から反映するためここでは送らない
            }
        }
    }
}

/// 導入イベント受信側の補助。`Progress` 受信時に最新の合流値を取り出す。
pub struct InstallEventConsumer {
    progress: Arc<Mutex<ProgressSlot>>,
}

impl InstallEventConsumer {
    pub fn resolve(&self, event: ManagedInstallEvent) -> ManagedInstallEvent {
        match event {
            ManagedInstallEvent::Progress { .. } => {
                let mut slot = self.progress.lock().unwrap_or_else(|e| e.into_inner());
                let latest = slot.latest.take();
                slot.queued = false;
                latest.unwrap_or(event)
            }
            other => other,
        }
    }
}

/// 有界チャネルと合流スロットの組を生成する。
pub fn install_event_channel(
    cancel: InstallCancel,
) -> (
    InstallEventProducer,
    InstallEventConsumer,
    mpsc::Receiver<ManagedInstallEvent>,
) {
    let (tx, rx) = mpsc::channel(INSTALL_EVENT_CHANNEL_CAPACITY);
    let progress = Arc::new(Mutex::new(ProgressSlot::default()));
    (
        InstallEventProducer {
            tx,
            progress: Arc::clone(&progress),
            cancel,
        },
        InstallEventConsumer { progress },
        rx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_machine_guards_same_and_concurrent_tools() {
        let mut st = DepsInstallState::new();
        assert!(st.can_start(ManagedTool::YtDlp));
        assert!(st.can_start(ManagedTool::Deno));
        assert!(st.begin(ManagedTool::YtDlp));
        assert!(!st.can_start(ManagedTool::YtDlp));
        assert!(!st.can_start(ManagedTool::Deno));
        assert!(!st.begin(ManagedTool::Deno));
        assert_eq!(st.active_tool(), Some(ManagedTool::YtDlp));

        st.apply_event(&ManagedInstallEvent::Phase {
            tool: ManagedTool::YtDlp,
            phase: ManagedInstallPhase::Downloading,
        });
        st.apply_event(&ManagedInstallEvent::Progress {
            tool: ManagedTool::YtDlp,
            downloaded: 3 * 1024 * 1024,
            total: Some(10 * 1024 * 1024),
        });
        // 別ツールの遅延イベントは無視する
        st.apply_event(&ManagedInstallEvent::Phase {
            tool: ManagedTool::Deno,
            phase: ManagedInstallPhase::Installing,
        });
        assert_eq!(st.tool_state(ManagedTool::Deno), &ToolInstallState::Idle);
        assert_eq!(
            st.tool_state(ManagedTool::YtDlp),
            &ToolInstallState::Running {
                phase: ManagedInstallPhase::Downloading,
                downloaded: 3 * 1024 * 1024,
                total: Some(10 * 1024 * 1024),
                cancel_requested: false,
            }
        );

        assert!(!st.request_cancel(ManagedTool::Deno));
        assert!(st.request_cancel(ManagedTool::YtDlp));
        assert!(!st.request_cancel(ManagedTool::YtDlp));
        assert!(st.is_cancel_requested(ManagedTool::YtDlp));

        st.finish_err(
            ManagedTool::YtDlp,
            ManagedInstallErrorKind::Cancelled,
            "cancelled",
        );
        assert_eq!(st.tool_state(ManagedTool::YtDlp), &ToolInstallState::Idle);
        assert!(st.can_start(ManagedTool::Deno));
    }

    #[test]
    fn finish_err_classifies_replace_busy_and_clears_on_ok() {
        let mut st = DepsInstallState::new();
        assert!(st.begin(ManagedTool::YtDlp));
        let busy_kind = ManagedInstallErrorKind::from_error(&ManagedInstallError::ReplaceBusy {
            path: r"C:\bin\yt-dlp.exe".to_string(),
        });
        assert_eq!(busy_kind, ManagedInstallErrorKind::ReplaceBusy);
        assert_eq!(busy_kind.i18n_key(), "deps.install.error.replaceBusy");
        st.finish_err(ManagedTool::YtDlp, busy_kind, "busy");
        assert_eq!(
            st.tool_state(ManagedTool::YtDlp),
            &ToolInstallState::Failed {
                kind: ManagedInstallErrorKind::ReplaceBusy,
                message: "busy".to_string(),
            }
        );
        assert!(st.begin(ManagedTool::YtDlp));
        st.finish_ok(ManagedTool::YtDlp);
        assert_eq!(st.tool_state(ManagedTool::YtDlp), &ToolInstallState::Idle);
    }

    #[test]
    fn format_download_progress_handles_known_and_unknown_total() {
        let mib = 1024 * 1024;
        assert_eq!(
            format_download_progress(12 * mib + 307 * 1024, Some(45 * mib + 614 * 1024)),
            "12.3 / 45.6 MiB"
        );
        assert_eq!(
            format_download_progress(12 * mib + 307 * 1024, None),
            "12.3 MiB"
        );
        assert_eq!(format_download_progress(0, Some(0)), "0.0 MiB");
    }

    #[test]
    fn managed_tool_path_requires_exact_match_and_normalizes_unc() {
        let dir = Path::new(r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin");
        let expected_ytdlp =
            r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin\yt-dlp.exe";
        let expected_deno =
            r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin\deno.exe";
        if cfg!(windows) {
            assert!(is_managed_tool_path(
                ManagedTool::YtDlp,
                Path::new(
                    r"c:/users/DEV/appdata/local/io.github.tkg-tamagohan.yt-browser/bin/YT-DLP.EXE"
                ),
                dir,
            ));
            assert!(!is_managed_tool_path(
                ManagedTool::YtDlp,
                Path::new(
                    r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin\yt-dlp-nightly.exe"
                ),
                dir,
            ));
            assert!(!is_managed_tool_path(
                ManagedTool::YtDlp,
                Path::new(
                    r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin\deno.exe"
                ),
                dir,
            ));
            assert!(is_managed_tool_path(
                ManagedTool::Deno,
                Path::new(expected_deno),
                dir,
            ));
            assert!(!is_managed_tool_path(
                ManagedTool::Deno,
                Path::new(r"bin\deno.exe"),
                Path::new("bin"),
            ));
        }

        // Windows 規則: 大小文字差・区切り差・`.`/`..` 正規化・小文字 `\\?\unc\` 一致
        assert!(is_managed_tool_path_str(
            r"c:/users/DEV/appdata/local/io.github.tkg-tamagohan.yt-browser/bin/YT-DLP.EXE",
            expected_ytdlp,
            true,
        ));
        assert!(is_managed_tool_path_str(
            r"\\?\C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin\.\yt-dlp.exe",
            expected_ytdlp,
            true,
        ));
        assert!(is_managed_tool_path_str(
            r"\\?\C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\other\..\bin\yt-dlp.exe",
            expected_ytdlp,
            true,
        ));
        assert!(is_managed_tool_path_str(
            r"\\?\unc\SERVER\Share\ytb\bin\deno.exe",
            r"\\server\share\ytb\bin\deno.exe",
            true,
        ));
        assert!(is_managed_tool_path_str(
            r"\\?\UNC\server\share\ytb\bin\yt-dlp.exe",
            r"\\?\unc\SERVER\SHARE\ytb\bin\YT-DLP.EXE",
            true,
        ));

        // 別名ファイル・任意子孫・前方一致誤認・同ディレクトリ・`..` 脱出・相対パス・ドライブ相対はすべて拒否
        assert!(!is_managed_tool_path_str(
            r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin\yt-dlp-nightly.exe",
            expected_ytdlp,
            true,
        ));
        assert!(!is_managed_tool_path_str(
            r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin\sub\yt-dlp.exe",
            expected_ytdlp,
            true,
        ));
        assert!(!is_managed_tool_path_str(
            r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin_old\yt-dlp.exe",
            expected_ytdlp,
            true,
        ));
        assert!(!is_managed_tool_path_str(
            r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin",
            expected_ytdlp,
            true,
        ));
        assert!(!is_managed_tool_path_str(
            r"C:\Users\dev\AppData\Local\io.github.tkg-tamagohan.yt-browser\bin\..\bin_old\yt-dlp.exe",
            expected_ytdlp,
            true,
        ));
        assert!(!is_managed_tool_path_str(
            r"C:bin\yt-dlp.exe",
            expected_ytdlp,
            true,
        ));
        assert!(!is_managed_tool_path_str(
            r"bin\yt-dlp.exe",
            r"bin\yt-dlp.exe",
            true,
        ));
        assert!(!is_managed_tool_path_str(
            r"\bin\yt-dlp.exe",
            r"\bin\yt-dlp.exe",
            true,
        ));

        // POSIX 規則は大小文字区別・別名/子孫/相対パス拒否
        assert!(is_managed_tool_path_str(
            "/opt/ytb/bin/yt-dlp",
            "/opt/ytb/bin/yt-dlp",
            false,
        ));
        assert!(!is_managed_tool_path_str(
            "/opt/ytb/BIN/yt-dlp",
            "/opt/ytb/bin/yt-dlp",
            false,
        ));
        assert!(!is_managed_tool_path_str(
            "/opt/ytb/bin/yt-dlp-nightly",
            "/opt/ytb/bin/yt-dlp",
            false,
        ));
        assert!(!is_managed_tool_path_str(
            "/opt/ytb/bin/sub/yt-dlp",
            "/opt/ytb/bin/yt-dlp",
            false,
        ));
        assert!(!is_managed_tool_path_str("bin/yt-dlp", "bin/yt-dlp", false,));
    }

    #[test]
    fn setting_overrides_managed_ignores_empty_and_exact_managed_path() {
        let dir = Path::new(r"C:\Users\dev\AppData\Local\ytb\bin");
        assert!(!setting_overrides_managed(ManagedTool::Deno, None, dir));
        assert!(!setting_overrides_managed(
            ManagedTool::Deno,
            Some("   "),
            dir
        ));
        assert!(setting_overrides_managed(
            ManagedTool::Deno,
            Some(r"C:\missing\deno.exe"),
            dir
        ));
        assert!(setting_overrides_managed(
            ManagedTool::Deno,
            Some("custom-deno"),
            dir
        ));
        if cfg!(windows) {
            assert!(!setting_overrides_managed(
                ManagedTool::Deno,
                Some(r"c:/users/dev/appdata/local/ytb/bin/DENO.EXE"),
                dir
            ));
            assert!(setting_overrides_managed(
                ManagedTool::YtDlp,
                Some(r"C:\Users\dev\AppData\Local\ytb\bin\yt-dlp-nightly.exe"),
                dir
            ));
        }
    }

    #[test]
    fn sanitize_error_message_strips_url_query_fragment_and_userinfo() {
        let raw =
            "HTTP 失敗（https://user:pass@example.test/release/yt-dlp.exe?token=abc&x=1#frag）";
        assert_eq!(
            sanitize_error_message(raw),
            "HTTP 失敗（https://example.test/release/yt-dlp.exe）"
        );
    }

    #[tokio::test]
    async fn event_channel_coalesces_progress_and_keeps_all_phases() {
        let cancel = InstallCancel::new();
        let (producer, consumer, mut rx) = install_event_channel(cancel.clone());
        producer.send(ManagedInstallEvent::Phase {
            tool: ManagedTool::YtDlp,
            phase: ManagedInstallPhase::Downloading,
        });
        for i in 1..=200u64 {
            producer.send(ManagedInstallEvent::Progress {
                tool: ManagedTool::YtDlp,
                downloaded: i * 1024,
                total: Some(200 * 1024),
            });
        }
        producer.send(ManagedInstallEvent::Phase {
            tool: ManagedTool::YtDlp,
            phase: ManagedInstallPhase::Verifying,
        });
        producer.send(ManagedInstallEvent::Phase {
            tool: ManagedTool::YtDlp,
            phase: ManagedInstallPhase::Installing,
        });
        drop(producer);
        assert!(!cancel.is_cancelled());

        let mut received = Vec::new();
        while let Some(ev) = rx.recv().await {
            received.push(consumer.resolve(ev));
        }
        assert_eq!(
            received,
            vec![
                ManagedInstallEvent::Phase {
                    tool: ManagedTool::YtDlp,
                    phase: ManagedInstallPhase::Downloading,
                },
                ManagedInstallEvent::Progress {
                    tool: ManagedTool::YtDlp,
                    downloaded: 200 * 1024,
                    total: Some(200 * 1024),
                },
                ManagedInstallEvent::Phase {
                    tool: ManagedTool::YtDlp,
                    phase: ManagedInstallPhase::Verifying,
                },
                ManagedInstallEvent::Phase {
                    tool: ManagedTool::YtDlp,
                    phase: ManagedInstallPhase::Installing,
                },
            ]
        );
    }

    #[test]
    fn event_channel_cancels_when_receiver_dropped() {
        let cancel_phase = InstallCancel::new();
        let (producer_phase, _consumer_phase, rx_phase) =
            install_event_channel(cancel_phase.clone());
        drop(rx_phase);
        producer_phase.send(ManagedInstallEvent::Phase {
            tool: ManagedTool::YtDlp,
            phase: ManagedInstallPhase::Downloading,
        });
        assert!(cancel_phase.is_cancelled());

        let cancel_progress = InstallCancel::new();
        let (producer_progress, _consumer_progress, rx_progress) =
            install_event_channel(cancel_progress.clone());
        // 先行進捗が合流スロットに滞留した状態で rx を drop してもキャンセルされること
        producer_progress.send(ManagedInstallEvent::Progress {
            tool: ManagedTool::Deno,
            downloaded: 1024,
            total: Some(4096),
        });
        assert!(!cancel_progress.is_cancelled());
        drop(rx_progress);
        producer_progress.send(ManagedInstallEvent::Progress {
            tool: ManagedTool::Deno,
            downloaded: 2048,
            total: Some(4096),
        });
        assert!(cancel_progress.is_cancelled());

        let cancel_wake_progress = InstallCancel::new();
        let (producer_wake, _consumer_wake, rx_wake) =
            install_event_channel(cancel_wake_progress.clone());
        drop(rx_wake);
        producer_wake.send(ManagedInstallEvent::Progress {
            tool: ManagedTool::Deno,
            downloaded: 512,
            total: None,
        });
        assert!(cancel_wake_progress.is_cancelled());
    }
}
