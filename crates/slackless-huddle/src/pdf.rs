//! Pure-Rust cross-platform PDF inspection and rasterization powered by [`hayro`].
//!
//! Parses a PDF document once into [`PdfDoc`], reports exact per-page dimensions in PDF points
//! without rasterizing, and renders individual pages directly to GPUI-ready BGRA pixels (or PNG)
//! with full upscaling, downscaling, CropBox clipping, and page rotation support.

use std::path::Path;
use std::sync::Arc;

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_interpret::util::TransformExt as _;
use hayro::hayro_syntax::Pdf;
use hayro::kurbo::Affine;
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
}
