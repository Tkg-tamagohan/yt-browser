//! 再生窓オーバーレイ（上端タイトルバー・下端コントロールバー・ポップオーバー）の
//! 幾何定数、配置計算、座標変換、および 6 段階ヒットテストを担う純粋レイアウトモジュール。

/// タイトルバーの論理高さ（px）。
pub const TITLE_BAR_HEIGHT_LOGICAL: f64 = 36.0;
/// タイトルバーボタンの論理幅（px）。
pub const BUTTON_WIDTH_LOGICAL: f64 = 28.0;
/// タイトルバーボタンの論理高さ（px）。
pub const BUTTON_HEIGHT_LOGICAL: f64 = 24.0;
/// タイトルバーボタン間の論理間隔（px）。
pub const BUTTON_GAP_LOGICAL: f64 = 2.0;
/// タイトルバーボタンの上余白（px）。Zone 1 上辺リサイズ帯（6 px）と非重複にする。
pub const BUTTON_TOP_MARGIN_LOGICAL: f64 = 6.0;
/// タイトルバーボタンの右余白（px）。Zone 1 右辺リサイズ帯（8 px）と非重複にする。
pub const BUTTON_RIGHT_MARGIN_LOGICAL: f64 = 8.0;
/// タイトル描画の左余白（px）。
pub const TITLE_LEFT_MARGIN_LOGICAL: f64 = 10.0;
/// タイトル末尾とボタン群の間の論理余白（px）。
pub const TITLE_BUTTON_GAP_LOGICAL: f64 = 8.0;
/// タイトル文字列を表示する最小ウィンドウ論理幅（px）。
pub const TITLE_MIN_WINDOW_WIDTH_LOGICAL: f64 = 200.0;
/// 上端 3 ボタンすべてを表示する最小ウィンドウ論理幅（px）。
pub const ALL_BUTTONS_MIN_WINDOW_WIDTH_LOGICAL: f64 = 106.0;

/// 下部コントロールバーの論理高さ（px）。
pub const CONTROL_BAR_HEIGHT_LOGICAL: f64 = 64.0;
/// VOD ホバー時刻ピル表示時に下部バー描画クアッド上端へ付与する透明ヘッドルーム（論理 px）。
pub const SEEK_PILL_HEADROOM_LOGICAL: f64 = 16.0;
/// 静的状態バッジの論理幅（px）。
pub const STATUS_BADGE_WIDTH_LOGICAL: f64 = 86.0;
/// 静的状態バッジの論理高さ（px）。
pub const STATUS_BADGE_HEIGHT_LOGICAL: f64 = 20.0;
/// 狭幅時に静的状態バッジをコントロールバー上端の外側へ配置する透明ヘッドルーム（論理 px）。
pub const STATUS_BADGE_HEADROOM_LOGICAL: f64 = 26.0;

/// 静的状態バッジの描画レイヤ位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusBadgeSlot {
    /// 下段左右ボタン群の空き領域（静的ベース層内）。
    StaticRow2,
    /// 狭幅時に操作ボタン・シークバーとの重なりを避けるコントロールバー上端外の透明帯。
    AboveBar,
}

/// 静的状態バッジの配置矩形と配置スロット。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatusBadgePlacement {
    pub rect: LogicalRect,
    pub slot: StatusBadgeSlot,
}
/// 下部コントロールバーの上余白（px）。
pub const CONTROL_BAR_TOP_PADDING_LOGICAL: f64 = 6.0;
/// 下部コントロールバーの上段シーク行の論理高さ（px）。
pub const CONTROL_BAR_SEEK_ROW_HEIGHT_LOGICAL: f64 = 20.0;
/// 下部コントロールバーの上段と下段の行間（px）。
pub const CONTROL_BAR_ROW_GAP_LOGICAL: f64 = 4.0;
/// 下部コントロールバーの下段ボタン行の論理高さ（px）。
pub const CONTROL_BAR_BUTTON_ROW_HEIGHT_LOGICAL: f64 = 26.0;
/// 下部コントロールバーの下余白（px）。Zone 1 下辺リサイズ帯（8 px）と非重複にする。
pub const CONTROL_BAR_BOTTOM_MARGIN_LOGICAL: f64 = 8.0;
/// 下部コントロールバーの左右パディング（px）。Zone 1 左右リサイズ帯（8 px）と非重複にする。
pub const CONTROL_BAR_PADDING_X_LOGICAL: f64 = 12.0;
/// 下部コントロールバーの標準ボタン論理幅（px）。
pub const CONTROL_BUTTON_WIDTH_LOGICAL: f64 = 28.0;
/// 下部コントロールバーの前後スキップボタン（`-5s` / `+5s`）論理幅（px）。
pub const SKIP_BUTTON_WIDTH_LOGICAL: f64 = 32.0;
/// 下部コントロールバーの再生速度ボタン論理幅（px）。
pub const SPEED_BUTTON_WIDTH_LOGICAL: f64 = 40.0;
/// 下部コントロールバーの字幕ボタン論理幅（px）。
pub const SUBTITLE_BUTTON_WIDTH_LOGICAL: f64 = 30.0;
/// 下部コントロールバーのボタン間論理間隔（px）。
pub const CONTROL_BUTTON_GAP_LOGICAL: f64 = 4.0;
/// 音量スライダートラックの論理幅（px）。
pub const VOLUME_TRACK_WIDTH_LOGICAL: f64 = 72.0;
/// 音量数値ラベルの論理幅（px）。
pub const VOLUME_LABEL_WIDTH_LOGICAL: f64 = 38.0;
/// ライブ配信バッジの論理幅（px）。
pub const LIVE_BADGE_WIDTH_LOGICAL: f64 = 50.0;
/// 「ライブ先頭へ」ボタンの論理幅（px）。
pub const JUMP_TO_LIVE_WIDTH_LOGICAL: f64 = 96.0;
/// 音量スライダー上限（%）。実体は共有層 `crate::model` に置く。
pub use crate::model::MAX_VOLUME_PERCENT;
/// 前後スキップボタンの移動秒数（D1 固定定数）。
pub const SEEK_SKIP_SECONDS: f64 = 5.0;

/// 下部バー狭幅レスポンシブ縮退の段階境界（論理幅 px）。
pub const CONTROL_BAR_NORMAL_MIN_WIDTH_LOGICAL: f64 = 480.0;
pub const CONTROL_BAR_MEDIUM_MIN_WIDTH_LOGICAL: f64 = 360.0;
pub const CONTROL_BAR_NARROW_MIN_WIDTH_LOGICAL: f64 = 280.0;
pub const CONTROL_BAR_SMALL_MIN_WIDTH_LOGICAL: f64 = 200.0;

/// ポップオーバーの幾何定数（論理 px / 件数）。
pub const POPOVER_ROW_HEIGHT_LOGICAL: f64 = 26.0;
pub const POPOVER_PADDING_Y_LOGICAL: f64 = 4.0;
pub const POPOVER_GAP_ABOVE_BAR_LOGICAL: f64 = 6.0;
pub const POPOVER_GAP_BELOW_TITLE_LOGICAL: f64 = 4.0;
pub const POPOVER_SPEED_WIDTH_LOGICAL: f64 = 112.0;
pub const POPOVER_SUBTITLE_MAX_WIDTH_LOGICAL: f64 = 220.0;
pub const POPOVER_MAX_VISIBLE_ITEMS: usize = 8;
pub const POPOVER_MIN_VISIBLE_ITEMS: usize = 3;
pub const POPOVER_SCROLLBAR_WIDTH_LOGICAL: f64 = 4.0;
pub const POPOVER_SCROLLBAR_MARGIN_LOGICAL: f64 = 4.0;
/// スクロールバー左端とアイテム行右端の論理余白（px）。描画とヒット領域の単一ソースとする。
pub const POPOVER_SCROLLBAR_TEXT_GAP_LOGICAL: f64 = 3.0;
/// スクロールバー表示時に右端へ予約する合計論理幅（px）。
pub const POPOVER_SCROLLBAR_RESERVED_WIDTH_LOGICAL: f64 = POPOVER_SCROLLBAR_MARGIN_LOGICAL
    + POPOVER_SCROLLBAR_WIDTH_LOGICAL
    + POPOVER_SCROLLBAR_TEXT_GAP_LOGICAL;

/// Zone 1 上辺リサイズ帯の論理高さ（px）。
pub const RESIZE_TOP_LOGICAL: f64 = 6.0;
/// Zone 1 左右辺および下辺リサイズ帯の論理幅（px）。
pub const RESIZE_SIDE_BOTTOM_LOGICAL: f64 = 8.0;
/// Zone 1 四隅リサイズ判定の論理幅・高さ（px）。
pub const RESIZE_CORNER_LOGICAL: f64 = 14.0;

/// 右クリック一時停止を許容する押下〜解放間の最大移動距離（論理 px）。
pub const RIGHT_CLICK_SLOP_LOGICAL: f64 = 5.0;

/// 8 方向リサイズ境界。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResizeEdge {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

/// タイトルバー右上の 3 ボタン（D3: フルスクリーンは下部コントロールバー右端へ移設）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TitleBarButton {
    ToggleOntop,
    Minimize,
    Close,
}

/// 下部コントロールバー上の操作ウィジェット。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlWidget {
    SeekTrack,
    PlayPause,
    SkipBack,
    SkipForward,
    Mute,
    VolumeTrack,
    JumpToLive,
    Screenshot,
    SpeedButton,
    SubtitleButton,
    Fullscreen,
}

/// ポップオーバー種別（Phase 2 でメニュー描画・操作を接続）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopoverKind {
    Speed,
    Subtitle,
}

/// ポップオーバー内アイテム識別子（Phase 2 向け予約）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopoverItemId {
    Speed(u16),
    SubtitleNo,
    SubtitleAuto,
    SubtitleTrack(u64),
}

/// ウィンドウ内の 6 段階ヒットテスト結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitZone {
    Resize(ResizeEdge),
    PopoverItem(PopoverItemId),
    PopoverBackground,
    TitleBarButton(TitleBarButton),
    ControlBarWidget(ControlWidget),
    ControlBarBackground,
    TitleBarDrag,
    VideoCanvas,
}

impl HitZone {
    /// 自動非表示を抑止すべきオーバーレイ操作領域上かを返す。
    pub fn suppresses_auto_hide(self) -> bool {
        matches!(
            self,
            Self::PopoverItem(_)
                | Self::PopoverBackground
                | Self::TitleBarButton(_)
                | Self::ControlBarWidget(_)
                | Self::ControlBarBackground
                | Self::TitleBarDrag
        )
    }
}

/// 論理座標上の矩形。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl LogicalRect {
    pub fn contains(self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    pub fn right(self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(self) -> f64 {
        self.y + self.height
    }
}

/// ポップオーバー内アイテムの配置情報（Phase 2 向け）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PopoverItemLayout {
    pub id: PopoverItemId,
    pub rect: LogicalRect,
}

/// ポップオーバー全体の配置情報。
#[derive(Debug, Clone, PartialEq)]
pub struct PopoverLayout {
    pub kind: PopoverKind,
    pub rect: LogicalRect,
    pub items: Vec<PopoverItemLayout>,
    pub total_items: usize,
    pub visible_items: usize,
    pub scroll_offset: usize,
    pub max_scroll_offset: usize,
}

/// タイトルバー個別ボタンの配置情報。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ButtonLayout {
    pub button: TitleBarButton,
    pub rect: LogicalRect,
}

/// ウィンドウ論理幅に対するタイトルバーの配置計算結果。
#[derive(Debug, Clone, PartialEq)]
pub struct TitleBarLayout {
    pub show_title: bool,
    pub title_rect: Option<LogicalRect>,
    /// 左から右の順に並んだ可視ボタン配置。
    pub buttons: Vec<ButtonLayout>,
}

/// 下部コントロールバー個別ウィジェットの配置情報。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControlWidgetLayout {
    pub widget: ControlWidget,
    pub rect: LogicalRect,
}

/// 下部コントロールバーの配置計算結果。
#[derive(Debug, Clone, PartialEq)]
pub struct ControlBarLayout {
    /// 下部コントロールバー全体の論理矩形（ウィンドウ座標）。
    pub bar_rect: LogicalRect,
    /// シークバー描画トラックの論理矩形（ライブ時は非活性表示用）。
    pub seek_track_rect: Option<LogicalRect>,
    /// VOD 時の時刻テキスト矩形（通常/中幅は `経過 / 総尺`、狭幅は経過のみ）。
    pub time_rect: Option<LogicalRect>,
    /// `time_rect` に総尺も含めるか（狭幅時は `false` で経過時刻のみ）。
    pub show_duration: bool,
    /// ライブ時の `LIVE` バッジ矩形。
    pub live_badge_rect: Option<LogicalRect>,
    /// 狭幅等で `LIVE` バッジを非表示にしたとき `JumpToLive` ボタン内に赤ドットを表示するか。
    pub jump_to_live_shows_dot: bool,
    /// 音量数値ラベル矩形。
    pub volume_label_rect: Option<LogicalRect>,
    /// 操作可能ウィジェット一覧。
    pub widgets: Vec<ControlWidgetLayout>,
}

impl ControlBarLayout {
    /// 指定ウィジェットの論理矩形を返す。
    pub fn widget_rect(&self, target: ControlWidget) -> Option<LogicalRect> {
        self.widgets
            .iter()
            .find(|item| item.widget == target)
            .map(|item| item.rect)
    }
}

/// ウィンドウ論理幅に応じてタイトル表示有無と可視ボタン配置を計算する。
///
/// - `>= 200 px`: 左に動画タイトル、右に 3 ボタン（`ToggleOntop`, `Minimize`, `Close`）
/// - `106..200 px`: タイトル非表示（左をドラッグ余白）、右に 3 ボタン（合計幅 88 px）
/// - `< 106 px`: 生存優先順 `Close > ToggleOntop > Minimize` で収まらないボタンを非表示化し、
///   `Close` は必ず残す
pub fn compute_title_bar_layout(window_width_logical: f64) -> TitleBarLayout {
    let width = if window_width_logical.is_finite() {
        window_width_logical.max(0.0)
    } else {
        0.0
    };

    // 表示順（左→右）: ToggleOntop, Minimize, Close
    // 生存優先順（高→低）: Close > ToggleOntop > Minimize
    let visible_buttons: &[TitleBarButton] = if width >= ALL_BUTTONS_MIN_WINDOW_WIDTH_LOGICAL {
        &[
            TitleBarButton::ToggleOntop,
            TitleBarButton::Minimize,
            TitleBarButton::Close,
        ]
    } else {
        let available_for_buttons =
            (width - TITLE_LEFT_MARGIN_LOGICAL - BUTTON_RIGHT_MARGIN_LOGICAL).max(0.0);
        let needed = |count: usize| -> f64 {
            count as f64 * BUTTON_WIDTH_LOGICAL
                + count.saturating_sub(1) as f64 * BUTTON_GAP_LOGICAL
        };
        if available_for_buttons >= needed(2) {
            &[TitleBarButton::ToggleOntop, TitleBarButton::Close]
        } else {
            &[TitleBarButton::Close]
        }
    };

    let count = visible_buttons.len();
    let total_buttons_w =
        count as f64 * BUTTON_WIDTH_LOGICAL + count.saturating_sub(1) as f64 * BUTTON_GAP_LOGICAL;
    let buttons_start_x = (width - BUTTON_RIGHT_MARGIN_LOGICAL - total_buttons_w).max(0.0);

    let mut buttons = Vec::with_capacity(count);
    for (idx, &button) in visible_buttons.iter().enumerate() {
        let x = buttons_start_x + idx as f64 * (BUTTON_WIDTH_LOGICAL + BUTTON_GAP_LOGICAL);
        buttons.push(ButtonLayout {
            button,
            rect: LogicalRect {
                x,
                y: BUTTON_TOP_MARGIN_LOGICAL,
                width: BUTTON_WIDTH_LOGICAL,
                height: BUTTON_HEIGHT_LOGICAL,
            },
        });
    }

    let show_title = width >= TITLE_MIN_WINDOW_WIDTH_LOGICAL;
    let title_rect = if show_title {
        let max_x = (buttons_start_x - TITLE_BUTTON_GAP_LOGICAL).max(TITLE_LEFT_MARGIN_LOGICAL);
        let title_w = (max_x - TITLE_LEFT_MARGIN_LOGICAL).max(0.0);
        if title_w > 0.0 {
            Some(LogicalRect {
                x: TITLE_LEFT_MARGIN_LOGICAL,
                y: 0.0,
                width: title_w,
                height: TITLE_BAR_HEIGHT_LOGICAL,
            })
        } else {
            None
        }
    } else {
        None
    };

    TitleBarLayout {
        show_title: show_title && title_rect.is_some(),
        title_rect,
        buttons,
    }
}

/// ウィンドウ論理寸法と配信種別から下部コントロールバーの配置を計算する。
///
/// 上端タイトルバー（36 px）と下端コントロールバー（64 px）が重複する極小高さ（< 100 px）では
/// `None` を返す。すべての操作ウィジェットは左右・下辺リサイズ帯（8 px）の内側に配置する。
pub fn compute_control_bar_layout(
    window_size_logical: (f64, f64),
    is_live: bool,
    has_hour: bool,
) -> Option<ControlBarLayout> {
    let (w, h) = window_size_logical;
    if !w.is_finite()
        || !h.is_finite()
        || w <= 0.0
        || h < TITLE_BAR_HEIGHT_LOGICAL + CONTROL_BAR_HEIGHT_LOGICAL
    {
        return None;
    }

    let bar_y = h - CONTROL_BAR_HEIGHT_LOGICAL;
    let bar_rect = LogicalRect {
        x: 0.0,
        y: bar_y,
        width: w,
        height: CONTROL_BAR_HEIGHT_LOGICAL,
    };

    let inner_left = CONTROL_BAR_PADDING_X_LOGICAL;
    let inner_right = (w - CONTROL_BAR_PADDING_X_LOGICAL).max(inner_left);
    let inner_width = (inner_right - inner_left).max(0.0);

    let row1_y = bar_y + CONTROL_BAR_TOP_PADDING_LOGICAL;
    let row1_h = CONTROL_BAR_SEEK_ROW_HEIGHT_LOGICAL;
    let row2_y = row1_y + row1_h + CONTROL_BAR_ROW_GAP_LOGICAL;
    let row2_h = CONTROL_BAR_BUTTON_ROW_HEIGHT_LOGICAL;

    let mut widgets = Vec::with_capacity(10);
    let mut seek_track_rect = None;
    let mut time_rect = None;
    let mut show_duration = false;
    let mut live_badge_rect = None;
    let mut jump_to_live_shows_dot = false;
    let mut volume_label_rect = None;

    let is_normal = w >= CONTROL_BAR_NORMAL_MIN_WIDTH_LOGICAL;
    let is_medium = w >= CONTROL_BAR_MEDIUM_MIN_WIDTH_LOGICAL;
    let is_narrow = w >= CONTROL_BAR_NARROW_MIN_WIDTH_LOGICAL;
    let is_small = w >= CONTROL_BAR_SMALL_MIN_WIDTH_LOGICAL;

    // 1) 上段: シークバー + 時刻（VOD）、または LIVE バッジ + 「ライブ先頭へ」（ライブ）
    if is_live {
        let jump_w = JUMP_TO_LIVE_WIDTH_LOGICAL.min(inner_width);
        if is_narrow && inner_width >= LIVE_BADGE_WIDTH_LOGICAL + 8.0 + jump_w {
            let badge = LogicalRect {
                x: inner_left,
                y: row1_y,
                width: LIVE_BADGE_WIDTH_LOGICAL,
                height: row1_h,
            };
            live_badge_rect = Some(badge);
            let jump_rect = LogicalRect {
                x: inner_right - jump_w,
                y: row1_y,
                width: jump_w,
                height: row1_h,
            };
            let track_left = badge.right() + 8.0;
            let track_right = jump_rect.x - 8.0;
            if track_right - track_left >= 24.0 {
                seek_track_rect = Some(LogicalRect {
                    x: track_left,
                    y: row1_y,
                    width: track_right - track_left,
                    height: row1_h,
                });
            }
            widgets.push(ControlWidgetLayout {
                widget: ControlWidget::JumpToLive,
                rect: jump_rect,
            });
        } else if jump_w >= 40.0 {
            jump_to_live_shows_dot = true;
            widgets.push(ControlWidgetLayout {
                widget: ControlWidget::JumpToLive,
                rect: LogicalRect {
                    x: inner_right - jump_w,
                    y: row1_y,
                    width: jump_w,
                    height: row1_h,
                },
            });
        }
    } else if is_medium {
        // >= 360 px: シークバー + 経過 / 総尺
        let time_w = if has_hour { 114.0 } else { 86.0 };
        let time_gap = 10.0;
        if inner_width >= time_w + time_gap + 60.0 {
            let track_w = inner_width - time_w - time_gap;
            let track_rect = LogicalRect {
                x: inner_left,
                y: row1_y,
                width: track_w,
                height: row1_h,
            };
            seek_track_rect = Some(track_rect);
            widgets.push(ControlWidgetLayout {
                widget: ControlWidget::SeekTrack,
                rect: track_rect,
            });
            time_rect = Some(LogicalRect {
                x: inner_right - time_w,
                y: row1_y,
                width: time_w,
                height: row1_h,
            });
            show_duration = true;
        } else if inner_width >= 20.0 {
            let track_rect = LogicalRect {
                x: inner_left,
                y: row1_y,
                width: inner_width,
                height: row1_h,
            };
            seek_track_rect = Some(track_rect);
            widgets.push(ControlWidgetLayout {
                widget: ControlWidget::SeekTrack,
                rect: track_rect,
            });
        }
    } else if is_narrow {
        // 280..360 px: シークバー + 経過時刻のみ（総尺省略）
        let time_w = if has_hour { 56.0 } else { 42.0 };
        let time_gap = 8.0;
        if inner_width >= time_w + time_gap + 40.0 {
            let track_w = inner_width - time_w - time_gap;
            let track_rect = LogicalRect {
                x: inner_left,
                y: row1_y,
                width: track_w,
                height: row1_h,
            };
            seek_track_rect = Some(track_rect);
            widgets.push(ControlWidgetLayout {
                widget: ControlWidget::SeekTrack,
                rect: track_rect,
            });
            time_rect = Some(LogicalRect {
                x: inner_right - time_w,
                y: row1_y,
                width: time_w,
                height: row1_h,
            });
            show_duration = false;
        } else if inner_width >= 20.0 {
            let track_rect = LogicalRect {
                x: inner_left,
                y: row1_y,
                width: inner_width,
                height: row1_h,
            };
            seek_track_rect = Some(track_rect);
            widgets.push(ControlWidgetLayout {
                widget: ControlWidget::SeekTrack,
                rect: track_rect,
            });
        }
    } else if inner_width >= 20.0 {
        // < 280 px: シークバーのみ（時刻省略）
        let track_rect = LogicalRect {
            x: inner_left,
            y: row1_y,
            width: inner_width,
            height: row1_h,
        };
        seek_track_rect = Some(track_rect);
        widgets.push(ControlWidgetLayout {
            widget: ControlWidget::SeekTrack,
            rect: track_rect,
        });
    }

    // 2) 下段右側グループ: スクショ（>= 200 px）・速度ボタン・字幕ボタン（>= 280 px）・フルスクリーン
    let mut right_widgets: Vec<ControlWidgetLayout> = Vec::with_capacity(4);
    let mut right_cursor = inner_right;
    let can_show_fullscreen =
        inner_width >= CONTROL_BUTTON_WIDTH_LOGICAL * 2.0 + CONTROL_BUTTON_GAP_LOGICAL;
    if can_show_fullscreen {
        right_cursor -= CONTROL_BUTTON_WIDTH_LOGICAL;
        right_widgets.push(ControlWidgetLayout {
            widget: ControlWidget::Fullscreen,
            rect: LogicalRect {
                x: right_cursor,
                y: row2_y,
                width: CONTROL_BUTTON_WIDTH_LOGICAL,
                height: row2_h,
            },
        });
    }
    if is_narrow && can_show_fullscreen {
        let sub_x = right_cursor - CONTROL_BUTTON_GAP_LOGICAL - SUBTITLE_BUTTON_WIDTH_LOGICAL;
        let speed_x = sub_x - CONTROL_BUTTON_GAP_LOGICAL - SPEED_BUTTON_WIDTH_LOGICAL;
        if speed_x >= inner_left + CONTROL_BUTTON_WIDTH_LOGICAL + CONTROL_BUTTON_GAP_LOGICAL {
            right_widgets.push(ControlWidgetLayout {
                widget: ControlWidget::SubtitleButton,
                rect: LogicalRect {
                    x: sub_x,
                    y: row2_y,
                    width: SUBTITLE_BUTTON_WIDTH_LOGICAL,
                    height: row2_h,
                },
            });
            right_widgets.push(ControlWidgetLayout {
                widget: ControlWidget::SpeedButton,
                rect: LogicalRect {
                    x: speed_x,
                    y: row2_y,
                    width: SPEED_BUTTON_WIDTH_LOGICAL,
                    height: row2_h,
                },
            });
            right_cursor = speed_x;
        }
    }
    if is_small && can_show_fullscreen {
        let shot_x = right_cursor - CONTROL_BUTTON_GAP_LOGICAL - CONTROL_BUTTON_WIDTH_LOGICAL;
        if shot_x >= inner_left + CONTROL_BUTTON_WIDTH_LOGICAL + CONTROL_BUTTON_GAP_LOGICAL {
            right_widgets.push(ControlWidgetLayout {
                widget: ControlWidget::Screenshot,
                rect: LogicalRect {
                    x: shot_x,
                    y: row2_y,
                    width: CONTROL_BUTTON_WIDTH_LOGICAL,
                    height: row2_h,
                },
            });
            right_cursor = shot_x;
        }
    }
    right_widgets.reverse();
    let right_limit = if right_widgets.is_empty() {
        inner_right
    } else {
        right_cursor - CONTROL_BUTTON_GAP_LOGICAL
    };

    // 3) 下段左側グループ: 5 段階レスポンシブ縮退
    let mut x = inner_left;
    if x + CONTROL_BUTTON_WIDTH_LOGICAL <= inner_right {
        widgets.push(ControlWidgetLayout {
            widget: ControlWidget::PlayPause,
            rect: LogicalRect {
                x,
                y: row2_y,
                width: CONTROL_BUTTON_WIDTH_LOGICAL,
                height: row2_h,
            },
        });
        x += CONTROL_BUTTON_WIDTH_LOGICAL + CONTROL_BUTTON_GAP_LOGICAL;
    }

    // >= 480 px かつ VOD のみ前後スキップ（-5s / +5s）を表示
    if is_normal && !is_live {
        let skip_pair_w = SKIP_BUTTON_WIDTH_LOGICAL * 2.0 + CONTROL_BUTTON_GAP_LOGICAL;
        if x + skip_pair_w <= right_limit {
            widgets.push(ControlWidgetLayout {
                widget: ControlWidget::SkipBack,
                rect: LogicalRect {
                    x,
                    y: row2_y,
                    width: SKIP_BUTTON_WIDTH_LOGICAL,
                    height: row2_h,
                },
            });
            x += SKIP_BUTTON_WIDTH_LOGICAL + CONTROL_BUTTON_GAP_LOGICAL;
            widgets.push(ControlWidgetLayout {
                widget: ControlWidget::SkipForward,
                rect: LogicalRect {
                    x,
                    y: row2_y,
                    width: SKIP_BUTTON_WIDTH_LOGICAL,
                    height: row2_h,
                },
            });
            x += SKIP_BUTTON_WIDTH_LOGICAL + CONTROL_BUTTON_GAP_LOGICAL;
        }
    }

    // >= 200 px: ミュートボタン
    if is_small && x + CONTROL_BUTTON_WIDTH_LOGICAL <= right_limit {
        widgets.push(ControlWidgetLayout {
            widget: ControlWidget::Mute,
            rect: LogicalRect {
                x,
                y: row2_y,
                width: CONTROL_BUTTON_WIDTH_LOGICAL,
                height: row2_h,
            },
        });
        x += CONTROL_BUTTON_WIDTH_LOGICAL + CONTROL_BUTTON_GAP_LOGICAL;
    }

    // >= 360 px: 音量スライダートラック
    if is_medium && x + VOLUME_TRACK_WIDTH_LOGICAL <= right_limit {
        widgets.push(ControlWidgetLayout {
            widget: ControlWidget::VolumeTrack,
            rect: LogicalRect {
                x,
                y: row2_y,
                width: VOLUME_TRACK_WIDTH_LOGICAL,
                height: row2_h,
            },
        });
        x += VOLUME_TRACK_WIDTH_LOGICAL + CONTROL_BUTTON_GAP_LOGICAL;
    }

    // >= 280 px: 音量数値ラベル
    if is_narrow && x + VOLUME_LABEL_WIDTH_LOGICAL <= right_limit {
        volume_label_rect = Some(LogicalRect {
            x,
            y: row2_y,
            width: VOLUME_LABEL_WIDTH_LOGICAL,
            height: row2_h,
        });
    }

    widgets.extend(right_widgets);

    Some(ControlBarLayout {
        bar_rect,
        seek_track_rect,
        time_rect,
        show_duration,
        live_badge_rect,
        jump_to_live_shows_dot,
        volume_label_rect,
        widgets,
    })
}

/// ポップオーバー（再生速度 / 字幕トラック）の配置・可視件数・スクロール範囲を計算する。
///
/// - アンカーボタン（`SpeedButton` / `SubtitleButton`）直上に下部バー上端から 6 px 空けて配置する。
/// - 左右は Zone 1 リサイズ帯（`8 px`）の内側へクランプし、上端は `TITLE_BAR_HEIGHT_LOGICAL + 4 px` を下回らない。
/// - 最大可視件数は 8 件。ウィンドウ高さが狭い場合は利用可能高さから 3〜8 件へ動的縮小し、
///   3 件すら収まらない極小高またはアンカーボタン非表示時は `None` を返す（自動閉鎖トリガ）。
pub fn compute_popover_layout(
    kind: PopoverKind,
    window_size_logical: (f64, f64),
    control_layout: &ControlBarLayout,
    item_ids: &[PopoverItemId],
    scroll_offset: usize,
) -> Option<PopoverLayout> {
    compute_popover_layout_for_status_badge(
        kind,
        window_size_logical,
        control_layout,
        item_ids,
        scroll_offset,
        false,
    )
}

/// 状態バッジ表示有無を考慮し、`AboveBar` バッジ矩形と横方向に交差する場合のみ
/// 縦オフセット（`STATUS_BADGE_HEADROOM_LOGICAL`）を適用する 2D AABB 非交差版ポップオーバー配置計算。
pub fn compute_popover_layout_for_status_badge(
    kind: PopoverKind,
    window_size_logical: (f64, f64),
    control_layout: &ControlBarLayout,
    item_ids: &[PopoverItemId],
    scroll_offset: usize,
    has_status_badge: bool,
) -> Option<PopoverLayout> {
    let (win_w, win_h) = window_size_logical;
    if !win_w.is_finite()
        || !win_h.is_finite()
        || win_w <= 0.0
        || win_h <= 0.0
        || item_ids.is_empty()
    {
        return None;
    }

    let anchor_widget = match kind {
        PopoverKind::Speed => ControlWidget::SpeedButton,
        PopoverKind::Subtitle => ControlWidget::SubtitleButton,
    };
    let anchor = control_layout.widget_rect(anchor_widget)?;

    // 縦オフセットは横位置・幅と独立に決まるため先に横方向を確定し、
    // `AboveBar` バッジと横交差するときのみ縦オフセットを適用して不要な縮退・閉鎖を防ぐ。
    let max_allowed_w = (win_w - RESIZE_SIDE_BOTTOM_LOGICAL * 2.0).max(0.0);
    let preferred_w = match kind {
        PopoverKind::Speed => POPOVER_SPEED_WIDTH_LOGICAL,
        PopoverKind::Subtitle => POPOVER_SUBTITLE_MAX_WIDTH_LOGICAL,
    };
    let popover_w = preferred_w.min(max_allowed_w);
    if popover_w < 40.0 {
        return None;
    }
    let ideal_x = anchor.x + anchor.width * 0.5 - popover_w * 0.5;
    let min_x = RESIZE_SIDE_BOTTOM_LOGICAL;
    let max_x = (win_w - RESIZE_SIDE_BOTTOM_LOGICAL - popover_w).max(min_x);
    let x = ideal_x.clamp(min_x, max_x);

    let extra_offset = if has_status_badge {
        match compute_status_badge_placement(control_layout) {
            Some(placement)
                if placement.slot == StatusBadgeSlot::AboveBar
                    && x < placement.rect.right()
                    && x + popover_w > placement.rect.x =>
            {
                STATUS_BADGE_HEADROOM_LOGICAL
            }
            _ => 0.0,
        }
    } else {
        0.0
    };
    let min_y = TITLE_BAR_HEIGHT_LOGICAL + POPOVER_GAP_BELOW_TITLE_LOGICAL;
    let max_bottom = control_layout.bar_rect.y - POPOVER_GAP_ABOVE_BAR_LOGICAL - extra_offset;
    let available_h = max_bottom - min_y;
    if available_h <= POPOVER_PADDING_Y_LOGICAL * 2.0 {
        return None;
    }
    let max_rows_by_height = ((available_h - POPOVER_PADDING_Y_LOGICAL * 2.0)
        / POPOVER_ROW_HEIGHT_LOGICAL)
        .floor() as usize;
    if max_rows_by_height < POPOVER_MIN_VISIBLE_ITEMS {
        return None;
    }

    let total_items = item_ids.len();
    let visible_items = total_items
        .min(POPOVER_MAX_VISIBLE_ITEMS)
        .min(max_rows_by_height);
    if visible_items == 0 {
        return None;
    }

    let popover_h =
        visible_items as f64 * POPOVER_ROW_HEIGHT_LOGICAL + POPOVER_PADDING_Y_LOGICAL * 2.0;
    let y = (max_bottom - popover_h).max(min_y);

    let max_scroll_offset = total_items.saturating_sub(visible_items);
    let clamped_scroll = scroll_offset.min(max_scroll_offset);
    let has_scrollbar = total_items > visible_items && visible_items > 0;
    let item_w = if has_scrollbar {
        (popover_w - POPOVER_SCROLLBAR_RESERVED_WIDTH_LOGICAL).max(0.0)
    } else {
        popover_w
    };
    let mut items = Vec::with_capacity(visible_items);
    for (idx, &id) in item_ids
        .iter()
        .skip(clamped_scroll)
        .take(visible_items)
        .enumerate()
    {
        items.push(PopoverItemLayout {
            id,
            rect: LogicalRect {
                x,
                y: y + POPOVER_PADDING_Y_LOGICAL + idx as f64 * POPOVER_ROW_HEIGHT_LOGICAL,
                width: item_w,
                height: POPOVER_ROW_HEIGHT_LOGICAL,
            },
        });
    }

    Some(PopoverLayout {
        kind,
        rect: LogicalRect {
            x,
            y,
            width: popover_w,
            height: popover_h,
        },
        items,
        total_items,
        visible_items,
        scroll_offset: clamped_scroll,
        max_scroll_offset,
    })
}

/// シークバー論理矩形上の水平座標 `x` を `[0.0, 1.0]` 比率へ変換する。
pub fn seek_ratio_at_x(track: LogicalRect, x: f64) -> f64 {
    if !x.is_finite() || !track.width.is_finite() || track.width <= 0.0 {
        return 0.0;
    }
    ((x - track.x) / track.width).clamp(0.0, 1.0)
}

/// 音量スライダー論理矩形上の水平座標 `x` を `0.0..=130.0`（1% 刻み）へ変換する。
pub fn volume_percent_at_x(track: LogicalRect, x: f64) -> f64 {
    (seek_ratio_at_x(track, x) * MAX_VOLUME_PERCENT)
        .round()
        .clamp(0.0, MAX_VOLUME_PERCENT)
}

/// 論理座標がウィンドウクライアント領域 `[0, w) x [0, h)` 内にあるか判定する。
pub fn is_pos_in_window(pos_logical: (f64, f64), window_size_logical: (f64, f64)) -> bool {
    let (x, y) = pos_logical;
    let (w, h) = window_size_logical;
    x.is_finite()
        && y.is_finite()
        && w.is_finite()
        && h.is_finite()
        && w > 0.0
        && h > 0.0
        && (0.0..w).contains(&x)
        && (0.0..h).contains(&y)
}

/// 6 段階ヒットテストの入力コンテキスト。
#[derive(Debug, Clone, Copy)]
pub struct HitTestContext<'a> {
    pub window_size_logical: (f64, f64),
    pub overlay_visible: bool,
    pub fullscreen: bool,
    pub maximized: bool,
    pub is_live: bool,
    pub has_hour: bool,
    pub popover: Option<&'a PopoverLayout>,
}

/// 優先順 `Resize -> Popover -> TitleBarButton -> ControlBarWidget -> ControlBarBackground -> TitleBarDrag -> VideoCanvas`
/// で 6 段階ヒットテストを行う。
pub fn hit_test_window_with_context(pos_logical: (f64, f64), ctx: &HitTestContext<'_>) -> HitZone {
    if !is_pos_in_window(pos_logical, ctx.window_size_logical) {
        return HitZone::VideoCanvas;
    }
    let (x, y) = pos_logical;
    let (w, h) = ctx.window_size_logical;

    // 1. Resize（通常窓のみ。フルスクリーンおよび最大化時は無効）
    if !ctx.fullscreen && !ctx.maximized {
        let on_top = y < RESIZE_TOP_LOGICAL;
        let on_bottom = y >= h - RESIZE_SIDE_BOTTOM_LOGICAL;
        let on_left = x < RESIZE_SIDE_BOTTOM_LOGICAL;
        let on_right = x >= w - RESIZE_SIDE_BOTTOM_LOGICAL;

        if on_top || on_bottom || on_left || on_right {
            let corner_x = RESIZE_CORNER_LOGICAL.min(w * 0.5);
            let corner_y = RESIZE_CORNER_LOGICAL.min(h * 0.5);
            let near_left = x < corner_x;
            let near_right = x >= w - corner_x;
            let near_top = y < corner_y;
            let near_bottom = y >= h - corner_y;

            let edge = if (on_top && near_left) || (on_left && near_top) {
                ResizeEdge::NorthWest
            } else if (on_top && near_right) || (on_right && near_top) {
                ResizeEdge::NorthEast
            } else if (on_bottom && near_left) || (on_left && near_bottom) {
                ResizeEdge::SouthWest
            } else if (on_bottom && near_right) || (on_right && near_bottom) {
                ResizeEdge::SouthEast
            } else if on_top {
                ResizeEdge::North
            } else if on_bottom {
                ResizeEdge::South
            } else if on_left {
                ResizeEdge::West
            } else {
                ResizeEdge::East
            };
            return HitZone::Resize(edge);
        }
    }

    if ctx.overlay_visible {
        // 2. Popover（展開時最優先）
        if let Some(popover) = ctx.popover {
            for item in &popover.items {
                if item.rect.contains(x, y) {
                    return HitZone::PopoverItem(item.id);
                }
            }
            if popover.rect.contains(x, y) {
                return HitZone::PopoverBackground;
            }
        }

        // 3. TitleBarButton（上端 36 論理 px 以内）
        if (0.0..TITLE_BAR_HEIGHT_LOGICAL).contains(&y) {
            let layout = compute_title_bar_layout(w);
            for item in &layout.buttons {
                if item.rect.contains(x, y) {
                    return HitZone::TitleBarButton(item.button);
                }
            }
        }

        // 4. ControlBarWidget / ControlBarBackground（下端 64 論理 px 以内）
        if let Some(control_layout) = compute_control_bar_layout((w, h), ctx.is_live, ctx.has_hour)
        {
            if control_layout.bar_rect.contains(x, y) {
                for item in &control_layout.widgets {
                    if item.rect.contains(x, y) {
                        return HitZone::ControlBarWidget(item.widget);
                    }
                }
                return HitZone::ControlBarBackground;
            }
        }

        // 5. TitleBarDrag（上端タイトルバーのボタン外領域）
        if (0.0..TITLE_BAR_HEIGHT_LOGICAL).contains(&y) {
            return HitZone::TitleBarDrag;
        }
    }

    // 6. VideoCanvas
    HitZone::VideoCanvas
}

/// ポップオーバー未展開時の簡易 6 段階ヒットテスト。
pub fn hit_test_window(
    pos_logical: (f64, f64),
    window_size_logical: (f64, f64),
    overlay_visible: bool,
    fullscreen: bool,
    maximized: bool,
    is_live: bool,
    has_hour: bool,
) -> HitZone {
    hit_test_window_with_context(
        pos_logical,
        &HitTestContext {
            window_size_logical,
            overlay_visible,
            fullscreen,
            maximized,
            is_live,
            has_hour,
            popover: None,
        },
    )
}

/// 論理高さ `36 px` に対するタイトルバー物理ピクセル高さを算出する（サーフェス高さ上限へクランプ）。
/// DPI スケール係数を 1/1000 単位へ量子化する（下限 0.25 = 250）。
pub fn quantize_scale_milli(scale: f64) -> u32 {
    if scale.is_finite() && scale > 0.0 {
        (scale * 1000.0).round().clamp(250.0, 100_000.0) as u32
    } else {
        1000
    }
}

/// 量子化済み `scale_milli` から復元した実効 DPI スケールを返す。
/// ヒットテスト・レイアウト計算・視覚キー構築・ラスタライズの全経路でこれを共有し、
/// 非整数 DPI（例: 5/3 = 167%）の段階境界幅でも描画と入力判定の乖離を防ぐ。
pub fn effective_overlay_scale(scale: f64) -> f64 {
    f64::from(quantize_scale_milli(scale)) / 1000.0
}

pub fn title_bar_height_px(scale_factor: f64, surface_height: u32) -> u32 {
    scaled_bar_height_px(TITLE_BAR_HEIGHT_LOGICAL, scale_factor, surface_height)
}

/// 論理高さ `64 px` に対する下部コントロールバー物理ピクセル高さを算出する（サーフェス高さ上限へクランプ）。
pub fn control_bar_height_px(scale_factor: f64, surface_height: u32) -> u32 {
    scaled_bar_height_px(CONTROL_BAR_HEIGHT_LOGICAL, scale_factor, surface_height)
}

/// ホバー時刻ピル表示時に下部バー描画クアッド上端へ付与する透明ヘッドルーム（物理 px）を算出する。
pub fn control_bar_headroom_px(scale_factor: f64, surface_height: u32, bar_height_px: u32) -> u32 {
    scaled_headroom_px(
        SEEK_PILL_HEADROOM_LOGICAL,
        scale_factor,
        surface_height,
        bar_height_px,
    )
}

/// 狭幅時の静的状態バッジ用に下部バー描画クアッド上端へ付与する透明ヘッドルーム（物理 px）を算出する。
pub fn control_bar_badge_headroom_px(
    scale_factor: f64,
    surface_height: u32,
    bar_height_px: u32,
) -> u32 {
    scaled_headroom_px(
        STATUS_BADGE_HEADROOM_LOGICAL,
        scale_factor,
        surface_height,
        bar_height_px,
    )
}

fn scaled_headroom_px(
    logical_height: f64,
    scale_factor: f64,
    surface_height: u32,
    bar_height_px: u32,
) -> u32 {
    if surface_height == 0 || bar_height_px == 0 {
        return 0;
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let raw = (logical_height * scale).round().max(1.0) as u32;
    raw.min(surface_height.saturating_sub(bar_height_px))
}

/// 静的状態バッジの配置矩形と配置スロットを返す。
/// - `StatusBadgeSlot::StaticRow2`: 下段左右グループ間の空き領域へ非重複で配置できる（静的層内）。
/// - `StatusBadgeSlot::AboveBar`: 狭幅のため操作行の外側（バー上端の透明ヘッドルーム）へ配置し、
///   「ライブ先頭へ」ボタンやシークバーとの重なりをゼロにする。
pub fn compute_status_badge_placement(layout: &ControlBarLayout) -> Option<StatusBadgePlacement> {
    let bar = layout.bar_rect;
    let inner_left = CONTROL_BAR_PADDING_X_LOGICAL;
    let inner_right = (bar.width - CONTROL_BAR_PADDING_X_LOGICAL).max(inner_left);
    let inner_width = (inner_right - inner_left).max(0.0);
    if inner_width < 24.0 {
        return None;
    }

    let row1_y = bar.y + CONTROL_BAR_TOP_PADDING_LOGICAL;
    let row2_y = row1_y + CONTROL_BAR_SEEK_ROW_HEIGHT_LOGICAL + CONTROL_BAR_ROW_GAP_LOGICAL;
    let row2_h = CONTROL_BAR_BUTTON_ROW_HEIGHT_LOGICAL;

    let mut left_end = inner_left;
    let mut right_start = inner_right;
    for item in &layout.widgets {
        if item.rect.y < row2_y - 0.5 {
            continue;
        }
        match item.widget {
            ControlWidget::Screenshot
            | ControlWidget::SpeedButton
            | ControlWidget::SubtitleButton
            | ControlWidget::Fullscreen => {
                right_start = right_start.min(item.rect.x);
            }
            _ => {
                left_end = left_end.max(item.rect.right());
            }
        }
    }
    if let Some(vol_rect) = layout.volume_label_rect {
        if vol_rect.y >= row2_y - 0.5 {
            left_end = left_end.max(vol_rect.right());
        }
    }

    let gap = right_start - left_end;
    let badge_h = STATUS_BADGE_HEIGHT_LOGICAL.min(row2_h);
    if gap >= STATUS_BADGE_WIDTH_LOGICAL + 8.0 {
        let rect = LogicalRect {
            x: left_end + (gap - STATUS_BADGE_WIDTH_LOGICAL) * 0.5,
            y: row2_y + (row2_h - badge_h) * 0.5,
            width: STATUS_BADGE_WIDTH_LOGICAL,
            height: badge_h,
        };
        return Some(StatusBadgePlacement {
            rect,
            slot: StatusBadgeSlot::StaticRow2,
        });
    }

    let badge_w = STATUS_BADGE_WIDTH_LOGICAL.min(inner_width);
    let badge_y =
        bar.y - STATUS_BADGE_HEADROOM_LOGICAL + (STATUS_BADGE_HEADROOM_LOGICAL - badge_h) * 0.5;
    let rect = LogicalRect {
        x: inner_left + (inner_width - badge_w) * 0.5,
        y: badge_y,
        width: badge_w,
        height: badge_h,
    };
    Some(StatusBadgePlacement {
        rect,
        slot: StatusBadgeSlot::AboveBar,
    })
}

fn scaled_bar_height_px(logical_height: f64, scale_factor: f64, surface_height: u32) -> u32 {
    if surface_height == 0 {
        return 0;
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let px = (logical_height * scale).round().max(1.0) as u32;
    px.min(surface_height)
}
