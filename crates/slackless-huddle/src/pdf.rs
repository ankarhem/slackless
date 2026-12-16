//! Pure-Rust cross-platform PDF inspection and rasterization powered by [`hayro`].
//!
//! Parses a PDF document once into [`PdfDoc`], reports exact per-page dimensions in PDF points
//! without rasterizing, and renders individual pages directly to GPUI-ready BGRA pixels (or PNG)
//! with full upscaling, downscaling, CropBox clipping, and page rotation support.

use std::path::Path;
use std::sync::Arc;

use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::util::TransformExt as _;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context as InterpretContext, Device, DrawMode, DrawProps, Image,
    ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
};
use hayro::hayro_syntax::Pdf;
use hayro::kurbo::{Affine, BezPath, Rect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{RenderCache, RenderSettings, render_into};

use crate::{HuddleError, Result};

/// Hard pixel-dimension ceiling for a single rasterized PDF page (matches 4K texture limits).
const MAX_PDF_RENDER_DIM: u32 = 4096;
/// Default fit box when a caller passes `0` for `max_width` / `max_height`.
const DEFAULT_PDF_MAX_W: u32 = 1600;
const DEFAULT_PDF_MAX_H: u32 = 2200;

/// One rasterized PDF page in GPUI-native premultiplied BGRA byte order (`width * height * 4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPdfBgra {
    pub bgra_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// One rasterized PDF page encoded as PNG bytes together with its pixel dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPdfPage {
    pub png_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// One selectable character (or multi-codepoint ligature glyph) positioned in visual top-down
/// PDF page points `(0..page_width, 0..page_height)`.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfTextChar {
    pub text: String,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    /// Zero-based visual line index within the page.
    pub line: u32,
    /// True for whitespace (explicit space glyphs or synthetic inter-word spaces).
    pub is_space: bool,
}

/// Extracted selectable text for one PDF page in visual reading order, with bounding boxes in
/// top-down PDF page points so selection overlays scale cleanly at any viewer zoom level.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PdfPageText {
    pub page_width: f32,
    pub page_height: f32,
    pub chars: Vec<PdfTextChar>,
}

impl PdfPageText {
    /// Locate the character index closest to page-point coordinates `(pt_x, pt_y)`.
    /// Returns `None` only when the page contains no extractable text.
    pub fn hit_test(&self, pt_x: f32, pt_y: f32) -> Option<usize> {
        if self.chars.is_empty() || !pt_x.is_finite() || !pt_y.is_finite() {
            return None;
        }
        // 1. Direct hit inside a character's bounding box.
        if let Some((ix, _)) = self
            .chars
            .iter()
            .enumerate()
            .find(|(_, c)| pt_x >= c.x0 && pt_x <= c.x1 && pt_y >= c.y0 && pt_y <= c.y1)
        {
            return Some(ix);
        }
        // 2. Nearest character on a line whose vertical band covers `pt_y`.
        let mut best_on_line: Option<(usize, f32)> = None;
        for (ix, c) in self.chars.iter().enumerate() {
            let pad = ((c.y1 - c.y0) * 0.25).max(2.0);
            if pt_y >= c.y0 - pad && pt_y <= c.y1 + pad {
                let dx = if pt_x < c.x0 {
                    c.x0 - pt_x
                } else if pt_x > c.x1 {
                    pt_x - c.x1
                } else {
                    0.0
                };
                if best_on_line.is_none_or(|(_, best_dx)| dx < best_dx) {
                    best_on_line = Some((ix, dx));
                }
            }
        }
        if let Some((ix, _)) = best_on_line {
            return Some(ix);
        }
        // 3. Nearest character overall (weighted vertically so drags snap smoothly across lines).
        self.chars
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let dist = |c: &PdfTextChar| {
                    let cx = (c.x0 + c.x1) * 0.5;
                    let cy = (c.y0 + c.y1) * 0.5;
                    let dx = pt_x - cx;
                    let dy = (pt_y - cy) * 2.5;
                    dx * dx + dy * dy
                };
                dist(a).total_cmp(&dist(b))
            })
            .map(|(ix, _)| ix)
    }

    /// Whether a point is directly over (or very near) a text character (for I-beam cursor).
    pub fn is_over_text(&self, pt_x: f32, pt_y: f32) -> bool {
        self.chars.iter().any(|c| {
            let pad = ((c.y1 - c.y0) * 0.2).max(2.0);
            pt_x >= c.x0 - pad && pt_x <= c.x1 + pad && pt_y >= c.y0 - pad && pt_y <= c.y1 + pad
        })
    }

    /// Inclusive `(start, end)` word range containing `char_ix` on the same line (for double-click).
    pub fn word_range_at(&self, char_ix: usize) -> Option<(usize, usize)> {
        let cur = self.chars.get(char_ix)?;
        let line = cur.line;
        let is_word_char = |c: &PdfTextChar| {
            !c.is_space
                && c.text
                    .chars()
                    .any(|ch| ch.is_alphanumeric() || ch == '_' || ch == '-')
        };
        if !is_word_char(cur) {
            return Some((char_ix, char_ix));
        }
        let mut start = char_ix;
        while start > 0
            && self.chars[start - 1].line == line
            && is_word_char(&self.chars[start - 1])
        {
            start -= 1;
        }
        let mut end = char_ix;
        while end + 1 < self.chars.len()
            && self.chars[end + 1].line == line
            && is_word_char(&self.chars[end + 1])
        {
            end += 1;
        }
        Some((start, end))
    }

    /// Inclusive `(start, end)` line range containing `char_ix` (for triple-click).
    pub fn line_range_at(&self, char_ix: usize) -> Option<(usize, usize)> {
        let line = self.chars.get(char_ix)?.line;
        let mut start = char_ix;
        while start > 0 && self.chars[start - 1].line == line {
            start -= 1;
        }
        let mut end = char_ix;
        while end + 1 < self.chars.len() && self.chars[end + 1].line == line {
            end += 1;
        }
        Some((start, end))
    }

    /// Extract plain UTF-8 text for the inclusive character range `start..=end`, inserting `'\n'`
    /// between distinct visual lines.
    pub fn extract_range(&self, start: usize, end: usize) -> String {
        if self.chars.is_empty() {
            return String::new();
        }
        let lo = start.min(end).min(self.chars.len() - 1);
        let hi = start.max(end).min(self.chars.len() - 1);
        let mut out = String::new();
        let mut prev_line: Option<u32> = None;
        for c in &self.chars[lo..=hi] {
            if let Some(pl) = prev_line
                && c.line != pl
            {
                out.push('\n');
            }
            out.push_str(&c.text);
            prev_line = Some(c.line);
        }
        out
    }

    /// Merge selected characters in `start..=end` into clean per-line highlight rectangles
    /// `(x0, y0, x1, y1)` in PDF page points.
    pub fn selection_rects(&self, start: usize, end: usize) -> Vec<(f32, f32, f32, f32)> {
        if self.chars.is_empty() {
            return Vec::new();
        }
        let lo = start.min(end).min(self.chars.len() - 1);
        let hi = start.max(end).min(self.chars.len() - 1);
        let mut rects: Vec<(f32, f32, f32, f32)> = Vec::new();
        let mut cur_line: Option<u32> = None;
        for c in &self.chars[lo..=hi] {
            if cur_line == Some(c.line)
                && let Some(last) = rects.last_mut()
            {
                last.0 = last.0.min(c.x0);
                last.1 = last.1.min(c.y0);
                last.2 = last.2.max(c.x1);
                last.3 = last.3.max(c.y1);
            } else {
                rects.push((c.x0, c.y0, c.x1, c.y1));
                cur_line = Some(c.line);
            }
        }
        rects
    }
}

struct RawGlyphBox {
    text: String,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    font_h: f32,
    is_space: bool,
}

struct TextExtractDevice {
    page_w: f64,
    page_h: f64,
    glyphs: Vec<RawGlyphBox>,
}

impl Device<'_> for TextExtractDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'_>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph_run(&mut self, glyph_run: &GlyphRun<'_, '_>, props: DrawProps<'_>, _: &DrawMode) {
        for glyph in glyph_run.glyphs() {
            let text = match glyph.as_unicode() {
                Some(BfString::Char(ch)) => {
                    if ch.is_control() {
                        continue;
                    }
                    ch.to_string()
                }
                Some(BfString::String(s)) => {
                    let cleaned: String = s.chars().filter(|ch| !ch.is_control()).collect();
                    if cleaned.is_empty() {
                        continue;
                    }
                    cleaned
                }
                None => {
                    // Fallback for simple standard-encoded PDFs without a ToUnicode CMap.
                    let code = glyph.char_code();
                    if (0x20..=0x7e).contains(&code) {
                        char::from(code as u8).to_string()
                    } else {
                        continue;
                    }
                }
            };
            let is_space = text.chars().all(char::is_whitespace);
            let adv = match &**glyph {
                Glyph::Outline(g) => g.advance_width().unwrap_or(500.0),
                Glyph::Type3(g) => g.advance_width().unwrap_or(500.0),
            };
            let adv = if adv.is_finite() && adv > 1.0 {
                adv.clamp(40.0, 2500.0)
            } else {
                500.0
            };

            let full = props.transform * glyph.transform();
            let [_, _, c, d, _, _] = full.as_coeffs();
            let font_h = ((c * c + d * d).sqrt() * 1000.0).clamp(2.0, 500.0) as f32;
            let bbox = full.transform_rect_bbox(Rect::new(0.0, -220.0, f64::from(adv), 880.0));
            if !bbox.x0.is_finite()
                || !bbox.y0.is_finite()
                || !bbox.x1.is_finite()
                || !bbox.y1.is_finite()
            {
                continue;
            }
            if bbox.x1 < 0.0 || bbox.y1 < 0.0 || bbox.x0 > self.page_w || bbox.y0 > self.page_h {
                continue;
            }
            let x0 = bbox.x0.clamp(0.0, self.page_w) as f32;
            let y0 = bbox.y0.clamp(0.0, self.page_h) as f32;
            let x1 = bbox.x1.clamp(0.0, self.page_w) as f32;
            let y1 = bbox.y1.clamp(0.0, self.page_h) as f32;
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            self.glyphs.push(RawGlyphBox {
                text,
                x0,
                y0,
                x1,
                y1,
                font_h,
                is_space,
            });
        }
    }
}

fn assemble_page_text(page_w: f32, page_h: f32, mut glyphs: Vec<RawGlyphBox>) -> PdfPageText {
    if glyphs.is_empty() {
        return PdfPageText {
            page_width: page_w,
            page_height: page_h,
            chars: Vec::new(),
        };
    }

    // Group raw glyphs into visual lines using vertical midpoint overlap, keeping lines sorted
    // top-to-bottom and glyphs within each line sorted left-to-right.
    glyphs.sort_by(|a, b| {
        let ay = (a.y0 + a.y1) * 0.5;
        let by = (b.y0 + b.y1) * 0.5;
        ay.total_cmp(&by).then_with(|| a.x0.total_cmp(&b.x0))
    });

    struct LineBucket {
        y_center: f32,
        height: f32,
        glyphs: Vec<RawGlyphBox>,
    }

    let mut lines: Vec<LineBucket> = Vec::new();
    for g in glyphs {
        let gy = (g.y0 + g.y1) * 0.5;
        let gh = (g.y1 - g.y0).max(g.font_h);
        if let Some(last) = lines.last_mut()
            && (gy - last.y_center).abs() <= 0.45 * gh.min(last.height).max(4.0)
        {
            let n = last.glyphs.len() as f32;
            last.y_center = (last.y_center * n + gy) / (n + 1.0);
            last.height = last.height.max(gh);
            last.glyphs.push(g);
        } else {
            lines.push(LineBucket {
                y_center: gy,
                height: gh,
                glyphs: vec![g],
            });
        }
    }

    let mut chars = Vec::new();
    for (line_ix, mut bucket) in lines.into_iter().enumerate() {
        bucket.glyphs.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        let line_id = line_ix as u32;
        let mut prev_end: Option<(f32, f32, f32, f32, bool)> = None;
        for g in bucket.glyphs {
            // Infer a word space when horizontal kerning/Td jumps past ~22% of the font height.
            if let Some((px1, py0, py1, p_font_h, prev_space)) = prev_end {
                let gap = g.x0 - px1;
                let threshold = 0.22 * p_font_h.min(g.font_h).max(4.0);
                if gap > threshold && !prev_space && !g.is_space {
                    chars.push(PdfTextChar {
                        text: " ".to_owned(),
                        x0: px1,
                        y0: py0.min(g.y0),
                        x1: g.x0,
                        y1: py1.max(g.y1),
                        line: line_id,
                        is_space: true,
                    });
                }
            }
            prev_end = Some((g.x1, g.y0, g.y1, g.font_h, g.is_space));
            chars.push(PdfTextChar {
                text: g.text,
                x0: g.x0,
                y0: g.y0,
                x1: g.x1,
                y1: g.y1,
                line: line_id,
                is_space: g.is_space,
            });
        }
    }

    PdfPageText {
        page_width: page_w,
        page_height: page_h,
        chars,
    }
}

/// Parsed PDF document kept in memory so multi-page viewers can inspect page dimensions once and
/// lazily rasterize individual pages on background threads without re-reading or re-parsing disk
/// files.
#[derive(Clone)]
pub struct PdfDoc {
    pdf: Arc<Pdf>,
}

impl std::fmt::Debug for PdfDoc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PdfDoc")
            .field("page_count", &self.page_count())
            .finish()
    }
}

impl PdfDoc {
    /// Read and parse a local PDF file from disk.
    pub fn open(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Err(HuddleError::Video(format!(
                "PDF file not found: {}",
                path.display()
            )));
        }
        let bytes = std::fs::read(path).map_err(|err| {
            HuddleError::Video(format!("failed to read PDF {}: {err}", path.display()))
        })?;
        Self::from_bytes(bytes).map_err(|err| {
            HuddleError::Video(format!("failed to open PDF {}: {err}", path.display()))
        })
    }

    /// Parse a PDF document from in-memory bytes (unlocking owner-only encrypted PDFs with an
    /// empty password automatically).
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        if bytes.is_empty() {
            return Err(HuddleError::Video("PDF document is empty".to_owned()));
        }
        let pdf = Pdf::new(bytes).map_err(|err| {
            HuddleError::Video(format!("invalid or unsupported encrypted PDF: {err:?}"))
        })?;
        if pdf.pages().is_empty() {
            return Err(HuddleError::Video("PDF document has no pages".to_owned()));
        }
        Ok(Self { pdf: Arc::new(pdf) })
    }

    /// Number of pages in this PDF document (always `>= 1`).
    pub fn page_count(&self) -> u32 {
        u32::try_from(self.pdf.pages().len()).unwrap_or(u32::MAX)
    }

    /// Visual `(width_pt, height_pt)` of every page in PDF points (accounting for `CropBox`
    /// intersection and `/Rotate`), ordered `0..page_count()`.
    pub fn page_dimensions(&self) -> Vec<(f32, f32)> {
        self.pdf
            .pages()
            .iter()
            .map(|page| {
                let (w, h) = page.render_dimensions();
                let w = if w.is_finite() && w > 0.0 { w } else { 612.0 };
                let h = if h.is_finite() && h > 0.0 { h } else { 792.0 };
                (w, h)
            })
            .collect()
    }

    /// Extract selectable Unicode text and per-character visual bounding boxes (in top-down PDF
    /// page points) for zero-based `page_index`.
    pub fn extract_page_text(&self, page_index: u32) -> Result<PdfPageText> {
        let pages = self.pdf.pages();
        let page = pages.get(page_index as usize).ok_or_else(|| {
            HuddleError::Video(format!(
                "PDF page {} out of range (document has {} pages)",
                u64::from(page_index) + 1,
                pages.len()
            ))
        })?;
        let (src_w, src_h) = page.render_dimensions();
        if !src_w.is_finite() || !src_h.is_finite() || src_w <= 0.0 || src_h <= 0.0 {
            return Ok(PdfPageText::default());
        }
        let initial = page.initial_transform(true).to_kurbo();
        let target = Rect::new(0.0, 0.0, f64::from(src_w), f64::from(src_h));
        let cache = InterpreterCache::new();
        let mut state = InterpretContext::new(
            initial,
            target,
            &cache,
            page.xref(),
            InterpreterSettings::default(),
        );
        let mut device = TextExtractDevice {
            page_w: f64::from(src_w),
            page_h: f64::from(src_h),
            glyphs: Vec::new(),
        };
        interpret_page(page, &mut state, &mut device);
        Ok(assemble_page_text(src_w, src_h, device.glyphs))
    }

    /// Rasterize zero-based `page_index` into an opaque-white `Pixmap` fitted within
    /// `(max_width, max_height)` pixels while preserving aspect ratio.
    fn render_pixmap(&self, page_index: u32, max_width: u32, max_height: u32) -> Result<Pixmap> {
        let pages = self.pdf.pages();
        let page = pages.get(page_index as usize).ok_or_else(|| {
            HuddleError::Video(format!(
                "PDF page {} out of range (document has {} pages)",
                u64::from(page_index) + 1,
                pages.len()
            ))
        })?;

        let (src_w, src_h) = page.render_dimensions();
        if !src_w.is_finite() || !src_h.is_finite() || src_w <= 0.0 || src_h <= 0.0 {
            return Err(HuddleError::Video(format!(
                "PDF page {} has invalid dimensions ({src_w}x{src_h})",
                u64::from(page_index) + 1
            )));
        }

        let limit_w = f64::from(if max_width > 0 {
            max_width.min(MAX_PDF_RENDER_DIM)
        } else {
            DEFAULT_PDF_MAX_W
        });
        let limit_h = f64::from(if max_height > 0 {
            max_height.min(MAX_PDF_RENDER_DIM)
        } else {
            DEFAULT_PDF_MAX_H
        });

        let src_w = f64::from(src_w);
        let src_h = f64::from(src_h);
        let scale = (limit_w / src_w).min(limit_h / src_h);
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };

        let target_w = ((src_w * scale).round() as u32).clamp(1, MAX_PDF_RENDER_DIM);
        let target_h = ((src_h * scale).round() as u32).clamp(1, MAX_PDF_RENDER_DIM);

        let mut ctx = RenderContext::new(target_w as u16, target_h as u16);
        let transform =
            Affine::scale_non_uniform(f64::from(target_w) / src_w, f64::from(target_h) / src_h)
                * page.initial_transform(true).to_kurbo();

        let cache = RenderCache::new();
        let interpreter_settings = InterpreterSettings::default();
        let render_settings = RenderSettings::default();
        render_into(
            page,
            &cache,
            &interpreter_settings,
            &render_settings,
            &mut ctx,
            transform,
        );
        ctx.flush();

        let mut pixmap = Pixmap::new(ctx.width(), ctx.height());
        ctx.render_with(
            &mut pixmap,
            &mut Resources::default(),
            RasterizerSettings {
                target_init: TargetInit::Clear(WHITE),
                ..Default::default()
            },
        );
        Ok(pixmap)
    }

    /// Rasterize zero-based `page_index` directly into GPUI-ready BGRA pixels (`width * height * 4`).
    pub fn render_page_bgra(
        &self,
        page_index: u32,
        max_width: u32,
        max_height: u32,
    ) -> Result<RenderedPdfBgra> {
        let pixmap = self.render_pixmap(page_index, max_width, max_height)?;
        let width = u32::from(pixmap.width());
        let height = u32::from(pixmap.height());
        // `TargetInit::Clear(WHITE)` makes every pixel opaque (`a = 255`), so premultiplied RGBA
        // equals straight RGBA and an in-place R<->B channel swap produces exact GPUI BGRA.
        let mut bgra_bytes = pixmap.data_as_u8_slice().to_vec();
        for px in bgra_bytes.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        Ok(RenderedPdfBgra {
            bgra_bytes,
            width,
            height,
        })
    }

    /// Rasterize zero-based `page_index` into PNG bytes fitted within `(max_width, max_height)`.
    pub fn render_page_png(
        &self,
        page_index: u32,
        max_width: u32,
        max_height: u32,
    ) -> Result<RenderedPdfPage> {
        let pixmap = self.render_pixmap(page_index, max_width, max_height)?;
        let width = u32::from(pixmap.width());
        let height = u32::from(pixmap.height());
        let png_bytes = pixmap
            .into_png()
            .map_err(|err| HuddleError::Video(format!("failed to encode PDF page PNG: {err}")))?;
        Ok(RenderedPdfPage {
            png_bytes,
            width,
            height,
        })
    }
}

/// Return the number of pages in a local PDF document.
pub fn pdf_page_count(path: &Path) -> Result<u32> {
    Ok(PdfDoc::open(path)?.page_count())
}

/// Render zero-based `page_index` of the local PDF at `path` directly into GPUI-ready BGRA bytes
/// fitted within `(max_width, max_height)` pixels while preserving aspect ratio.
pub fn render_pdf_page_bgra(
    path: &Path,
    page_index: u32,
    max_width: u32,
    max_height: u32,
) -> Result<RenderedPdfBgra> {
    PdfDoc::open(path)?.render_page_bgra(page_index, max_width, max_height)
}

/// Render zero-based `page_index` of the local PDF at `path` into PNG bytes fitted within
/// `(max_width, max_height)` pixels while preserving aspect ratio.
pub fn render_pdf_page_png(
    path: &Path,
    page_index: u32,
    max_width: u32,
    max_height: u32,
) -> Result<RenderedPdfPage> {
    PdfDoc::open(path)?.render_page_png(page_index, max_width, max_height)
}

/// Build a minimal valid multi-page PDF document in memory (useful for tests).
#[cfg(test)]
pub(crate) fn build_minimal_test_pdf(page_count: usize) -> Vec<u8> {
    let page_count = page_count.max(1);
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");

    let mut offsets = Vec::new();
    // Object 1: Catalog
    offsets.push(out.len());
    out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    // Object 2: Pages
    offsets.push(out.len());
    let kids: String = (0..page_count)
        .map(|i| format!("{} 0 R", 3 + i))
        .collect::<Vec<_>>()
        .join(" ");
    out.extend_from_slice(
        format!("2 0 obj\n<< /Type /Pages /Kids [{kids}] /Count {page_count} >>\nendobj\n")
            .as_bytes(),
    );

    // Objects 3..=2+page_count: individual Page objects (alternate portrait / landscape boxes).
    for i in 0..page_count {
        offsets.push(out.len());
        let (w, h) = if i % 2 == 0 { (300, 400) } else { (400, 200) };
        out.extend_from_slice(
            format!(
                "{} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] >>\nendobj\n",
                3 + i
            )
            .as_bytes(),
        );
    }

    let xref_offset = out.len();
    let total_objs = offsets.len() + 1;
    out.extend_from_slice(format!("xref\n0 {total_objs}\n0000000000 65535 f \n").as_bytes());
    for off in &offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {total_objs} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n")
            .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_corrupt_pdf_return_clean_error() {
        let missing =
            std::env::temp_dir().join(format!("slackless-pdf-missing-{}.pdf", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        assert!(pdf_page_count(&missing).is_err());
        assert!(render_pdf_page_png(&missing, 0, 800, 800).is_err());
        assert!(render_pdf_page_bgra(&missing, 0, 800, 800).is_err());

        let corrupt =
            std::env::temp_dir().join(format!("slackless-pdf-corrupt-{}.pdf", std::process::id()));
        std::fs::write(&corrupt, b"not a valid pdf document").expect("write corrupt test file");
        assert!(pdf_page_count(&corrupt).is_err());
        assert!(render_pdf_page_png(&corrupt, 0, 800, 800).is_err());
        assert!(render_pdf_page_bgra(&corrupt, 0, 800, 800).is_err());
        let _ = std::fs::remove_file(&corrupt);
    }

    #[test]
    fn renders_multipage_synthetic_pdf_and_rejects_out_of_range_page() {
        let path =
            std::env::temp_dir().join(format!("slackless-pdf-test-{}.pdf", std::process::id()));
        std::fs::write(&path, build_minimal_test_pdf(2)).expect("write test PDF");

        let doc = PdfDoc::open(&path).expect("open PDF");
        assert_eq!(doc.page_count(), 2);
        assert_eq!(doc.page_dimensions(), vec![(300.0, 400.0), (400.0, 200.0)]);
        assert_eq!(pdf_page_count(&path).expect("page count"), 2);

        let page0 = doc.render_page_png(0, 600, 800).expect("render page 0");
        assert!(page0.png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!((page0.width, page0.height), (600, 800));

        let page1 = doc.render_page_bgra(1, 600, 800).expect("render page 1");
        assert_eq!((page1.width, page1.height), (600, 300));
        assert_eq!(page1.bgra_bytes.len(), 600 * 300 * 4);

        assert!(
            doc.render_page_bgra(2, 600, 800).is_err(),
            "out-of-range page must fail cleanly"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// Line 0 "ab cd" (y 10..22) and line 1 "e-f, g" (y 40..52), with a gap at x 135..138.
    fn two_line_page() -> PdfPageText {
        let glyph = |text: &str, x0: f32, x1: f32, line: u32| {
            let y0 = if line == 0 { 10.0 } else { 40.0 };
            PdfTextChar {
                text: text.to_owned(),
                x0,
                y0,
                x1,
                y1: y0 + 12.0,
                line,
                is_space: text == " ",
            }
        };
        PdfPageText {
            page_width: 200.0,
            page_height: 100.0,
            chars: vec![
                glyph("a", 10.0, 20.0, 0),
                glyph("b", 20.0, 30.0, 0),
                glyph(" ", 30.0, 35.0, 0),
                glyph("c", 35.0, 45.0, 0),
                glyph("d", 45.0, 55.0, 0),
                glyph("e", 110.0, 120.0, 1),
                glyph("-", 120.0, 125.0, 1),
                glyph("f", 125.0, 133.0, 1),
                glyph(",", 133.0, 135.0, 1),
                glyph(" ", 138.0, 140.0, 1),
                glyph("g", 140.0, 150.0, 1),
            ],
        }
    }

    #[test]
    fn page_text_hit_tests_selects_words_and_lines_and_extracts() {
        let page = two_line_page();
        for ((x, y), want) in [
            ((15.0, 15.0), 0),
            ((130.0, 45.0), 7),
            // Off a glyph but inside a line's padded band: nearest glyph on that line.
            ((145.0, 16.0), 4),
            ((145.0, 24.5), 4),
            ((60.0, 38.0), 5),
            ((-5.0, 24.0), 0),
            ((136.0, 53.0), 8),
            ((136.8, 53.0), 9),
            ((136.5, 53.0), 8),
            // Between the bands: nearest glyph centre, vertical distance weighted 2.5x.
            ((145.0, 26.0), 10),
            ((85.0, 28.0), 4),
        ] {
            assert_eq!(page.hit_test(x, y), Some(want), "hit_test({x}, {y})");
        }
        assert_eq!(page.hit_test(f32::NAN, 0.0), None);
        assert_eq!(PdfPageText::default().hit_test(0.0, 0.0), None);

        for ((x, y), over) in [
            ((15.0, 15.0), true),
            ((7.7, 15.0), true),
            ((57.3, 15.0), true),
            ((15.0, 7.7), true),
            ((15.0, 24.3), true),
            ((7.5, 15.0), false),
            ((5.0, 15.0), false),
            ((57.5, 15.0), false),
            ((60.0, 15.0), false),
            ((15.0, 5.0), false),
            ((15.0, 24.5), false),
            ((15.0, 30.0), false),
        ] {
            assert_eq!(page.is_over_text(x, y), over, "is_over_text({x}, {y})");
        }

        for (ix, want) in [
            (0, (0, 1)),
            (1, (0, 1)),
            (2, (2, 2)),
            (3, (3, 4)),
            (4, (3, 4)),
            (5, (5, 7)),
            (6, (5, 7)),
            (7, (5, 7)),
            (8, (8, 8)),
            (9, (9, 9)),
            (10, (10, 10)),
        ] {
            assert_eq!(page.word_range_at(ix), Some(want), "word_range_at({ix})");
        }
        assert_eq!(page.word_range_at(11), None);
        for (ix, want) in [(0, (0, 4)), (4, (0, 4)), (5, (5, 10)), (10, (5, 10))] {
            assert_eq!(page.line_range_at(ix), Some(want), "line_range_at({ix})");
        }
        assert_eq!(page.line_range_at(11), None);

        assert_eq!(page.extract_range(4, 5), "d\ne");
        assert_eq!(page.extract_range(100, 3), "cd\ne-f, g");
        assert_eq!(page.extract_range(100, 100), "g");
        assert_eq!(
            page.selection_rects(1, 6),
            vec![(20.0, 10.0, 55.0, 22.0), (110.0, 40.0, 125.0, 52.0)]
        );
        assert_eq!(
            page.selection_rects(100, 100),
            vec![(140.0, 40.0, 150.0, 52.0)]
        );
    }

    fn build_painted_test_pdf() -> Vec<u8> {
        // 5 pages:
        //  0: 300x500 rot=0, full green + red square at PDF top-left (0,400,100,100)
        //  1: 300x500 rot=90 (red corner rotates to top-right)
        //  2: 300x500 rot=180 (red corner rotates to bottom-right)
        //  3: 300x500 rot=270 (red corner rotates to bottom-left)
        //  4: MediaBox [0 0 600 700] with CropBox [100 100 500 600] (400x500 visible):
        //     draws blue across full MediaBox, green inside CropBox, red at CropBox top-left.
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::new();

        offsets.push(out.len());
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

        offsets.push(out.len());
        out.extend_from_slice(
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R 7 0 R] /Count 5 >>\nendobj\n",
        );

        for (i, rot) in [0, 90, 180, 270].into_iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(
                format!(
                    "{} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 500] /Rotate {rot} /Contents 8 0 R >>\nendobj\n",
                    3 + i
                )
                .as_bytes(),
            );
        }

        offsets.push(out.len());
        out.extend_from_slice(
            b"7 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 700] /CropBox [100 100 500 600] /Contents 9 0 R >>\nendobj\n",
        );

        let s1 = "0.2 0.8 0.2 rg 0 0 300 500 re f 1 0 0 rg 0 400 100 100 re f\n";
        offsets.push(out.len());
        out.extend_from_slice(
            format!(
                "8 0 obj\n<< /Length {} >>\nstream\n{s1}endstream\nendobj\n",
                s1.len()
            )
            .as_bytes(),
        );

        let s2 = "0 0 1 rg 0 0 600 700 re f 0.2 0.8 0.2 rg 100 100 400 500 re f 1 0 0 rg 100 500 100 100 re f\n";
        offsets.push(out.len());
        out.extend_from_slice(
            format!(
                "9 0 obj\n<< /Length {} >>\nstream\n{s2}endstream\nendobj\n",
                s2.len()
            )
            .as_bytes(),
        );

        let xref_offset = out.len();
        let total = offsets.len() + 1;
        out.extend_from_slice(format!("xref\n0 {total}\n0000000000 65535 f \n").as_bytes());
        for off in &offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {total} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n")
                .as_bytes(),
        );
        out
    }

    #[test]
    fn hayro_upscaled_rotated_and_cropped_pdf_pages_fill_entire_bgra_bitmap() {
        let doc = PdfDoc::from_bytes(build_painted_test_pdf()).expect("parse painted PDF");
        assert_eq!(doc.page_count(), 5);
        assert_eq!(
            doc.page_dimensions(),
            vec![
                (300.0, 500.0),
                (500.0, 300.0),
                (300.0, 500.0),
                (500.0, 300.0),
                (400.0, 500.0),
            ]
        );

        // Pixels are in GPUI BGRA byte order: [B, G, R, A].
        let is_red = |bgra: &[u8]| bgra[2] > 200 && bgra[1] < 50 && bgra[0] < 50 && bgra[3] == 255;
        let is_green =
            |bgra: &[u8]| bgra[1] > 170 && bgra[2] < 90 && bgra[0] < 90 && bgra[3] == 255;

        let expected_red_corner = [
            (0u32, (0usize, 0usize)), // rot=0   -> top-left
            (1u32, (1usize, 0usize)), // rot=90  -> top-right
            (2u32, (1usize, 1usize)), // rot=180 -> bottom-right
            (3u32, (0usize, 1usize)), // rot=270 -> bottom-left
        ];
        for (page_ix, (rx, ry)) in expected_red_corner {
            let rendered = doc
                .render_page_bgra(page_ix, 1200, 1600)
                .expect("render page");
            let w = rendered.width as usize;
            let h = rendered.height as usize;
            assert_eq!(rendered.bgra_bytes.len(), w * h * 4);
            let non_white = rendered
                .bgra_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[0] < 250 || p[1] < 250 || p[2] < 250)
                .count();
            assert_eq!(
                non_white,
                w * h,
                "page {page_ix} must fill 100% of upscaled bitmap (no white border)"
            );
            let sample = |cx: usize, cy: usize| {
                let x = if cx == 0 { 8 } else { w - 9 };
                let y = if cy == 0 { 8 } else { h - 9 };
                let off = (y * w + x) * 4;
                &rendered.bgra_bytes[off..off + 4]
            };
            assert!(
                is_red(sample(rx, ry)),
                "page {page_ix} expected red at corner ({rx},{ry}), got BGRA {:?}",
                sample(rx, ry)
            );
            assert!(
                is_green(sample(1 - rx, 1 - ry)),
                "page {page_ix} expected green at opposite corner, got BGRA {:?}",
                sample(1 - rx, 1 - ry)
            );
        }

        // Non-zero CropBox [100 100 500 600] upscaled to 1200x1600 -> 1200x1500: fills 100%,
        // top-left is red, bottom-right is green (no blue MediaBox bleed, no white margin).
        let cropped = doc
            .render_page_bgra(4, 1200, 1600)
            .expect("render cropped page");
        assert_eq!((cropped.width, cropped.height), (1200, 1500));
        let w = cropped.width as usize;
        let h = cropped.height as usize;
        assert!(is_red(&cropped.bgra_bytes[(8 * w + 8) * 4..][..4]));
        assert!(is_green(
            &cropped.bgra_bytes[((h - 9) * w + (w - 9)) * 4..][..4]
        ));
        assert!(
            cropped
                .bgra_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| (p[0] < 250 || p[1] < 250 || p[2] < 250) && p[0] < 100 && p[3] == 255),
            "CropBox page must have neither white margin nor blue outside-CropBox bleed"
        );
    }

    #[test]
    fn extracts_selectable_text_lines_word_spaces_hit_tests_and_selection_rects() {
        // Synthetic 1-page Letter PDF (612x792) with standard Helvetica font, two lines of text,
        // and a TJ horizontal jump (no explicit space glyph) to verify synthetic space insertion.
        let stream =
            "BT /F1 18 Tf 72 720 Td [(Hello) -450 (World)] TJ 0 -28 Td (Second line) Tj ET\n";
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::new();
        offsets.push(out.len());
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offsets.push(out.len());
        out.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        offsets.push(out.len());
        out.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n",
        );
        offsets.push(out.len());
        out.extend_from_slice(
            b"4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        );
        offsets.push(out.len());
        out.extend_from_slice(
            format!(
                "5 0 obj\n<< /Length {} >>\nstream\n{stream}endstream\nendobj\n",
                stream.len()
            )
            .as_bytes(),
        );
        let xref = out.len();
        out.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for off in &offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );

        let doc = PdfDoc::from_bytes(out).expect("parse text PDF");
        let page_text = doc.extract_page_text(0).expect("extract page 0 text");
        assert!(!page_text.chars.is_empty());

        let full = page_text.extract_range(0, page_text.chars.len() - 1);
        assert_eq!(full, "Hello World\nSecond line");

        // Hit-testing on the first glyph's center resolves to index 0, and double-click selects "Hello".
        let first = &page_text.chars[0];
        let hit = page_text
            .hit_test((first.x0 + first.x1) * 0.5, (first.y0 + first.y1) * 0.5)
            .expect("hit first glyph");
        assert_eq!(hit, 0);
        assert!(page_text.is_over_text((first.x0 + first.x1) * 0.5, (first.y0 + first.y1) * 0.5));
        let (ws, we) = page_text.word_range_at(0).expect("word range");
        assert_eq!(page_text.extract_range(ws, we), "Hello");
        let (ls, le) = page_text.line_range_at(0).expect("line range");
        assert_eq!(page_text.extract_range(ls, le), "Hello World");

        // Selection across both lines merges into exactly 2 highlight rectangles (one per line).
        let rects = page_text.selection_rects(0, page_text.chars.len() - 1);
        assert_eq!(rects.len(), 2);
        assert!(
            rects[0].1 < rects[1].1,
            "line 0 must be visually above line 1"
        );

        // Hit-test fallback branches: nearest char on same line (far right), nearest char across
        // lines (far below), NaN coordinates -> None, and `is_over_text` returns false in margin.
        let right_of_line0 = page_text
            .hit_test(580.0, (first.y0 + first.y1) * 0.5)
            .expect("nearest on line 0");
        assert_eq!(
            right_of_line0, le,
            "far right on line 0 must snap to last char of line 0"
        );
        let below_all = page_text.hit_test(100.0, 750.0).expect("nearest overall");
        assert!(
            below_all > le,
            "point far below page text must snap onto second line (idx={below_all}, le={le})"
        );
        assert_eq!(page_text.hit_test(f32::NAN, 10.0), None);
        assert!(!page_text.is_over_text(580.0, 750.0));
        // Reversed range produces the same highlight rectangles as forward range.
        assert_eq!(
            page_text.selection_rects(page_text.chars.len() - 1, 0),
            rects
        );
    }
}
