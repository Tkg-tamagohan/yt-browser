//! 最小自社テキスト入力コンポーネント（Windows MS-IME かな漢字変換・選択・コピペ・Enter 確定・無効状態・テーマ対応）。

use std::ops::Range;

use gpui::{
    actions, div, fill, point, prelude::*, px, relative, size, App, Bounds, ClipboardItem, Context,
    CursorStyle, Element, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, GlobalElementId, IntoElement, KeyBinding, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine,
    SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window,
};

use crate::theme::Theme;

actions!(
    ytb_text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        Paste,
        Copy,
        Cut,
        Submit,
        Cancel,
    ]
);

/// `TextInput` 用のキーバインドを GPUI アプリケーションへ登録する。
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("YtbTextInput")),
        KeyBinding::new("delete", Delete, Some("YtbTextInput")),
        KeyBinding::new("left", Left, Some("YtbTextInput")),
        KeyBinding::new("right", Right, Some("YtbTextInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("YtbTextInput")),
        KeyBinding::new("shift-right", SelectRight, Some("YtbTextInput")),
        KeyBinding::new("ctrl-a", SelectAll, Some("YtbTextInput")),
        KeyBinding::new("home", Home, Some("YtbTextInput")),
        KeyBinding::new("end", End, Some("YtbTextInput")),
        KeyBinding::new("ctrl-v", Paste, Some("YtbTextInput")),
        KeyBinding::new("ctrl-c", Copy, Some("YtbTextInput")),
        KeyBinding::new("ctrl-x", Cut, Some("YtbTextInput")),
        KeyBinding::new("enter", Submit, Some("YtbTextInput")),
        KeyBinding::new("escape", Cancel, Some("YtbTextInput")),
    ]);
}

/// `TextInput` が発行するイベント。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextInputEvent {
    Change(String),
    Submit(String),
    Cancel,
    Focus,
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: SharedString,
    /// IME 未確定変換突入前の確定済み文字列（変換キャンセル時の誤 `Change` 送出防止用）。
    committed_content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    scroll_x: Pixels,
    is_selecting: bool,
    disabled: bool,
    masked: bool,
    theme: Theme,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl TextInput {
    pub fn new(cx: &mut Context<Self>, placeholder: impl Into<SharedString>, theme: Theme) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            committed_content: "".into(),
            placeholder: placeholder.into(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            scroll_x: px(0.0),
            is_selecting: false,
            disabled: false,
            masked: false,
            theme,
        }
    }

    /// 初期無効状態（`disabled = true`）で `TextInput` を生成する（構築時の不要 `cx.notify()` を回避）。
    pub fn new_disabled(
        cx: &mut Context<Self>,
        placeholder: impl Into<SharedString>,
        theme: Theme,
    ) -> Self {
        let mut input = Self::new(cx, placeholder, theme);
        input.disabled = true;
        input
    }

    /// 構築時に初期テキストを無通知で設定するビルダー。
    pub fn with_initial_text(mut self, text: impl Into<SharedString>) -> Self {
        let text = text.into();
        let len = text.len();
        self.content = text.clone();
        self.committed_content = text;
        self.selected_range = len..len;
        self
    }

    /// 構築時に伏せ表示（`*` マスク）を無通知で設定するビルダー。
    pub fn with_masked(mut self, masked: bool) -> Self {
        self.masked = masked;
        self
    }

    pub fn text(&self) -> &str {
        self.content.as_ref()
    }

    pub fn set_text(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.content = text.into();
        self.committed_content = self.content.clone();
        let len = self.content.len();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        self.scroll_x = px(0.0);
        cx.notify();
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        self.disabled = disabled;
        if disabled {
            self.is_selecting = false;
            self.marked_range = None;
            self.committed_content = self.content.clone();
        }
        cx.notify();
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    /// パスワード・トークン等の伏せ表示（`*` マスク）を切り替える。
    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        if self.masked != masked {
            self.masked = masked;
            cx.notify();
        }
    }

    #[allow(dead_code)]
    pub fn is_masked(&self) -> bool {
        self.masked
    }

    /// MS-IME 等による未確定変換テキストが存在するかを返す。
    pub fn has_marked_text(&self) -> bool {
        self.marked_range.is_some()
    }

    /// MS-IME 等の未確定変換範囲のみを解除する（入力済み文字列は保持）。
    ///
    /// `Window::blur()` は `EntityInputHandler::unmark_text` を自動発火しないため、
    /// フォーカス解除時に孤立した `marked_range` が残って `has_marked_text()` が
    /// `Escape` オーバーレイ閉鎖を阻害し続けるのを防ぐ。
    pub fn clear_marked_text(&mut self, cx: &mut Context<Self>) {
        if clear_marked_range(&mut self.marked_range) {
            self.committed_content = self.content.clone();
            cx.notify();
        }
    }

    pub fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx);
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        self.move_to(self.content.len(), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let single_line = text.replace(['\r', '\n'], " ");
            self.replace_text_in_range(None, &single_line, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.masked {
            return;
        }
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled || self.masked {
            return;
        }
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled || self.marked_range.is_some() {
            return;
        }
        cx.emit(TextInputEvent::Submit(self.content.to_string()));
    }

    fn cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled || self.marked_range.is_some() {
            return;
        }
        cx.emit(TextInputEvent::Cancel);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        cx.stop_propagation();
        self.is_selecting = true;
        window.focus(&self.focus_handle, cx);
        cx.emit(TextInputEvent::Focus);
        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting && !self.disabled {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if self.masked {
            let expected = mask_display_text(self.content.as_ref());
            if line.text.as_ref() != expected {
                return clamp_to_char_boundary(self.content.as_ref(), self.cursor_offset());
            }
            if position.y < bounds.top() {
                return 0;
            }
            if position.y > bounds.bottom() {
                return self.content.len();
            }
            let masked_idx = line.closest_index_for_x(position.x - bounds.left() + self.scroll_x);
            return masked_byte_to_content_byte(self.content.as_ref(), masked_idx);
        }
        if line.text != self.content {
            return clamp_to_char_boundary(self.content.as_ref(), self.cursor_offset());
        }
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        resolve_mouse_offset(
            self.content.as_ref(),
            line.text.as_ref(),
            line.closest_index_for_x(position.x - bounds.left() + self.scroll_x),
            self.cursor_offset(),
        )
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify();
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        offset_to_utf16_in(self.content.as_ref(), offset)
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        range_from_utf16_in(self.content.as_ref(), range_utf16)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .char_indices()
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .char_indices()
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }
}

/// 伏せ入力時は IME/アクセシビリティ側へ平文を返さないよう `None` とする。
fn masked_text_for_range(masked: bool, content: &str, range: Range<usize>) -> Option<String> {
    if masked {
        None
    } else {
        Some(content[range].to_string())
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        if self.masked {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        masked_text_for_range(self.masked, &self.content, range)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
        self.committed_content = self.content.clone();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        let new_cursor = range.start + new_text.len();
        self.selected_range = new_cursor..new_cursor;
        self.selection_reversed = false;
        self.marked_range.take();
        self.committed_content = self.content.clone();
        cx.emit(TextInputEvent::Change(self.content.to_string()));
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        let outcome = apply_replace_and_mark(
            self.content.as_ref(),
            self.committed_content.as_ref(),
            range,
            new_text,
            new_selected_range_utf16.as_ref(),
        );
        self.content = outcome.content.into();
        self.marked_range = outcome.marked_range;
        self.selected_range = outcome.selected_range;
        self.selection_reversed = outcome.selection_reversed;
        if self.marked_range.is_none() {
            self.committed_content = self.content.clone();
        }
        if outcome.emit_change {
            cx.emit(TextInputEvent::Change(self.content.to_string()));
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let clamped_start = clamp_to_char_boundary(self.content.as_ref(), range.start);
        let clamped_end = clamp_to_char_boundary(self.content.as_ref(), range.end);
        let is_zero_origin = self.content.is_empty() || (clamped_start == 0 && clamped_end == 0);
        let last_layout = self.last_layout.as_ref();
        let (start_x, end_x) = if self.masked {
            if is_zero_origin {
                (px(0.0), px(0.0))
            } else {
                let line = last_layout?;
                let expected = mask_display_text(self.content.as_ref());
                if line.text.as_ref() != expected {
                    return None;
                }
                let ms = content_byte_to_masked_byte(self.content.as_ref(), clamped_start);
                let me = content_byte_to_masked_byte(self.content.as_ref(), clamped_end);
                (line.x_for_index(ms), line.x_for_index(me))
            }
        } else {
            resolve_bounds_x_offsets(
                self.content.as_ref(),
                range,
                last_layout.map(|line| line.text.as_ref()),
                |idx| last_layout.map_or(px(0.0), |line| line.x_for_index(idx)),
            )?
        };
        let (vis_start_x, vis_end_x) = apply_scroll_to_ime_bounds_x(
            start_x,
            end_x,
            self.scroll_x,
            bounds.size.width,
            is_zero_origin,
        );
        Some(Bounds::from_corners(
            point(bounds.left() + vis_start_x, bounds.top()),
            point(bounds.left() + vis_end_x, bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        pt: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&pt)?;
        let last_layout = self.last_layout.as_ref()?;
        if self.masked {
            let expected = mask_display_text(self.content.as_ref());
            if last_layout.text.as_ref() != expected {
                return None;
            }
            let masked_idx = last_layout.index_for_x(line_point.x + self.scroll_x)?;
            let utf8_index = masked_byte_to_content_byte(self.content.as_ref(), masked_idx);
            return Some(self.offset_to_utf16(utf8_index));
        }
        if last_layout.text != self.content {
            return None;
        }
        let utf8_index = last_layout.index_for_x(line_point.x + self.scroll_x)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
    scroll_x: Pixels,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let theme = input.theme;
        let disabled = input.disabled;
        let masked = input.masked;
        let prev_scroll_x = input.scroll_x;
        let style = window.text_style();

        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), theme.fg_muted)
        } else {
            let shown = if masked {
                SharedString::from(mask_display_text(content.as_ref()))
            } else {
                content.clone()
            };
            let color = if disabled {
                theme.fg_muted
            } else {
                theme.fg_strong
            };
            (shown, color)
        };

        let map_idx = |byte_idx: usize| -> usize {
            if masked && !content.is_empty() {
                content_byte_to_masked_byte(content.as_ref(), byte_idx)
            } else {
                byte_idx
            }
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = input.marked_range.as_ref() {
            let m_start = map_idx(marked_range.start);
            let m_end = map_idx(marked_range.end);
            vec![
                TextRun {
                    len: m_start,
                    ..run.clone()
                },
                TextRun {
                    len: m_end.saturating_sub(m_start),
                    underline: Some(UnderlineStyle {
                        color: Some(theme.accent),
                        thickness: px(2.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len().saturating_sub(m_end),
                    ..run
                },
            ]
            .into_iter()
            .filter(|r| r.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let cursor_pos = line.x_for_index(map_idx(cursor));
        let scroll_x = if content.is_empty() {
            px(0.0)
        } else {
            compute_horizontal_scroll_offset(
                prev_scroll_x,
                cursor_pos,
                line.width,
                bounds.size.width,
            )
        };
        let visible_w = bounds.size.width.max(px(0.0));
        let mut selection_color = theme.accent;
        selection_color.a = 0.28;
        let (selection, cursor_quad) = if disabled {
            (None, None)
        } else if selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_pos - scroll_x, bounds.top()),
                        size(px(2.0), bounds.bottom() - bounds.top()),
                    ),
                    theme.accent,
                )),
            )
        } else {
            let sel_start = (line.x_for_index(map_idx(selected_range.start)) - scroll_x)
                .clamp(px(0.0), visible_w);
            let sel_end = (line.x_for_index(map_idx(selected_range.end)) - scroll_x)
                .clamp(px(0.0), visible_w);
            (
                Some(fill(
                    Bounds::from_corners(
                        point(bounds.left() + sel_start, bounds.top()),
                        point(bounds.left() + sel_end, bounds.bottom()),
                    ),
                    selection_color,
                )),
                None,
            )
        };
        PrepaintState {
            line: Some(line),
            cursor: cursor_quad,
            selection,
            scroll_x,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (focus_handle, disabled) = {
            let input = self.input.read(cx);
            (input.focus_handle.clone(), input.disabled)
        };
        if !disabled {
            window.handle_input(
                &focus_handle,
                ElementInputHandler::new(bounds, self.input.clone()),
                cx,
            );
        }
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        if let Some(line) = prepaint.line.take() {
            let _ = line.paint(
                point(bounds.origin.x - prepaint.scroll_x, bounds.origin.y),
                window.line_height(),
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            );
            if !disabled && focus_handle.is_focused(window) {
                if let Some(cursor) = prepaint.cursor.take() {
                    window.paint_quad(cursor);
                }
            }
            let scroll_x = prepaint.scroll_x;
            self.input.update(cx, |input, _cx| {
                input.last_layout = Some(line);
                input.last_bounds = Some(bounds);
                input.scroll_x = scroll_x;
            });
        }
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = !self.disabled && self.focus_handle.is_focused(window);
        let theme = self.theme;
        let bg = if self.disabled {
            theme.bg_deep
        } else {
            theme.bg_raise
        };
        let border = if focused { theme.accent } else { theme.border };

        div()
            .flex()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .key_context("YtbTextInput")
            .track_focus(&self.focus_handle)
            .cursor(if self.disabled {
                CursorStyle::Arrow
            } else {
                CursorStyle::IBeam
            })
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::cancel))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .px_3()
            .py_1p5()
            .rounded_md()
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_color(if self.disabled {
                theme.fg_muted
            } else {
                theme.fg_strong
            })
            .line_height(px(22.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(TextElement {
                        input: cx.entity().clone(),
                    }),
            )
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

const CARET_WIDTH_PX: f32 = 2.0;

/// キャレットが可視幅 `[scroll_x, scroll_x + visible_width]` 内に収まるよう
/// 水平スクロールオフセットを計算する。
fn compute_horizontal_scroll_offset(
    current_scroll_x: Pixels,
    cursor_x: Pixels,
    text_width: Pixels,
    visible_width: Pixels,
) -> Pixels {
    let caret_w = px(CARET_WIDTH_PX);
    if visible_width <= px(0.0) || text_width + caret_w <= visible_width {
        return px(0.0);
    }
    let max_scroll = (text_width + caret_w - visible_width).max(px(0.0));
    let mut scroll = current_scroll_x.clamp(px(0.0), max_scroll);
    if cursor_x < scroll {
        scroll = cursor_x;
    } else if cursor_x + caret_w > scroll + visible_width {
        scroll = (cursor_x + caret_w - visible_width).max(px(0.0));
    }
    scroll.clamp(px(0.0), max_scroll)
}

/// `bounds_for_range` の X オフセットへ水平スクロールを適用し、可視枠内へクランプする。
/// 空欄または `0..0`（`is_zero_origin == true`）時は左端 `(px(0.0), px(0.0))` を維持する。
fn apply_scroll_to_ime_bounds_x(
    start_x: Pixels,
    end_x: Pixels,
    scroll_x: Pixels,
    visible_width: Pixels,
    is_zero_origin: bool,
) -> (Pixels, Pixels) {
    if is_zero_origin {
        return (px(0.0), px(0.0));
    }
    let max_x = visible_width.max(px(0.0));
    (
        (start_x - scroll_x).clamp(px(0.0), max_x),
        (end_x - scroll_x).clamp(px(0.0), max_x),
    )
}

/// 任意文字列 `s` における UTF-16 オフセットを UTF-8 バイト境界へ変換する。
fn offset_from_utf16_in(s: &str, offset: usize) -> usize {
    let mut utf8_offset = 0;
    let mut utf16_count = 0;
    for ch in s.chars() {
        if utf16_count >= offset {
            break;
        }
        utf16_count += ch.len_utf16();
        utf8_offset += ch.len_utf8();
    }
    utf8_offset
}

/// 任意文字列 `s` における UTF-8 バイトオフセットを UTF-16 オフセットへ変換する。
fn offset_to_utf16_in(s: &str, offset: usize) -> usize {
    let mut utf16_offset = 0;
    let mut utf8_count = 0;
    for ch in s.chars() {
        if utf8_count >= offset {
            break;
        }
        utf8_count += ch.len_utf8();
        utf16_offset += ch.len_utf16();
    }
    utf16_offset
}

fn range_from_utf16_in(s: &str, range_utf16: &Range<usize>) -> Range<usize> {
    let start = offset_from_utf16_in(s, range_utf16.start);
    let end = offset_from_utf16_in(s, range_utf16.end);
    if start <= end {
        start..end
    } else {
        end..start
    }
}

/// IME 未確定文字列 `new_text` 内の相対 UTF-16 選択範囲を、本文全体の UTF-8 範囲へ変換する。
fn compute_marked_selection_utf8(
    insert_start_utf8: usize,
    new_text: &str,
    new_selected_range_utf16: Option<&Range<usize>>,
) -> Range<usize> {
    new_selected_range_utf16
        .map(|r| range_from_utf16_in(new_text, r))
        .map(|rel| insert_start_utf8 + rel.start..insert_start_utf8 + rel.end)
        .unwrap_or_else(|| insert_start_utf8 + new_text.len()..insert_start_utf8 + new_text.len())
}

#[derive(Debug, PartialEq, Eq)]
struct MarkedReplaceOutcome {
    content: String,
    marked_range: Option<Range<usize>>,
    selected_range: Range<usize>,
    selection_reversed: bool,
    emit_change: bool,
}

/// `replace_and_mark_text_in_range` の状態遷移を純粋関数として適用する。
///
/// 未確定途中入力での過剰な `Change` 発火を避けつつ `selection_reversed` を明示解除し、
/// `new_text.is_empty()` かつ未確定変換前の確定値（`committed_content`）と異なる場合のみ
/// `emit_change = true` を返す。
fn apply_replace_and_mark(
    prev_content: &str,
    committed_content: &str,
    range: Range<usize>,
    new_text: &str,
    new_selected_range_utf16: Option<&Range<usize>>,
) -> MarkedReplaceOutcome {
    let content = prev_content[0..range.start].to_owned() + new_text + &prev_content[range.end..];
    let marked_range = if new_text.is_empty() {
        None
    } else {
        Some(range.start..range.start + new_text.len())
    };
    let selected_range =
        compute_marked_selection_utf8(range.start, new_text, new_selected_range_utf16);
    let emit_change = new_text.is_empty() && content != committed_content;
    MarkedReplaceOutcome {
        content,
        marked_range,
        selected_range,
        selection_reversed: false,
        emit_change,
    }
}

/// 未確定変換範囲のみを解除し、状態変化があった場合のみ `true` を返す。
fn clear_marked_range(marked_range: &mut Option<Range<usize>>) -> bool {
    marked_range.take().is_some()
}

/// バイトオフセット `offset` を `s` の末尾以内かつ有効な UTF-8 文字境界へ切り下げる。
fn clamp_to_char_boundary(s: &str, offset: usize) -> usize {
    let mut idx = offset.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// マウス座標から得たオフセットを現在の本文 `content` に対して安全な UTF-8 境界へ解決する。
///
/// `layout_text != content` のときは古いレイアウトからのオフセットを破棄し、
/// `fallback_cursor` を文字境界へ丸めて返す。
fn resolve_mouse_offset(
    content: &str,
    layout_text: &str,
    closest_index: usize,
    fallback_cursor: usize,
) -> usize {
    if layout_text != content {
        return clamp_to_char_boundary(content, fallback_cursor);
    }
    clamp_to_char_boundary(content, closest_index)
}

/// `bounds_for_range` の横方向オフセット `(start_x, end_x)` を解決する。
///
/// 空欄時は `TextElement::prepaint` がプレースホルダ文字列をシェイプして
/// `last_layout` へ保存するため、`last_layout.text != content` となる。
/// `content` が空または `0..0` 範囲のときは `last_layout` に依存せず左端
/// `(px(0.0), px(0.0))` を返し、Windows MS-IME の `WM_IME_STARTCOMPOSITION`
/// における候補窓位置設定と `HIMC` 解放を維持する。非ゼロ範囲のみ
/// `layout_text == Some(content)` を要求して古いレイアウト参照を防ぐ。
fn mask_display_text(content: &str) -> String {
    "*".repeat(content.chars().count())
}

fn content_byte_to_masked_byte(content: &str, byte_idx: usize) -> usize {
    let clamped = clamp_to_char_boundary(content, byte_idx);
    content[..clamped].chars().count()
}

fn masked_byte_to_content_byte(content: &str, masked_idx: usize) -> usize {
    content
        .char_indices()
        .nth(masked_idx)
        .map(|(i, _)| i)
        .unwrap_or(content.len())
}

fn resolve_bounds_x_offsets<F>(
    content: &str,
    range: Range<usize>,
    layout_text: Option<&str>,
    mut x_for_index: F,
) -> Option<(Pixels, Pixels)>
where
    F: FnMut(usize) -> Pixels,
{
    let start = clamp_to_char_boundary(content, range.start);
    let end = clamp_to_char_boundary(content, range.end);
    if content.is_empty() || (start == 0 && end == 0) {
        return Some((px(0.0), px(0.0)));
    }
    let text = layout_text?;
    if text != content {
        return None;
    }
    Some((x_for_index(start), x_for_index(end)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_conversion_handles_ascii_multibyte_and_surrogate_pairs() {
        let s = "aあ😀b";
        // UTF-16: 'a'=1, 'あ'=1, '😀'=2, 'b'=1 -> total 5
        // UTF-8:  'a'=1, 'あ'=3, '😀'=4, 'b'=1 -> total 9
        assert_eq!(offset_from_utf16_in(s, 0), 0);
        assert_eq!(offset_from_utf16_in(s, 1), 1);
        assert_eq!(offset_from_utf16_in(s, 2), 4);
        assert_eq!(offset_from_utf16_in(s, 4), 8);
        assert_eq!(offset_from_utf16_in(s, 5), 9);
        assert_eq!(offset_from_utf16_in(s, 99), 9);

        assert_eq!(offset_to_utf16_in(s, 0), 0);
        assert_eq!(offset_to_utf16_in(s, 1), 1);
        assert_eq!(offset_to_utf16_in(s, 4), 2);
        assert_eq!(offset_to_utf16_in(s, 8), 4);
        assert_eq!(offset_to_utf16_in(s, 9), 5);
    }

    #[test]
    fn marked_selection_uses_new_text_relative_utf16_offsets() {
        // 先頭 ASCII "a" (1B) の後に MS-IME で "あい" (6B) を変換入力（選択 1..1）
        let content_1 = "aあい";
        let sel_1 = compute_marked_selection_utf8(1, "あい", Some(&(1..1)));
        assert_eq!(sel_1, 4..4);
        assert!(content_1.is_char_boundary(sel_1.start));
        assert!(content_1.is_char_boundary(sel_1.end));

        // 先頭日本語 "あ" (3B) の後に半角 "a" (1B) を入力（選択 1..1）
        let content_2 = "あa";
        let sel_2 = compute_marked_selection_utf8(3, "a", Some(&(1..1)));
        assert_eq!(sel_2, 4..4);
        assert!(sel_2.end <= content_2.len());
        assert!(content_2.is_char_boundary(sel_2.start));
    }

    /// TI-01: `clear_marked_range` は未確定変換範囲のみを解除し、2 回目以降は変化なしを返す。
    #[test]
    fn ti_01_clear_marked_range_clears_only_marked_and_is_idempotent() {
        let content = String::from("プレイリスト候補");
        let mut marked_range = Some(0..content.len());

        assert!(clear_marked_range(&mut marked_range));
        assert_eq!(marked_range, None);
        assert_eq!(content, "プレイリスト候補");

        // 既に None の状態では再通知不要（false）
        assert!(!clear_marked_range(&mut marked_range));
        assert_eq!(marked_range, None);
    }

    /// TI-02: マルチバイト・サロゲートペア・範囲外オフセットを常に UTF-8 文字境界へ丸める。
    #[test]
    fn ti_02_clamp_to_char_boundary_handles_multibyte_surrogate_and_oob() {
        assert_eq!(clamp_to_char_boundary("", 0), 0);
        assert_eq!(clamp_to_char_boundary("", 10), 0);

        let s = "aあ😀b";
        // 'a': [0..1), 'あ': [1..4), '😀': [4..8), 'b': [8..9)
        assert_eq!(clamp_to_char_boundary(s, 0), 0);
        assert_eq!(clamp_to_char_boundary(s, 1), 1);
        assert_eq!(clamp_to_char_boundary(s, 2), 1);
        assert_eq!(clamp_to_char_boundary(s, 3), 1);
        assert_eq!(clamp_to_char_boundary(s, 4), 4);
        assert_eq!(clamp_to_char_boundary(s, 5), 4);
        assert_eq!(clamp_to_char_boundary(s, 7), 4);
        assert_eq!(clamp_to_char_boundary(s, 8), 8);
        assert_eq!(clamp_to_char_boundary(s, 9), 9);
        assert_eq!(clamp_to_char_boundary(s, 99), 9);

        for raw in 0..=15 {
            let clamped = clamp_to_char_boundary(s, raw);
            assert!(clamped <= s.len());
            assert!(s.is_char_boundary(clamped));
        }
    }

    /// TI-03: 古い `layout_text` 不一致時は `fallback_cursor` へフォールバックし、一致時も境界丸めする。
    #[test]
    fn ti_03_resolve_mouse_offset_guards_stale_layout_and_clamps_boundary() {
        let content = "あいう"; // 9 bytes: [0, 3, 6, 9]
        let stale_layout = "あいうえおかきくけこ";

        // 不一致時: 古いレイアウト由来の範囲外インデックス 20 を使わず、fallback_cursor を境界丸め
        assert_eq!(resolve_mouse_offset(content, stale_layout, 20, 6), 6);
        assert_eq!(resolve_mouse_offset(content, stale_layout, 20, 5), 3);
        assert_eq!(resolve_mouse_offset(content, stale_layout, 20, 99), 9);

        // 一致時: closest_index を使用し、非境界や範囲外でも安全な境界へ丸める
        assert_eq!(resolve_mouse_offset(content, content, 3, 0), 3);
        assert_eq!(resolve_mouse_offset(content, content, 4, 0), 3);
        assert_eq!(resolve_mouse_offset(content, content, 20, 0), 9);
    }

    /// TI-04: 空欄プレースホルダ描画時の `0..0` は左端 `px(0.0)` を返し、非ゼロ範囲の古いレイアウト不一致は `None` を返す。
    #[test]
    fn ti_04_resolve_bounds_x_offsets_handles_empty_placeholder_and_stale_layout() {
        // 空欄かつ last_layout にプレースホルダが入っていても 0..0 は左端キャレットを返し、x_for_index を呼ばない
        let mut called = 0usize;
        let empty_with_placeholder =
            resolve_bounds_x_offsets("", 0..0, Some("検索キーワード"), |_| {
                called += 1;
                px(99.0)
            });
        assert_eq!(empty_with_placeholder, Some((px(0.0), px(0.0))));
        assert_eq!(called, 0);

        // 空欄かつ last_layout 未構築 (None) でも左端キャレットを返す
        let empty_no_layout = resolve_bounds_x_offsets("", 0..0, None, |_| {
            called += 1;
            px(99.0)
        });
        assert_eq!(empty_no_layout, Some((px(0.0), px(0.0))));
        assert_eq!(called, 0);

        // 非空本文でも先頭 0..0 は last_layout 不一致に依存せず左端を返す
        let non_empty_zero =
            resolve_bounds_x_offsets("あいう", 0..0, Some("古い文字列"), |_| {
                called += 1;
                px(99.0)
            });
        assert_eq!(non_empty_zero, Some((px(0.0), px(0.0))));
        assert_eq!(called, 0);

        // 非空本文で非ゼロ範囲かつ古いレイアウト不一致（または None）は None を返し、x_for_index を呼ばない
        assert_eq!(
            resolve_bounds_x_offsets("あいう", 3..6, Some("あいうえお"), |_| {
                called += 1;
                px(99.0)
            }),
            None
        );
        assert_eq!(
            resolve_bounds_x_offsets("あいう", 3..6, None, |_| {
                called += 1;
                px(99.0)
            }),
            None
        );
        assert_eq!(called, 0);

        // 非空本文でレイアウト一致時は x_for_index の値を返す（非境界オフセットも丸めて渡される）
        let matched = resolve_bounds_x_offsets("あいう", 4..9, Some("あいう"), |idx| {
            called += 1;
            px((idx as f32) * 4.0)
        });
        assert_eq!(matched, Some((px(12.0), px(36.0))));
        assert_eq!(called, 2);
    }

    /// TI-06: 伏せ入力マスク表示とバイト位置⇔マスク文字位置の相互変換を検証する。
    #[test]
    fn ti_06_masked_display_and_index_mapping() {
        let s = "aあ😀b";
        assert_eq!(mask_display_text(s), "****");
        // 'a':0, 'あ':1, '😀':4, 'b':8, end:9
        assert_eq!(content_byte_to_masked_byte(s, 0), 0);
        assert_eq!(content_byte_to_masked_byte(s, 1), 1);
        assert_eq!(content_byte_to_masked_byte(s, 2), 1); // 非境界は文字開始へ丸め
        assert_eq!(content_byte_to_masked_byte(s, 4), 2);
        assert_eq!(content_byte_to_masked_byte(s, 8), 3);
        assert_eq!(content_byte_to_masked_byte(s, 9), 4);

        assert_eq!(masked_byte_to_content_byte(s, 0), 0);
        assert_eq!(masked_byte_to_content_byte(s, 1), 1);
        assert_eq!(masked_byte_to_content_byte(s, 2), 4);
        assert_eq!(masked_byte_to_content_byte(s, 3), 8);
        assert_eq!(masked_byte_to_content_byte(s, 4), 9);
        assert_eq!(masked_byte_to_content_byte(s, 99), 9);
    }

    /// GU-05: 伏せ入力時は `masked_text_for_range` が平文を返さず `None` を返すことを検証する。
    #[test]
    fn ti_07_masked_text_for_range_helper_hides_plaintext() {
        let sample = ["dummy", "val"].join("-");
        assert_eq!(masked_text_for_range(true, &sample, 0..sample.len()), None);
        assert_eq!(
            masked_text_for_range(false, &sample, 0..5),
            Some("dummy".to_string())
        );
    }

    /// TI-07: 長文入力時の水平スクロール追従クランプと IME 候補窓 X 座標クランプを検証する。
    #[test]
    fn ti_07_horizontal_scroll_tracks_caret_and_clamps_ime_bounds() {
        // 枠内に収まる場合は常に 0 へ戻る
        assert_eq!(
            compute_horizontal_scroll_offset(px(40.0), px(80.0), px(100.0), px(200.0)),
            px(0.0)
        );
        // 枠幅 200px に対しテキスト 320px、キャレット末尾 320px で右端へ追従（キャレット幅 2px 込み）
        assert_eq!(
            compute_horizontal_scroll_offset(px(0.0), px(320.0), px(320.0), px(200.0)),
            px(122.0)
        );
        // 既存のスクロール範囲内のキャレット移動ではスクロールを維持
        assert_eq!(
            compute_horizontal_scroll_offset(px(122.0), px(200.0), px(320.0), px(200.0)),
            px(122.0)
        );
        // 左端を超えてキャレットが戻った場合は左へ追従
        assert_eq!(
            compute_horizontal_scroll_offset(px(122.0), px(60.0), px(320.0), px(200.0)),
            px(60.0)
        );
        // 削除でテキストが短くなった場合は max_scroll へ巻き戻る
        assert_eq!(
            compute_horizontal_scroll_offset(px(122.0), px(220.0), px(240.0), px(200.0)),
            px(42.0)
        );

        // 0..0 または空欄時は scroll_x に依存せず左端 (0, 0) を維持
        assert_eq!(
            apply_scroll_to_ime_bounds_x(px(0.0), px(0.0), px(122.0), px(200.0), true),
            (px(0.0), px(0.0))
        );
        // 非ゼロ範囲は scroll_x を減算して [0, visible_width] にクランプ
        assert_eq!(
            apply_scroll_to_ime_bounds_x(px(280.0), px(320.0), px(122.0), px(200.0), false),
            (px(158.0), px(198.0))
        );
        assert_eq!(
            apply_scroll_to_ime_bounds_x(px(50.0), px(400.0), px(122.0), px(200.0), false),
            (px(0.0), px(200.0))
        );
    }

    /// TI-08: `replace_and_mark_text_in_range` が `selection_reversed` を解除し、IME キャンセルで確定値が変化した場合のみ `Change` を送出する。
    #[test]
    fn ti_08_replace_and_mark_resets_reversed_and_emits_change_only_on_cancel_diff() {
        // 1. 既存確定値 "a" 末尾への未確定入力では Change を発火しない
        let comp = apply_replace_and_mark("a", "a", 1..1, "か", Some(&(1..1)));
        assert_eq!(comp.content, "aか");
        assert_eq!(comp.marked_range, Some(1..4));
        assert_eq!(comp.selected_range, 4..4);
        assert!(!comp.selection_reversed);
        assert!(!comp.emit_change);

        // 2. 末尾への未確定入力を IME キャンセルして確定値 "a" へ戻った場合は Change を誤送出しない
        let canceled_no_diff = apply_replace_and_mark("aか", "a", 1..4, "", None);
        assert_eq!(canceled_no_diff.content, "a");
        assert_eq!(canceled_no_diff.marked_range, None);
        assert_eq!(canceled_no_diff.selected_range, 1..1);
        assert!(!canceled_no_diff.selection_reversed);
        assert!(!canceled_no_diff.emit_change);

        // 3. 選択範囲 "bc" (1..3) を IME 未確定文字で上書き後にキャンセルした場合は確定値 "abc" -> "a" へ変化したため Change を送出する
        let overwrite_comp = apply_replace_and_mark("abc", "abc", 1..3, "あ", None);
        assert_eq!(overwrite_comp.content, "aあ");
        assert!(!overwrite_comp.emit_change);
        let overwrite_canceled =
            apply_replace_and_mark(&overwrite_comp.content, "abc", 1..4, "", None);
        assert_eq!(overwrite_canceled.content, "a");
        assert_eq!(overwrite_canceled.marked_range, None);
        assert!(!overwrite_canceled.selection_reversed);
        assert!(overwrite_canceled.emit_change);

        // 4. new_text が空でも確定値と同一なら Change を送出しない
        let no_diff = apply_replace_and_mark("abc", "abc", 1..1, "", None);
        assert_eq!(no_diff.content, "abc");
        assert_eq!(no_diff.marked_range, None);
        assert!(!no_diff.selection_reversed);
        assert!(!no_diff.emit_change);
    }
}
