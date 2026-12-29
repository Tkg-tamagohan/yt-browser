//! `src/app.css` の配色テーマ変数（`ui.theme`）と表示密度変数（`ui.density`）の Rust 実装。

use gpui::{rgb, rgba, Hsla};

/// DB 設定キー（Svelte 版 `ui-prefs.ts` と完全互換）。
pub const SETTING_UI_THEME: &str = "ui.theme";
pub const SETTING_UI_DENSITY: &str = "ui.density";
/// GPUI 版の UI フォント設定キー。
pub const SETTING_UI_FONT_FAMILY: &str = "ui.font_family";

/// ウィンドウ最小幅（px）。要件: 最小幅 600px を維持する。
pub const MIN_WINDOW_WIDTH_PX: f32 = 600.0;
pub const MIN_WINDOW_HEIGHT_PX: f32 = 420.0;
/// 無効状態コントロール共通の不透明度（二重減光を避ける単一基準）。
pub const DISABLED_OPACITY: f32 = 0.55;

/// `ui.theme` が取り得るテーマ指定。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

impl ThemeMode {
    pub fn from_setting(raw: Option<&str>) -> Self {
        match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("light") => Self::Light,
            Some("system") => Self::System,
            _ => Self::Dark,
        }
    }

    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::System => "system",
        }
    }

    /// `System` を OS の明暗設定へ解決した実効テーマ種別を返す。
    pub fn resolve(self, os_is_light: bool) -> ResolvedTheme {
        match self {
            Self::Dark => ResolvedTheme::Dark,
            Self::Light => ResolvedTheme::Light,
            Self::System => {
                if os_is_light {
                    ResolvedTheme::Light
                } else {
                    ResolvedTheme::Dark
                }
            }
        }
    }
}

/// 解決済みの配色種別。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedTheme {
    Dark,
    Light,
}

/// `ui.density` が取り得る表示密度。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

impl Density {
    pub fn from_setting(raw: Option<&str>) -> Self {
        match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("compact") => Self::Compact,
            _ => Self::Comfortable,
        }
    }

    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comfortable => "comfortable",
            Self::Compact => "compact",
        }
    }

    pub fn metrics(self) -> DensityMetrics {
        match self {
            Self::Comfortable => DensityMetrics {
                row_gap: 12.0,
                row_pad_y: 10.0,
                row_sub_margin_top: 4.0,
                row_sub_margin_bottom: 8.0,
                thumb_sm: 96.0,
                thumb_md: 120.0,
                thumb_lg: 160.0,
                nav_height: 48.0,
                list_row_height: 52.0,
            },
            Self::Compact => DensityMetrics {
                row_gap: 8.0,
                row_pad_y: 5.0,
                row_sub_margin_top: 2.0,
                row_sub_margin_bottom: 4.0,
                thumb_sm: 72.0,
                thumb_md: 90.0,
                thumb_lg: 120.0,
                nav_height: 44.0,
                list_row_height: 36.0,
            },
        }
    }
}

/// 表示密度に応じたレイアウト寸法（`src/app.css` の `--row-*` / `--thumb-*` に対応）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DensityMetrics {
    pub row_gap: f32,
    pub row_pad_y: f32,
    pub row_sub_margin_top: f32,
    pub row_sub_margin_bottom: f32,
    pub thumb_sm: f32,
    pub thumb_md: f32,
    pub thumb_lg: f32,
    pub nav_height: f32,
    pub list_row_height: f32,
}

/// `ui.font_family` が取り得る UI フォント設定。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiFontFamily {
    #[default]
    MeiryoUi,
    BizUdpGothic,
    System,
}

impl UiFontFamily {
    pub fn from_setting(raw: Option<&str>) -> Self {
        match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("biz_udp_gothic") => Self::BizUdpGothic,
            Some("system") => Self::System,
            _ => Self::MeiryoUi,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MeiryoUi => "meiryo_ui",
            Self::BizUdpGothic => "biz_udp_gothic",
            Self::System => "system",
        }
    }

    /// GPUI の `.font_family(...)` へ渡すフォントファミリ名（`System` は OS 既定のまま `None`）。
    pub const fn gpui_font_family(self) -> Option<&'static str> {
        match self {
            Self::MeiryoUi => Some("Meiryo UI"),
            Self::BizUdpGothic => Some("BIZ UDPGothic"),
            Self::System => None,
        }
    }
}

/// 独立ルートで描画されるツールチップ等から参照する UI フォント設定の共有グローバル。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiFontGlobal(pub UiFontFamily);

impl gpui::Global for UiFontGlobal {}

/// `src/app.css` の色トークン一式。
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub kind: ResolvedTheme,
    pub bg: Hsla,
    pub bg_panel: Hsla,
    pub bg_deep: Hsla,
    pub bg_inset: Hsla,
    pub bg_raise: Hsla,
    pub bg_button: Hsla,
    pub bg_hover: Hsla,
    /// 通常ボタン、トリガー、項目押下瞬間（`.active(...)`）の背景。
    pub bg_active: Hsla,
    /// 選択済み行、展開中トリガー、ON 状態トグルボタン専用の青系サーフェス（トグルスイッチのトラックは `accent_strong`、情報通知面は `bg_notice`）。
    pub bg_selected: Hsla,
    pub bg_subtle: Hsla,
    /// 将来の情報通知バナー用予約トークン（情報通知面。Light は暫定的に `bg_selected` と同値のため導入時に視覚差を再確認する）。選択状態や展開トリガーには `bg_selected` を使う。
    #[allow(dead_code)]
    pub bg_notice: Hsla,
    pub bg_superchat: Hsla,
    pub bg_highlight: Hsla,
    pub fg: Hsla,
    pub fg_strong: Hsla,
    pub fg_dim: Hsla,
    pub fg_muted: Hsla,
    pub border: Hsla,
    pub border_row: Hsla,
    pub accent: Hsla,
    pub accent_strong: Hsla,
    /// `ButtonVariant::Primary` 押下瞬間（`.active(...)`）の背景。
    pub accent_active: Hsla,
    pub accent_bright: Hsla,
    pub on_accent: Hsla,
    pub warn: Hsla,
    pub warn_soft: Hsla,
    pub nav_active_fg: Hsla,
    #[allow(dead_code)]
    pub warn_band: Hsla,
    pub on_warn: Hsla,
    pub danger: Hsla,
    pub danger_border: Hsla,
    #[allow(dead_code)]
    pub danger_soft: Hsla,
    #[allow(dead_code)]
    pub danger_soft_border: Hsla,
    pub success: Hsla,
    /// LIVE 放送バッジ背景。
    pub live_badge_bg: Hsla,
    /// LIVE 放送バッジ前景。
    pub live_badge_fg: Hsla,
    pub overlay: Hsla,
    #[allow(dead_code)]
    pub shadow: Hsla,
}

impl Theme {
    pub fn from_mode(mode: ThemeMode) -> Self {
        Self::from_resolved(mode.resolve(detect_os_light_theme()))
    }

    pub fn from_resolved(kind: ResolvedTheme) -> Self {
        match kind {
            ResolvedTheme::Dark => Self::dark(),
            ResolvedTheme::Light => Self::light(),
        }
    }

    pub fn dark() -> Self {
        Self {
            kind: ResolvedTheme::Dark,
            bg: rgb(0x1a1b1e).into(),
            bg_panel: rgb(0x202124).into(),
            bg_deep: rgb(0x161719).into(),
            bg_inset: rgb(0x26282c).into(),
            bg_raise: rgb(0x303134).into(),
            bg_button: rgb(0x2d2f33).into(),
            bg_hover: rgb(0x3a3d42).into(),
            bg_active: rgb(0x32353a).into(),
            bg_selected: rgb(0x1e2a3a).into(),
            bg_subtle: rgb(0x3c4043).into(),
            bg_notice: rgb(0x263040).into(),
            bg_superchat: rgb(0x3d2b1f).into(),
            bg_highlight: rgb(0x453d16).into(),
            fg: rgb(0xe8e8e8).into(),
            fg_strong: rgb(0xe8eaed).into(),
            fg_dim: rgb(0xc8c9cc).into(),
            fg_muted: rgb(0xa6acb2).into(),
            border: rgb(0x3c4043).into(),
            border_row: rgb(0x2d2f33).into(),
            accent: rgb(0x8ab4f8).into(),
            accent_strong: rgb(0x7aa2f7).into(),
            accent_active: rgb(0x6b93eb).into(),
            accent_bright: rgb(0xd5e0ff).into(),
            on_accent: rgb(0x202124).into(),
            warn: rgb(0xf9ab00).into(),
            warn_soft: rgb(0xfdd663).into(),
            nav_active_fg: rgb(0xfdd663).into(),
            warn_band: rgba(0xf9ab0073).into(),
            on_warn: rgb(0x202124).into(),
            danger: rgb(0xff8a82).into(),
            danger_border: rgb(0x7c3a3a).into(),
            danger_soft: rgb(0xe0a0a0).into(),
            danger_soft_border: rgb(0xb06060).into(),
            success: rgb(0x7ee787).into(),
            live_badge_bg: rgb(0xc62828).into(),
            live_badge_fg: rgb(0xffffff).into(),
            overlay: rgba(0x00000080).into(),
            shadow: rgba(0x00000080).into(),
        }
    }

    pub fn light() -> Self {
        Self {
            kind: ResolvedTheme::Light,
            bg: rgb(0xffffff).into(),
            bg_panel: rgb(0xf8f9fa).into(),
            bg_deep: rgb(0xe8eaed).into(),
            bg_inset: rgb(0xe8eaed).into(),
            bg_raise: rgb(0xffffff).into(),
            bg_button: rgb(0xf1f3f4).into(),
            bg_hover: rgb(0xe2e5e9).into(),
            bg_active: rgb(0xdadce0).into(),
            bg_selected: rgb(0xe8f0fe).into(),
            bg_subtle: rgb(0xe8eaed).into(),
            bg_notice: rgb(0xe8f0fe).into(),
            bg_superchat: rgb(0xfce8e6).into(),
            bg_highlight: rgb(0xfef7e0).into(),
            fg: rgb(0x202124).into(),
            fg_strong: rgb(0x202124).into(),
            fg_dim: rgb(0x3c4043).into(),
            fg_muted: rgb(0x4a4e54).into(),
            border: rgb(0xc2c6cc).into(),
            border_row: rgb(0xe8eaed).into(),
            accent: rgb(0x1558b0).into(),
            accent_strong: rgb(0x1863c7).into(),
            accent_active: rgb(0x10428a).into(),
            accent_bright: rgb(0x0f448a).into(),
            on_accent: rgb(0xffffff).into(),
            warn: rgb(0x964800).into(),
            warn_soft: rgb(0x964800).into(),
            nav_active_fg: rgb(0x964800).into(),
            warn_band: rgba(0xf9ab0073).into(),
            on_warn: rgb(0xffffff).into(),
            danger: rgb(0xb3261e).into(),
            danger_border: rgb(0xb3261e).into(),
            danger_soft: rgb(0xb3261e).into(),
            danger_soft_border: rgb(0xb3261e).into(),
            success: rgb(0x136b2e).into(),
            live_badge_bg: rgb(0xc62828).into(),
            live_badge_fg: rgb(0xffffff).into(),
            overlay: rgba(0x00000080).into(),
            shadow: rgba(0x0000004d).into(),
        }
    }
}

/// Windows のアプリ向け明色テーマ設定（`AppsUseLightTheme`）を読み取る。
/// 取得できない場合はダーク（`false`）へフォールバックする。
#[cfg(windows)]
pub fn detect_os_light_theme() -> bool {
    let key = windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    match key {
        Ok(k) => k
            .get_u32("AppsUseLightTheme")
            .map(|v| v != 0)
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[cfg(not(windows))]
pub fn detect_os_light_theme() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_theme_mode_and_resolve() {
        assert_eq!(ThemeMode::from_setting(None), ThemeMode::Dark);
        assert_eq!(ThemeMode::from_setting(Some("dark")), ThemeMode::Dark);
        assert_eq!(ThemeMode::from_setting(Some("light")), ThemeMode::Light);
        assert_eq!(ThemeMode::from_setting(Some("system")), ThemeMode::System);
        assert_eq!(ThemeMode::from_setting(Some("unknown")), ThemeMode::Dark);

        assert_eq!(ThemeMode::System.resolve(true), ResolvedTheme::Light);
        assert_eq!(ThemeMode::System.resolve(false), ResolvedTheme::Dark);
    }

    #[test]
    fn parse_density_and_metrics() {
        assert_eq!(Density::from_setting(None), Density::Comfortable);
        assert_eq!(Density::from_setting(Some("compact")), Density::Compact);
        assert_eq!(
            Density::from_setting(Some("comfortable")),
            Density::Comfortable
        );

        let comfy = Density::Comfortable.metrics();
        let compact = Density::Compact.metrics();
        assert_eq!(comfy.thumb_md, 120.0);
        assert_eq!(compact.thumb_md, 90.0);
        assert!(compact.row_pad_y < comfy.row_pad_y);
    }

    #[test]
    fn parse_ui_font_family() {
        assert_eq!(UiFontFamily::default(), UiFontFamily::MeiryoUi);
        assert_eq!(UiFontFamily::from_setting(None), UiFontFamily::MeiryoUi);
        assert_eq!(
            UiFontFamily::from_setting(Some("meiryo_ui")),
            UiFontFamily::MeiryoUi
        );
        assert_eq!(
            UiFontFamily::from_setting(Some("biz_udp_gothic")),
            UiFontFamily::BizUdpGothic
        );
        assert_eq!(
            UiFontFamily::from_setting(Some(" BIZ_UDP_GOTHIC ")),
            UiFontFamily::BizUdpGothic
        );
        assert_eq!(
            UiFontFamily::from_setting(Some("system")),
            UiFontFamily::System
        );
        assert_eq!(
            UiFontFamily::from_setting(Some(" SYSTEM ")),
            UiFontFamily::System
        );
        assert_eq!(
            UiFontFamily::from_setting(Some("unknown")),
            UiFontFamily::MeiryoUi
        );
        assert_eq!(UiFontFamily::from_setting(Some("")), UiFontFamily::MeiryoUi);

        assert_eq!(UiFontFamily::MeiryoUi.as_str(), "meiryo_ui");
        assert_eq!(UiFontFamily::BizUdpGothic.as_str(), "biz_udp_gothic");
        assert_eq!(UiFontFamily::System.as_str(), "system");

        assert_eq!(UiFontFamily::MeiryoUi.gpui_font_family(), Some("Meiryo UI"));
        assert_eq!(
            UiFontFamily::BizUdpGothic.gpui_font_family(),
            Some("BIZ UDPGothic")
        );
        assert_eq!(UiFontFamily::System.gpui_font_family(), None);
    }

    fn srgb_channel_to_linear(channel: f32) -> f64 {
        let c = f64::from(channel.clamp(0.0, 1.0));
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(color: Hsla) -> f64 {
        let rgba = gpui::Rgba::from(color);
        0.2126 * srgb_channel_to_linear(rgba.r)
            + 0.7152 * srgb_channel_to_linear(rgba.g)
            + 0.0722 * srgb_channel_to_linear(rgba.b)
    }

    fn contrast_ratio(fg: Hsla, bg: Hsla) -> f64 {
        let l1 = relative_luminance(fg);
        let l2 = relative_luminance(bg);
        let (lighter, darker) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (lighter + 0.05) / (darker + 0.05)
    }

    fn wcag_aa_pairs(theme: &Theme) -> Vec<(&'static str, Hsla, &'static str, Hsla)> {
        let mut pairs = Vec::with_capacity(92);

        // テキスト系（44 ペア）
        let text_fgs = [
            ("fg", theme.fg),
            ("fg_strong", theme.fg_strong),
            ("fg_dim", theme.fg_dim),
            ("fg_muted", theme.fg_muted),
        ];
        let text_bgs = [
            ("bg", theme.bg),
            ("bg_panel", theme.bg_panel),
            ("bg_deep", theme.bg_deep),
            ("bg_inset", theme.bg_inset),
            ("bg_button", theme.bg_button),
            ("bg_hover", theme.bg_hover),
            ("bg_active", theme.bg_active),
            ("bg_selected", theme.bg_selected),
            ("bg_subtle", theme.bg_subtle),
            ("bg_superchat", theme.bg_superchat),
            ("bg_highlight", theme.bg_highlight),
        ];
        for (fg_name, fg) in text_fgs {
            for (bg_name, bg) in text_bgs {
                pairs.push((fg_name, fg, bg_name, bg));
            }
        }

        // アクセント系（14 ペア）
        let accent_fgs = [
            ("accent", theme.accent),
            ("accent_bright", theme.accent_bright),
        ];
        let accent_bgs = [
            ("bg", theme.bg),
            ("bg_panel", theme.bg_panel),
            ("bg_selected", theme.bg_selected),
            ("bg_hover", theme.bg_hover),
            ("bg_active", theme.bg_active),
            ("bg_highlight", theme.bg_highlight),
            ("bg_superchat", theme.bg_superchat),
        ];
        for (fg_name, fg) in accent_fgs {
            for (bg_name, bg) in accent_bgs {
                pairs.push((fg_name, fg, bg_name, bg));
            }
        }

        // 状態色系（25 ペア）
        let status_fgs = [
            ("warn", theme.warn),
            ("warn_soft", theme.warn_soft),
            ("danger", theme.danger),
            ("danger_soft", theme.danger_soft),
            ("success", theme.success),
        ];
        let status_bgs = [
            ("bg", theme.bg),
            ("bg_panel", theme.bg_panel),
            ("bg_hover", theme.bg_hover),
            ("bg_button", theme.bg_button),
            ("bg_active", theme.bg_active),
        ];
        for (fg_name, fg) in status_fgs {
            for (bg_name, bg) in status_bgs {
                pairs.push((fg_name, fg, bg_name, bg));
            }
        }

        // ナビ文字（4 ペア）
        let nav_bgs = [
            ("bg", theme.bg),
            ("bg_panel", theme.bg_panel),
            ("bg_hover", theme.bg_hover),
            ("bg_selected", theme.bg_selected),
        ];
        for (bg_name, bg) in nav_bgs {
            pairs.push(("nav_active_fg", theme.nav_active_fg, bg_name, bg));
        }

        // 反転文字とバッジ（5 ペア）
        pairs.push((
            "on_accent",
            theme.on_accent,
            "accent_strong",
            theme.accent_strong,
        ));
        pairs.push(("on_accent", theme.on_accent, "accent", theme.accent));
        pairs.push((
            "on_accent",
            theme.on_accent,
            "accent_active",
            theme.accent_active,
        ));
        pairs.push(("on_warn", theme.on_warn, "warn", theme.warn));
        pairs.push((
            "live_badge_fg",
            theme.live_badge_fg,
            "live_badge_bg",
            theme.live_badge_bg,
        ));

        pairs
    }

    #[test]
    fn theme_wcag_aa_contrast_all_pairs() {
        // THEME-01: Dark/Light 双方で実使用 92 ペアすべてが WCAG AA (>= 4.5:1) を満たす
        for (theme_name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let pairs = wcag_aa_pairs(&theme);
            assert_eq!(pairs.len(), 92, "{theme_name} pair count mismatch");

            let mut failures = Vec::new();
            for (fg_name, fg, bg_name, bg) in pairs {
                let ratio = contrast_ratio(fg, bg);
                if ratio < 4.5 {
                    failures.push(format!("{theme_name}: {fg_name} on {bg_name} = {ratio:.2}"));
                }
            }
            assert!(
                failures.is_empty(),
                "WCAG AA (< 4.5:1) violations:\n{}",
                failures.join("\n")
            );
        }
    }

    #[test]
    fn theme_interactive_state_colors_are_distinct() {
        // THEME-02: 操作状態・選択面のトークンが視覚的に識別可能（非同色）である
        for (theme_name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            assert_ne!(
                theme.bg_button, theme.bg_hover,
                "{theme_name}: bg_button must differ from bg_hover"
            );
            assert_ne!(
                theme.bg_deep, theme.bg_hover,
                "{theme_name}: bg_deep must differ from bg_hover"
            );
            assert_ne!(
                theme.bg_inset, theme.bg_hover,
                "{theme_name}: bg_inset must differ from bg_hover"
            );
            assert_ne!(
                theme.bg_hover, theme.bg_active,
                "{theme_name}: bg_hover must differ from bg_active"
            );
            assert_ne!(
                theme.bg_button, theme.bg_active,
                "{theme_name}: bg_button must differ from bg_active"
            );
            assert_ne!(
                theme.accent_strong, theme.accent,
                "{theme_name}: accent_strong must differ from accent"
            );
            assert_ne!(
                theme.accent_strong, theme.accent_active,
                "{theme_name}: accent_strong must differ from accent_active"
            );
            assert_ne!(
                theme.accent, theme.accent_active,
                "{theme_name}: accent must differ from accent_active"
            );
            assert_ne!(
                theme.bg_selected, theme.bg_highlight,
                "{theme_name}: bg_selected must differ from bg_highlight"
            );
        }
    }

    #[test]
    fn theme_contrast_01_light_muted_border_and_disabled_opacity() {
        // THEME-CONTRAST-01: DISABLED_OPACITY 統一値とライトテーマ fg_muted / border の補正値および WCAG AA を検証する
        assert!((DISABLED_OPACITY - 0.55).abs() < f32::EPSILON);

        let light = Theme::light();
        let expected_muted: Hsla = rgb(0x4a4e54).into();
        let expected_border: Hsla = rgb(0xc2c6cc).into();
        assert_eq!(light.fg_muted, expected_muted);
        assert_eq!(light.border, expected_border);
        assert_ne!(light.border, light.bg);
        assert_ne!(light.border, light.bg_panel);
        assert_ne!(light.border, light.bg_button);

        for (bg_name, bg) in [
            ("bg", light.bg),
            ("bg_panel", light.bg_panel),
            ("bg_deep", light.bg_deep),
            ("bg_inset", light.bg_inset),
            ("bg_button", light.bg_button),
            ("bg_hover", light.bg_hover),
            ("bg_active", light.bg_active),
            ("bg_selected", light.bg_selected),
            ("bg_subtle", light.bg_subtle),
            ("bg_superchat", light.bg_superchat),
            ("bg_highlight", light.bg_highlight),
        ] {
            let ratio = contrast_ratio(light.fg_muted, bg);
            assert!(
                ratio >= 4.5,
                "THEME-CONTRAST-01: light fg_muted on {bg_name} = {ratio:.2} (< 4.5)"
            );
        }
    }
}
