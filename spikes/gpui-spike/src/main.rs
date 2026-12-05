// Phase 4-0 GPUI Go/No-Go スパイク（Windows 実機検証・定量計測用）。
// デフォルトでは gpui 0.2.2 単体構成、`--features with-component` で gpui-component 0.5.1 比較構成になる。

#[cfg(not(feature = "with-component"))]
mod text_input;

use std::io::Write;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use gpui::{
    div, img, prelude::*, px, rgb, size, App, Application, Bounds, ClipboardItem, Context, Entity,
    Image, ImageFormat, MouseButton, MouseMoveEvent, PathPromptOptions, Pixels, Point,
    SharedString, Window, WindowBounds, WindowOptions,
};

#[cfg(not(feature = "with-component"))]
use text_input::TextInput;

const SAMPLE_THUMB_JPEG: &[u8] = include_bytes!("../assets/sample-thumb.jpg");

#[derive(Clone, Copy)]
struct BenchConfig {
    exit_after_first_frame: bool,
    idle_exit_sec: Option<u64>,
}

impl BenchConfig {
    fn from_args() -> Self {
        let mut args = std::env::args().skip(1);
        let mut exit_after_first_frame = false;
        let mut idle_exit_sec = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--bench-first-frame" => exit_after_first_frame = true,
                "--bench-idle-sec" => {
                    if let Some(val) = args.next() {
                        idle_exit_sec = val.parse::<u64>().ok();
                    }
                }
                _ => {}
            }
        }
        Self {
            exit_after_first_frame,
            idle_exit_sec,
        }
    }
}

struct SubWindowState {
    id: usize,
    counter: usize,
    active_count: Arc<AtomicUsize>,
}

impl Drop for SubWindowState {
    fn drop(&mut self) {
        self.active_count.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Render for SubWindowState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scale = window.scale_factor();
        let vp = window.viewport_size();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(rgb(0x111827))
            .text_color(rgb(0xf8fafc))
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui::FontWeight::BOLD)
                    .child(format!("💬 チャットポップアップ検証窓 #{}", self.id)),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(0x94a3b8))
                    .child(format!(
                        "scale={:.2}x / viewport={:.0}x{:.0} / 親窓と独立操作可能",
                        scale,
                        f32::from(vp.width),
                        f32::from(vp.height)
                    )),
            )
            .child(
                div()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x1e293b))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child("🎉 配信開始！日本語と絵文字テスト 🔴 🎵 👍 🇯🇵")
                    .child(format!("独立カウンタ: {}", self.counter)),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .id("sub-inc")
                            .px_3()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(0x2563eb))
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.counter += 1;
                                    cx.notify();
                                }),
                            )
                            .child("カウンタ +1"),
                    )
                    .child(
                        div()
                            .id("sub-close")
                            .px_3()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(0xdc2626))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, window, _| {
                                window.remove_window();
                            })
                            .child("この窓を閉じる"),
                    ),
            )
    }
}

struct SpikeApp {
    started_at: Instant,
    first_frame_ms: Option<f64>,
    bench: BenchConfig,
    #[cfg(not(feature = "with-component"))]
    input: Entity<TextInput>,
    #[cfg(feature = "with-component")]
    input_state: Entity<gpui_component::input::InputState>,
    thumb_image: Arc<Image>,
    clipboard_status: SharedString,
    dialog_status: SharedString,
    hit_target: SharedString,
    mouse_pos: Option<Point<Pixels>>,
    sub_window_seq: usize,
    sub_window_active: Arc<AtomicUsize>,
}

impl SpikeApp {
    fn new(started_at: Instant, bench: BenchConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        #[cfg(not(feature = "with-component"))]
        let input = cx.new(|cx| TextInput::new(cx, "ここに日本語を入力（MS-IME 変換・確定・BS 確認）"));
        #[cfg(feature = "with-component")]
        let input_state = cx.new(|cx| {
            gpui_component::input::InputState::new(window, cx)
                .placeholder("ここに日本語を入力（gpui-component Input 確認）")
        });

        let thumb_image = Arc::new(Image::from_bytes(
            ImageFormat::Jpeg,
            SAMPLE_THUMB_JPEG.to_vec(),
        ));

        let this_entity = cx.entity().clone();
        window.on_next_frame(move |_window, cx| {
            let elapsed_ms = started_at.elapsed().as_secs_f64() * 1000.0;
            println!("FIRST_FRAME_MS={:.3}", elapsed_ms);
            let _ = std::io::stdout().flush();
            this_entity.update(cx, |this, cx| {
                this.first_frame_ms = Some(elapsed_ms);
                cx.notify();
            });
            if bench.exit_after_first_frame {
                cx.quit();
            }
        });

        if let Some(sec) = bench.idle_exit_sec {
            cx.spawn(async move |_this, cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(sec))
                    .await;
                let _ = cx.update(|cx| cx.quit());
            })
            .detach();
        }

        Self {
            started_at,
            first_frame_ms: None,
            bench,
            #[cfg(not(feature = "with-component"))]
            input,
            #[cfg(feature = "with-component")]
            input_state,
            thumb_image,
            clipboard_status: "未実行".into(),
            dialog_status: "未実行".into(),
            hit_target: "下の A / B / C ボックスをクリックしてヒット領域を確認".into(),
            mouse_pos: None,
            sub_window_seq: 0,
            sub_window_active: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn open_sub_window(&mut self, cx: &mut Context<Self>) {
        self.sub_window_seq += 1;
        let id = self.sub_window_seq;
        let active = self.sub_window_active.clone();
        active.fetch_add(1, Ordering::SeqCst);

        let bounds = Bounds::centered(None, size(px(420.0), px(260.0)), cx);
        let res = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|_cx| SubWindowState {
                    id,
                    counter: 0,
                    active_count: active.clone(),
                })
            },
        );
        if res.is_err() {
            self.sub_window_active.fetch_sub(1, Ordering::SeqCst);
        }
        cx.notify();
    }

    fn write_clipboard(&mut self, cx: &mut Context<Self>) {
        let sample = "yt-browser GPUI クリップボード確認 🎬 日本語テスト";
        cx.write_to_clipboard(ClipboardItem::new_string(sample.to_string()));
        self.clipboard_status = format!("書込完了: {}", sample).into();
        cx.notify();
    }

    fn read_clipboard(&mut self, cx: &mut Context<Self>) {
        let text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_else(|| "(空または非テキスト)".to_string());
        self.clipboard_status = format!("読込結果: {}", text).into();
        cx.notify();
    }

    fn open_file_dialog(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("GPUI ファイル選択テスト".into()),
        });
        cx.spawn(async move |this, cx| {
            let status = match rx.await {
                Ok(Ok(Some(paths))) => format!(
                    "選択: {}",
                    paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                Ok(Ok(None)) => "キャンセルされました".to_string(),
                Ok(Err(e)) => format!("エラー: {}", e),
                Err(_) => "チャネル切断".to_string(),
            };
            let _ = this.update(cx, |this, cx| {
                this.dialog_status = status.into();
                cx.notify();
            });
        })
        .detach();
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.mouse_pos = Some(ev.position);
        cx.notify();
    }
}

impl Render for SpikeApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _ = (self.started_at, self.bench);
        let mode_label = if cfg!(feature = "with-component") {
            "gpui-component 0.5.1 + gpui 0.2.2"
        } else {
            "gpui 0.2.2 単体（最小構成）"
        };
        let scale = window.scale_factor();
        let vp = window.viewport_size();
        let first_frame = self
            .first_frame_ms
            .map(|ms| format!("{:.2} ms", ms))
            .unwrap_or_else(|| "計測中...".to_string());
        let mouse_text = self
            .mouse_pos
            .map(|p| format!("({:.1}, {:.1})", f32::from(p.x), f32::from(p.y)))
            .unwrap_or_else(|| "(-, -)".to_string());

        #[cfg(not(feature = "with-component"))]
        let ime_debug = {
            let inp = self.input.read(cx);
            format!(
                "文字数={} / 未確定={:?} / 内容=\"{}\"",
                inp.content.chars().count(),
                inp.marked_range,
                inp.content
            )
        };
        #[cfg(feature = "with-component")]
        let ime_debug = {
            let val = self.input_state.read(cx).value();
            format!("文字数={} / 内容=\"{}\"", val.chars().count(), val)
        };

        let active_subs = self.sub_window_active.load(Ordering::SeqCst);

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(rgb(0x0b1120))
            .text_color(rgb(0xf8fafc))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            // 1. ヘッダ & DPI 情報
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x1e293b))
                    .child(
                        div()
                            .text_lg()
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(format!("yt-browser Phase 4-0 Spike [{}]", mode_label)),
                    )
                    .child(div().text_sm().text_color(rgb(0x38bdf8)).child(format!(
                        "初回描画: {} | DPI: {:.0}% ({:.2}x) | 論理サイズ: {:.0}x{:.0} | ポインタ: {}",
                        first_frame,
                        scale * 100.0,
                        scale,
                        f32::from(vp.width),
                        f32::from(vp.height),
                        mouse_text
                    ))),
            )
            // 2. 日本語 IME 検証
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x1e293b))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("1. 日本語 IME 検証（かな漢字変換・候補位置・確定・Backspace 削除）"),
                    )
                    .child({
                        #[cfg(not(feature = "with-component"))]
                        {
                            self.input.clone().into_any_element()
                        }
                        #[cfg(feature = "with-component")]
                        {
                            gpui_component::input::Input::new(&self.input_state).into_any_element()
                        }
                    })
                    .child(div().text_xs().text_color(rgb(0x94a3b8)).child(ime_debug)),
            )
            // 3. 絵文字 & 日本語描画 + サムネイル画像
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_3()
                            .rounded_md()
                            .bg(rgb(0x1e293b))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("2. 日本語テキスト & 絵文字描画"),
                            )
                            .child("あいうえお カタカナ 漢字（憂鬱・薔薇・動画配信・通知設定）")
                            .child("絵文字: 🎬 🎵 🔴 📺 👍 🎉 💬 ⚙️ 🔍 📌 🇯🇵 ✨")
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x94a3b8))
                                    .child("混在文: 【生配信🔴】Rust + GPUI で YouTube 専ブラを作る 🎉 #42"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_3()
                            .rounded_md()
                            .bg(rgb(0x1e293b))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("3. サムネイル画像描画 (JPEG 320x180)"),
                            )
                            .child(
                                img(self.thumb_image.clone())
                                    .w(px(240.0))
                                    .h(px(135.0))
                                    .rounded_md(),
                            ),
                    ),
            )
            // 4. 高 DPI ヒット領域テスト
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x1e293b))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("4. 高 DPI ヒット領域検証（100% / 125% / 150% で枠内クリック一致を確認）"),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .child(
                                div()
                                    .id("hit-a")
                                    .px_4()
                                    .py_2()
                                    .rounded_md()
                                    .bg(rgb(0x0f766e))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                                            this.hit_target = format!(
                                                "Box A ヒット @ ({:.1}, {:.1}) / scale={:.2}x",
                                                f32::from(ev.position.x),
                                                f32::from(ev.position.y),
                                                window.scale_factor()
                                            )
                                            .into();
                                            cx.notify();
                                        }),
                                    )
                                    .child("Box A（左端）"),
                            )
                            .child(
                                div()
                                    .id("hit-b")
                                    .px_4()
                                    .py_2()
                                    .rounded_md()
                                    .bg(rgb(0x1d4ed8))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                                            this.hit_target = format!(
                                                "Box B ヒット @ ({:.1}, {:.1}) / scale={:.2}x",
                                                f32::from(ev.position.x),
                                                f32::from(ev.position.y),
                                                window.scale_factor()
                                            )
                                            .into();
                                            cx.notify();
                                        }),
                                    )
                                    .child("Box B（中央）"),
                            )
                            .child(
                                div()
                                    .id("hit-c")
                                    .px_4()
                                    .py_2()
                                    .rounded_md()
                                    .bg(rgb(0x7e22ce))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                                            this.hit_target = format!(
                                                "Box C ヒット @ ({:.1}, {:.1}) / scale={:.2}x",
                                                f32::from(ev.position.x),
                                                f32::from(ev.position.y),
                                                window.scale_factor()
                                            )
                                            .into();
                                            cx.notify();
                                        }),
                                    )
                                    .child("Box C（右端）"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x38bdf8))
                            .child(self.hit_target.clone()),
                    ),
            )
            // 5. マルチウィンドウ & 内蔵 API (Clipboard / Dialog)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x1e293b))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("5. マルチウィンドウ & GPUI 内蔵 Clipboard / Dialog API"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-subwindow")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(rgb(0x2563eb))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| this.open_sub_window(cx)),
                                    )
                                    .child(format!(
                                        "サブウィンドウを開く（生存={} / 累計={}）",
                                        active_subs, self.sub_window_seq
                                    )),
                            )
                            .child(
                                div()
                                    .id("btn-clip-write")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(rgb(0x059669))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| this.write_clipboard(cx)),
                                    )
                                    .child("Clipboard 書込"),
                            )
                            .child(
                                div()
                                    .id("btn-clip-read")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(rgb(0x0d9488))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| this.read_clipboard(cx)),
                                    )
                                    .child("Clipboard 読込"),
                            )
                            .child(
                                div()
                                    .id("btn-dialog")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(rgb(0xd97706))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| this.open_file_dialog(cx)),
                                    )
                                    .child("ファイル選択ダイアログ"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x94a3b8))
                            .child(format!("Clipboard: {}", self.clipboard_status)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x94a3b8))
                            .child(format!("Dialog: {}", self.dialog_status)),
                    ),
            )
    }
}

fn main() {
    let started_at = Instant::now();
    let bench = BenchConfig::from_args();

    Application::new().run(move |cx: &mut App| {
        #[cfg(not(feature = "with-component"))]
        text_input::bind_keys(cx);

        #[cfg(feature = "with-component")]
        gpui_component::init(cx);

        let bounds = Bounds::centered(None, size(px(960.0), px(720.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| SpikeApp::new(started_at, bench, window, cx));
                #[cfg(feature = "with-component")]
                {
                    cx.new(|cx| gpui_component::Root::new(view, window, cx))
                }
                #[cfg(not(feature = "with-component"))]
                {
                    view
                }
            },
        )
        .expect("メインウィンドウの作成に失敗しました");
        cx.activate(true);
    });
}
