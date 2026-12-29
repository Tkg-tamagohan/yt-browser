//! 画像フォーマット判定・サムネイル縮小デコード・テスト用 BMP 生成。

use std::sync::Arc;

use gpui::{App, Image, ImageFormat, RenderImage};

/// `SvgRenderer` を型名露出させずにバックグラウンドデコードを行うためのクロージャ型。
pub type ImageDecoder =
    Arc<dyn Fn(ImageFormat, &[u8]) -> Result<Arc<RenderImage>, String> + Send + Sync>;

/// GPUI の `App` からスレッド安全な画像デコーダを生成する。
pub fn make_decoder(cx: &App) -> ImageDecoder {
    let svg = cx.svg_renderer();
    Arc::new(move |format: ImageFormat, bytes: &[u8]| {
        let img = Image::from_bytes(format, bytes.to_vec());
        img.to_image_data(svg.clone())
            .map_err(|e| format!("image decode failed: {e}"))
    })
}

/// サムネイル縮小デコード後の目標幅（16:9・高 DPI の 2x 描画を想定した 320x180）。
pub const THUMB_TARGET_WIDTH: u32 = 320;
/// サムネイル縮小デコード後の目標高さ（16:9・高 DPI の 2x 描画を想定した 320x180）。
pub const THUMB_TARGET_HEIGHT: u32 = 180;
/// サムネイル元画像の許容最大幅・高さ（ピクセル爆弾対策）。
pub const MAX_THUMB_SOURCE_DIM: u32 = 4096;
/// サムネイルデコード時の最大メモリ割当上限（64 MiB、ピクセル爆弾対策）。
pub const MAX_THUMB_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;

/// 任意アスペクト比の画像寸法から中央 16:9 クロップ矩形 `(x, y, width, height)` を計算する。
///
/// 4:3 レターボックス画像の上下黒帯や超横長画像の左右余白を整数演算のみで除去する。
pub fn compute_16_9_center_crop(src_w: u32, src_h: u32) -> Result<(u32, u32, u32, u32), String> {
    if src_w == 0 || src_h == 0 {
        return Err(format!("invalid image dimensions: {src_w}x{src_h}"));
    }
    let lhs = src_w as u64 * 9;
    let rhs = src_h as u64 * 16;
    if lhs == rhs {
        Ok((0, 0, src_w, src_h))
    } else if lhs < rhs {
        let crop_w = src_w;
        let crop_h = ((src_w as u64 * 9 + 8) / 16).clamp(1, src_h as u64) as u32;
        let x = 0;
        let y = (src_h - crop_h) / 2;
        Ok((x, y, crop_w, crop_h))
    } else {
        let crop_h = src_h;
        let crop_w = ((src_h as u64 * 16 + 4) / 9).clamp(1, src_w as u64) as u32;
        let x = (src_w - crop_w) / 2;
        let y = 0;
        Ok((x, y, crop_w, crop_h))
    }
}

/// RGBA8 バイト列をインプレースで BGRA8 へ変換する（4 バイト単位で R/B チャンネルを入れ替え）。
///
/// 連続スライスを固定長 4 バイトチャンク（`as_chunks_mut::<4>()`）＋ 32-bit レーン演算で走査し、
/// baseline x86_64 SSE2 を含む環境で LLVM の SIMD 自動ベクトル化を可能にする。
pub fn swap_rgba_to_bgra_in_place(bytes: &mut [u8]) {
    let (pixels, _) = bytes.as_chunks_mut::<4>();
    for px in pixels {
        let v = u32::from_le_bytes(*px);
        let swapped = (v & 0xFF00_FF00) | ((v & 0x00FF_0000) >> 16) | ((v & 0x0000_00FF) << 16);
        *px = swapped.to_le_bytes();
    }
}

/// ラスタ形式のサムネイル画像バイト列をデコードし、中央 16:9 クロップ・必要時縮小・BGRA 変換を行う。
pub(super) fn decode_thumbnail_bytes(
    format: ImageFormat,
    bytes: &[u8],
) -> Result<Arc<RenderImage>, String> {
    let fmt = match format {
        ImageFormat::Png => image::ImageFormat::Png,
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::Webp => image::ImageFormat::WebP,
        ImageFormat::Gif => image::ImageFormat::Gif,
        ImageFormat::Bmp => image::ImageFormat::Bmp,
        other => return Err(format!("unsupported thumbnail image format: {other:?}")),
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_THUMB_SOURCE_DIM);
    limits.max_image_height = Some(MAX_THUMB_SOURCE_DIM);
    limits.max_alloc = Some(MAX_THUMB_DECODE_ALLOC_BYTES);
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), fmt);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| format!("thumbnail decode failed: {e}"))?;
    let (src_w, src_h) = (decoded.width(), decoded.height());
    let (x, y, cw, ch) = compute_16_9_center_crop(src_w, src_h)?;
    let mut rgba = if cw > THUMB_TARGET_WIDTH || ch > THUMB_TARGET_HEIGHT {
        let view = image::imageops::crop_imm(&decoded, x, y, cw, ch);
        image::imageops::resize(
            &*view,
            THUMB_TARGET_WIDTH,
            THUMB_TARGET_HEIGHT,
            image::imageops::FilterType::CatmullRom,
        )
    } else if x == 0 && y == 0 && cw == src_w && ch == src_h {
        decoded.into_rgba8()
    } else {
        image::imageops::crop_imm(&decoded, x, y, cw, ch).to_image()
    };
    // GPUI の RenderImage は BGRA8 前提のため R と B を入れ替える
    swap_rgba_to_bgra_in_place(rgba.as_mut());
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])))
}

/// ラスタ形式のサムネイル画像をデコードし、中央 16:9 クロップ・必要時縮小・BGRA 変換を行う。
#[cfg(test)]
pub fn decode_thumbnail_image(img: &Image) -> Result<Arc<RenderImage>, String> {
    decode_thumbnail_bytes(img.format(), img.bytes())
}

/// サムネイル用のスレッド安全な画像デコーダを生成する。
///
/// ラスタ形式（PNG/JPEG/WebP/GIF/BMP）は 16:9 中央クロップ付きでデコードし、
/// SVG 等の非ラスタ形式は汎用デコーダ（`make_decoder`）へフォールバックする。
pub fn make_thumbnail_decoder(cx: &App) -> ImageDecoder {
    let fallback = make_decoder(cx);
    Arc::new(move |format: ImageFormat, bytes: &[u8]| match format {
        ImageFormat::Png
        | ImageFormat::Jpeg
        | ImageFormat::Webp
        | ImageFormat::Gif
        | ImageFormat::Bmp => decode_thumbnail_bytes(format, bytes),
        _ => fallback(format, bytes),
    })
}

/// 先頭マジックバイトから画像フォーマットを判定する。
pub fn detect_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some(ImageFormat::Png);
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormat::Webp);
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some(ImageFormat::Gif);
    }
    if bytes.len() >= 2 && bytes.starts_with(b"BM") {
        return Some(ImageFormat::Bmp);
    }
    None
}

/// 動作確認・テスト用に単色 BMP（24bit）バイト列を外部依存なしで生成する。
#[cfg(test)]
pub fn generate_solid_bmp(width: u32, height: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
    let row_stride = (width as usize * 3).div_ceil(4) * 4;
    let pixel_data_size = row_stride * height as usize;
    let file_size = 54 + pixel_data_size;
    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&24u16.to_le_bytes()); // bpp
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(pixel_data_size as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    // Pixel rows (BGR + padding)
    let pad = row_stride - (width as usize * 3);
    for _ in 0..height {
        for _ in 0..width {
            out.push(b);
            out.push(g);
            out.push(r);
        }
        out.resize(out.len() + pad, 0);
    }
    out
}
