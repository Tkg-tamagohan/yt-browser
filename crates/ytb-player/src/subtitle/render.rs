use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use fontdue::{Font, FontSettings, Metrics};

use crate::error::YtbError;
use crate::model::RgbaFrame;
/// システムフォントを使う簡易字幕レンダラー。
/// 動画下部へ白文字・黒縁で中央揃え合成する。
pub struct SubtitleRenderer {
    pub(super) font: Arc<Font>,
}

impl SubtitleRenderer {
    pub fn system_default() -> Result<Self, YtbError> {
        Ok(Self {
            font: shared_system_font()?,
        })
    }

    /// システムフォントを用いて字幕テキストを指定幅で折り返す。
    pub fn wrap_lines(&self, lines: &[String], font_size: f32, max_width: f32) -> Vec<String> {
        wrap_lines(&self.font, lines, font_size, max_width)
    }

    pub fn render(&self, frame: &mut RgbaFrame, lines: &[String]) -> Result<(), YtbError> {
        if lines.is_empty() || frame.width == 0 || frame.height == 0 {
            return Ok(());
        }
        let font_size = (frame.height as f32 / 15.0).clamp(14.0, 42.0);
        let line_metrics = self
            .font
            .horizontal_line_metrics(font_size)
            .ok_or_else(|| YtbError::Render("字幕フォントに行メトリクスがありません".into()))?;
        let max_width = (frame.width as f32 * 0.9).max(1.0);
        let wrapped = wrap_lines(&self.font, lines, font_size, max_width);
        if wrapped.is_empty() {
            return Ok(());
        }
        let line_height = line_metrics.new_line_size.max(font_size * 1.15);
        let bottom_margin = (frame.height as f32 * 0.05).max(4.0);
        let mut baseline = frame.height as f32 - bottom_margin + line_metrics.descent.min(0.0)
            - line_height * (wrapped.len().saturating_sub(1) as f32);
        for line in wrapped {
            let sprites = rasterize_line(&self.font, &line, font_size);
            let width = sprites
                .iter()
                .map(|sprite| sprite.glyph.metrics.advance_width)
                .sum::<f32>();
            let mut pen_x = ((frame.width as f32 - width) / 2.0).max(0.0);
            for sprite in &sprites {
                draw_glyph(frame, sprite, pen_x, baseline, true);
                pen_x += sprite.glyph.metrics.advance_width;
            }
            let mut pen_x = ((frame.width as f32 - width) / 2.0).max(0.0);
            for sprite in &sprites {
                draw_glyph(frame, sprite, pen_x, baseline, false);
                pen_x += sprite.glyph.metrics.advance_width;
            }
            baseline += line_height;
        }
        Ok(())
    }
}

/// `shared_system_font()` 専用のグリフキャッシュ上限エントリ数（512〜1,024 帯）。
pub(super) const SHARED_GLYPH_CACHE_CAPACITY: usize = 1024;

type FontWakeCallback = Box<dyn FnOnce() + Send>;

/// ラスタライズ済みグリフのメトリクスとカバレッジビットマップ。
#[derive(Debug)]
pub(crate) struct CachedGlyph {
    pub(crate) metrics: Metrics,
    pub(crate) bitmap: Arc<[u8]>,
}

type GlyphCacheKey = (char, u32);

#[inline]
pub(super) fn canonical_font_size_bits(font_size: f32) -> u32 {
    if font_size == 0.0 {
        0.0_f32.to_bits()
    } else {
        font_size.to_bits()
    }
}

struct GlyphLruSlot {
    key: GlyphCacheKey,
    value: Arc<CachedGlyph>,
    prev: Option<usize>,
    next: Option<usize>,
}

/// 共有システムフォント専用の有界 LRU グリフキャッシュ。
pub(super) struct GlyphLruCache {
    capacity: usize,
    map: HashMap<GlyphCacheKey, usize>,
    slots: Vec<GlyphLruSlot>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl GlyphLruCache {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            map: HashMap::with_capacity(capacity),
            slots: Vec::with_capacity(capacity),
            head: None,
            tail: None,
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.map.len()
    }

    fn detach(&mut self, idx: usize) {
        let prev = self.slots[idx].prev.take();
        let next = self.slots[idx].next.take();
        match prev {
            Some(p) => self.slots[p].next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.slots[n].prev = prev,
            None => self.tail = prev,
        }
    }

    fn attach_front(&mut self, idx: usize) {
        self.slots[idx].prev = None;
        self.slots[idx].next = self.head;
        if let Some(old_head) = self.head {
            self.slots[old_head].prev = Some(idx);
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    pub(super) fn get(&mut self, key: GlyphCacheKey) -> Option<Arc<CachedGlyph>> {
        let &idx = self.map.get(&key)?;
        if self.head != Some(idx) {
            self.detach(idx);
            self.attach_front(idx);
        }
        Some(Arc::clone(&self.slots[idx].value))
    }

    pub(super) fn insert(&mut self, key: GlyphCacheKey, value: Arc<CachedGlyph>) {
        if self.capacity == 0 {
            return;
        }
        if let Some(&idx) = self.map.get(&key) {
            self.slots[idx].value = value;
            if self.head != Some(idx) {
                self.detach(idx);
                self.attach_front(idx);
            }
            return;
        }
        if self.slots.len() < self.capacity {
            let idx = self.slots.len();
            self.slots.push(GlyphLruSlot {
                key,
                value,
                prev: None,
                next: None,
            });
            self.map.insert(key, idx);
            self.attach_front(idx);
        } else if let Some(evict_idx) = self.tail {
            self.detach(evict_idx);
            let old_key = self.slots[evict_idx].key;
            self.map.remove(&old_key);
            self.slots[evict_idx].key = key;
            self.slots[evict_idx].value = value;
            self.map.insert(key, evict_idx);
            self.attach_front(evict_idx);
        }
    }
}

/// 共有システムフォントの同期/非同期ロード状態と完了通知コールバックを管理する。
pub(super) struct FontPrewarmState {
    pub(super) cell: OnceLock<Result<Arc<Font>, String>>,
    prewarm_active: AtomicBool,
    prewarm_started: AtomicBool,
    wakers: Mutex<Vec<FontWakeCallback>>,
}

impl FontPrewarmState {
    pub(super) const fn new() -> Self {
        Self {
            cell: OnceLock::new(),
            prewarm_active: AtomicBool::new(false),
            prewarm_started: AtomicBool::new(false),
            wakers: Mutex::new(Vec::new()),
        }
    }

    fn get_loaded(&self) -> Option<&Result<Arc<Font>, String>> {
        self.cell.get()
    }

    pub(super) fn finish_load(&self) {
        self.prewarm_active.store(false, Ordering::Release);
        let callbacks = {
            let mut guard = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for cb in callbacks {
            cb();
        }
    }

    fn get_blocking<F>(&self, loader: F) -> Result<Arc<Font>, YtbError>
    where
        F: FnOnce() -> Result<Arc<Font>, String>,
    {
        let res = self.cell.get_or_init(loader);
        if self.prewarm_active.load(Ordering::Acquire) {
            self.finish_load();
        }
        res.as_ref()
            .map(Arc::clone)
            .map_err(|error| YtbError::Render(error.clone()))
    }

    pub(super) fn get_for_overlay<F>(&self, loader: F) -> Option<Arc<Font>>
    where
        F: FnOnce() -> Result<Arc<Font>, String>,
    {
        if let Some(res) = self.cell.get() {
            return res.as_ref().ok().map(Arc::clone);
        }
        if self.prewarm_active.load(Ordering::Acquire) {
            return None;
        }
        self.get_blocking(loader).ok()
    }

    /// プリウォーム用コールバックを登録し、背景ロードスレッド起動権を得た場合のみ `true` を返す。
    pub(super) fn begin_prewarm(&self, on_ready: FontWakeCallback) -> bool {
        if self.cell.get().is_some() {
            return false;
        }
        self.prewarm_active.store(true, Ordering::Release);
        let already_loaded = {
            let mut guard = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
            if self.cell.get().is_some() {
                self.prewarm_active.store(false, Ordering::Release);
                true
            } else {
                guard.push(on_ready);
                false
            }
        };
        if already_loaded {
            return false;
        }
        self.prewarm_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    #[cfg(not(test))]
    fn abort_prewarm_spawn(&self) {
        self.prewarm_started.store(false, Ordering::Release);
        self.prewarm_active.store(false, Ordering::Release);
        let mut guard = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    #[cfg(not(test))]
    fn prewarm_async(&'static self, on_ready: FontWakeCallback) {
        if !self.begin_prewarm(on_ready) {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("ytb-font-prewarm".to_string())
            .spawn(move || {
                let _ = self.cell.get_or_init(load_system_font_uncached);
                self.finish_load();
            });
        if spawned.is_err() {
            self.abort_prewarm_spawn();
        }
    }
}

static SHARED_SYSTEM_FONT: FontPrewarmState = FontPrewarmState::new();

fn load_system_font_uncached() -> Result<Arc<Font>, String> {
    let Some(path) = default_font_path() else {
        return Err("字幕描画に使えるシステムフォントが見つかりません".to_string());
    };
    let bytes = std::fs::read(&path)
        .map_err(|error| format!("字幕フォント {} を読めません: {error}", path.display()))?;
    Font::from_bytes(bytes, FontSettings::default())
        .map(Arc::new)
        .map_err(|error| format!("字幕フォントを解析できません: {error}"))
}

pub(super) fn shared_glyph_cache() -> &'static Mutex<GlyphLruCache> {
    static CACHE: OnceLock<Mutex<GlyphLruCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(GlyphLruCache::with_capacity(SHARED_GLYPH_CACHE_CAPACITY)))
}

pub(crate) fn is_shared_system_font(font: &Font) -> bool {
    SHARED_SYSTEM_FONT
        .get_loaded()
        .and_then(|res| res.as_ref().ok())
        .is_some_and(|shared| ptr::eq(font, Arc::as_ptr(shared)))
}

/// `shared_system_font()` に限り有界 LRU キャッシュ経由でグリフをラスタライズする。
pub(crate) fn rasterize_shared_glyph(font: &Font, ch: char, font_size: f32) -> Arc<CachedGlyph> {
    if !is_shared_system_font(font) {
        let (metrics, bitmap) = font.rasterize(ch, font_size);
        return Arc::new(CachedGlyph {
            metrics,
            bitmap: Arc::from(bitmap),
        });
    }
    let key = (ch, canonical_font_size_bits(font_size));
    {
        let mut cache = shared_glyph_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = cache.get(key) {
            return hit;
        }
    }
    let (metrics, bitmap) = font.rasterize(ch, font_size);
    let glyph = Arc::new(CachedGlyph {
        metrics,
        bitmap: Arc::from(bitmap),
    });
    let mut cache = shared_glyph_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.insert(key, Arc::clone(&glyph));
    glyph
}

pub(crate) fn shared_system_font() -> Result<Arc<Font>, YtbError> {
    SHARED_SYSTEM_FONT.get_blocking(load_system_font_uncached)
}

/// オーバーレイ用のフォント取得。窓モードの非同期プリウォーム中はブロックせず `None` を返す。
pub(crate) fn shared_system_font_for_overlay() -> Option<Arc<Font>> {
    #[cfg(not(test))]
    {
        SHARED_SYSTEM_FONT.get_for_overlay(load_system_font_uncached)
    }
    #[cfg(test)]
    {
        SHARED_SYSTEM_FONT
            .get_blocking(load_system_font_uncached)
            .ok()
    }
}

/// 窓モード限定でシステムフォントをバックグラウンド読み込みし、完了時に 1 回だけ `on_ready` を呼ぶ。
/// テストビルドでは決定性維持のため起動しない。
#[cfg(not(test))]
pub(crate) fn prewarm_system_font_async(on_ready: impl FnOnce() + Send + 'static) {
    SHARED_SYSTEM_FONT.prewarm_async(Box::new(on_ready));
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn prewarm_system_font_async(_on_ready: impl FnOnce() + Send + 'static) {}

fn default_font_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("YTB_PLAYER_FONT") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let candidates = [
        r"C:\Windows\Fonts\YuGothM.ttc",
        r"C:\Windows\Fonts\msgothic.ttc",
        r"C:\Windows\Fonts\arial.ttf",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.otf",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
        "/System/Library/Fonts/Helvetica.ttc",
    ];
    candidates
        .iter()
        .map(Path::new)
        .find(|path| path.is_file())
        .map(Path::to_path_buf)
}

struct GlyphSprite {
    glyph: Arc<CachedGlyph>,
}

fn rasterize_line(font: &Font, line: &str, font_size: f32) -> Vec<GlyphSprite> {
    line.chars()
        .filter(|character| !character.is_control())
        .map(|character| GlyphSprite {
            glyph: rasterize_shared_glyph(font, character, font_size),
        })
        .collect()
}

fn draw_glyph(
    frame: &mut RgbaFrame,
    sprite: &GlyphSprite,
    pen_x: f32,
    baseline: f32,
    outline: bool,
) {
    let metrics = sprite.glyph.metrics;
    let bitmap = &sprite.glyph.bitmap;
    let base_x = pen_x.round() as i32 + metrics.xmin;
    let base_y = baseline.round() as i32 - metrics.ymin - metrics.height as i32;
    let offsets: &[(i32, i32)] = if outline {
        &[(-1, 0), (1, 0), (0, -1), (0, 1), (-1, -1), (1, 1)]
    } else {
        &[(0, 0)]
    };
    for (offset_x, offset_y) in offsets {
        for row in 0..metrics.height {
            for column in 0..metrics.width {
                let coverage = bitmap[row * metrics.width + column];
                if coverage == 0 {
                    continue;
                }
                let x = base_x + column as i32 + offset_x;
                let y = base_y + row as i32 + offset_y;
                if x < 0 || y < 0 || x >= frame.width as i32 || y >= frame.height as i32 {
                    continue;
                }
                let color = if outline { [0, 0, 0] } else { [255, 255, 255] };
                blend_pixel(frame, x as u32, y as u32, color, coverage);
            }
        }
    }
}

fn blend_pixel(frame: &mut RgbaFrame, x: u32, y: u32, color: [u8; 3], alpha: u8) {
    let offset = ((y * frame.width + x) * 4) as usize;
    let alpha = u16::from(alpha);
    let inverse = 255 - alpha;
    for channel in 0..3 {
        let existing = u16::from(frame.pixels[offset + channel]);
        let mixed = (u16::from(color[channel]) * alpha + existing * inverse) / 255;
        frame.pixels[offset + channel] = mixed as u8;
    }
    frame.pixels[offset + 3] = 255;
}

pub(super) fn wrap_lines(
    font: &Font,
    lines: &[String],
    font_size: f32,
    max_width: f32,
) -> Vec<String> {
    let mut output = Vec::new();
    for line in lines {
        let mut current = String::new();
        let mut current_width = 0.0_f32;
        for character in line.chars() {
            let advance = font.metrics(character, font_size).advance_width;
            if !current.is_empty() && current_width + advance > max_width {
                output.push(std::mem::take(&mut current));
                current_width = 0.0;
            }
            current.push(character);
            current_width += advance;
        }
        if !current.is_empty() {
            output.push(current);
        }
    }
    output
}
