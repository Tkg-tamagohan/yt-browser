use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// FFmpeg へ渡す 1 入力の場所、HTTP ヘッダ、lavf オプション。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaInput {
    pub location: String,
    pub headers: BTreeMap<String, String>,
    pub lavf_options: BTreeMap<String, String>,
}

impl MediaInput {
    pub fn local(path: &Path) -> Self {
        Self {
            location: path.to_string_lossy().to_string(),
            headers: BTreeMap::new(),
            lavf_options: BTreeMap::new(),
        }
    }

    pub fn remote(
        location: String,
        headers: BTreeMap<String, String>,
        lavf_options: BTreeMap<String, String>,
    ) -> Self {
        Self {
            location,
            headers,
            lavf_options,
        }
    }

    pub fn is_remote(&self) -> bool {
        self.location.starts_with("http://") || self.location.starts_with("https://")
    }

    /// FFmpeg HTTP プロトコルの `headers` オプション形式を返す。
    /// 値そのものは認証情報を含み得るため、ログへ出さない。
    pub fn ffmpeg_headers_payload(&self) -> Option<String> {
        if self.headers.is_empty() {
            return None;
        }
        let mut payload = String::new();
        for (name, value) in &self.headers {
            if name.contains('\r')
                || name.contains('\n')
                || value.contains('\r')
                || value.contains('\n')
            {
                continue;
            }
            payload.push_str(name);
            payload.push_str(": ");
            payload.push_str(value);
            payload.push_str("\r\n");
        }
        if payload.is_empty() {
            return None;
        }
        Some(payload)
    }
}

/// yt-dlp が返した 1 ストリームの解決結果。
#[derive(Debug, Clone, PartialEq)]
pub struct StreamSource {
    pub url: String,
    pub format_id: String,
    pub protocol: String,
    pub extension: String,
    pub headers: BTreeMap<String, String>,
    pub codec: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
}

impl StreamSource {
    pub fn to_media_input(&self, lavf_options: &BTreeMap<String, String>) -> MediaInput {
        MediaInput::remote(self.url.clone(), self.headers.clone(), lavf_options.clone())
    }
}

/// yt-dlp が返した字幕トラック。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleStream {
    pub url: String,
    pub language: String,
    pub extension: String,
    pub automatic: bool,
    pub headers: BTreeMap<String, String>,
}

/// yt-dlp JSON を正規化した内部マニフェスト。
/// `resolution_args` には PO Token 等を含み得るため表示・ログ出力へ使わない。
#[derive(Debug, Clone, PartialEq)]
pub struct StreamManifest {
    pub original_url: String,
    pub title: String,
    pub duration_seconds: f64,
    pub is_live: bool,
    /// `yt-dlp` JSON の生 `is_live` フィールド（未欠落時は `Some(true|false)`）。
    /// `is_live` は `"is_upcoming"` 等を `false` へ畳むため、VOD キャッシュ判定で直接参照する。
    pub raw_is_live: Option<bool>,
    /// `yt-dlp` JSON の生 `live_status` フィールド（例: `"not_live"`, `"was_live"`, `"is_upcoming"`）。
    pub raw_live_status: Option<String>,
    pub format_expression: String,
    pub selected_format_id: String,
    pub video: Option<StreamSource>,
    pub audio: Option<StreamSource>,
    pub subtitles: Vec<SubtitleStream>,
    pub expires_at_unix: Option<u64>,
    pub resolution_args: Vec<String>,
}

impl StreamManifest {
    pub fn has_media(&self) -> bool {
        self.video.is_some() || self.audio.is_some()
    }
}

/// mpv `--hwdec` から解釈したハードウェア decode 方針。
/// Phase 8 で保証するのは `*-copy` の CPU 読み戻しだけで、
/// ゼロコピー指定は別実験としてソフトウェア decode へ退避する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwDecodeMode {
    No,
    Auto,
    AutoCopy,
    AutoSafe,
    D3d11va,
    D3d11vaCopy,
    D3d12va,
    D3d12vaCopy,
    NvdecCopy,
    VulkanCopy,
    VaapiCopy,
    ZeroCopyExperimental,
}

impl HwDecodeMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "no" => Some(Self::No),
            "auto" => Some(Self::Auto),
            "auto-copy" | "auto-copy-safe" => Some(Self::AutoCopy),
            "auto-safe" => Some(Self::AutoSafe),
            "d3d11va" => Some(Self::D3d11va),
            "d3d11va-copy" | "dxva2-copy" => Some(Self::D3d11vaCopy),
            "d3d12va" => Some(Self::D3d12va),
            "d3d12va-copy" => Some(Self::D3d12vaCopy),
            "nvdec-copy" | "cuda-copy" => Some(Self::NvdecCopy),
            "vulkan-copy" => Some(Self::VulkanCopy),
            "vaapi-copy" => Some(Self::VaapiCopy),
            "vaapi" => Some(Self::VaapiCopy),
            "dxva2" | "nvdec" | "cuda" | "vulkan" | "zero-copy-experimental" => {
                Some(Self::ZeroCopyExperimental)
            }
            _ => None,
        }
    }

    pub fn as_mpv_name(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Auto => "auto",
            Self::AutoCopy => "auto-copy",
            Self::AutoSafe => "auto-safe",
            Self::D3d11va => "d3d11va",
            Self::D3d11vaCopy => "d3d11va-copy",
            Self::D3d12va => "d3d12va",
            Self::D3d12vaCopy => "d3d12va-copy",
            Self::NvdecCopy => "nvdec-copy",
            Self::VulkanCopy => "vulkan-copy",
            Self::VaapiCopy => "vaapi-copy",
            Self::ZeroCopyExperimental => "zero-copy-experimental",
        }
    }

    /// Windows 窓モードで単一 `ID3D11Device` ゼロコピー経路を優先試行するモードか。
    pub fn prefers_d3d11_zero_copy(self) -> bool {
        matches!(self, Self::Auto | Self::AutoSafe | Self::D3d11va)
    }

    /// Windows 窓モードで D3D12VA → D3D11 クロス API ゼロコピー経路を試行するモードか。
    pub fn prefers_d3d12_zero_copy(self) -> bool {
        matches!(self, Self::D3d12va)
    }
}

/// ストリーム再生中のエラー発生段階。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamErrorStage {
    /// デマックス・入力読み取り・再接続段階のエラー。
    Demux,
    /// デコード・リサンプル・フレーム変換段階のエラー。
    Decode,
    /// GPU 描画・デバイス復旧段階のエラー。
    Render,
}

impl StreamErrorStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Demux => "demux",
            Self::Decode => "decode",
            Self::Render => "render",
        }
    }
}

/// 発生段階付きのストリーム再生エラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFailure {
    pub stage: StreamErrorStage,
    pub message: String,
}

/// 再生窓下部コントロールバーへ表示する静的状態バッジ（アニメーションなし）。
/// 表示優先度は `Error > Reconnecting > Buffering > None`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackStatusBadge {
    #[default]
    None,
    Buffering,
    Reconnecting,
    Error,
}

impl PlaybackStatusBadge {
    /// 再生状態フラグから優先度順（`Error > Reconnecting > Buffering > None`）にバッジを決定する。
    pub fn resolve(has_error: bool, reconnecting: bool, buffering: bool) -> Self {
        if has_error {
            Self::Error
        } else if reconnecting {
            Self::Reconnecting
        } else if buffering {
            Self::Buffering
        } else {
            Self::None
        }
    }

    /// 静的バッジに表示する短い日本語ラベルを返す。
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Buffering => Some("バッファ中"),
            Self::Reconnecting => Some("再接続中"),
            Self::Error => Some("再生エラー"),
        }
    }

    /// 日本語グリフ非収録フォント（DejaVu Sans 等）で用いる短い英語ラベルを返す。
    pub fn fallback_label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Buffering => Some("Buffering"),
            Self::Reconnecting => Some("Reconnect"),
            Self::Error => Some("Error"),
        }
    }
}

type DemuxReconnectEdgeCallback = Arc<dyn Fn(bool) + Send + Sync>;

/// `demux` 再接続エピソードの活性状態を参照カウント付きで共有する軽量シグナル。
/// DASH の映像・音声 2 ストリームが同一インスタンスを共有し、
/// `0 -> 1` と `1 -> 0` の遷移時のみエッジ通知を送る。
pub struct DemuxReconnectSignal {
    active_episodes: AtomicUsize,
    on_edge: Option<DemuxReconnectEdgeCallback>,
}

impl std::fmt::Debug for DemuxReconnectSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DemuxReconnectSignal")
            .field(
                "active_episodes",
                &self.active_episodes.load(Ordering::Relaxed),
            )
            .field("has_on_edge", &self.on_edge.is_some())
            .finish()
    }
}

impl DemuxReconnectSignal {
    /// エッジ通知コールバック（任意）を受け取り、非活性状態（参照カウント 0）で生成する。
    pub fn new(on_edge: Option<Arc<dyn Fn(bool) + Send + Sync>>) -> Self {
        Self {
            active_episodes: AtomicUsize::new(0),
            on_edge,
        }
    }

    /// 1 本以上の `demux` ストリームが再接続エピソード実行中か返す。
    pub fn is_active(&self) -> bool {
        self.active_episodes.load(Ordering::Acquire) > 0
    }

    /// 再接続エピソード開始を宣言し、完了時に自動解除する RAII ガードを返す。
    /// `0 -> 1` 遷移時のみ `on_edge(true)` を発火する。
    pub fn enter_episode(&self) -> DemuxReconnectScope<'_> {
        if self.active_episodes.fetch_add(1, Ordering::AcqRel) == 0 {
            if let Some(on_edge) = &self.on_edge {
                on_edge(true);
            }
        }
        DemuxReconnectScope { signal: self }
    }
}

/// `DemuxReconnectSignal::enter_episode` が返す RAII ガード。
/// ドロップ時に参照カウントを減算し、`1 -> 0` 遷移時のみ `on_edge(false)` を発火する。
pub struct DemuxReconnectScope<'a> {
    signal: &'a DemuxReconnectSignal,
}

impl Drop for DemuxReconnectScope<'_> {
    fn drop(&mut self) {
        let prev = self.signal.active_episodes.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(
            prev > 0,
            "DemuxReconnectSignal 参照カウントがアンダーフローしました"
        );
        if prev == 1 {
            if let Some(on_edge) = &self.signal.on_edge {
                on_edge(false);
            }
        }
    }
}
