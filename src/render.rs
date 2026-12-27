//! Pure RGBA8 image composition, typography, schematic annotations, closeup cropping,
//! side-by-side comparison layout, and even-dimension H.264 padding.

use std::path::Path;
use std::sync::{Mutex, OnceLock};

use image::{Rgba, RgbaImage};
use swash::FontRef;
use swash::scale::{Render, ScaleContext, Source};

use crate::model::{
    FrameRecord, MarkerRecord, PixelRect, PointI32, ReelError, ReviewStatus, TakeManifest,
};

/// Duration in milliseconds that the schematic click halo remains visible after an action.
pub const CLICK_HALO_DURATION_MS: f64 = 350.0;

/// Duration in milliseconds that an action callout pill remains visible.
pub const ACTION_BADGE_DURATION_MS: f64 = 450.0;

/// Duration in milliseconds that a marker callout pill remains visible.
pub const MARKER_BADGE_DURATION_MS: f64 = 400.0;

/// Gutter width between Before and After frames in side-by-side comparison videos.
pub const COMPARE_GUTTER_PX: u32 = 4;

/// Top header height in side-by-side comparison videos.
pub const COMPARE_HEADER_PX: u32 = 54;

/// Bottom synchronized timecode footer height in side-by-side comparison videos.
pub const COMPARE_FOOTER_PX: u32 = 30;

/// Options controlling optional annotation overlays on exported frames.
#[derive(Debug, Clone, Default)]
pub struct AnnotateOptions {
    pub enabled: bool,
    pub crop_origin: PointI32,
}

/// Options for side-by-side comparison canvas headers and overlays.
#[derive(Debug, Clone)]
pub struct CompareRenderConfig {
    pub before_label: String,
    pub after_label: String,
    pub before_subtitle: String,
    pub after_subtitle: String,
    pub annotate: bool,
}

struct OwnedFont {
    data: Vec<u8>,
    index: usize,
}

impl OwnedFont {
    fn from_file(path: &str) -> Option<Self> {
        let data = std::fs::read(path).ok()?;
        // Verify index 0 parses cleanly as a TTF/OTF/TTC face.
        FontRef::from_index(&data, 0)?;
        Some(Self { data, index: 0 })
    }

    fn as_ref(&self) -> FontRef<'_> {
        FontRef::from_index(&self.data, self.index).expect("validated font data")
    }
}

struct FontBank {
    regular: Option<OwnedFont>,
    bold: Option<OwnedFont>,
    cjk: Option<OwnedFont>,
    scaler_ctx: Mutex<ScaleContext>,
}

static FONT_BANK: OnceLock<FontBank> = OnceLock::new();

fn font_bank() -> &'static FontBank {
    FONT_BANK.get_or_init(|| {
        let load_single = |candidates: &[&str]| -> Option<OwnedFont> {
            for path in candidates {
                if let Some(font) = OwnedFont::from_file(path) {
                    return Some(font);
                }
            }
            None
        };

        let regular = load_single(&[
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
        ]);
        let bold = load_single(&[
            r"C:\Windows\Fonts\segoeuib.ttf",
            r"C:\Windows\Fonts\arialbd.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ]);
        let cjk = load_single(&[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\simsun.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ]);

        FontBank {
            regular,
            bold,
            cjk,
            scaler_ctx: Mutex::new(ScaleContext::new()),
        }
    })
}

/// Alpha-blends a foreground RGBA color onto a destination pixel at `(x, y)` with extra coverage `cov` in `[0, 1]`.
#[inline]
pub fn blend_pixel(img: &mut RgbaImage, x: i32, y: i32, color: Rgba<u8>, cov: f32) {
    if x < 0 || y < 0 {
        return;
    }
    let ux = x as u32;
    let uy = y as u32;
    if ux >= img.width() || uy >= img.height() {
        return;
    }
    let alpha = (f32::from(color[3]) / 255.0) * cov.clamp(0.0, 1.0);
    if alpha <= 0.0001 {
        return;
    }
    let dst = img.get_pixel_mut(ux, uy);
    let inv = 1.0 - alpha;
    dst[0] = (f32::from(color[0]) * alpha + f32::from(dst[0]) * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[1] = (f32::from(color[1]) * alpha + f32::from(dst[1]) * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[2] = (f32::from(color[2]) * alpha + f32::from(dst[2]) * inv)
        .round()
        .clamp(0.0, 255.0) as u8;
    dst[3] = (255.0 * (alpha + (f32::from(dst[3]) / 255.0) * inv))
        .round()
        .clamp(0.0, 255.0) as u8;
}

/// Fills an axis-aligned rectangle with alpha blending.
pub fn fill_rect(img: &mut RgbaImage, x: i32, y: i32, w: i32, h: i32, color: Rgba<u8>) {
    if w <= 0 || h <= 0 {
        return;
    }
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(img.width() as i32);
    let y1 = (y + h).min(img.height() as i32);
    for py in y0..y1 {
        for px in x0..x1 {
            blend_pixel(img, px, py, color, 1.0);
        }
    }
}

/// Draws a rounded rectangle with smooth anti-aliased corners.
pub fn fill_rounded_rect(
    img: &mut RgbaImage,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    color: Rgba<u8>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.min(w as f32 / 2.0).min(h as f32 / 2.0).max(0.0);
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(img.width() as i32);
    let y1 = (y + h).min(img.height() as i32);

    let left = x as f32 + r;
    let right = (x + w) as f32 - r;
    let top = y as f32 + r;
    let bottom = (y + h) as f32 - r;

    for py in y0..y1 {
        let cy = py as f32 + 0.5;
        for px in x0..x1 {
            let cx = px as f32 + 0.5;
            let dx = if cx < left {
                left - cx
            } else if cx > right {
                cx - right
            } else {
                0.0
            };
            let dy = if cy < top {
                top - cy
            } else if cy > bottom {
                cy - bottom
            } else {
                0.0
            };
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= r - 0.5 {
                blend_pixel(img, px, py, color, 1.0);
            } else if dist < r + 0.5 {
                let cov = (r + 0.5 - dist).clamp(0.0, 1.0);
                blend_pixel(img, px, py, color, cov);
            }
        }
    }
}

/// Draws a stroked rectangle border of thickness `thickness` pixels.
pub fn stroke_rect(
    img: &mut RgbaImage,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    thickness: i32,
    color: Rgba<u8>,
) {
    if w <= 0 || h <= 0 || thickness <= 0 {
        return;
    }
    let t = thickness.min(w / 2).min(h / 2).max(1);
    fill_rect(img, x, y, w, t, color);
    fill_rect(img, x, y + h - t, w, t, color);
    fill_rect(img, x, y + t, t, h - 2 * t, color);
    fill_rect(img, x + w - t, y + t, t, h - 2 * t, color);
}

/// Draws an anti-aliased ring centered at `(cx, cy)` with radius `radius` and stroke width `thickness`.
pub fn draw_ring(
    img: &mut RgbaImage,
    cx: f32,
    cy: f32,
    radius: f32,
    thickness: f32,
    color: Rgba<u8>,
) {
    let half = thickness * 0.5;
    let outer = radius + half + 1.0;
    let x0 = ((cx - outer).floor() as i32).max(0);
    let y0 = ((cy - outer).floor() as i32).max(0);
    let x1 = ((cx + outer).ceil() as i32).min(img.width() as i32);
    let y1 = ((cy + outer).ceil() as i32).min(img.height() as i32);

    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let edge = (dist - radius).abs();
            if edge <= half - 0.5 {
                blend_pixel(img, px, py, color, 1.0);
            } else if edge < half + 0.5 {
                let cov = (half + 0.5 - edge).clamp(0.0, 1.0);
                blend_pixel(img, px, py, color, cov);
            }
        }
    }
}

/// Draws an anti-aliased filled circle centered at `(cx, cy)`.
pub fn draw_filled_circle(img: &mut RgbaImage, cx: f32, cy: f32, radius: f32, color: Rgba<u8>) {
    let outer = radius + 1.0;
    let x0 = ((cx - outer).floor() as i32).max(0);
    let y0 = ((cy - outer).floor() as i32).max(0);
    let x1 = ((cx + outer).ceil() as i32).min(img.width() as i32);
    let y1 = ((cy + outer).ceil() as i32).min(img.height() as i32);

    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= radius - 0.5 {
                blend_pixel(img, px, py, color, 1.0);
            } else if dist < radius + 0.5 {
                let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
                blend_pixel(img, px, py, color, cov);
            }
        }
    }
}

/// Copies `src` onto `dst` at `(dst_x, dst_y)`.
pub fn blit_image(dst: &mut RgbaImage, src: &RgbaImage, dst_x: u32, dst_y: u32) {
    let max_w = src.width().min(dst.width().saturating_sub(dst_x));
    let max_h = src.height().min(dst.height().saturating_sub(dst_y));
    for y in 0..max_h {
        for x in 0..max_w {
            let p = *src.get_pixel(x, y);
            dst.put_pixel(dst_x + x, dst_y + y, p);
        }
    }
}

/// Smoothly resizes an RGBA image to `(target_w, target_h)` using Triangle (bilinear) filtering.
pub fn resize_image(src: &RgbaImage, target_w: u32, target_h: u32) -> RgbaImage {
    if src.width() == target_w && src.height() == target_h {
        return src.clone();
    }
    image::imageops::resize(
        src,
        target_w.max(1),
        target_h.max(1),
        image::imageops::FilterType::Triangle,
    )
}

/// Pads an image by 1 pixel on the right and/or bottom via edge pixel replication
/// whenever width or height is odd, satisfying H.264 `yuv420p` even-dimension
/// requirements without shifting the `(0, 0)` origin or any watched region coordinates.
pub fn pad_even(img: &RgbaImage) -> RgbaImage {
    let w = img.width();
    let h = img.height();
    let even_w = if w % 2 == 1 { w + 1 } else { w };
    let even_h = if h % 2 == 1 { h + 1 } else { h };
    if even_w == w && even_h == h {
        return img.clone();
    }
    let mut out = RgbaImage::new(even_w, even_h);
    blit_image(&mut out, img, 0, 0);
    if even_w > w && w > 0 {
        for y in 0..h {
            let edge = *img.get_pixel(w - 1, y);
            out.put_pixel(w, y, edge);
        }
    }
    if even_h > h && h > 0 {
        for x in 0..even_w {
            let edge = *out.get_pixel(x, h - 1);
            out.put_pixel(x, h, edge);
        }
    }
    out
}

/// Crops `img` strictly to `rect` without modifying `img`.
pub fn crop_region(img: &RgbaImage, rect: PixelRect) -> Result<RgbaImage, ReelError> {
    if rect.width == 0 || rect.height == 0 {
        return Err(ReelError::InvalidInput(
            "closeup crop rectangle must have positive width and height".to_string(),
        ));
    }
    if rect.x.saturating_add(rect.width) > img.width()
        || rect.y.saturating_add(rect.height) > img.height()
    {
        return Err(ReelError::InvalidTake(format!(
            "crop rectangle ({}, {}, {}x{}) exceeds frame dimensions {}x{}",
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            img.width(),
            img.height()
        )));
    }
    let mut out = RgbaImage::new(rect.width, rect.height);
    for y in 0..rect.height {
        for x in 0..rect.width {
            out.put_pixel(x, y, *img.get_pixel(rect.x + x, rect.y + y));
        }
    }
    Ok(out)
}

/// Measures text width in pixels for the given font size and weight.
pub fn measure_text(text: &str, size: f32, bold: bool) -> f32 {
    let bank = font_bank();
    let primary = if bold {
        bank.bold.as_ref().or(bank.regular.as_ref())
    } else {
        bank.regular.as_ref()
    };
    let Some(primary_owned) = primary else {
        return measure_bitmap_text(text, size);
    };
    let primary_font = primary_owned.as_ref();
    let primary_metrics = primary_font.glyph_metrics(&[]).scale(size);
    let cjk_font = bank.cjk.as_ref().map(OwnedFont::as_ref);
    let cjk_metrics = cjk_font.map(|f| f.glyph_metrics(&[]).scale(size));

    let mut width = 0.0f32;
    for ch in text.chars() {
        let gid = primary_font.charmap().map(ch);
        if gid != 0 {
            width += primary_metrics.advance_width(gid);
        } else if let (Some(cf), Some(cm)) = (cjk_font, cjk_metrics) {
            let cgid = cf.charmap().map(ch);
            if cgid != 0 {
                width += cm.advance_width(cgid);
            } else {
                width += (size * 0.58).max(5.0);
            }
        } else {
            width += (size * 0.58).max(5.0);
        }
    }
    width
}

/// Draws crisp hinted & anti-aliased text with top-left `(x, y)` using system TrueType fonts
/// (with CJK fallback for Chinese markers) and an embedded bitmap fallback.
pub fn draw_text(
    img: &mut RgbaImage,
    x: i32,
    y: i32,
    text: &str,
    size: f32,
    bold: bool,
    color: Rgba<u8>,
) {
    let bank = font_bank();
    let primary = if bold {
        bank.bold.as_ref().or(bank.regular.as_ref())
    } else {
        bank.regular.as_ref()
    };
    let Some(primary_owned) = primary else {
        draw_bitmap_text(img, x, y, text, size, color);
        return;
    };

    let primary_font = primary_owned.as_ref();
    let primary_gm = primary_font.glyph_metrics(&[]).scale(size);
    let ascent = primary_font.metrics(&[]).scale(size).ascent;
    let baseline = y as f32 + ascent;
    let cjk_font = bank.cjk.as_ref().map(OwnedFont::as_ref);
    let cjk_gm = cjk_font.map(|f| f.glyph_metrics(&[]).scale(size));

    let Ok(mut ctx) = bank.scaler_ctx.lock() else {
        draw_bitmap_text(img, x, y, text, size, color);
        return;
    };

    let mut pen_x = x as f32;
    for ch in text.chars() {
        let gid = primary_font.charmap().map(ch);
        if gid != 0 {
            let mut scaler = ctx.builder(primary_font).size(size).hint(true).build();
            if let Some(glyph_img) = Render::new(&[Source::Outline]).render(&mut scaler, gid) {
                blit_glyph_mask(img, &glyph_img, pen_x, baseline, color);
            }
            pen_x += primary_gm.advance_width(gid);
        } else if let (Some(cf), Some(cgm)) = (cjk_font, cjk_gm) {
            let cgid = cf.charmap().map(ch);
            if cgid != 0 {
                let mut scaler = ctx.builder(cf).size(size).hint(true).build();
                if let Some(glyph_img) = Render::new(&[Source::Outline]).render(&mut scaler, cgid) {
                    blit_glyph_mask(img, &glyph_img, pen_x, baseline, color);
                }
                pen_x += cgm.advance_width(cgid);
            } else {
                draw_fallback_box(img, pen_x.round() as i32, y, size, color);
                pen_x += (size * 0.58).max(5.0);
            }
        } else {
            draw_fallback_box(img, pen_x.round() as i32, y, size, color);
            pen_x += (size * 0.58).max(5.0);
        }
    }
}

fn blit_glyph_mask(
    dst: &mut RgbaImage,
    glyph: &swash::scale::image::Image,
    pen_x: f32,
    baseline_y: f32,
    color: Rgba<u8>,
) {
    let w = glyph.placement.width;
    let h = glyph.placement.height;
    if w == 0 || h == 0 {
        return;
    }
    let gx0 = pen_x.round() as i32 + glyph.placement.left;
    let gy0 = baseline_y.round() as i32 - glyph.placement.top;
    for row in 0..h {
        let row_off = (row * w) as usize;
        for col in 0..w {
            let cov = glyph.data[row_off + col as usize];
            if cov > 0 {
                blend_pixel(
                    dst,
                    gx0 + col as i32,
                    gy0 + row as i32,
                    color,
                    f32::from(cov) / 255.0,
                );
            }
        }
    }
}

/// Truncates a string cleanly with an ellipsis so it fits within `max_width_px`.
pub fn fit_text(text: &str, size: f32, bold: bool, max_width_px: f32) -> String {
    if measure_text(text, size, bold) <= max_width_px {
        return text.to_string();
    }
    let ellipsis = "...";
    let ellipsis_w = measure_text(ellipsis, size, bold);
    let mut out = String::new();
    for ch in text.chars() {
        let mut candidate = out.clone();
        candidate.push(ch);
        if measure_text(&candidate, size, bold) + ellipsis_w > max_width_px {
            break;
        }
        out = candidate;
    }
    out.push_str(ellipsis);
    out
}

/// Style parameters for a rounded pill badge.
#[derive(Debug, Clone, Copy)]
pub struct PillStyle {
    pub font_size: f32,
    pub bold: bool,
    pub bg: Rgba<u8>,
    pub fg: Rgba<u8>,
}

fn pill_padding(font_size: f32) -> (i32, i32) {
    (
        (font_size * 0.65).round() as i32,
        (font_size * 0.30).round() as i32,
    )
}

/// Draws a rounded pill badge containing text and returns its `(width, height)`.
pub fn draw_pill_badge(
    img: &mut RgbaImage,
    x: i32,
    y: i32,
    text: &str,
    style: PillStyle,
) -> (i32, i32) {
    let (pad_x, pad_y) = pill_padding(style.font_size);
    let tw = measure_text(text, style.font_size, style.bold).ceil() as i32;
    let w = tw + pad_x * 2;
    let h = style.font_size.ceil() as i32 + pad_y * 2;
    fill_rounded_rect(img, x, y, w, h, (h as f32) * 0.45, style.bg);
    draw_text(
        img,
        x + pad_x,
        y + pad_y - 1,
        text,
        style.font_size,
        style.bold,
        style.fg,
    );
    (w, h)
}

/// Applies schematic click halo/ripple and semantic callout pill overlays onto `frame_img`
/// without touching source PNGs on disk.
pub fn annotate_frame(
    frame_img: &mut RgbaImage,
    manifest: &TakeManifest,
    frame: &FrameRecord,
    opts: &AnnotateOptions,
) {
    if !opts.enabled {
        return;
    }
    let scale = ((manifest.environment.scale_x + manifest.environment.scale_y) * 0.5)
        .clamp(0.75, 3.0) as f32;
    let w = frame_img.width() as i32;
    let h = frame_img.height() as i32;

    // 1. Schematic click halo/ripple rings for actions active within [reel_ms, reel_ms + 350ms).
    let mut active_action = None;
    let mut clicks = Vec::new();
    for action in &manifest.actions {
        let elapsed = frame.start_ms - (action.reel_ms as f64);
        if !(0.0..ACTION_BADGE_DURATION_MS).contains(&elapsed) {
            continue;
        }
        active_action = Some(action);
        let cx = action.click_pixel.x - opts.crop_origin.x;
        let cy = action.click_pixel.y - opts.crop_origin.y;
        clicks.push((cx, cy));
        if elapsed < CLICK_HALO_DURATION_MS {
            let t = (elapsed / CLICK_HALO_DURATION_MS) as f32;
            let (cx, cy) = (cx as f32, cy as f32);

            // Only draw halo when it intersects the current (possibly cropped) canvas.
            let max_r = 28.0 * scale;
            if cx >= -max_r && cy >= -max_r && cx <= (w as f32 + max_r) && cy <= (h as f32 + max_r)
            {
                let outer_r = (9.0 + 18.0 * t) * scale;
                let inner_r = (5.0 + 10.0 * t) * scale;
                let fade = (1.0 - t).powf(0.85);

                // Subtle soft fill + high-contrast white outer ring + vibrant blue ripple ring
                let fill_alpha = (55.0 * fade).round() as u8;
                draw_filled_circle(frame_img, cx, cy, outer_r, Rgba([37, 99, 235, fill_alpha]));
                let white_alpha = (225.0 * fade).round() as u8;
                draw_ring(
                    frame_img,
                    cx,
                    cy,
                    outer_r,
                    3.2 * scale,
                    Rgba([255, 255, 255, white_alpha]),
                );
                let ring_alpha = (240.0 * fade).round() as u8;
                draw_ring(
                    frame_img,
                    cx,
                    cy,
                    outer_r,
                    2.0 * scale,
                    Rgba([37, 99, 235, ring_alpha]),
                );
                draw_ring(
                    frame_img,
                    cx,
                    cy,
                    inner_r,
                    1.4 * scale,
                    Rgba([96, 165, 250, (190.0 * fade).round() as u8]),
                );
                if elapsed < 220.0 {
                    let dot_fade = (1.0 - (elapsed / 220.0) as f32).clamp(0.0, 1.0);
                    draw_filled_circle(
                        frame_img,
                        cx,
                        cy,
                        3.5 * scale,
                        Rgba([255, 255, 255, (230.0 * dot_fade).round() as u8]),
                    );
                    draw_filled_circle(
                        frame_img,
                        cx,
                        cy,
                        2.3 * scale,
                        Rgba([29, 78, 216, (250.0 * dot_fade).round() as u8]),
                    );
                }
            }
        }
    }

    // Reserve the full ripple for the lifetime of the callout, so labels don't
    // jump back onto the button as the rings fade. Work in cropped coordinates.
    let font_size = (12.0 * scale).clamp(11.0, 16.0);
    let margin = (8.0 * scale).round() as i32;
    let radius = (30.0 * scale).ceil() as i32;
    let clear = |x: i32, y: i32, width: i32, height: i32| {
        clicks.iter().all(|&(cx, cy)| {
            cx < x - radius
                || cx > x + width + radius
                || cy < y - radius
                || cy > y + height + radius
        })
    };
    let (pad_x, pad_y) = pill_padding(font_size);
    let pill_h = font_size.ceil() as i32 + 2 * pad_y;
    let mut badge_y = margin;
    let mut callout = |text: &str, bg, fg| {
        let label = fit_text(text, font_size, true, (w - 2 * (margin + pad_x)) as f32);
        let pill_w = measure_text(&label, font_size, true).ceil() as i32 + 2 * pad_x;
        if pill_w > w - 2 * margin {
            return;
        }
        let style = PillStyle {
            font_size,
            bold: true,
            bg,
            fg,
        };
        // Prefer the usual corner, then its mirror, then a lower row on narrow crops.
        while badge_y + pill_h <= h - margin {
            let y = badge_y;
            badge_y += pill_h + 4;
            for x in [margin, w - margin - pill_w] {
                if clear(x, y, pill_w, pill_h) {
                    draw_pill_badge(frame_img, x, y, &label, style);
                    return;
                }
            }
        }
    };

    if let Some(action) = active_action {
        callout(
            &format!("Press {}", action.selector),
            Rgba([15, 23, 42, 215]),
            Rgba([248, 250, 252, 255]),
        );
    }

    // Active marker callout pill (displays the marker's own event time, never advancing with playback)
    if let Some(marker) = active_marker_for_frame(manifest, frame) {
        let marker_since_anchor = marker
            .since_anchor_ms
            .or_else(|| {
                marker
                    .sample_id
                    .and_then(|sid| manifest.samples.get(sid)?.since_anchor_ms)
            })
            .or_else(|| {
                marker
                    .frame_index
                    .and_then(|fi| manifest.frames.get(fi)?.since_last_action_ms)
            });
        let time_label = match marker_since_anchor {
            Some(ms) if ms >= 0 => format!("{} +{ms} ms", marker.name),
            Some(ms) => format!("{} {ms} ms", marker.name),
            None => format!("{} ({} ms)", marker.name, marker.reel_ms),
        };
        callout(
            &time_label,
            Rgba([30, 64, 175, 220]),
            Rgba([255, 255, 255, 255]),
        );
    }

    // Subtle bottom-right relative timestamp pill
    let time_chip = match frame.since_last_action_ms {
        Some(ms) if ms >= 0 => format!("#{:02}  +{ms} ms", frame.index),
        _ => format!(
            "#{:02}  {} ms",
            frame.index,
            format_ms_compact(frame.start_ms)
        ),
    };
    let chip_size = (10.5 * scale).clamp(10.0, 14.0);
    let (chip_pad_x, chip_pad_y) = pill_padding(chip_size);
    let chip_w = measure_text(&time_chip, chip_size, false).ceil() as i32 + 2 * chip_pad_x;
    let chip_h = chip_size.ceil() as i32 + 2 * chip_pad_y;
    let chip_y = h - chip_h - margin;
    if w > chip_w + margin * 2
        && chip_y >= badge_y
        && let Some(x) = [w - chip_w - margin, margin]
            .into_iter()
            .find(|&x| clear(x, chip_y, chip_w, chip_h))
    {
        draw_pill_badge(
            frame_img,
            x,
            chip_y,
            &time_chip,
            PillStyle {
                font_size: chip_size,
                bold: false,
                bg: Rgba([15, 23, 42, 185]),
                fg: Rgba([226, 232, 240, 255]),
            },
        );
    }
}

fn active_marker_for_frame<'a>(
    manifest: &'a TakeManifest,
    frame: &FrameRecord,
) -> Option<&'a MarkerRecord> {
    manifest.markers.iter().rev().find(|m| {
        m.raw_app_ms >= manifest.shot.warmup_ms
            && (m.frame_index == Some(frame.index)
                || (frame.start_ms >= m.reel_ms as f64
                    && frame.start_ms < (m.reel_ms as f64) + MARKER_BADGE_DURATION_MS))
    })
}

/// Formats a millisecond value without trailing decimals when integral (e.g. `116`),
/// or with 1 decimal place when fractional (e.g. `66.7`).
pub fn format_ms_compact(ms: f64) -> String {
    if (ms - ms.round()).abs() <= 1e-3 {
        format!("{:.0}", ms.round())
    } else {
        format!("{ms:.1}")
    }
}

/// Composes one synchronized side-by-side comparison frame with crisp header and footer bars.
#[allow(clippy::too_many_arguments)]
pub fn compose_comparison_frame(
    before_img: &RgbaImage,
    after_img: &RgbaImage,
    before_manifest: &TakeManifest,
    after_manifest: &TakeManifest,
    before_frame: &FrameRecord,
    after_frame: &FrameRecord,
    anchor_selector: &str,
    anchor_app_ms_before: u64,
    frame_idx: usize,
    total_frames: usize,
    cfg: &CompareRenderConfig,
) -> RgbaImage {
    let w = before_img.width();
    let h = before_img.height();
    let canvas_w = w * 2 + COMPARE_GUTTER_PX;
    let canvas_h = COMPARE_HEADER_PX + h + COMPARE_FOOTER_PX;
    let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, Rgba([15, 23, 42, 255]));

    // Header background + subtle bottom border
    fill_rect(
        &mut canvas,
        0,
        0,
        canvas_w as i32,
        COMPARE_HEADER_PX as i32,
        Rgba([15, 23, 42, 255]),
    );
    fill_rect(
        &mut canvas,
        0,
        COMPARE_HEADER_PX as i32 - 1,
        canvas_w as i32,
        1,
        Rgba([51, 65, 85, 255]),
    );
    // Center header divider
    fill_rect(
        &mut canvas,
        w as i32,
        0,
        COMPARE_GUTTER_PX as i32,
        canvas_h as i32,
        Rgba([30, 41, 59, 255]),
    );

    // Header labels
    let pad = 12i32;
    let half_max_w = (w as i32 - pad * 2).max(80) as f32;

    // Left: Before
    let before_title = fit_text(&cfg.before_label, 18.0, true, half_max_w);
    draw_text(
        &mut canvas,
        pad,
        7,
        &before_title,
        18.0,
        true,
        Rgba([248, 250, 252, 255]),
    );
    let before_sub = fit_text(&cfg.before_subtitle, 12.0, false, half_max_w);
    draw_text(
        &mut canvas,
        pad,
        30,
        &before_sub,
        12.0,
        false,
        Rgba([148, 163, 184, 255]),
    );

    // Right: After
    let right_x = (w + COMPARE_GUTTER_PX) as i32 + pad;
    let after_title = fit_text(&cfg.after_label, 18.0, true, half_max_w);
    draw_text(
        &mut canvas,
        right_x,
        7,
        &after_title,
        18.0,
        true,
        Rgba([248, 250, 252, 255]),
    );
    let after_sub = fit_text(&cfg.after_subtitle, 12.0, false, half_max_w);
    draw_text(
        &mut canvas,
        right_x,
        30,
        &after_sub,
        12.0,
        false,
        Rgba([148, 163, 184, 255]),
    );

    // Optional annotation copies for left/right frames
    if cfg.annotate {
        let mut left = before_img.clone();
        let mut right = after_img.clone();
        let opts = AnnotateOptions {
            enabled: true,
            crop_origin: PointI32 { x: 0, y: 0 },
        };
        annotate_frame(&mut left, before_manifest, before_frame, &opts);
        annotate_frame(&mut right, after_manifest, after_frame, &opts);
        blit_image(&mut canvas, &left, 0, COMPARE_HEADER_PX);
        blit_image(
            &mut canvas,
            &right,
            w + COMPARE_GUTTER_PX,
            COMPARE_HEADER_PX,
        );
    } else {
        blit_image(&mut canvas, before_img, 0, COMPARE_HEADER_PX);
        blit_image(
            &mut canvas,
            after_img,
            w + COMPARE_GUTTER_PX,
            COMPARE_HEADER_PX,
        );
    }

    // Footer bar with synchronized timing and marker indicator
    let footer_y = (COMPARE_HEADER_PX + h) as i32;
    fill_rect(
        &mut canvas,
        0,
        footer_y,
        canvas_w as i32,
        1,
        Rgba([51, 65, 85, 255]),
    );

    let rel_app_ms = before_frame.app_ms as i64 - anchor_app_ms_before as i64;
    let anchor_frame_idx = before_manifest
        .actions
        .iter()
        .find(|a| a.selector == anchor_selector)
        .and_then(|a| a.frame_index)
        .unwrap_or(0);
    let rel_text = if before_frame.index < anchor_frame_idx {
        format!("Pre-action ({anchor_selector})")
    } else if rel_app_ms >= 0 {
        format!("+{rel_app_ms} ms after {anchor_selector}")
    } else {
        format!("{rel_app_ms} ms vs {anchor_selector}")
    };

    let marker_suffix = before_manifest
        .markers
        .iter()
        .find(|m| m.frame_index == Some(before_frame.index))
        .or_else(|| {
            after_manifest
                .markers
                .iter()
                .find(|m| m.frame_index == Some(after_frame.index))
        })
        .map(|m| format!("  |  mark: {}", m.name))
        .unwrap_or_default();

    let footer_label = format!(
        "Frame {:02}/{}  |  {:.0} ms  |  {}{}",
        frame_idx, total_frames, before_frame.start_ms, rel_text, marker_suffix
    );
    let fitted_footer = fit_text(
        &footer_label,
        12.5,
        false,
        (canvas_w as i32 - pad * 2) as f32,
    );
    draw_text(
        &mut canvas,
        pad,
        footer_y + 7,
        &fitted_footer,
        12.5,
        false,
        Rgba([226, 232, 240, 255]),
    );

    canvas
}

/// Renders a crisp `review.png` contact sheet from the persisted raw PNG samples of `manifest`.
/// Never mutates any source PNG files on disk.
pub fn render_contact_sheet(
    take_dir: &Path,
    manifest: &TakeManifest,
    out_path: &Path,
) -> Result<(), ReelError> {
    let key_frames = &manifest.review.key_frames;
    if key_frames.is_empty() {
        return Err(ReelError::InvalidTake(
            "cannot render review contact sheet with zero key frames".to_string(),
        ));
    }

    let cols: u32 = match key_frames.len() {
        1 => 1,
        2 | 4 => 2,
        3 | 5..=18 => 3,
        _ => 4,
    };
    let rows = (key_frames.len() as u32).div_ceil(cols);

    let src_w = manifest.environment.frame_px.width.max(1);
    let src_h = manifest.environment.frame_px.height.max(1);
    let max_thumb_w: u32 = if key_frames.len() > 18 { 280 } else { 340 };
    let thumb_w = src_w.min(max_thumb_w);
    let thumb_h = ((u64::from(src_h) * u64::from(thumb_w)) / u64::from(src_w)).max(1) as u32;
    let thumb_scale_x = f64::from(thumb_w) / f64::from(src_w);
    let thumb_scale_y = f64::from(thumb_h) / f64::from(src_h);

    let outer_pad: u32 = 24;
    let cell_gap: u32 = 16;
    let card_pad: u32 = 10;
    let caption_h: u32 = 44;
    let cell_w = thumb_w + card_pad * 2;
    let cell_h = thumb_h + card_pad * 2 + caption_h;

    let findings_shown = manifest.review.findings.len().min(6);
    let header_h: u32 = 96 + (findings_shown as u32) * 20;

    let grid_w = cols * cell_w + (cols.saturating_sub(1)) * cell_gap;
    let canvas_w = (grid_w + outer_pad * 2).max(680);
    let canvas_h =
        outer_pad + header_h + 16 + rows * cell_h + (rows.saturating_sub(1)) * cell_gap + outer_pad;

    let mut canvas = RgbaImage::from_pixel(canvas_w, canvas_h, Rgba([248, 250, 252, 255]));

    // Header card
    let header_w = (canvas_w - outer_pad * 2) as i32;
    fill_rounded_rect(
        &mut canvas,
        outer_pad as i32,
        outer_pad as i32,
        header_w,
        header_h as i32,
        10.0,
        Rgba([255, 255, 255, 255]),
    );
    stroke_rect(
        &mut canvas,
        outer_pad as i32,
        outer_pad as i32,
        header_w,
        header_h as i32,
        1,
        Rgba([226, 232, 240, 255]),
    );

    // Status pill badge
    let (badge_text, badge_bg) = match manifest.review.status {
        ReviewStatus::Passed => ("PASSED", Rgba([22, 163, 74, 255])),
        ReviewStatus::NeedsReview => ("NEEDS REVIEW", Rgba([220, 38, 38, 255])),
        ReviewStatus::NotChecked => ("NOT CHECKED", Rgba([100, 116, 139, 255])),
    };

    let hx = outer_pad as i32 + 16;
    let hy = outer_pad as i32 + 14;
    let (badge_w, _) = draw_pill_badge(
        &mut canvas,
        hx,
        hy,
        badge_text,
        PillStyle {
            font_size: 13.0,
            bold: true,
            bg: badge_bg,
            fg: Rgba([255, 255, 255, 255]),
        },
    );

    let title_max_w = (header_w - badge_w - 44).max(120) as f32;
    let title = fit_text(&manifest.shot.name, 20.0, true, title_max_w);
    draw_text(
        &mut canvas,
        hx + badge_w + 12,
        hy - 1,
        &title,
        20.0,
        true,
        Rgba([15, 23, 42, 255]),
    );

    // Metadata line 1
    let meta1 = format!(
        "{} fps  |  {} frames  |  scripted {} ms / encoded {:.0} ms  |  {:.0}x{:.0} pt -> {}x{} px ({:.2}x)",
        manifest.shot.fps,
        manifest.shot.frame_count,
        manifest.shot.scripted_duration_ms,
        manifest.shot.encoded_duration_ms,
        manifest.environment.viewport_pt.width,
        manifest.environment.viewport_pt.height,
        manifest.environment.frame_px.width,
        manifest.environment.frame_px.height,
        manifest.environment.scale_x,
    );
    let fitted_meta1 = fit_text(&meta1, 12.5, false, (header_w - 32) as f32);
    draw_text(
        &mut canvas,
        hx,
        hy + 32,
        &fitted_meta1,
        12.5,
        false,
        Rgba([71, 85, 105, 255]),
    );

    // Metadata line 2 (NSH provenance + environment)
    let rm = match manifest.environment.reduced_motion {
        Some(true) => "reducedMotion=true",
        Some(false) => "reducedMotion=false",
        None => "reducedMotion=default",
    };
    let meta2 = format!(
        "target={}  |  {}  |  host={}  |  {}",
        manifest.environment.target,
        manifest.environment.nsh_version,
        manifest.environment.nsh_host_source,
        rm,
    );
    let fitted_meta2 = fit_text(&meta2, 12.0, false, (header_w - 32) as f32);
    draw_text(
        &mut canvas,
        hx,
        hy + 52,
        &fitted_meta2,
        12.0,
        false,
        Rgba([100, 116, 139, 255]),
    );

    // Findings summary lines
    for (idx, finding) in manifest
        .review
        .findings
        .iter()
        .take(findings_shown)
        .enumerate()
    {
        let line = format!("[{}] {}: {}", finding.kind, finding.region, finding.message);
        let fitted = fit_text(&line, 12.0, false, (header_w - 32) as f32);
        draw_text(
            &mut canvas,
            hx,
            hy + 74 + (idx as i32) * 20,
            &fitted,
            12.0,
            false,
            Rgba([185, 28, 28, 255]),
        );
    }

    // Key frame cards
    let grid_top = outer_pad + header_h + 16;
    for (idx, kf) in key_frames.iter().enumerate() {
        let col = (idx as u32) % cols;
        let row = (idx as u32) / cols;
        let cx = outer_pad + col * (cell_w + cell_gap);
        let cy = grid_top + row * (cell_h + cell_gap);

        fill_rounded_rect(
            &mut canvas,
            cx as i32,
            cy as i32,
            cell_w as i32,
            cell_h as i32,
            8.0,
            Rgba([255, 255, 255, 255]),
        );
        stroke_rect(
            &mut canvas,
            cx as i32,
            cy as i32,
            cell_w as i32,
            cell_h as i32,
            1,
            Rgba([203, 213, 225, 255]),
        );

        let sample = manifest.samples.get(kf.sample_id).ok_or_else(|| {
            ReelError::InvalidTake(format!(
                "key entry (frame {:?}) references missing sample {}",
                kf.frame_index, kf.sample_id
            ))
        })?;
        let png_path = take_dir.join(&sample.rel_path);
        let raw_img = image::open(&png_path)
            .map_err(|err| {
                ReelError::InvalidTake(format!(
                    "failed to decode sample '{}' for contact sheet: {err}",
                    png_path.display()
                ))
            })?
            .to_rgba8();
        let mut thumb = resize_image(&raw_img, thumb_w, thumb_h);

        // Draw subtle watched-region outlines on the contact sheet thumbnail ONLY.
        for region in &manifest.regions {
            let rx = (f64::from(region.pixel_bounds.x) * thumb_scale_x).round() as i32;
            let ry = (f64::from(region.pixel_bounds.y) * thumb_scale_y).round() as i32;
            let rw = (f64::from(region.pixel_bounds.width) * thumb_scale_x)
                .round()
                .max(2.0) as i32;
            let rh = (f64::from(region.pixel_bounds.height) * thumb_scale_y)
                .round()
                .max(2.0) as i32;
            let highlight = kf.region.as_deref() == Some(region.name.as_str());
            let outline = if highlight {
                Rgba([220, 38, 38, 220])
            } else {
                Rgba([14, 165, 233, 200])
            };
            stroke_rect(&mut thumb, rx, ry, rw, rh, 2, outline);
        }

        blit_image(&mut canvas, &thumb, cx + card_pad, cy + card_pad);
        stroke_rect(
            &mut canvas,
            (cx + card_pad) as i32,
            (cy + card_pad) as i32,
            thumb_w as i32,
            thumb_h as i32,
            1,
            Rgba([226, 232, 240, 255]),
        );

        // Caption line 1: semantic label
        let cap_x = (cx + card_pad) as i32;
        let cap_y = (cy + card_pad + thumb_h + 6) as i32;
        let label = fit_text(&kf.caption, 13.0, true, thumb_w as f32);
        draw_text(
            &mut canvas,
            cap_x,
            cap_y,
            &label,
            13.0,
            true,
            Rgba([15, 23, 42, 255]),
        );

        // Caption line 2: output frame or inter-frame sample number, reel time, app / relative action time
        let reel_str = format_ms_compact(kf.reel_ms);
        let timing = match (kf.frame_index, kf.since_last_action_ms) {
            (Some(fi), Some(ms)) if ms >= 0 => {
                format!(
                    "Frame #{fi} (s#{}) | {reel_str} ms | +{ms} ms",
                    kf.sample_id
                )
            }
            (Some(fi), _) => {
                format!(
                    "Frame #{fi} (s#{}) | {reel_str} ms | app {} ms",
                    kf.sample_id, kf.app_ms
                )
            }
            (None, Some(ms)) if ms >= 0 => {
                format!(
                    "Sample #{} ({}) | {reel_str} ms | +{ms} ms",
                    kf.sample_id,
                    sample.kind.label()
                )
            }
            (None, _) => {
                format!(
                    "Sample #{} ({}) | {reel_str} ms | app {} ms",
                    kf.sample_id,
                    sample.kind.label(),
                    kf.app_ms
                )
            }
        };
        let fitted_timing = fit_text(&timing, 11.5, false, thumb_w as f32);
        draw_text(
            &mut canvas,
            cap_x,
            cap_y + 18,
            &fitted_timing,
            11.5,
            false,
            Rgba([100, 116, 139, 255]),
        );
    }

    // Write atomically via temporary sibling file.
    let tmp_path = sibling_temp_path(out_path, "png");
    if let Err(err) = canvas.save(&tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(ReelError::Io(std::io::Error::other(format!(
            "failed to save review contact sheet '{}': {err}",
            out_path.display()
        ))));
    }
    std::fs::rename(&tmp_path, out_path)?;
    Ok(())
}

/// Builds a sibling temporary file path preserving the requested file extension
/// so encoders and image writers infer the exact format.
pub fn sibling_temp_path(target: &Path, ext: &str) -> std::path::PathBuf {
    let file_name = target
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out".to_string());
    let pid = std::process::id();
    let tmp_name = format!(".{file_name}.{pid}.tmp.{ext}");
    target.with_file_name(tmp_name)
}

// ---------------------------------------------------------------------------
// Crisp embedded 5x7 bitmap ASCII fallback (used only if no TrueType font exists)
// ---------------------------------------------------------------------------

fn draw_fallback_box(img: &mut RgbaImage, x: i32, y: i32, size: f32, color: Rgba<u8>) {
    let bw = (size * 0.48).round().max(4.0) as i32;
    let bh = (size * 0.72).round().max(6.0) as i32;
    stroke_rect(img, x + 1, y + 2, bw, bh, 1, color);
}

fn measure_bitmap_text(text: &str, size: f32) -> f32 {
    let scale = (size / 9.0).max(1.0);
    text.chars().count() as f32 * 6.0 * scale
}

fn draw_bitmap_text(img: &mut RgbaImage, x: i32, y: i32, text: &str, size: f32, color: Rgba<u8>) {
    let scale = (size / 9.0).round().max(1.0) as i32;
    let mut pen_x = x;
    for ch in text.chars() {
        if let Some(rows) = bitmap_glyph_5x7(ch) {
            for (ry, &row_bits) in rows.iter().enumerate() {
                for rx in 0..5 {
                    if (row_bits >> (4 - rx)) & 1 == 1 {
                        fill_rect(
                            img,
                            pen_x + rx * scale,
                            y + (ry as i32) * scale + scale,
                            scale,
                            scale,
                            color,
                        );
                    }
                }
            }
        } else {
            draw_fallback_box(img, pen_x, y, size, color);
        }
        pen_x += 6 * scale;
    }
}

fn bitmap_glyph_5x7(ch: char) -> Option<[u8; 7]> {
    let c = ch.to_ascii_uppercase();
    let rows = match c {
        ' ' => [0, 0, 0, 0, 0, 0, 0],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        '%' => [0x19, 0x1A, 0x04, 0x04, 0x0B, 0x13, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06],
        '/' => [0x01, 0x02, 0x04, 0x04, 0x08, 0x10, 0x00],
        ':' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x06, 0x00],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x06, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        _ => return None,
    };
    Some(rows)
}
