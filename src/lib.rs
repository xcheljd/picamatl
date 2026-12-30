//! **picamatl** — PDF size optimization in Rust, with no Ghostscript.
//!
//! Named for the Nahuatl word for the fig-bark paper used in pre-Columbian
//! Mesoamerican codices. Picamatl shrinks PDFs by downsampling over-resolution
//! embedded images to the resolution they are actually rendered at.
//!
//! ```
//! use picamatl::{optimize_with_options, OptimizeOptions};
//!
//! // Any &[u8]; this is the crate's own four-page test fixture.
//! let input: &[u8] = include_bytes!("../fixtures/sample.pdf");
//!
//! let opts = OptimizeOptions::default().with_target_dpi(130.0);
//! let output = optimize_with_options(input, opts);
//!
//! // The contract, in one line: never larger than what you handed in. Any
//! // change that cannot prove it shrinks is declined, and a file picamatl
//! // cannot make smaller comes back byte for byte.
//! assert!(output.len() <= input.len());
//! ```
//!
//! [`optimize`] is the same call with default options; [`optimize_with_report`]
//! additionally returns what the run found — notably any digital signatures it
//! would invalidate. None of them return an error, and none of them panic: see
//! *Hard safety guarantees* below.
//!
//! For the dominant input shape this targets — business documents (flyers,
//! catalogs, decks, reports) exported from office suites, where embedded JPEG
//! product photos are ~80% of file bytes — a measured sweet spot of ~130 DPI /
//! JPEG quality 78 yields ~40-60% smaller files with no perceptible quality
//! loss at the displayed size. JPEGs are encoded with mozjpeg, a bundled C
//! library (optimized Huffman + trellis quantization).
//!
//! Strategy (lossy only on over-resolution images, never on text/vectors):
//!   1. Walk each page's content stream, tracking the CTM, to compute the
//!      on-page rendered size (in points) of every painted image XObject.
//!   2. For DCTDecode (JPEG) images whose *effective* DPI exceeds the target,
//!      decode, resize to the target pixel dimensions, and re-encode as JPEG.
//!      For FlateDecode raster images (screenshots, exported bitmaps), decode,
//!      resize, and re-deflate — same format, `/ColorSpace` untouched, so no
//!      JPEG artifacts are ever introduced on that content class.
//!   3. Replace the stream only when the result is actually smaller.
//!
//! Soft-masked images (`/SMask`) are handled too, under rules narrow enough
//! that alignment cannot break; they are documented on [`OptimizeOptions`].
//!
//! By default (opt-out via [`OptimizeOptions::subset_fonts`]), embedded
//! Type0/CIDFontType2 (Identity-H/V) fonts and nonsymbolic simple TrueType
//! fonts (WinAnsi/MacRoman) are subset to the glyphs actually shown, using
//! techniques that never rewrite content-stream text bytes (see
//! `src/fonts.rs`).
//!
//! Hard safety guarantees:
//!   - Images we can't measure a placement for are left untouched.
//!   - Images already at/below the target DPI are left untouched (no upscaling).
//!   - A re-encode that isn't smaller is discarded.
//!   - Any failure (parse, decode, save) falls back to the original bytes.
//!
//! Calling this from a server, or on files you do not control? The
//! [embedding guide](https://github.com/xcheljd/picamatl/blob/main/docs/EMBEDDING.md)
//! covers memory, threads, time limits and what the fail-safe cannot catch.

mod bitonal;
mod ccitt;
mod cffhint;
mod cffmerge;
mod classify;
mod cmyk;
mod deflate;
mod encodings;
mod encrypt;
mod fonts;
mod forms;
mod formslim;
mod intake;
mod jbig2;
mod jpeghuff;
mod jpx;
mod legacy;
mod limits;
mod lzw;
mod placements;
mod serialize;
mod signatures;
mod truetype;
mod type1;

/// Compiles and runs the examples in the embedding guide.
#[cfg(doctest)]
#[doc = include_str!("../docs/EMBEDDING.md")]
mod embedding_guide {}

/// Thin wrappers over internals, for the fuzz harness only.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzz_api {
    pub fn jpeghuff(d: &[u8]) -> Option<Vec<u8>> {
        crate::jpeghuff::optimize(d)
    }
    pub fn type1(d: &[u8], keep_all: bool) -> Option<Vec<u8>> {
        let f = crate::type1::parse(d)?;
        let mut keep = std::collections::BTreeSet::new();
        if keep_all {
            for c in 0..=255u8 {
                if let Some(n) = f.builtin_name(c) {
                    keep.insert(n.to_vec());
                }
            }
        }
        crate::type1::convert_to_cff(&f, &keep)
    }
    pub fn inflate(d: &[u8], limit: usize) -> Option<Vec<u8>> {
        crate::deflate::inflate_capped(d, limit)
    }
    pub fn png_defilter(d: &[u8], bpp: usize, bpr: usize) -> Option<Vec<u8>> {
        crate::deflate::png_defilter(d, bpp, bpr)
    }
    /// The legacy-filter decoders: `kind` 0/1 = LZW with EarlyChange 0/1,
    /// 2 = ASCII85, 3 = ASCIIHex, anything else = RunLength.
    pub fn legacy_decode(kind: u8, d: &[u8], limit: usize) -> Option<Vec<u8>> {
        match kind {
            0 | 1 => crate::lzw::lzw_decode(d, kind == 1, limit),
            2 => crate::legacy::ascii85_decode(d, limit),
            3 => crate::legacy::ascii_hex_decode(d, limit),
            _ => crate::legacy::run_length_decode(d, limit),
        }
    }
    /// The in-house strict G4 decoder (`byte_align` = `/EncodedByteAlign
    /// true`) on arbitrary bytes, packed sample rows under `/BlackIs1
    /// false`. The caller bounds `w * h`.
    pub fn ccitt_g4_decode(d: &[u8], w: u32, h: usize, byte_align: bool) -> Option<Vec<u8>> {
        crate::ccitt::decode_g4(d, w, h, false, byte_align)
    }
    /// Byte-aligned G4 encoding of packed sample rows (`/BlackIs1 false`),
    /// for round trips through [`ccitt_g4_decode`] and for seed building.
    pub fn ccitt_g4_encode_aligned(samples: &[u8], w: u32, h: usize) -> Vec<u8> {
        crate::ccitt::encode_g4_aligned(samples, w, h).0
    }
    /// The `fax`-based strict G4 decoder the non-aligned bitonal path uses
    /// (exactly `h` rows then EOFB), as the differential oracle for
    /// [`ccitt_g4_decode`].
    pub fn fax_g4_decode(d: &[u8], w: u32, h: usize) -> Option<Vec<u8>> {
        crate::bitonal::fuzz_g4_strict(d, w, h)
    }
    /// The JBIG2 decode-back gate on arbitrary bytes: parses picamatl's
    /// two-segment embedded shape and decodes exactly `w × h` pixels.
    pub fn jbig2_decode(d: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
        crate::jbig2::decode_embedded(d, w, h).map(|b| b.data)
    }
    /// JBIG2 encoder: `d` as packed rows of a `width`-pixel bitmap
    /// (padding bits cleared, partial last row dropped), coded with
    /// template `sel & 3`, TPGD `sel & 4`, and the first AT pixel at `at`.
    /// Returns the embedded stream and its height; `None` when the input
    /// makes no bitmap or `at` is not a causal pixel.
    pub fn jbig2_encode(width: usize, d: &[u8], sel: u8, at: (i8, i8)) -> Option<(Vec<u8>, u32)> {
        let bm = fuzz_bitmap(width, d)?;
        jbig2_encode_bitmap(bm, sel, at).map(|(s, _, h)| (s, h))
    }
    /// [`jbig2_encode`], then decode back: `Some(true)` when the decode
    /// reproduced the bitmap (always expected), `None` as for the encoder.
    pub fn jbig2_round_trip(width: usize, d: &[u8], sel: u8, at: (i8, i8)) -> Option<bool> {
        let (s, bm, h) = jbig2_encode_bitmap(fuzz_bitmap(width, d)?, sel, at)?;
        Some(crate::jbig2::decode_embedded(&s, width as u32, h).as_ref() == Some(&bm))
    }
    fn fuzz_bitmap(width: usize, d: &[u8]) -> Option<crate::jbig2::Bitmap> {
        let stride = width.div_ceil(8);
        if width == 0 || d.len() < stride {
            return None;
        }
        let height = d.len() / stride;
        let mut data = d[..stride * height].to_vec();
        if !width.is_multiple_of(8) {
            let mask = 0xFFu8 << (8 - width % 8);
            for row in data.chunks_exact_mut(stride) {
                row[stride - 1] &= mask;
            }
        }
        Some(crate::jbig2::Bitmap {
            width,
            height,
            stride,
            data,
        })
    }
    fn jbig2_encode_bitmap(
        bm: crate::jbig2::Bitmap,
        sel: u8,
        at: (i8, i8),
    ) -> Option<(Vec<u8>, crate::jbig2::Bitmap, u32)> {
        let (w, h) = (
            u32::try_from(bm.width).ok()?,
            u32::try_from(bm.height).ok()?,
        );
        let mut p = crate::jbig2::GenericParams::nominal(sel & 3, sel & 4 != 0);
        p.at[0] = at;
        let mq = crate::jbig2::encode_generic(&bm, &p)?;
        let s = crate::jbig2::embed(w, h, &p, &mq)?;
        Some((s, bm, h))
    }
    pub fn number_tokens(d: &[u8]) -> Option<Vec<std::ops::Range<usize>>> {
        crate::content_number_tokens(d)
    }
    pub fn replan(d: &[u8]) -> Option<(Vec<u8>, bool)> {
        crate::replan_content(d, d.len(), d.len(), true, crate::DeflateBackend::Zlib)
    }
    /// The Form XObject pass's operator lexer (src/formslim.rs). Panics if a
    /// span it returns is out of bounds, out of order, or does not end in the
    /// operator it names.
    pub fn op_spans(d: &[u8]) {
        if let Some(spans) = crate::formslim::op_spans(d) {
            let mut end = 0;
            for (span, op) in spans {
                assert!(span.start >= end && span.end <= d.len() && span.start < span.end);
                assert!(d[span.clone()].ends_with(&op));
                end = span.end;
            }
        }
    }
    pub fn cffhint(d: &[u8], drop: bool) -> Option<Vec<u8>> {
        crate::cffhint::strip_hints(d, drop, &mut crate::cffhint::TRACE_BUDGET.clone())
    }
    /// Every TrueType entry point that reads untrusted sfnt bytes.
    pub fn truetype(d: &[u8]) {
        let _ = crate::truetype::find_table(d, b"glyf");
        let _ = crate::truetype::mask_subset_tags(d);
        let _ = crate::truetype::strip_hinting(d);
        if let Some(cmap) = crate::truetype::parse_cmap(d) {
            let _ = crate::truetype::insert_cmap(d, &cmap);
        }
    }
    /// A whole CFF font: hint stripping both ways, then a self-merge (the
    /// merge parses both fragments fully and checks glyph conflicts).
    pub fn cff_font(d: &[u8]) {
        let _ = cffhint(d, false);
        let _ = cffhint(d, true);
        let _ = crate::cffmerge::has_empty_builtin_encoding(d);
        let _ = crate::cffmerge::merge_type1c(&[d, d], false);
    }
    pub fn cffmerge(d: &[u8]) -> Option<Vec<u8>> {
        let mid = d.len() / 2;
        crate::cffmerge::merge_type1c(
            &[&d[..mid], &d[mid..]],
            d.first().is_some_and(|b| b & 1 == 1),
        )
    }
}

use std::collections::{HashMap, HashSet};

use image::{DynamicImage, ImageFormat};
use lopdf::{dictionary, Document, Object, ObjectId};
use rayon::prelude::*;

use limits::Deadline;

#[cfg(test)]
use classify::image_is_figure_like;
use classify::{
    image_kind, looks_like_line_art, mask_carries_flat_ink, ImageKind, TEXT_MIN_SHARE,
    TEXT_MIN_SHARE_SETTLED,
};
use cmyk::{jpeg_component_count, jpeg_frame_info, plan_dct_cmyk};
use deflate::{
    deflate_backend, deflate_level9, deflate_zopfli, inflate_capped, png_defilter, png_filter,
    PNG_FILTERS,
};
use placements::collect_placements;
use serialize::save_document;
use signatures::detect_signatures;

pub use signatures::{SignatureInfo, SignatureKind};

/// Default target for charts and diagrams, whose lettering is hard to read at
/// [`TARGET_DPI`]. See [`OptimizeOptions::figure_dpi`].
const FIGURE_DPI: f32 = 195.0;

/// Default target for scanned pages of text, whose small print is hard to read
/// at [`TARGET_DPI`]. See [`OptimizeOptions::text_dpi`].
const TEXT_DPI: f32 = 150.0;
/// JPEG quality for them: resolution does more for small print than quality.
const TEXT_JPEG_QUALITY: u8 = 70;
/// Shorter side, in points, from which an image counts as a page: 4.5 inches.
/// Keeps screenshots and clippings out.
const TEXT_PAGE_MIN_PTS: f32 = 324.0;

/// Target resolution for downsampled images, in dots per inch.
const TARGET_DPI: f32 = 130.0;
/// JPEG quality (0-100) for re-encoded images.
const JPEG_QUALITY: u8 = 78;
/// Only downsample when the effective DPI exceeds the target by this factor,
/// so we don't churn images that are already close to ideal.
const DPI_MARGIN: f32 = 1.15;

/// Options for [`optimize_with_options`]. Defaults preserve the input's
/// accessibility data and pack objects into compressed streams (PDF 1.5).
///
/// As a library, picamatl is accessibility-preserving by default. Callers who
/// know their audience (e.g. sighted-only retail promotions) can opt in to
/// `strip_accessibility` for ~18 percentage points of additional reduction.
/// Stripping removes the PDF structure tree (`/StructTreeRoot`, `/MarkInfo`,
/// `/Lang`), which screen readers use to navigate the document semantically.
/// Visually, the output is identical.
///
/// `pack_object_streams` controls whether eligible non-stream objects are
/// packed into PDF 1.5 `ObjStm` streams with a binary xref stream. Default
/// `true` (it was `false` through 0.3.0). The saving scales with
/// the *object* count, not the file size: on the 58-page NASA reference at
/// otherwise-default settings — object-heavy, structure tree intact, 2,497
/// objects — packing measured **−162,069 B (3.27%)**, replacing ~168 KB of
/// plaintext object bodies and their `N G obj … endobj` framing with a single
/// 41 KB `ObjStm`. Documents with few non-stream objects left to pack (e.g.
/// after `strip_accessibility`) gain proportionally less.
///
/// The cost is a **PDF 1.5 floor**: a reader older than Acrobat 6 (2003)
/// cannot open an `ObjStm` file *at all* — a hard failure, not a degradation.
/// Set this to `false` (CLI: `--no-pack-object-streams`) when the audience may
/// include such readers. Implemented in pure Rust (no native deps) to avoid
/// bundling an external tool such as qpdf.
///
/// # Soft-masked images
///
/// No option turns this on or off; it is how `target_dpi`, `jpeg_quality` and
/// `allow_lossy_reencode` behave when an image carries an `/SMask`. The rules
/// are named D-M1/D-M2/D-M3 in the source and in `docs/ARCHITECTURE.md`.
///
/// Soft-masked DCTDecode bases: over-resolution pairs are **downsampled as a
/// unit** (D-M2) — the base JPEG and its `/SMask` stream are resampled to the
/// SAME target geometry and replaced together or not at all — while pairs at
/// or below the target resolution take the dimension-preserving D-M1
/// requantization (the base is re-encoded at `jpeg_quality` at its OWN
/// dimensions, never resized, and the `/SMask` stream is never modified).
/// Both apply only when the mask is a plain 8-bit DeviceGray image stream with
/// no `/Matte`. `/Mask` (stencil/color-key) images and any ineligible `/SMask`
/// stay untouched.
///
/// Soft-masked FlateDecode bases (D-M3) take the coupled downsample when
/// over-resolution; otherwise they are untouched by default, and with
/// `allow_lossy_reencode` they take the dimension-preserving Flate→JPEG
/// conversion. That conversion rewrites the base stream only — the `/SMask`
/// object keeps its bytes and its dimensions, so alignment is preserved by
/// construction (and shared masks stay safe for the same reason the D-M1
/// requant is safe for them). Under the same flag the over-resolution coupled
/// downsample also runs a JPEG competitor at its TARGET geometry, against the
/// losslessly resampled mask, so a masked pair reaches its final encoding in
/// one pass instead of two.
///
/// Over-resolution pairs whose FlateDecode base is 8-bit `/Indexed` (D-M4)
/// take the same coupled downsample with the palette EXPANDED first — indices
/// are never interpolated. The base ships either re-indexed into its own
/// palette (only when every resampled pixel is exactly an entry) or as a
/// raster in the palette's base space (DeviceGray, DeviceRGB or ICCBased with
/// one or three components; any other base leaves the pair untouched).
///
/// A mask shared by more than one base is never resized (P-M1), so no other
/// consumer of it can be misaligned by a decision made for one base.
///
/// # Example
///
/// ```
/// use picamatl::OptimizeOptions;
/// let opts = OptimizeOptions::default()
///     .with_strip_accessibility(true)
///     .with_target_dpi(110.0);
/// ```
///
/// `#[non_exhaustive]`: construct via [`OptimizeOptions::default()`] plus the
/// `with_*` setters, never a struct literal. This lets future options ship in a
/// *minor* release instead of a breaking one once picamatl is published.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct OptimizeOptions {
    /// Target resolution for downsampled images, in dots per inch. Images
    /// whose effective on-page DPI exceeds this (by `dpi_margin`) are
    /// downsampled to it. Values <= 0 disable downsampling entirely.
    /// Default: 130.0 (a measured visual-lossless sweet spot for business
    /// documents).
    pub target_dpi: f32,

    /// JPEG quality (1-100) for re-encoded images. Clamped to [1, 100] at
    /// use. Default: 78 (matches Ghostscript's image payload within ~0.01%).
    pub jpeg_quality: u8,

    /// Only downsample when the effective DPI exceeds `target_dpi` by this
    /// factor, so images already near the target are not churned. Clamped to
    /// a minimum of 1.0 at use. Default: 1.15.
    pub dpi_margin: f32,

    /// Optional higher target resolution, in DPI, for images that a cheap
    /// pixel-statistic heuristic classifies as *figure-like*: charts, graphs,
    /// and diagrams carrying rendered text, where `target_dpi` turns axis
    /// labels to mush while a photograph at the same DPI looks fine. See
    /// `src/classify.rs` for the classifier and its calibration.
    ///
    /// This is a QUALITY knob, not a consent tier: it only ever raises the
    /// target geometry of an image the pipeline was already going to
    /// downsample, so output is more faithful and (at most) larger than with
    /// it unset — never lossier. The never-larger-than-the-original contract
    /// is untouched: a candidate at the higher target that fails the
    /// strictly-smaller guard is declined and the image is left alone.
    ///
    /// Only values ABOVE `target_dpi` do anything; at or below it the knob is
    /// inert, which is what keeps the "never lossier" promise true. It also
    /// requires a positive `target_dpi` — `target_dpi <= 0` means "do not
    /// downsample at all" and returns before any of this is consulted.
    ///
    /// Costs one full-resolution decode per over-resolution image to classify.
    /// Default: `Some(195.0)`. `None` treats charts like any other image, as
    /// releases through 0.4.11 did by default.
    pub figure_dpi: Option<f32>,

    /// Optional higher target resolution, in DPI, for scanned pages of text,
    /// whose small print suffers first. An image counts as one if it covers
    /// most of a page and looks like dark print on paper; see `src/classify.rs`.
    ///
    /// In exchange these pages are stored at JPEG quality 70, unless
    /// `jpeg_quality` is lower, or higher than its default. At the default of
    /// 78 that makes them about as large as with this off, and easier to read.
    ///
    /// Like [`figure_dpi`](OptimizeOptions::figure_dpi), it does nothing at or
    /// below `target_dpi`. An image that looks like a chart gets `figure_dpi`.
    /// Default: `Some(150.0)`.
    pub text_dpi: Option<f32>,

    /// If true, remove the PDF's structure tree (accessibility metadata) for
    /// additional size reduction. Visually lossless; accessibility-lossy.
    /// Default: `false`.
    pub strip_accessibility: bool,

    /// If true, remove every `/Metadata` entry (XMP packets on the catalog,
    /// pages, and XObjects). Visually lossless — no viewer consults XMP to
    /// render — but it discards document provenance and breaks PDF/A and
    /// PDF/UA identification, so it is strictly opt-in. Producers that write a
    /// full XMP packet per page/XObject can spend a double-digit percentage of
    /// the file on it (adobe-spec: 860 KB, 12%). Because the output then
    /// carries no PDF/A claim, the passes that decline PDF/A-declared
    /// documents (font subsetting and conversion, hint stripping, form
    /// flattening, content minification, and the lossless re-encodes, bar
    /// the JBIG2 re-store and the page-content re-deflate, which run on
    /// PDF/A claims anyway) run on them too — otherwise a second run over the
    /// output would do that work and the result would not be idempotent.
    /// Default: `false`.
    pub strip_metadata: bool,

    /// If true, remove every `/PieceInfo` entry — the "page-piece"
    /// dictionaries of ISO 32000-1 14.5, where an authoring application
    /// stashes its own private data (Illustrator's `AIPrivateData`,
    /// InDesign's, Photoshop's). Conforming readers ignore them entirely, so
    /// this is visually lossless and changes no page content; what it costs
    /// is round-trip editability in the producing application, which is why
    /// it is opt-in like `strip_metadata`. Illustrator-authored figures carry
    /// the whole editable artwork alongside the flattened page: measured at
    /// 295 KB of a 374 KB file, and 307 KB inside a 2.2 MB paper.
    /// Default: `false`.
    pub strip_private_data: bool,

    /// If true, pack eligible non-stream objects into PDF 1.5 `ObjStm` streams
    /// with a binary cross-reference stream (additional structural
    /// compression). Default: `true` (was `false` through 0.3.0). Lossless —
    /// same objects, same semantics, different serialization — but it imposes
    /// a PDF 1.5 floor on the output. See struct doc for the measured benefit
    /// and the escape hatch.
    pub pack_object_streams: bool,

    /// Downsample over-resolution FlateDecode raster images in place (format
    /// preserved: the result is still FlateDecode with the same `/ColorSpace`,
    /// so no JPEG artifacts are introduced). Applies the same effective-DPI
    /// threshold as the JPEG path. Default: `true`.
    pub downsample_flate_images: bool,

    /// Subset embedded fonts to the glyphs the document actually shows:
    /// Type0/CIDFontType2 (Identity-H/V) fonts, and nonsymbolic simple
    /// TrueType fonts with WinAnsi/MacRoman encodings (incl. `/Differences`).
    /// Only the font program is replaced (plus `/CIDToGIDMap` on the Type0
    /// path and the subset name tag): content-stream text bytes are never
    /// rewritten, and `/W`, `/DW`, `/Widths`, `/Encoding`, and `/ToUnicode`
    /// stay untouched, so text extraction is bit-identical. Any parse
    /// uncertainty disables subsetting for the affected font or the whole
    /// document — output is always valid. PDF/A-declared documents (unless
    /// `strip_metadata` removes the claim) are skipped. Default: `true`
    /// (was `false` through 0.3.1;
    /// rendering-preserving and verified, so it joined the lossless
    /// defaults).
    pub subset_fonts: bool,

    /// Convert embedded Type1 (`/FontFile`) fonts to subsetted Type1C/CFF
    /// (`/FontFile3`), the same re-encoding Ghostscript applies. Charstrings
    /// are re-expressed as Type2 with outlines preserved exactly (flex
    /// becomes the curves it rasterizes as, `seac` composites are inlined,
    /// stem hints and widths carry over); only the glyphs the document shows
    /// are retained. The font dictionary's `/Encoding`, `/Widths`, and
    /// `/ToUnicode` never change (the CFF replicates the font's built-in
    /// encoding, so every name-lookup path resolves as before) and each font
    /// is swapped only when the new stream is strictly smaller. Any parse or
    /// conversion doubt — MM OtherSubrs, non-zero `/PaintType`, encoding
    /// constructions we cannot replicate — leaves that font untouched.
    /// Default: `false` (opt-in for at least one release cycle).
    pub convert_type1: bool,

    /// Strip font hinting.
    ///
    /// For TrueType (`/FontFile2`) subsets: the `fpgm`, `prep`, and `cvt `
    /// tables plus every per-glyph instruction block. Only takes effect where
    /// `subset_fonts` already rewrites the program.
    ///
    /// For Type1C / CFF (`/FontFile3`) programs: the Type2 hint operators
    /// (`hstem`, `vstem`, `hstemhm`, `vstemhm`, `hintmask`, `cntrmask`) and
    /// their operands, plus the Private DICT hinting parameters
    /// (`BlueValues`, `StemSnap*`, …) that describe nothing once they are
    /// gone. This one applies to *every* Type1C program in the document,
    /// including the ones this run produced by union-merging fragments or
    /// converting Type1 — a hint strip changes no glyph name, glyph order, or
    /// advance width, so it is inert to every font dictionary pointing at the
    /// program. Coordinates are never re-encoded: charstrings are rewritten
    /// token by token and each glyph's outline and advance are re-verified
    /// from the emitted bytes.
    ///
    /// In both cases outlines, metrics, and character mappings are untouched,
    /// but hinted rasterization at small sizes can change (modern viewers
    /// largely ignore hinting; classic Windows GDI paths do not), so this is
    /// NOT covered by the pixel-identity contract and is strictly opt-in.
    /// Default: `false`.
    pub strip_hinting: bool,

    /// Losslessly recompress bitonal (1-bit) images to CCITT G4: CCITT-stored
    /// sources (G4 `/K -1`, or EOL-framed G3 `/K 0` with `/EndOfLine true`)
    /// and Flate-stored 1-bit images. Pixels are never resampled and
    /// `/Width`/`/Height` never change; `/BlackIs1` polarity is normalized at
    /// the sample level so rendered output is bit-identical. A stream is
    /// replaced only when the G4 payload is strictly smaller AND a decode-back
    /// pass reproduces the source samples exactly; every parse or parameter
    /// doubt (`/EncodedByteAlign true`, `/K > 0`, non-identity `/Decode`, …)
    /// leaves the image untouched. Default: `false` (opt-in for at least one
    /// release cycle).
    pub recompress_bitonal_images: bool,

    /// Losslessly re-store CCITT-encoded bitonal images as JBIG2
    /// (`/JBIG2Decode`, PDF 1.4): one arithmetic-coded generic region per
    /// image, written by picamatl's own encoder (src/jbig2.rs). The image's
    /// samples are decoded with the strict CCITT decoder and re-encoded
    /// unchanged — `/Width`, `/Height`, `/ColorSpace`, `/Decode` and every
    /// other key keep their meaning, so the page renders pixel-identically.
    /// A stream is replaced only when the JBIG2 stream is strictly smaller
    /// AND picamatl's decoder reproduces the source samples exactly; images
    /// already stored as JBIG2 are never touched. Runs on documents
    /// claiming PDF/A (PDF/A-1 and PDF/A-2 both
    /// allow `/JBIG2Decode`). When [`recompress_bitonal_images`](Self::recompress_bitonal_images)
    /// is also on, Flate 1-bit images get the JBIG2 candidate too and the
    /// smaller of G4 and JBIG2 wins. Default: `true`.
    pub jbig2_bitonal_images: bool,

    /// Allow LOSSY re-encoding of lossless (FlateDecode) raster images to
    /// JPEG (`/DCTDecode`) — an encoding-class change, which the library
    /// contract otherwise forbids, so this is strictly opt-in consent
    /// (Phase 7 spike). Scope: unmasked 8-bit DeviceGray / DeviceRGB /
    /// ICCBased(N=1/3) FlateDecode images only. Over-resolution images get a
    /// JPEG candidate at the same target geometry as the format-preserving
    /// downsample and the smaller candidate wins; images at/below the DPI
    /// threshold are re-encoded at their own geometry, replaced only when the
    /// JPEG saves at least 5% AND passes decode-back verification. Indexed,
    /// CMYK, and non-8-bit images are never converted. Images with an eligible
    /// `/SMask` convert too: on the dimension-preserving path the mask
    /// stream's bytes and geometry are never modified, so base/mask alignment
    /// is preserved by construction, and on the over-resolution coupled
    /// downsample the JPEG candidate is computed at the SAME target geometry
    /// the mask is losslessly resampled to, so the two land on identical pixel
    /// grids (both validated by the mask-alignment compositing experiment — a
    /// hard-edged or antialiased mask over a q78 4:2:0 base shows no
    /// misregistration, only the JPEG quantization this flag consents to).
    /// Default: `false`.
    pub allow_lossy_reencode: bool,

    /// Collapse channel-identical `/DeviceRGB` FlateDecode images to
    /// `/DeviceGray`: when EVERY pixel has R == G == B exactly, store the
    /// single channel instead of three. Sample-preserving — the decoded
    /// value of each pixel is unchanged, and the PDF color model defines
    /// DeviceGray g as DeviceRGB (g, g, g) — but it does rewrite
    /// `/ColorSpace`, so like the bitonal G4 recompression it stays opt-in
    /// for at least one release cycle. Scope: unmasked-or-SMasked 8-bit
    /// plain-`/DeviceRGB` images only (ICCBased color is never collapsed —
    /// dropping a profile is not sample-preserving in color meaning; a
    /// color-key `/Mask` is RGB-range-based and disqualifies). Replaced only
    /// when the gray stream is strictly smaller. Default: `false`.
    pub collapse_gray_images: bool,

    /// Flatten interactive forms: paint every widget annotation's appearance
    /// stream into its page's content stream at the position ISO 32000-1
    /// 12.5.5 places it, then remove the whole form layer — `/AcroForm`, the
    /// field tree, the XFA packet set (template, datasets, and the rest), and
    /// every `/Widget` annotation. Non-widget annotations (`/Link`, markup,
    /// popups) are not form machinery and are never touched.
    ///
    /// This is a **semantic** change, which is why it is opt-in: the output is
    /// no longer a form. It cannot be filled in, exported, or signed. What it
    /// is not, and will never be, is a silent loss of entered data. A field's
    /// value survives only if the appearance stream that *shows* it becomes
    /// page content, or if the field has no value to lose (`/V` absent, empty,
    /// or a button's `/Off`); anything else declines the entire document and
    /// the run proceeds byte-for-byte as if the flag were off. Dynamic XFA
    /// forms (`/NeedsRendering true`) always decline — their pages are a
    /// placeholder the reader builds from the XFA template, and picamatl does not
    /// render XFA. XFA data that the AcroForm field tree does not mirror
    /// declines. So does a value with no appearance to burn, a hidden field
    /// carrying data, `/NeedAppearances true` over a filled form, a signature
    /// field holding a signature, and an optional-content widget. The full
    /// decline table is `docs/FORMS-PLAN.md`.
    ///
    /// The win is the removed machinery: `corpus-expanded/irs-w2.pdf` spends
    /// 1.58 MB of its 2.15 MB on an XFA packet set whose AcroForm layer draws
    /// no ink at all. Default: `false`.
    pub flatten_forms: bool,

    /// Deflate implementation for the final serialization passes: the
    /// whole-document re-deflate (`redeflate_flate_streams`) and the
    /// cross-reference stream. [`DeflateBackend::Zopfli`] spends ~30× the CPU
    /// of zlib level 9 searching for a smaller deflate encoding of the SAME
    /// bytes (measured −142 KB / 3.2% of output on the NASA reference); the
    /// strictly-smaller + inflate-back guard applies to both backends, so the
    /// choice affects size and speed only, never correctness. Earlier
    /// planning passes (image re-deflate, font streams) stay on zlib either
    /// way — the final pass revisits their output. Default:
    /// [`DeflateBackend::Zlib`].
    pub deflate_backend: DeflateBackend,

    /// Whether to detect digital signatures in the input. Every run
    /// re-serializes the whole document, so a `/ByteRange` digest — which
    /// pins file offsets — is invalid in the output. Detection covers the
    /// `/AcroForm` field tree (walked through `/Kids`, with `/FT` and `/V`
    /// inherited), merged field/widget signature dictionaries, and the
    /// catalog's `/Perms` `/UR3` usage-rights and `/DocMDP` certification
    /// entries.
    ///
    /// [`SignatureHandling::Warn`] (the default) runs the walk and returns
    /// the findings in [`OptimizeReport::signatures`] — which the `picamatl`
    /// binary prints as one stderr line, and only when the run actually
    /// returned a rewritten document. [`SignatureHandling::Silence`] skips
    /// detection entirely.
    pub on_signature: SignatureHandling,

    /// Give up after this long and return the input, with
    /// [`UnchangedReason::TimedOut`]. Default: `None`, no limit.
    ///
    /// The clock is read between passes and before each image or stream, and
    /// a step that has begun is finished. The call therefore returns later
    /// than this by as long as one step takes: usually milliseconds, seconds
    /// for a very large image or document. For a hard limit, run picamatl in
    /// a process of its own.
    ///
    /// Whether a file near the limit is optimized depends on how busy the
    /// machine is. What it is optimized to does not.
    pub time_limit: Option<std::time::Duration>,
}

/// A set of options for one purpose, for [`OptimizeOptions::preset`].
///
/// [`OptimizeOptions::default`] sits between [`Email`](Preset::Email) and
/// [`Print`](Preset::Print): it suits reading on a screen.
///
/// All three convert Type 1 fonts and turn on the lossless image options that
/// are off by default. What a preset sets may be tuned in a minor release.
///
/// `#[non_exhaustive]`: presets may be added in a minor release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Preset {
    /// The smallest files, for sending. Photos get softer (110 DPI, JPEG
    /// quality 70), graphics may become JPEGs, and the private data design
    /// programs leave for themselves is removed. Charts stay readable.
    Email,
    /// Sharp on paper: 300 DPI, JPEG quality 90.
    Print,
    /// No image loses resolution or quality.
    FullQuality,
}

/// Which deflate implementation the final re-deflate and xref-stream passes
/// use. See [`OptimizeOptions::deflate_backend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeflateBackend {
    /// zlib level 9 via `flate2`'s zlib-rs backend — fast, the default.
    #[default]
    Zlib,
    /// Exhaustive-search deflate (pure-Rust `zopfli` crate) — smallest
    /// output, ~30× the CPU. Opt-in for callers who value bytes over speed.
    Zopfli,
}

/// Whether to look for digital signatures in the input document.
/// See [`OptimizeOptions::on_signature`].
///
/// The library never prints: this only decides whether the (read-only)
/// detection walk runs at all, and therefore whether
/// [`optimize_with_report`] can return any [`SignatureInfo`]. The picamatl
/// binary turns a non-empty report into its one stderr line.
///
/// `#[non_exhaustive]`: a future `Decline` variant (refuse to optimize a
/// signed document) would otherwise break every downstream `match`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SignatureHandling {
    /// Detect signatures and report them. The default — the CLI turns the
    /// report into one stderr warning; a library caller reads
    /// [`OptimizeReport::signatures`].
    #[default]
    Warn,
    /// Skip detection entirely, for callers that already know (batch
    /// pipelines that pre-filter signed files, etc.). Costs nothing: the
    /// walk does not run and [`OptimizeReport::signatures`] is empty.
    Silence,
}

/// What [`optimize_with_report`] observed, alongside the bytes it returned.
///
/// `#[non_exhaustive]`: future findings ship in a minor release.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct OptimizeReport {
    /// Digital signatures the input carried, deduplicated by object id and
    /// ordered deterministically.
    ///
    /// **Non-empty only when `rewritten` is true.** A passthrough returns the
    /// input bytes verbatim, so nothing was invalidated and there is nothing
    /// to report — which is exactly what keeps the CLI's warning honest.
    /// Also always empty under [`SignatureHandling::Silence`], which skips
    /// detection.
    pub signatures: Vec<SignatureInfo>,
    /// True when the returned bytes are a rewritten, strictly smaller
    /// document; false when they are the input, byte for byte (nothing to
    /// do, a parse error, a caught panic, or a non-shrinking result).
    pub rewritten: bool,
    /// Why the input came back as it was; `None` exactly when `rewritten` is
    /// true.
    pub unchanged: Option<UnchangedReason>,
}

/// Why [`optimize_with_report`] returned the input.
///
/// It names the first obstacle met, not every one, and says nothing about
/// parts left alone inside a file that was rewritten. `Display` gives a
/// sentence for people, [`UnchangedReason::as_str`] a stable name for
/// programs.
///
/// `#[non_exhaustive]`: reasons may be split further in a minor release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UnchangedReason {
    /// The file was read, and nothing these options allow makes it smaller.
    NothingToGain,
    /// The file is not a PDF, or is too damaged to be read at all.
    Unreadable,
    /// The file needs a password, or its encryption could not be reproduced
    /// exactly.
    Encrypted,
    /// The file was read, but parts of it are missing, contradict each other,
    /// or can be understood in two ways. A rewrite could lose something.
    Damaged,
    /// Optimizing the file would take too much memory or time.
    OverLimits,
    /// [`OptimizeOptions::time_limit`] ran out.
    TimedOut,
    /// A bug: picamatl or a library it uses failed. Worth reporting.
    InternalError,
}

impl UnchangedReason {
    /// A name that stays the same across releases, such as
    /// `nothing-to-gain`. The CLI prints it with `--json`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            UnchangedReason::NothingToGain => "nothing-to-gain",
            UnchangedReason::Unreadable => "unreadable",
            UnchangedReason::Encrypted => "encrypted",
            UnchangedReason::Damaged => "damaged",
            UnchangedReason::OverLimits => "over-limits",
            UnchangedReason::TimedOut => "timed-out",
            UnchangedReason::InternalError => "internal-error",
        }
    }
}

impl std::fmt::Display for UnchangedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            UnchangedReason::NothingToGain => "no size reduction possible",
            UnchangedReason::Unreadable => "the file cannot be read as a PDF",
            UnchangedReason::Encrypted => {
                "the file needs a password or uses encryption that cannot be kept exactly"
            }
            UnchangedReason::Damaged => {
                "the file is damaged or ambiguous, and a rewrite could lose something"
            }
            UnchangedReason::OverLimits => "the file would take too much memory or time",
            UnchangedReason::TimedOut => "the time limit ran out",
            UnchangedReason::InternalError => "an internal error occurred",
        })
    }
}

/// Any lopdf error after the file has been loaded.
impl From<lopdf::Error> for UnchangedReason {
    fn from(_: lopdf::Error) -> Self {
        UnchangedReason::InternalError
    }
}

/// Written by hand, NOT derived: a derived `Default` would zero the numeric
/// fields, making `target_dpi` 0.0 and collapsing every image toward 1px. The
/// module consts are the single source of truth for the measured sweet spot.
/// `default_options_match_documented_sweet_spot` pins these values.
impl Default for OptimizeOptions {
    fn default() -> Self {
        Self {
            target_dpi: TARGET_DPI,
            jpeg_quality: JPEG_QUALITY,
            dpi_margin: DPI_MARGIN,
            figure_dpi: Some(FIGURE_DPI),
            text_dpi: Some(TEXT_DPI),
            strip_accessibility: false,
            strip_metadata: false,
            strip_private_data: false,
            pack_object_streams: true,
            downsample_flate_images: true,
            subset_fonts: true,
            convert_type1: false,
            strip_hinting: false,
            recompress_bitonal_images: false,
            jbig2_bitonal_images: true,
            allow_lossy_reencode: false,
            collapse_gray_images: false,
            flatten_forms: false,
            deflate_backend: DeflateBackend::Zlib,
            on_signature: SignatureHandling::Warn,
            time_limit: None,
        }
    }
}

/// Chainable setters. Because the struct is `#[non_exhaustive]`, these are the
/// only way an external crate can configure it — which is what keeps adding a
/// future option a non-breaking (minor) release. `Copy`, so taking `self` by
/// value is cheap.
impl OptimizeOptions {
    /// The options of a [`Preset`]. Setters chained after it change single
    /// options:
    ///
    /// ```
    /// use picamatl::{OptimizeOptions, Preset};
    /// let options = OptimizeOptions::preset(Preset::Email).with_jpeg_quality(80);
    /// assert_eq!(options.target_dpi, 110.0);
    /// ```
    #[must_use]
    pub fn preset(preset: Preset) -> Self {
        let base = Self::default()
            .with_convert_type1(true)
            .with_recompress_bitonal_images(true)
            .with_collapse_gray_images(true);
        match preset {
            Preset::Email => base
                .with_target_dpi(110.0)
                .with_jpeg_quality(70)
                .with_allow_lossy_reencode(true)
                .with_strip_private_data(true),
            Preset::Print => base.with_target_dpi(300.0).with_jpeg_quality(90),
            Preset::FullQuality => base.with_target_dpi(0.0),
        }
    }

    /// Set the target downsampling resolution in DPI. See the field docs.
    #[must_use]
    pub fn with_target_dpi(mut self, dpi: f32) -> Self {
        self.target_dpi = dpi;
        self
    }

    /// Set the JPEG quality (1-100) for re-encoded images.
    #[must_use]
    pub fn with_jpeg_quality(mut self, quality: u8) -> Self {
        self.jpeg_quality = quality;
        self
    }

    /// Set the over-resolution margin factor (minimum 1.0 at use).
    #[must_use]
    pub fn with_dpi_margin(mut self, margin: f32) -> Self {
        self.dpi_margin = margin;
        self
    }

    /// Set the figure-detection target resolution in DPI. See the
    /// [`figure_dpi`](OptimizeOptions::figure_dpi) field docs.
    ///
    /// Validated at the setter rather than at use, so the stored `Option` is
    /// always a usable DPI: a non-finite or non-positive `dpi` means "off" and
    /// stores `None`.
    #[must_use]
    pub fn with_figure_dpi(mut self, dpi: f32) -> Self {
        self.figure_dpi = (dpi.is_finite() && dpi > 0.0).then_some(dpi);
        self
    }

    /// Set the target resolution in DPI for scanned pages of text. See the
    /// [`text_dpi`](OptimizeOptions::text_dpi) field docs. A non-finite or
    /// non-positive `dpi` means "off".
    #[must_use]
    pub fn with_text_dpi(mut self, dpi: f32) -> Self {
        self.text_dpi = (dpi.is_finite() && dpi > 0.0).then_some(dpi);
        self
    }

    /// Enable/disable stripping the PDF structure tree (accessibility metadata).
    #[must_use]
    pub fn with_strip_accessibility(mut self, strip: bool) -> Self {
        self.strip_accessibility = strip;
        self
    }

    /// Enable/disable stripping every `/Metadata` (XMP) entry.
    #[must_use]
    pub fn with_strip_metadata(mut self, strip: bool) -> Self {
        self.strip_metadata = strip;
        self
    }

    /// Enable/disable stripping every `/PieceInfo` (private application data)
    /// entry. See [`OptimizeOptions::strip_private_data`].
    #[must_use]
    pub fn with_strip_private_data(mut self, strip: bool) -> Self {
        self.strip_private_data = strip;
        self
    }

    /// Enable/disable PDF 1.5 object-stream packing.
    #[must_use]
    pub fn with_pack_object_streams(mut self, pack: bool) -> Self {
        self.pack_object_streams = pack;
        self
    }

    /// Enable/disable in-place downsampling of over-resolution FlateDecode
    /// raster images (on by default).
    #[must_use]
    pub fn with_downsample_flate_images(mut self, downsample: bool) -> Self {
        self.downsample_flate_images = downsample;
        self
    }

    /// Enable/disable subsetting of embedded fonts (on by default). See [`OptimizeOptions::subset_fonts`].
    #[must_use]
    pub fn with_subset_fonts(mut self, subset: bool) -> Self {
        self.subset_fonts = subset;
        self
    }

    /// Enable/disable Type1 → Type1C (CFF) font conversion
    /// (off by default). See [`OptimizeOptions::convert_type1`].
    #[must_use]
    pub fn with_convert_type1(mut self, convert: bool) -> Self {
        self.convert_type1 = convert;
        self
    }

    /// Set whether subsetted TrueType programs also lose their hinting
    /// (off by default; not pixel-identical). See
    /// [`OptimizeOptions::strip_hinting`].
    #[must_use]
    pub fn with_strip_hinting(mut self, strip: bool) -> Self {
        self.strip_hinting = strip;
        self
    }

    /// Enable/disable lossless G4 recompression of bitonal images
    /// (off by default). See [`OptimizeOptions::recompress_bitonal_images`].
    #[must_use]
    pub fn with_recompress_bitonal_images(mut self, recompress: bool) -> Self {
        self.recompress_bitonal_images = recompress;
        self
    }

    /// Enable/disable lossless JBIG2 re-storage of CCITT bitonal images
    /// (on by default). See [`OptimizeOptions::jbig2_bitonal_images`].
    #[must_use]
    pub fn with_jbig2_bitonal_images(mut self, jbig2: bool) -> Self {
        self.jbig2_bitonal_images = jbig2;
        self
    }

    /// Enable/disable lossy Flate→JPEG re-encoding of lossless images
    /// (off by default). See [`OptimizeOptions::allow_lossy_reencode`].
    #[must_use]
    pub fn with_allow_lossy_reencode(mut self, allow: bool) -> Self {
        self.allow_lossy_reencode = allow;
        self
    }

    /// Enable/disable collapsing channel-identical DeviceRGB Flate images to
    /// DeviceGray (off by default). See
    /// [`OptimizeOptions::collapse_gray_images`].
    #[must_use]
    pub fn with_collapse_gray_images(mut self, collapse: bool) -> Self {
        self.collapse_gray_images = collapse;
        self
    }

    /// Enable/disable interactive-form flattening (off by default). See
    /// [`OptimizeOptions::flatten_forms`].
    #[must_use]
    pub fn with_flatten_forms(mut self, flatten: bool) -> Self {
        self.flatten_forms = flatten;
        self
    }

    /// Choose the deflate backend for the final re-deflate and xref-stream
    /// passes (zlib by default). See [`OptimizeOptions::deflate_backend`].
    #[must_use]
    pub fn with_deflate_backend(mut self, backend: DeflateBackend) -> Self {
        self.deflate_backend = backend;
        self
    }

    /// Set what happens when the input carries a digital signature. See
    /// [`OptimizeOptions::on_signature`].
    #[must_use]
    pub fn with_on_signature(mut self, on_signature: SignatureHandling) -> Self {
        self.on_signature = on_signature;
        self
    }

    /// Give up and return the input after about this long (`None` = no
    /// limit). See [`OptimizeOptions::time_limit`].
    #[must_use]
    pub fn with_time_limit(mut self, limit: Option<std::time::Duration>) -> Self {
        self.time_limit = limit;
        self
    }
}

/// Optimize a PDF with default options (accessibility data preserved), returning
/// smaller bytes when possible. On any failure or if the result is not smaller,
/// the original bytes are returned unchanged. Equivalent to
/// [`optimize_with_options`] with [`OptimizeOptions::default()`].
pub fn optimize(input: &[u8]) -> Vec<u8> {
    optimize_with_options(input, OptimizeOptions::default())
}

/// Optimize a PDF with the given options, returning smaller bytes when possible.
/// On any failure or if the result is not smaller, the original bytes are
/// returned unchanged.
///
/// # Fail-safe contract (invariant)
///
/// For any `input: &[u8]` — including malformed PDFs, truncated streams,
/// crafted attacker input, and empty slices — this function returns without
/// panicking. On any error, panic, or non-shrinking result, the returned
/// bytes equal `input`. Callers can treat the output as always valid and
/// always at most as large as the input.
///
/// This is enforced by a [`std::panic::catch_unwind`] boundary that turns any
/// panic in the JPEG decoder, mozjpeg encoder, or lopdf into the same graceful
/// fallback as a `Result::Err`. The regression tests
/// `panic_in_the_pipeline_returns_the_input`, `degenerate_inputs_do_not_panic`,
/// and `invalid_pdf_falls_back_to_original` pin the three failure shapes
/// (panic, degenerate input, parse error); do not remove them.
///
/// # Encrypted input
///
/// The output of an encrypted input is encrypted exactly as the input was
/// (its own `/Encrypt` dictionary, file key and `/ID`, so the same
/// permissions), or it is the input unchanged: when the input needs a user
/// password to open, or uses an encryption variant picamatl does not
/// re-apply and prove. It is never returned unencrypted.
pub fn optimize_with_options(input: &[u8], options: OptimizeOptions) -> Vec<u8> {
    optimize_with_report(input, options).0
}

/// [`optimize_with_options`] plus what the run observed: the same bytes, and an
/// [`OptimizeReport`] naming the digital signatures the input carried.
///
/// The bytes are byte-identical to what [`optimize_with_options`] returns for
/// the same arguments, and the fail-safe contract is the same one — this
/// function only adds the findings the optimizer already had to compute.
///
/// The library performs no I/O of its own: a caller that wants a user-visible
/// warning formats [`OptimizeReport::signatures`] itself (each
/// [`SignatureInfo`] `Display`s as `signature field (object 7 0)`), exactly as
/// the picamatl binary does. Detection only runs under
/// [`SignatureHandling::Warn`].
///
/// ```
/// use picamatl::{optimize_with_report, OptimizeOptions};
/// let (bytes, report) = optimize_with_report(b"not a pdf", OptimizeOptions::default());
/// assert_eq!(bytes, b"not a pdf");
/// assert!(!report.rewritten);
/// assert_eq!(report.unchanged, Some(picamatl::UnchangedReason::Unreadable));
/// assert!(report.signatures.is_empty());
/// ```
pub fn optimize_with_report(input: &[u8], options: OptimizeOptions) -> (Vec<u8>, OptimizeReport) {
    // picamatl optimizes arbitrary user-supplied PDFs, and its contract is to
    // return the original bytes on ANY failure. try_optimize handles the
    // expected error paths (Result::Err), but a crafted PDF could still trigger
    // a panic deep in the JPEG decoder, the mozjpeg encoder, or lopdf. Catch it
    // here so a panic becomes the same graceful fallback as any other failure.
    let result = std::panic::catch_unwind(|| try_optimize(input, options));
    let reason = match result {
        // A rewritten document that actually got smaller. Everything else
        // falls through to returning the input unchanged.
        //
        // The signatures ride along ONLY on this arm, and that is the whole
        // point: every other arm hands back `input` verbatim, so no
        // /ByteRange digest moved and there is nothing to warn about. A
        // report built here cannot describe an invalidation that did not
        // happen.
        Ok(Ok((out, signatures))) if out.len() < input.len() => {
            let report = OptimizeReport {
                signatures,
                rewritten: true,
                unchanged: None,
            };
            return (out, report);
        }
        Ok(Ok(_)) => UnchangedReason::NothingToGain,
        Ok(Err(reason)) => reason,
        Err(_panic) => UnchangedReason::InternalError,
    };
    let report = OptimizeReport {
        unchanged: Some(reason),
        ..OptimizeReport::default()
    };
    (input.to_vec(), report)
}

/// Follow reference chains to the concrete object (bounded to avoid cycles).
fn resolve<'a>(doc: &'a Document, mut obj: &'a Object) -> &'a Object {
    for _ in 0..8 {
        match obj {
            Object::Reference(id) => match doc.get_object(*id) {
                Ok(next) => obj = next,
                Err(_) => break,
            },
            _ => break,
        }
    }
    obj
}

/// Resolve a page's `Resources` dict, climbing the `Parent` chain since
/// resources can be inherited from the page tree.
fn page_resources(doc: &Document, page_id: ObjectId) -> Option<&lopdf::Dictionary> {
    let mut current = page_id;
    for _ in 0..32 {
        let dict = doc.get_object(current).ok()?.as_dict().ok()?;
        if let Ok(res) = dict.get(b"Resources") {
            return resolve(doc, res).as_dict().ok();
        }
        match dict.get(b"Parent") {
            Ok(Object::Reference(parent)) => current = *parent,
            _ => break,
        }
    }
    None
}

/// Dictionary edits that accompany a replacement's new stream bytes, beyond
/// the always-updated `/Width`/`/Height`.
enum DictUpdate {
    /// JPEG path: the payload is still raw DCTDecode, nothing else changes.
    Dct,
    /// Flate path: normalize `/Filter` to the scalar name and set the new
    /// `/DecodeParms` (PNG-predictor variant) or remove it (plain deflate).
    Flate {
        decode_parms: Option<lopdf::Dictionary>,
    },
    /// Phase 7 spike (consent-gated): a FlateDecode payload became a JPEG.
    /// `/Filter` becomes the scalar `/DCTDecode` and any `/DecodeParms` (a
    /// Flate-predictor artifact, meaningless for DCT) is dropped.
    /// `/ColorSpace` and `/BitsPerComponent` are deliberately NOT rewritten:
    /// the conversion is only planned for 8-bit DeviceGray / DeviceRGB /
    /// ICCBased(N=1/3) sources and the JPEG preserves the channel count
    /// (gray → 1-channel, RGB → 3-channel), so the existing entries still
    /// describe the payload exactly.
    FlateToJpeg,
    /// An `/Indexed` base expanded through its palette and resampled
    /// (`plan_indexed_smask_pair_downsample`): `/ColorSpace` becomes the
    /// palette's BASE space, plus the [`DictUpdate::Flate`] filter/parms
    /// normalization. `/BitsPerComponent` stays 8.
    IndexedToFlate {
        decode_parms: Option<lopdf::Dictionary>,
        colorspace: Object,
    },
    /// The consent-gated JPEG competitor of the same expansion:
    /// [`DictUpdate::FlateToJpeg`] plus the `/ColorSpace` rewrite.
    IndexedToJpeg { colorspace: Object },
}

/// A planned image replacement, computed read-only before mutating the doc.
struct Replacement {
    id: ObjectId,
    content: Vec<u8>,
    width: i64,
    height: i64,
    dict_update: DictUpdate,
    /// Phase 5 D-M2: a paired `/SMask` stream replacement, applied atomically
    /// with the base (the mask/image unit rule — never one side alone). `None`
    /// for single-stream replacements (unmasked downsample, D-M1 requant).
    smask: Option<MaskReplacement>,
}

/// Phase 5 D-M2: the `/SMask` stream's half of a coupled downsampling. The
/// mask is re-encoded as plain FlateDecode 8-bit DeviceGray rows at the WIDTH
/// AND HEIGHT of the base's target geometry.
struct MaskReplacement {
    mask_id: ObjectId,
    content: Vec<u8>,
    width: i64,
    height: i64,
}

/// The single-filter classes the re-encode paths know how to handle.
/// `plan_replacement` (downsampling) consumes Dct/Flate; the lossless bitonal
/// pass (`bitonal::plan_bitonal_recompressions`) consumes Ccitt/Flate.
#[derive(Debug, PartialEq, Eq)]
enum FilterClass {
    DctOnly,
    FlateOnly,
    CcittOnly,
    /// `/JPXDecode`: JPEG2000, a JP2 container or bare codestream. Decodable
    /// via the pure-Rust `dicom-toolkit-jpeg2000` crate, but ONLY the
    /// consent-gated `JPX→JPEG` conversion under `--allow-lossy` uses it (see
    /// `plan_jpx_conversions`); every default-options path still declines the
    /// class wholesale. A lossless `JPX→Flate` was considered and rejected:
    /// irreversible (9/7) codestreams decode with implementation-specific
    /// rounding, so "the pixels we decoded" are not provably the pixels the
    /// viewer's decoder produces — not render-identical — and deflate never
    /// beats JPEG2000 on the photographic payloads the format carries anyway.
    JpxOnly,
    /// `/JBIG2Decode`: lossless JBIG2 bilevel compression, seen in scanned
    /// office / fax archives. No JBIG2 decoder is linked. Recognized so it is
    /// never treated as DCT/Flate/CCITT; always left untouched.
    Jbig2Only,
    Other,
}

/// The number of colour components an image dict DECLARES, or `None` when the
/// colour space is one we cannot count with certainty (an unresolvable
/// reference, a pattern, a name we do not know).
///
/// Used only as a consistency cross-check against the payload's own frame
/// header — never to decide how to decode anything.
fn colorspace_component_count(doc: &Document, dict: &lopdf::Dictionary) -> Option<usize> {
    let cs = resolve(doc, dict.get(b"ColorSpace").ok()?);
    match cs {
        Object::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"CalGray" | b"G" => Some(1),
            b"DeviceRGB" | b"CalRGB" | b"RGB" => Some(3),
            b"DeviceCMYK" | b"CMYK" => Some(4),
            _ => None,
        },
        Object::Array(items) => {
            let Object::Name(family) = resolve(doc, items.first()?) else {
                return None;
            };
            match family.as_slice() {
                b"CalGray" => Some(1),
                b"CalRGB" | b"Lab" => Some(3),
                // The ICC profile's own /N is authoritative for the stream.
                b"ICCBased" => {
                    let Object::Stream(profile) = resolve(doc, items.get(1)?) else {
                        return None;
                    };
                    usize::try_from(profile.dict.get(b"N").ok()?.as_i64().ok()?).ok()
                }
                // Indexed and Separation are both one sample per pixel.
                b"Indexed" | b"I" | b"Separation" => Some(1),
                b"DeviceN" => match resolve(doc, items.get(1)?) {
                    Object::Array(names) => Some(names.len()),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

/// Classify a stream's `/Filter`: exactly DCTDecode (raw JPEG payload),
/// exactly FlateDecode (deflated raster data), exactly CCITTFaxDecode (raw
/// CCITT bitstream), `/JPXDecode` (JPEG2000) and `/JBIG2Decode` (JBIG2) or
/// anything else. The exotic classes are recognized-and-declined: they are
/// never handed to a re-encode path (which has no decoder for them). Both the
/// scalar-name and one-element-array forms are recognized.
fn classify_filter(doc: &Document, filter: &Object) -> FilterClass {
    let name = match resolve(doc, filter) {
        Object::Name(n) => n.as_slice(),
        Object::Array(items) if items.len() == 1 => match resolve(doc, &items[0]) {
            Object::Name(n) => n.as_slice(),
            _ => return FilterClass::Other,
        },
        _ => return FilterClass::Other,
    };
    match name {
        b"DCTDecode" => FilterClass::DctOnly,
        b"FlateDecode" => FilterClass::FlateOnly,
        b"CCITTFaxDecode" => FilterClass::CcittOnly,
        b"JPXDecode" => FilterClass::JpxOnly,
        b"JBIG2Decode" => FilterClass::Jbig2Only,
        _ => FilterClass::Other,
    }
}

/// How the caller intends to transform a masked pair (Phase 6 P-M1). A
/// dimension-preserving requantization never touches the mask, so a mask
/// shared by several bases stays valid for every consumer; any RESIZE of a
/// shared mask would break the other consumers' pixel alignment, so only the
/// resize intent carries the shared-mask refcount guard.
#[derive(Clone, Copy)]
enum SmaskUse {
    /// D-M1/P-M1 requantization: base re-encoded at its own geometry, mask
    /// stream never modified.
    Requant,
    /// D-M2/D-M3 coupled downsample: base and mask change geometry together.
    Resize,
}

/// Phase 5 D-M1: return the mask's object id when the `/SMask` value resolves
/// to a plain 8-bit DeviceGray image stream — `/ImageMask` stencil unset, no
/// `/Matte` (premultiplied color semantics are not understood), exactly 8 bits
/// per component. Any doubt returns `None` (unresolvable reference, not an
/// image object, other color space, other bpc, stencil flag set), leaving the
/// masked pair untouched. `SmaskUse::Resize` additionally applies the
/// shared-mask refcount guard; `SmaskUse::Requant` deliberately does not
/// (Phase 6 P-M1 — see `SmaskUse`).
fn eligible_smask(doc: &Document, smask: &Object, usage: SmaskUse) -> Option<ObjectId> {
    // The `/SMask` value is normally a direct reference. Take the id from the
    // RAW value (not `resolve`, which would already have dereferenced it to
    // the mask stream itself) and only then look the stream up.
    let mask_id = match smask {
        Object::Reference(id) => *id,
        _ => return None,
    };
    let stream = doc.get_object(mask_id).ok()?.as_stream().ok()?;
    let dict = &stream.dict;

    if !matches!(
        dict.get(b"Subtype").map(|s| resolve(doc, s)),
        Ok(Object::Name(n)) if n == b"Image"
    ) {
        return None;
    }
    // Stencil masks (/ImageMask true) are bilevel sampling masks — skip.
    if matches!(dict.get(b"ImageMask"), Ok(Object::Boolean(true))) {
        return None;
    }
    // /Matte premultiplies the mask samples against a background color;
    // requantizing the base under that interpretation is not supported.
    if dict.get(b"Matte").is_ok() {
        return None;
    }
    // Plain DeviceGray only (an array-wrapped or ICCBased gray is out of scope).
    if !matches!(
        dict.get(b"ColorSpace").map(|c| resolve(doc, c)),
        Ok(Object::Name(n)) if n == b"DeviceGray"
    ) {
        return None;
    }
    if dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|b| b.as_i64().ok())
        != Some(8)
    {
        return None;
    }
    // Shared-mask fail-safe (Phase 5 review finding), RESIZE intent only: a
    // `/SMask` object referenced by MORE than one image cannot be safely
    // resized for one consumer's geometry without breaking the other's pixel
    // alignment. This is reachable in practice: dedup merges byte-identical
    // masks (e.g. three copies of the same 620-byte thumbnail mask on one
    // NASA page) BEFORE planning runs, so several images legitimately share
    // one mask id here. ANY second reference disqualifies the pair: the other
    // one may draw the mask as an image of its own, at any size.
    // A REQUANT never modifies the mask stream, so sharing is
    // harmless there — Phase 6 P-M1 measured 16 masked-JPEG payloads
    // (1,163,221 B) on the reference corpus that the guard needlessly blocked
    // from requantization.
    if matches!(usage, SmaskUse::Resize) {
        let refcount: usize = doc
            .objects
            .values()
            .map(|obj| count_references_to(obj, mask_id))
            .sum();
        if refcount > 1 {
            return None;
        }
    }
    Some(mask_id)
}

fn count_references_to(obj: &Object, id: ObjectId) -> usize {
    match obj {
        Object::Reference(r) => usize::from(*r == id),
        Object::Array(items) => items.iter().map(|o| count_references_to(o, id)).sum(),
        Object::Dictionary(d) => d.iter().map(|(_, o)| count_references_to(o, id)).sum(),
        Object::Stream(s) => s.dict.iter().map(|(_, o)| count_references_to(o, id)).sum(),
        _ => 0,
    }
}

/// Whether an image dictionary declares exactly these pixel dimensions.
fn has_dimensions(doc: &Document, dict: &lopdf::Dictionary, px_w: u32, px_h: u32) -> bool {
    let side = |key: &[u8]| {
        let value = dict.get(key).map(|v| resolve(doc, v));
        value.and_then(Object::as_i64).ok()
    };
    side(b"Width") == Some(i64::from(px_w)) && side(b"Height") == Some(i64::from(px_h))
}

/// Whether the samples are palette indices. Blending or requantizing those
/// picks unrelated colours, so a lossy codec's image of them is left alone.
fn is_indexed(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    let family = match dict.get(b"ColorSpace").map(|cs| resolve(doc, cs)) {
        Ok(Object::Array(items)) => items.first().map(|f| resolve(doc, f)),
        _ => None,
    };
    matches!(family, Some(Object::Name(n)) if n == b"Indexed" || n == b"I")
}

/// Whether `/DecodeParms` carries a `/ColorTransform` that changes how the
/// JPEG's samples are read (ISO 32000-1 Table 13). The decoders here only see
/// the JPEG, and the re-encoded one would inherit the key: either way the
/// colours could shift, so such an image is left alone. The default for three
/// components (1) says nothing new.
fn overrides_color_transform(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    let Ok(parms) = dict.get(b"DecodeParms").map(|p| resolve(doc, p)) else {
        return false;
    };
    let parms = match parms {
        Object::Array(items) => items.iter().map(|p| resolve(doc, p)).collect(),
        one => vec![one],
    };
    let three = colorspace_component_count(doc, dict) == Some(3);
    parms.iter().any(|p| {
        p.as_dict()
            .and_then(|d| d.get(b"ColorTransform"))
            .is_ok_and(|v| !(three && matches!(resolve(doc, v), Object::Integer(1))))
    })
}

/// Peak memory planning one image can need, its soft mask included: the
/// decoded raster, its float working copy, the re-encoded candidates, and
/// what the JPEG decoder buffers. A JPEG is decoded at the size its own
/// header gives, so the larger of the two claims counts.
fn plan_memory_estimate(doc: &Document, id: ObjectId) -> usize {
    let one = |s: &lopdf::Stream| {
        let side = |key: &[u8]| {
            let v = s.dict.get(key).map(|v| resolve(doc, v));
            v.and_then(Object::as_i64).unwrap_or(0).clamp(0, 1 << 20) as usize
        };
        let mut pixels = side(b"Width").saturating_mul(side(b"Height"));
        let mut buffered = 0;
        let filter = s.dict.get(b"Filter").map(|f| classify_filter(doc, f));
        if matches!(filter, Ok(FilterClass::DctOnly)) {
            if let Some(cost) = limits::jpeg_cost(&s.content) {
                pixels = pixels.max(cost.pixels as usize);
                buffered = cost.buffered as usize;
            }
        }
        pixels
            .saturating_mul(12)
            .min(4 * MAX_FLATE_PIXEL_BYTES as usize)
            .saturating_add(buffered)
            .saturating_add(s.content.len())
    };
    let Ok(Object::Stream(s)) = doc.get_object(id) else {
        return 0;
    };
    let mask = s.dict.get(b"SMask").map(|m| resolve(doc, m));
    one(s).saturating_add(mask.and_then(Object::as_stream).map_or(0, one))
}

/// Memory budget for images planned at the same time. As with
/// [`JPEG_REWRITE_BUDGET`], it decides when an image is planned, never whether.
const IMAGE_PLAN_BUDGET: usize = 1 << 30;

/// Decode, resize, and re-encode one image if it's an over-resolution JPEG or
/// Flate raster. Returns `None` to leave the image untouched.
fn plan_replacement(
    doc: &Document,
    id: ObjectId,
    rendered: (f32, f32),
    mut options: OptimizeOptions,
) -> Option<Replacement> {
    let (rendered_w_pts, rendered_h_pts) = rendered;
    // The finiteness half matters as much as the sign: a content stream whose
    // matrix arithmetic overflowed to ±inf, or whose operands multiplied out
    // to NaN, must decline here rather than reach the target geometry below
    // (NaN survives `<= 0.0`, and `f32::max` would then quietly turn it into a
    // 1px target).
    if !rendered_w_pts.is_finite()
        || !rendered_h_pts.is_finite()
        || rendered_w_pts <= 0.0
        || rendered_h_pts <= 0.0
    {
        return None;
    }

    // Defensive: a non-positive target DPI means "do not downsample".
    // Without this guard, target_w/target_h below would collapse toward 1px.
    let target_dpi = options.target_dpi;
    if !target_dpi.is_finite() || target_dpi <= 0.0 {
        return None;
    }
    let dpi_margin = options.dpi_margin.max(1.0);

    let stream = doc.get_object(id).ok()?.as_stream().ok()?;
    let dict = &stream.dict;

    // Must be an image.
    if !matches!(dict.get(b"Subtype").map(|s| resolve(doc, s)), Ok(Object::Name(n)) if n == b"Image")
    {
        return None;
    }

    // Transparency handling (Phase 5 D-M1 / D-M2). A `/Mask` (stencil /
    // color-key) is always a hard skip; `/SMask` soft masks open eligibility
    // only for the pair shapes D-M1 already vetted — a plain 8-bit DeviceGray
    // image stream, `/ImageMask` stencil unset, no `/Matte` anywhere in the
    // pair. An ineligible `/SMask` (unresolvable reference, non-image object,
    // `/ImageMask` stencil, non-DeviceGray color space, `BitsPerComponent`
    // other than 8) leaves the whole pair untouched. Eligibility is checked
    // here with the REQUANT intent (Phase 6 P-M1): a shared mask does not
    // disqualify the pair outright anymore — the refcount guard is re-applied
    // below only on the branches that would resize the mask.
    let smask_raw = dict.get(b"SMask").ok();
    let smask_present = smask_raw.is_some();
    if dict.get(b"Mask").is_ok() || (smask_present && dict.get(b"Matte").is_ok()) {
        return None;
    }
    let smask_id = smask_raw.and_then(|value| eligible_smask(doc, value, SmaskUse::Requant));
    if smask_present && smask_id.is_none() {
        return None;
    }
    let filter = dict.get(b"Filter").ok()?;
    let class = classify_filter(doc, filter);
    // CCITT streams are bitonal: never resampled here (quality trap — plan §B).
    // Their lossless G4 recompression lives in the dedicated bitonal pass.
    // JPX (JPEG2000) and JBIG2 streams are recognized-and-declined here: no
    // decoder is linked, so any re-encode path would corrupt them. The masks
    // of such a base are likewise out of scope (an eligible_smask check never
    // runs — the whole object stays untouched).
    if matches!(
        class,
        FilterClass::Other | FilterClass::CcittOnly | FilterClass::JpxOnly | FilterClass::Jbig2Only
    ) {
        return None;
    }

    // Dict/payload consistency for four-component JPEGs. The dict says how
    // many samples a pixel has; the frame header says how many the payload
    // carries. When those disagree the image is already broken, and any
    // re-encode picks a side — which is exactly how the pre-0.3.2 CMYK bug
    // wrote three RGB channels back under an unchanged /DeviceCMYK.
    //
    // `jpeg_route` handles the common case, but it reads the frame header,
    // and a payload damaged badly enough to defeat the structural walk while
    // a lenient decoder keeps going would slip past it (the mutation sweep in
    // `mutated_cmyk_streams_never_corrupt_or_escape` finds exactly that).
    // Hence `actual != Some(4)` rather than `actual == Some(n)`: an
    // unreadable header under a four-component colour space is a decline.
    //
    // Deliberately narrowed to mismatches INVOLVING four components. A
    // grayscale JPEG under /DeviceRGB is a long-standing, benign shape this
    // pipeline already handles (`build_pdf_gray_in_rgb`), and widening the
    // check would change behaviour on files that were never broken.
    if matches!(class, FilterClass::DctOnly) {
        if !limits::jpeg_affordable(&stream.content)
            || overrides_color_transform(doc, dict)
            || is_indexed(doc, dict)
        {
            return None;
        }
        let declared = colorspace_component_count(doc, dict);
        let actual = jpeg_component_count(&stream.content);
        if declared == Some(4) && actual != Some(4) {
            return None;
        }
        if actual == Some(4) && declared.is_some_and(|d| d != 4) {
            return None;
        }
    }

    let px_w = dict.get(b"Width").ok().and_then(|o| o.as_i64().ok())? as u32;
    let px_h = dict.get(b"Height").ok().and_then(|o| o.as_i64().ok())? as u32;
    if px_w == 0 || px_h == 0 {
        return None;
    }

    // Effective DPI = pixels / inches displayed, evaluated on BOTH axes. A
    // non-uniformly scaled image (say 1000x1000 px drawn into 500x100 pt) can
    // sit under the threshold horizontally while being ~6x over-resolved
    // vertically; testing width alone skipped the whole image. Consider it if
    // *either* axis is over-resolved — the `target_* < px_*` component here
    // still prevents any upscaling. This is EXACTLY the gate the unmasked
    // path applies below; D-M2's coupled downsampling shares it unchanged.
    // `non_uniform_placement_is_downsampled` pins the both-axes rule.
    let eff_dpi_w = px_w as f32 / (rendered_w_pts / 72.0);
    let eff_dpi_h = px_h as f32 / (rendered_h_pts / 72.0);
    // Target geometry and the over-resolution verdict for a given DPI. Both
    // inputs are finite and positive by the guards above, so the products can
    // only leave the finite range by overflowing to +inf — which `as u32`
    // would saturate to u32::MAX, an "upscale to 4 billion pixels" target.
    // Decline instead of clamping: a placement that large is not a real page.
    let geometry_at = |dpi: f32| -> Option<(u32, u32, bool)> {
        let target_w_f = (rendered_w_pts / 72.0) * dpi;
        let target_h_f = (rendered_h_pts / 72.0) * dpi;
        if !target_w_f.is_finite() || !target_h_f.is_finite() {
            return None;
        }
        let target_w = target_w_f.round().max(1.0) as u32;
        let target_h = target_h_f.round().max(1.0) as u32;
        let over =
            eff_dpi_w.max(eff_dpi_h) > dpi * dpi_margin && target_w < px_w && target_h < px_h;
        Some((target_w, target_h, over))
    };
    let (mut target_w, mut target_h, mut over_resolution) = geometry_at(target_dpi)?;

    // `--figure-dpi`: charts/diagrams with rendered text get a HIGHER target so
    // their axis labels stay legible, while photographic content keeps
    // compressing at the ordinary one. The ONLY semantic change is which DPI
    // feeds the three values above.
    //
    // Two gates before the classifier runs, and both are free:
    //   - `fig_dpi > target_dpi`. At or below the ordinary target the knob is
    //     documented as inert, which is what makes "only ever more faithful"
    //     true rather than aspirational.
    //   - `over_resolution` at the ORDINARY target. Being over-resolution at a
    //     higher DPI strictly implies being over-resolution at a lower one, so
    //     an image that already fails this gate cannot pass it at `fig_dpi`;
    //     and `target_w`/`target_h` are read only on the over-resolution
    //     branches below. Skipping here is therefore not an approximation —
    //     it is the same answer without the full-resolution decode.
    //
    // Resampling softens edges, so a chart may no longer pass for one once it
    // has been here, and the next run would take it down to the ordinary
    // target after all. An image that is exactly the size this would give it
    // therefore counts as a chart. One pixel of slack: the content minifier
    // may round the placement.
    let at_figure_size = options
        .figure_dpi
        .and_then(geometry_at)
        .is_some_and(|(w, h, _)| w.abs_diff(px_w) <= 1 && h.abs_diff(px_h) <= 1);
    let mut decoded = None;
    // `--text-dpi` works the same way for scanned pages of text. No shortcut
    // for an image already at that size: 150 DPI is a common scan setting, for
    // photographs too.
    let figure_dpi = options.figure_dpi.filter(|&dpi| dpi > target_dpi);
    let text_dpi = options
        .text_dpi
        .filter(|&dpi| dpi > target_dpi && rendered_w_pts.min(rendered_h_pts) >= TEXT_PAGE_MIN_PTS);
    let mut kind = ImageKind::Other;
    if over_resolution && figure_dpi.is_some() && at_figure_size {
        kind = ImageKind::Figure;
    } else if over_resolution && (figure_dpi.is_some() || text_dpi.is_some()) {
        let text = text_dpi.map(|dpi| {
            let settled = geometry_at(dpi)
                .is_some_and(|(w, h, _)| w.abs_diff(px_w) <= 1 && h.abs_diff(px_h) <= 1);
            let share = if settled {
                TEXT_MIN_SHARE_SETTLED
            } else {
                TEXT_MIN_SHARE
            };
            (eff_dpi_w.max(eff_dpi_h), share)
        });
        let figures = figure_dpi.is_some();
        (kind, decoded) = image_kind(doc, stream, &class, px_w, px_h, figures, text);
    }
    if kind == ImageKind::Text && options.jpeg_quality <= JPEG_QUALITY {
        options.jpeg_quality = options.jpeg_quality.min(TEXT_JPEG_QUALITY);
    }
    let raised = match kind {
        ImageKind::Figure => figure_dpi,
        ImageKind::Text => text_dpi,
        ImageKind::Other => None,
    };
    if let Some(dpi) = raised {
        let (w, h, over) = geometry_at(dpi)?;
        target_w = w;
        target_h = h;
        over_resolution = over;
    }

    // D-M1 / D-M2 / D-M3 masked-image handling.
    //   - DCTDecode bases: OVER-RESOLUTION pairs are downsampled as a unit
    //     (D-M2): base and `/SMask` are resampled to the SAME target geometry
    //     and replaced together (atomic — never one side alone); pairs
    //     at/below the target take the dimension-preserving D-M1
    //     requantization: the base is decoded at its own size, re-encoded at
    //     the configured quality, and the `/SMask` stream is never modified.
    //   - FlateDecode bases (D-M3): OVER-RESOLUTION pairs take the same
    //     atomic coupled downsample (an 8-bit `/Indexed` base through the
    //     palette-expanding D-M4 variant), with the base going through the
    //     format-preserving Flate→Flate path — or, under
    //     `allow_lossy_reencode`, through whichever of that path and a JPEG
    //     candidate at the same target geometry is smaller. Pairs that do not take that
    //     downsample are left untouched by default — the lossless requant
    //     analogue does not exist for a lossless payload — but with the
    //     `allow_lossy_reencode` consent flag they take the
    //     dimension-preserving Flate→JPEG conversion, which rewrites the base
    //     only and never the `/SMask` stream.
    //
    // Idempotence guard (D-M1, % ported to the D-M2 pair below): requantization
    // is lossy, so re-running it on an already-requantized payload keeps
    // shrinking by a fraction of a percent each pass (generation loss). A
    // stream is only requantized when the candidate saves at least 5% — a real
    // first-time requant of an over-quality scan saves far more (the NASA
    // corpus measured 40-55% per stream), while same-quality generation-loss
    // churn is 1-4% and decays each pass. This makes optimize(optimize(x)) a
    // no-op in practice without blocking genuine wins.
    if smask_present {
        // `smask_present && smask_id.is_none()` already returned above, so this
        // is `Some` — but the invariant lives 60 lines away, and a panic here
        // would be a page-wide DoS on untrusted input. `?` declines instead:
        // the outer contract is "any doubt leaves the image untouched".
        let mask_id = smask_id?;
        // Resize eligibility (Phase 6 P-M1 split): the shared-mask refcount
        // guard applies only to the branches that would change the mask's
        // geometry. Evaluated lazily — the requant branch never needs it.
        let resize_eligible = || {
            smask_raw.is_some_and(|value| eligible_smask(doc, value, SmaskUse::Resize).is_some())
        };
        if matches!(class, FilterClass::FlateOnly) {
            // D-M3: the masked-Flate pair. Two transforms live here — the
            // over-resolution coupled downsample (gated by the same consent
            // flag as the unmasked Flate path; a shared mask is never
            // resized), which under `allow_lossy_reencode` also runs a JPEG
            // competitor at its target geometry, and, when that downsample is
            // NOT taken, the dimension-preserving Flate→JPEG conversion under
            // the same flag. The dimension-preserving conversion never touches
            // the mask stream (`Replacement::smask` is `None`), so it is safe
            // for shared masks by exactly the P-M1 argument; the competitor
            // inside the downsample resizes the mask either way, so it stays
            // behind the `resize_eligible()` gate and changes nothing about
            // shared-mask exposure.
            if !over_resolution || !options.downsample_flate_images || !resize_eligible() {
                if options.allow_lossy_reencode {
                    return plan_flate_lossy_requant_replacement(
                        doc, stream, options, id, px_w, px_h,
                    );
                }
                return None;
            }
            // The coupled downsample was ATTEMPTED. With consent it carries its
            // own JPEG competitor at the target geometry (Option B), so the
            // full harvest lands in ONE pass; if the pair declines (decode-back
            // mismatch, or it does not save the 5% minimum) it stays untouched.
            // There is still no lossy fallback AFTER a decline — that would
            // re-litigate a resampling decision the lossless path already made,
            // the same no-compounding-losses rule the unmasked path applies.
            let geom = PairGeometry {
                px_w,
                px_h,
                target_w,
                target_h,
            };
            // An `/Indexed` base takes the palette-expanding variant (D-M4):
            // its indices cannot go through `plan_flate`'s resampler.
            if is_indexed_image(doc, dict) {
                return plan_indexed_smask_pair_downsample(doc, id, mask_id, stream, geom, options);
            }
            return plan_flate_smask_pair_downsample(doc, id, mask_id, stream, geom, options);
        }
        if over_resolution {
            // A shared mask is never RESIZED (P-M1 fail-safe, unchanged from
            // Phase 5): an over-resolution pair whose mask has a second
            // consumer cannot take the coupled downsample. It CAN still take
            // the dimension-preserving requant below: the mask stream is not
            // touched, so every other consumer keeps its alignment, and a
            // future coupled downsample of this pair is blocked by the same
            // shared mask either way — requantizing removes no option that
            // existed before (an earlier draft skipped over-res shared-mask
            // pairs entirely; that stranded ~1 MB of real savings on the NASA
            // corpus while protecting against nothing).
            if !resize_eligible() {
                return plan_requant_replacement(stream, options, id, px_w, px_h);
            }
            // The base is over-resolution, so the whole pair earns a
            // downsample. ATOMICITY (hard rule): plan both streams together
            // and apply both together — a failure on EITHER side (corrupt
            // base, corrupt mask, decode-back mismatch, or a COMBINED size
            // that does not save the 5% minimum) skips the entire pair. There
            // is deliberately no D-M1 fallback here: replacing only the base
            // would violate the mask/image unit rule.
            if let Some(replacement) = plan_smask_pair_downsample(
                doc,
                id,
                mask_id,
                stream,
                PairGeometry {
                    px_w,
                    px_h,
                    target_w,
                    target_h,
                },
                options,
            ) {
                return Some(replacement);
            }
            return None;
        }

        // D-M1: dimension-preserving requantization (see the guard note
        // above). Reachable for SHARED masks too (P-M1): the mask stream is
        // never modified, so every other consumer keeps its alignment.
        return plan_requant_replacement(stream, options, id, px_w, px_h);
    }

    // The unmasked path. Anything not over-resolved (effective DPI inside the
    // margin, or already at/below the target pixel geometry) is never
    // RESIZED; under-threshold DCTDecode payloads instead take the same
    // dimension-preserving requantization D-M1 applies to masked bases
    // (Phase 6 P-M2) — quality normalization for scanner-quality JPEGs the
    // resize pipeline never reaches. FlateDecode stays untouched under the
    // default lossless contract; with the `allow_lossy_reencode` consent flag
    // (Phase 7 spike) it takes the dimension-preserving Flate→JPEG conversion
    // instead, under the same 5% + decode-back guards as the requant.
    // CCITT/bitonal never reaches this point.
    if !over_resolution {
        if matches!(class, FilterClass::DctOnly) {
            return plan_requant_replacement(stream, options, id, px_w, px_h);
        }
        if matches!(class, FilterClass::FlateOnly) && options.allow_lossy_reencode {
            return plan_flate_lossy_requant_replacement(doc, stream, options, id, px_w, px_h);
        }
        return None;
    }

    let (out, dict_update) = match class {
        FilterClass::DctOnly => {
            let out = plan_dct_resize_verified(stream, options, target_w, target_h)?;
            (out, DictUpdate::Dct)
        }
        FilterClass::FlateOnly => {
            if !options.downsample_flate_images {
                // Geometry changes are declined (`downsample_flate_images`
                // off), but with consent the ENCODING CLASS can still change
                // in place: the same dimension-preserving Flate→JPEG
                // conversion the under-threshold branch applies.
                if options.allow_lossy_reencode {
                    return plan_flate_lossy_requant_replacement(
                        doc, stream, options, id, px_w, px_h,
                    );
                }
                return None;
            }
            // Phase 7 spike: with consent, a JPEG candidate at the SAME
            // target geometry competes with the format-preserving Flate
            // downsample and the smaller payload wins (the shared
            // never-larger guard below still decides against the original).
            // The line-art content guard applies here too, evaluated on the
            // SOURCE pixels (see `plan_flate_to_jpeg`): the p12 profiles that
            // failed human review are over-resolution in the source PDF, so
            // they reach this competition rather than the under-threshold
            // branch. Declining the JPEG candidate leaves the lossless
            // downsample to ship — line art then gets exactly the flag-off
            // result instead of a DCT-mottled one.
            //
            // NO COMPOUNDING LOSSES (Phase 7 post-review fix): the geometry
            // change is the LOSSLESS path's decision to make. If the Flate
            // candidate at this target would itself be declined by the shared
            // never-larger guard below — i.e. downsampling did not even pay
            // for itself in the format that preserves every sample — then the
            // resample is not worth doing, and a JPEG candidate must not
            // resurrect it by hiding the resolution loss behind a DCT win.
            // That is how the p7 TKE banners (objs 22-29) ended up carrying
            // BOTH losses in the spike: the flate downsample grew the stream
            // and was rejected, then the JPEG-of-downsampled-pixels shrank it
            // and shipped. `--allow-lossy` is consent to re-encode, not
            // consent to re-litigate a resampling decision the lossless path
            // already declined.
            let lossless = plan_flate(doc, stream, px_w, px_h, target_w, target_h, decoded);
            let lossless_declined = lossless
                .as_ref()
                .is_some_and(|(out, _)| out.len() >= stream.content.len());
            let lossy = if options.allow_lossy_reencode && !lossless_declined {
                plan_flate_to_jpeg(doc, stream, options, px_w, px_h, target_w, target_h)
            } else {
                None
            };
            match (lossless, lossy) {
                (Some((flate_out, parms)), Some(jpeg_out)) => {
                    if jpeg_out.len() < flate_out.len() {
                        (jpeg_out, DictUpdate::FlateToJpeg)
                    } else {
                        (
                            flate_out,
                            DictUpdate::Flate {
                                decode_parms: parms,
                            },
                        )
                    }
                }
                (Some((flate_out, parms)), None) => (
                    flate_out,
                    DictUpdate::Flate {
                        decode_parms: parms,
                    },
                ),
                (None, Some(jpeg_out)) => (jpeg_out, DictUpdate::FlateToJpeg),
                (None, None) => return None,
            }
        }
        FilterClass::CcittOnly
        | FilterClass::Other
        | FilterClass::JpxOnly
        | FilterClass::Jbig2Only => return None,
    };

    if out.len() >= stream.content.len() {
        return None;
    }

    Some(Replacement {
        id,
        content: out,
        width: target_w as i64,
        height: target_h as i64,
        dict_update,
        smask: None,
    })
}

/// Which pipeline a DCTDecode payload belongs to, decided from its frame
/// header's component count alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum JpegRoute {
    /// 1 or 3 components — the historical gray/RGB pipeline, byte-for-byte
    /// unchanged. An unparseable header also lands here so that streams the
    /// real decoders have always accepted keep being accepted.
    GrayOrRgb,
    /// 4 components — CMYK or YCCK, handled by [`plan_dct_cmyk`].
    Cmyk,
    /// Anything else (2 components, or a frame header claiming 0). Nothing
    /// here knows what those channels mean, so the stream is left untouched
    /// rather than passed to a decoder that would guess.
    Decline,
}

fn jpeg_route(data: &[u8]) -> JpegRoute {
    match jpeg_component_count(data) {
        Some(4) => JpegRoute::Cmyk,
        Some(1) | Some(3) | None => JpegRoute::GrayOrRgb,
        Some(_) => JpegRoute::Decline,
    }
}

/// Mean-absolute-difference ceiling for the D-M1 decode-back verification.
/// Deliberately loose: a JPEG requantization is lossy by design, so this gate
/// catches catastrophes (wrong component mix, stale/scrambled payloads,
/// shifted geometry), never ordinary quality loss — q78 round trips land at
/// single-digit MAD on document-like content.
const DECODE_BACK_MAX_MAD: f64 = 96.0;

/// Decode a JPEG at (at least) the requested target geometry: mozjpeg's
/// DCT-scaled path first (never materializing the full image when a smaller
/// scale covers the target), falling back to a full decode for color spaces
/// the scaled path declines (CMYK/YCCK) or streams libjpeg refuses. Returns
/// `(image, is_grayscale)`, or `None` on any decode doubt.
///
/// This is the ONLY place the full-decode fallback lives, so the
/// decompression-bomb budget below is applied once for every caller. The
/// fallback is the dangerous half: unlike the scaled path it is bounded by
/// nothing but the frame header, so a tiny crafted stream that libjpeg-turbo
/// refuses and `jpeg-decoder` accepts would allocate gigabytes — an OOM abort,
/// which is a process kill that `catch_unwind` cannot contain.
fn decode_jpeg(data: &[u8], target_w: u32, target_h: u32) -> Option<(DynamicImage, bool)> {
    if !limits::jpeg_affordable(data) {
        return None;
    }
    if let Some(decoded) = decode_jpeg_scaled(data, target_w, target_h) {
        return Some(decoded);
    }
    // libjpeg refused the stream. Before handing the same bytes to a more
    // permissive decoder, price the allocation it would make from the frame
    // header alone. An unreadable header declines: without dimensions there is
    // no ceiling to check, and "we cannot tell" is the decline case
    // everywhere else in this crate.
    let frame = jpeg_frame_info(data)?;
    if !jpeg_decode_within_budget(frame.width, frame.height, frame.components) {
        return None;
    }
    let decoded = image::load_from_memory_with_format(data, ImageFormat::Jpeg).ok()?;
    let is_gray = matches!(
        decoded,
        DynamicImage::ImageLuma8(_) | DynamicImage::ImageLuma16(_)
    );
    Some((decoded, is_gray))
}

/// True when a raster of `width * height * channels` bytes is small enough to
/// materialize. Mirrors [`MAX_FLATE_PIXEL_BYTES`] — the same 256 MiB ceiling
/// the Flate path applies before inflating, for the same reason, and shared by
/// every decoder that allocates from numbers a file told it (JPEG frame
/// headers, JPEG2000 codestream headers).
///
/// Overflowing the multiplication is itself a decline: a raster whose size
/// does not fit in a u64 is not one we are going to decode.
fn raster_within_budget(width: u64, height: u64, channels: u64) -> bool {
    width
        .checked_mul(height)
        .and_then(|px| px.checked_mul(channels))
        .is_some_and(|bytes| bytes <= MAX_FLATE_PIXEL_BYTES)
}

/// [`raster_within_budget`] for a JPEG frame header.
///
/// A zero component count is priced as 4 (the widest this crate ever decodes)
/// rather than as free: a frame header claiming zero components is already
/// nonsense, and pricing it at zero would wave it straight through.
fn jpeg_decode_within_budget(width: u16, height: u16, components: u8) -> bool {
    let channels = if components == 0 {
        4u64
    } else {
        u64::from(components)
    };
    raster_within_budget(u64::from(width), u64::from(height), channels)
}

/// Phase 5 D-M1: dimension-preserving JPEG requantization for a base image
/// carrying an eligible `/SMask`. The base is decoded at its OWN dimensions
/// (never resized → soft-mask alignment untouched by construction), re-encoded
/// at `OptimizeOptions::jpeg_quality`, and the candidate payload must pass a
/// decode-back verification before it is returned. Any doubt — decode failure,
/// lying stream geometry, or a divergent decode-back — returns `None`.
fn plan_dct_requant(
    stream: &lopdf::Stream,
    options: OptimizeOptions,
    px_w: u32,
    px_h: u32,
) -> Option<Vec<u8>> {
    let quality = options.jpeg_quality.clamp(1, 100);

    match jpeg_route(&stream.content) {
        // CMYK/YCCK: the same dimension-preserving contract, enforced inside
        // `plan_dct_cmyk` by its exact-source-geometry mode. It carries the
        // decode-back verification and the quantization-table idempotence
        // guard too, so this branch is complete as written.
        JpegRoute::Cmyk => return plan_dct_cmyk(stream, quality, px_w, px_h, true),
        JpegRoute::Decline => return None,
        // libjpeg paints what a truncated file lacks grey; readers differ.
        JpegRoute::GrayOrRgb if !cmyk::ends_with_eoi(&stream.content) => return None,
        JpegRoute::GrayOrRgb => {}
    }

    // Full decode: same path as the resize pipeline, with the target set to
    // the stream's own geometry (libjpeg then picks the unscaled 8/8 DCT
    // size), so the ordinary decoding machinery is reused as-is.
    let (img, is_gray) = decode_jpeg(&stream.content, px_w, px_h)?;

    // Dimension-preserving contract: the decoded pixel buffer must be EXACTLY
    // the declared geometry. If /Width//Height lie, any re-declaration or
    // implied scale would break mask alignment — fail-safe skip.
    if img.width() != px_w || img.height() != px_h {
        return None;
    }

    // Reference pixels are captured BEFORE the buffer is moved into the
    // encoder; the decode-back verification below compares against these.
    let reference_pixels = if is_gray {
        img.to_luma8().into_raw()
    } else {
        img.to_rgb8().into_raw()
    };

    let out = encode_jpeg(img, is_gray, quality)?;
    #[cfg(test)]
    let out = tests::faulty("dct", out);

    // Exact idempotence guard (Phase 7 measurement): if the source's
    // quantization tables are byte-identical to the candidate's, the payload
    // is ALREADY at the configured quality and this "requantization" is pure
    // generation-loss churn. The 5% rule alone does not converge here —
    // mozjpeg's trellis quantization keeps shaving 5-10% per pass on
    // graphics-heavy content it encoded itself (measured on the NASA corpus
    // once Flate→JPEG conversions started producing our own q78 payloads).
    // Table equality is the exact version of what the 5% rule approximates.
    if let (Some(src_tables), Some(out_tables)) =
        (jpeg_quant_tables(&stream.content), jpeg_quant_tables(&out))
    {
        if src_tables == out_tables {
            return None;
        }
    }

    // Decode-back verification of the re-encoded base (hard rule): re-decoding
    // the candidate must reproduce the same geometry, channel count, and
    // nearby pixels before it is allowed to replace the original bytes.
    if !decode_back_matches(
        &out,
        &reference_pixels,
        is_gray,
        px_w,
        px_h,
        DECODE_BACK_MAX_MAD,
    ) {
        return None;
    }
    Some(out)
}

/// The concatenated payloads of a JPEG stream's DQT (quantization table)
/// segments, in file order, up to the start-of-scan marker. Two JPEGs with
/// identical output from this function were quantized with the same tables —
/// i.e. they are at the same quality setting. Returns `None` on any parse
/// doubt (callers must then not draw conclusions either way).
fn jpeg_quant_tables(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 2 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 2usize;
    while i + 2 <= data.len() {
        if data[i] != 0xFF {
            return None;
        }
        let marker = data[i + 1];
        match marker {
            // Fill bytes before a marker.
            0xFF => {
                i += 1;
                continue;
            }
            // Standalone markers (no length field).
            0x01 | 0xD0..=0xD7 => {
                i += 2;
                continue;
            }
            // Start of scan: every table segment has been seen.
            0xDA => return Some(out),
            _ => {}
        }
        if i + 4 > data.len() {
            return None;
        }
        let len = ((data[i + 2] as usize) << 8) | data[i + 3] as usize;
        if len < 2 || i + 2 + len > data.len() {
            return None;
        }
        if marker == 0xDB {
            out.extend_from_slice(&data[i + 4..i + 2 + len]);
        }
        i += 2 + len;
    }
    None
}

/// The dimension-preserving requantization as a full `Replacement`, shared by
/// D-M1 (masked bases, shared or not) and P-M2 (unmasked under-threshold
/// JPEGs): re-encode at the configured quality via `plan_dct_requant`, then
/// apply the 5% minimum-savings guard (the idempotence note in
/// `plan_replacement` — generation-loss churn lands under 5% and is declined,
/// genuine first-time requants of scanner-quality payloads save far more).
fn plan_requant_replacement(
    stream: &lopdf::Stream,
    options: OptimizeOptions,
    id: ObjectId,
    px_w: u32,
    px_h: u32,
) -> Option<Replacement> {
    let out = plan_dct_requant(stream, options, px_w, px_h)?;
    if out.len() * 100 >= stream.content.len() * 95 {
        return None;
    }
    Some(Replacement {
        id,
        content: out,
        width: px_w as i64,
        height: px_h as i64,
        dict_update: DictUpdate::Dct,
        smask: None,
    })
}

/// True if re-decoding `out` reproduces the reference's geometry, channel
/// count, and pixels (mean absolute difference ≤ `max_mad`).
fn decode_back_matches(
    out: &[u8],
    reference_pixels: &[u8],
    reference_is_gray: bool,
    w: u32,
    h: u32,
    max_mad: f64,
) -> bool {
    let Some((decoded, is_gray)) = decode_jpeg(out, w, h) else {
        return false;
    };
    if is_gray != reference_is_gray {
        return false;
    }
    let actual = if is_gray {
        decoded.to_luma8().into_raw()
    } else {
        decoded.to_rgb8().into_raw()
    };
    if actual.len() != reference_pixels.len() {
        return false;
    }
    let sad: u64 = reference_pixels
        .iter()
        .zip(&actual)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    sad as f64 / reference_pixels.len() as f64 <= max_mad
}

/// Phase 5 D-M2. Overhead allowance for the combined-size guard, covering the
/// dict tokens the mask replacement writes beyond the stream bytes themselves
/// (`/Width`, `/Height`, the scalar `/Filter /FlateDecode` line). The real
/// delta is usually negative — a stale `/DecodeParms` (a multi-hundred-byte
/// dict) is dropped — so this fixed positive allowance is deliberately
/// conservative.
const MASK_DICT_OVERHEAD: usize = 64;

/// The D-M2 base half: decode (DCT-scaled when possible), resize to the EXACT
/// target geometry with the same Lanczos3 kernel the unmasked path uses,
/// re-encode as JPEG, and decode-back-verify the candidate against the exact
/// resized pixels (geometry + channel count + MAD ceiling) — the same MAD-based
/// check D-M1 applies to its requantized payloads.
fn plan_dct_resize_verified(
    stream: &lopdf::Stream,
    options: OptimizeOptions,
    target_w: u32,
    target_h: u32,
) -> Option<Vec<u8>> {
    let quality = options.jpeg_quality.clamp(1, 100);
    match jpeg_route(&stream.content) {
        // A CMYK base under an /SMask: the mask half is an independent
        // single-channel stream, so the pair only needs the base to land on
        // the same target geometry — which `plan_dct_cmyk` guarantees, along
        // with the decode-back verification this function is named for.
        JpegRoute::Cmyk => return plan_dct_cmyk(stream, quality, target_w, target_h, false),
        JpegRoute::Decline => return None,
        // libjpeg paints what a truncated file lacks grey; readers differ.
        JpegRoute::GrayOrRgb if !cmyk::ends_with_eoi(&stream.content) => return None,
        JpegRoute::GrayOrRgb => {}
    }
    let (decoded, is_gray) = decode_jpeg(&stream.content, target_w, target_h)?;
    let resized = decoded.resize_exact(target_w, target_h, image::imageops::FilterType::Lanczos3);
    // Reference pixels are the exact buffer handed to the encoder; the
    // decode-back below must reproduce its geometry, channel count and nearby
    // pixels from the re-encoded JPEG.
    let reference = if is_gray {
        resized.to_luma8().into_raw()
    } else {
        resized.to_rgb8().into_raw()
    };
    let out = encode_jpeg(resized, is_gray, quality)?;
    if !decode_back_matches(
        &out,
        &reference,
        is_gray,
        target_w,
        target_h,
        DECODE_BACK_MAX_MAD,
    ) {
        return None;
    }
    Some(out)
}

/// The D-M2 mask half: decode the `/SMask` stream — the payload may be JPEG OR
/// FlateDecode — resample gray samples to the BASE's exact target geometry
/// (the core invariant: base and mask must end at identical width/height), and
/// re-encode as plain FlateDecode 8-bit DeviceGray rows (zlib of packed rows,
/// no predictor). Returns `None` on any doubt: a mask that refuses to decode
/// as single-channel gray, a non-identity `/Decode`, lying geometry, or a
/// candidate that fails its own decode-back.
fn plan_mask_resample(
    doc: &Document,
    mask_stream: &lopdf::Stream,
    geom: PairGeometry,
) -> Option<Vec<u8>> {
    let PairGeometry {
        px_w,
        px_h,
        target_w,
        target_h,
    } = geom;
    let dict = &mask_stream.dict;
    // A non-identity `/Decode` would remap samples after decoding; the
    // exact-byte verification below assumes identity.
    if dict.get(b"Decode").is_ok() {
        return None;
    }
    let filter = dict.get(b"Filter").ok()?;
    let class = classify_filter(doc, filter);
    let mask_img = match class {
        FilterClass::DctOnly => {
            if !cmyk::ends_with_eoi(&mask_stream.content) {
                return None;
            }
            let (decoded, is_gray) = decode_jpeg(&mask_stream.content, target_w, target_h)?;
            // A soft mask is a one-component image; a non-gray payload behind
            // the DeviceGray declaration is a mismatch — skip the whole pair.
            if !is_gray {
                return None;
            }
            decoded
        }
        FilterClass::FlateOnly => {
            // The rows below are read at the base's geometry; a mask of
            // another shape can hold just as many samples.
            if flate_channels(doc, dict)? != 1 || !has_dimensions(doc, dict, px_w, px_h) {
                return None;
            }
            let encoding = flate_encoding(dict, 1, px_w)?;
            let expected = u64::from(px_w) * u64::from(px_h);
            if expected > MAX_FLATE_PIXEL_BYTES {
                return None;
            }
            let decoded = match encoding {
                FlateEncoding::Plain => inflate_capped(&mask_stream.content, expected as usize)?,
                FlateEncoding::PngPredictor => {
                    let filtered_len = (px_w as usize + 1) * px_h as usize;
                    let inflated = inflate_capped(&mask_stream.content, filtered_len)?;
                    if inflated.len() != filtered_len {
                        return None;
                    }
                    png_defilter(&inflated, 1, px_w as usize)?
                }
            };
            if decoded.len() as u64 != expected {
                return None;
            }
            DynamicImage::ImageLuma8(image::GrayImage::from_raw(px_w, px_h, decoded)?)
        }
        FilterClass::CcittOnly
        | FilterClass::Other
        | FilterClass::JpxOnly
        | FilterClass::Jbig2Only => return None,
    };

    // Bilinear on gray (plan §D-M2), to the base's exact target geometry.
    let resized = mask_img.resize_exact(target_w, target_h, image::imageops::FilterType::Triangle);
    let raw = resized.into_luma8().into_raw();
    let out = deflate_level9(&raw)?;
    #[cfg(test)]
    let out = tests::faulty("mask", out);

    // Mask decode-back verification (hard rule): the candidate must inflate
    // back to EXACTLY target_w*target_h gray samples, byte-identical to the
    // planned raster. Flate is lossless, so equality must be exact.
    let back = inflate_capped(&out, raw.len())?;
    if back != raw {
        return None;
    }
    Some(out)
}

/// The four numbers every coupled base+`/SMask` plan carries: the pair's
/// stored pixel dimensions and the geometry both halves are resampled to.
/// They only ever travel together — the whole point of D-M2/D-M3 is that base
/// and mask land on identical pixel grids — so they move as one value rather
/// than as four positional `u32`s that a call site could transpose.
#[derive(Debug, Clone, Copy)]
struct PairGeometry {
    px_w: u32,
    px_h: u32,
    target_w: u32,
    target_h: u32,
}

/// The combined never-larger / 5%-minimum-savings guard shared by D-M2 and
/// D-M3, evaluated over the pair rather than either stream alone.
///
/// The 5% floor is the D-M1 philosophy ported to the pair: a genuine first
/// pass saves far more, while a second pass over an already-optimized pair
/// lands under 5% and is declined (downsampling to a fixed DPI is naturally
/// idempotent anyway — the `target_* >= px_*` half of `over_resolution`
/// declines before either planner is reached). It also enforces strict-shrink
/// atomicity: the candidate must beat the pair's original size by the full 5%
/// before both streams are replaced.
///
/// `true` means "declined", so the two call sites read the same way as the
/// no-compounding-losses predicate D-M3 builds on top of it.
fn pair_savings_declined(
    base_original: usize,
    mask_original: usize,
    base_candidate: usize,
    mask_candidate: usize,
) -> bool {
    let combined_original = base_original + mask_original;
    let combined_candidate = base_candidate + mask_candidate + MASK_DICT_OVERHEAD;
    combined_candidate * 100 >= combined_original * 95
}

/// Phase 5 D-M2: coupled downsampling of an over-resolution JPEG base and its
/// eligible `/SMask`. Both streams are planned together — and carried by the
/// single returned `Replacement` so the apply pass replaces them together.
/// Any doubt on either side, or a COMBINED size that fails the never-larger /
/// 5% idempotence guard, returns `None` and the whole pair stays untouched.
fn plan_smask_pair_downsample(
    doc: &Document,
    id: ObjectId,
    mask_id: ObjectId,
    base_stream: &lopdf::Stream,
    geom: PairGeometry,
    options: OptimizeOptions,
) -> Option<Replacement> {
    let PairGeometry {
        target_w, target_h, ..
    } = geom;

    // Base: JPEG at the target geometry with the existing MAD decode-back.
    let base_out = plan_dct_resize_verified(base_stream, options, target_w, target_h)?;

    // Mask: decode (JPEG or Flate) + resample to the SAME geometry + Flate
    // re-encode, verified by its own decode-back.
    let mask_stream = doc.get_object(mask_id).ok()?.as_stream().ok()?;
    let mask_out = plan_mask_resample(doc, mask_stream, geom)?;

    // ATOMICITY + idempotence, evaluated over the COMBINED pair.
    if pair_savings_declined(
        base_stream.content.len(),
        mask_stream.content.len(),
        base_out.len(),
        mask_out.len(),
    ) {
        return None;
    }

    Some(Replacement {
        id,
        content: base_out,
        width: target_w as i64,
        height: target_h as i64,
        dict_update: DictUpdate::Dct, // base keeps its existing form (/Filter, /ColorSpace, ...)
        smask: Some(MaskReplacement {
            mask_id,
            content: mask_out,
            width: target_w as i64,
            height: target_h as i64,
        }),
    })
}

/// Phase 5 D-M3: coupled downsampling of an over-resolution FlateDecode base
/// and its eligible `/SMask` — the same atomicity structure as the D-M2 JPEG
/// pair, with the base going through the format-preserving Flate→Flate path
/// (`plan_flate`: same `/ColorSpace`, predictor handling unchanged) instead of
/// a JPEG re-encode. Both streams are planned together and carried by the
/// single returned `Replacement` so the apply pass replaces them together.
/// Any doubt on either side, or a COMBINED size that fails the never-larger /
/// 5% minimum-savings guard, returns `None` and the whole pair stays untouched.
///
/// Phase 7 (Option B): under `allow_lossy_reencode` the base additionally gets
/// a JPEG competitor at the SAME target geometry, mirroring the unmasked
/// over-resolution competition in `plan_replacement`. The mask half is
/// unchanged either way — it is still the losslessly resampled
/// `plan_mask_resample` raster at the base's target geometry — so base and
/// mask land on identical pixel grids whichever base candidate wins.
///
/// SHARED-MASK REASONING (P-M1 line): a target-geometry JPEG competitor sits
/// squarely on the RESIZE side of the requant-safe / resize-blocked split. It
/// does not widen the pair's mask exposure by one byte — the mask is resampled
/// here regardless of which base candidate wins, so this whole function is
/// already gated on `SmaskUse::Resize` eligibility in `plan_replacement` and a
/// shared mask never reaches it at all. The competitor changes only the base
/// stream's ENCODING, and every base that reaches it was already going to be
/// resampled losslessly. Nothing about the shared-mask refcount guard moves.
///
/// This is also what restores one-pass idempotence for masked Flate pairs:
/// before the competitor existed, pass 1 downsampled the pair to Flate-at-
/// target and pass 2 then saw an at-target masked *Flate* base and converted it
/// through `plan_flate_lossy_requant_replacement`, splitting one harvest across
/// two passes. With the competitor, the conversion happens in pass 1 and the
/// pass-2 base is DCTDecode at target geometry — not over-resolution, so it
/// takes only the D-M1 requant, which its own 5% guard declines. Pinned by
/// `smask_flate_lossy_pair_is_idempotent_in_one_pass`.
fn plan_flate_smask_pair_downsample(
    doc: &Document,
    id: ObjectId,
    mask_id: ObjectId,
    base_stream: &lopdf::Stream,
    geom: PairGeometry,
    options: OptimizeOptions,
) -> Option<Replacement> {
    let PairGeometry {
        px_w,
        px_h,
        target_w,
        target_h,
    } = geom;

    // Base: the exact eligibility gates and re-encode variants of the unmasked
    // Flate route (8bpc only, no /Decode, capped inflate + exact length check,
    // plain-vs-Up-predictor output selection). Flate is lossless; the
    // exact decode-back lives in `encode_flate_raster`.
    let (base_out, decode_parms) =
        plan_flate(doc, base_stream, px_w, px_h, target_w, target_h, None)?;

    // Mask: decode (JPEG or Flate) + resample to the SAME geometry + Flate
    // re-encode, verified by its own exact decode-back.
    let mask_stream = doc.get_object(mask_id).ok()?.as_stream().ok()?;
    let mask_out = plan_mask_resample(doc, mask_stream, geom)?;

    // NO COMPOUNDING LOSSES, the pair's form of the unmasked rule: the geometry
    // change is the LOSSLESS path's decision. If the fully lossless pair
    // candidate would itself be declined by the combined guard below — the
    // resample did not pay for itself in the format that preserves every sample
    // — then a JPEG base must not resurrect it by hiding the resolution loss
    // behind a DCT win. The predicate is the exact guard the pair is judged by,
    // so "declined" means the same thing on both sides.
    let lossless_declined = pair_savings_declined(
        base_stream.content.len(),
        mask_stream.content.len(),
        base_out.len(),
        mask_out.len(),
    );
    let lossy = if options.allow_lossy_reencode && !lossless_declined {
        // The line-art content guard lives inside `plan_flate_to_jpeg` and is
        // evaluated on the decoded SOURCE pixels; declining there just leaves
        // the lossless downsample to ship, i.e. exactly the flag-off pair.
        plan_flate_to_jpeg(doc, base_stream, options, px_w, px_h, target_w, target_h)
    } else {
        None
    };

    // Smaller base wins. The mask half is byte-for-byte the same either way, so
    // comparing the base candidates alone is the same comparison as comparing
    // the two combined pairs.
    let (content, dict_update) = match lossy {
        Some(jpeg_out) if jpeg_out.len() < base_out.len() => (jpeg_out, DictUpdate::FlateToJpeg),
        _ => (base_out, DictUpdate::Flate { decode_parms }),
    };

    // ATOMICITY + idempotence over the COMBINED pair — the same guard, re-run
    // against whichever base candidate won.
    if pair_savings_declined(
        base_stream.content.len(),
        mask_stream.content.len(),
        content.len(),
        mask_out.len(),
    ) {
        return None;
    }

    Some(Replacement {
        id,
        content,
        width: target_w as i64,
        height: target_h as i64,
        dict_update,
        smask: Some(MaskReplacement {
            mask_id,
            content: mask_out,
            width: target_w as i64,
            height: target_h as i64,
        }),
    })
}

/// An 8-bit FlateDecode `/Indexed` image decoded through its palette — the
/// only shape [`plan_indexed_smask_pair_downsample`] accepts.
pub(crate) struct IndexedImage {
    /// The base color space exactly as the `/Indexed` array names it (a name,
    /// a reference, or a direct `[/ICCBased ...]` array) — written verbatim
    /// as `/ColorSpace` when the expanded raster ships.
    base: Object,
    /// Components per base color: 1 or 3 (the [`colorspace_channels`] set).
    pub(crate) channels: usize,
    /// `(hival + 1) * channels` bytes: entry `i` is `palette[i*channels..]`.
    palette: Vec<u8>,
    /// Palette-expanded pixels at the stored geometry.
    pub(crate) expanded: DynamicImage,
}

/// Decode an `/Indexed` FlateDecode image and expand it through its palette
/// into the base color space. Every gate declines on doubt (image untouched):
///
/// - exactly 8 bits per index (1/2/4-bit index packing is out of scope), no
///   `/Decode` (a remapped index range would change which entry each sample
///   selects);
/// - `[/Indexed base hival lookup]`, `hival` in 0..=255, a base space from
///   the [`colorspace_channels`] set (DeviceGray, DeviceRGB, ICCBased N=1/3
///   — Separation, DeviceN, Lab, CalRGB, CMYK, nested Indexed all decline);
/// - a lookup table that is a string or an unfiltered/plain-Flate stream
///   holding at least `(hival + 1) * channels` bytes (only that prefix is
///   used, as viewers do);
/// - every index `<= hival` (out-of-range indices have no defined color).
///
/// Why expansion is EXACT for the accepted bases (PDF 32000-1 §8.6.6.3 and
/// §8.9.5.2): a lookup byte `b` denotes the base component value
/// `Rmin + b * (Rmax - Rmin) / 255`, and an 8-bit image sample `b` in the
/// base space with no `/Decode` denotes the same value under the default
/// decode array `[Rmin Rmax]` — `[0 1]` for DeviceGray/RGB and the profile's
/// `/Range` for ICCBased. So the expanded raster, tagged with the base space,
/// paints exactly the colors the indexed image paints.
pub(crate) fn decode_indexed_flate_image(
    doc: &Document,
    stream: &lopdf::Stream,
    px_w: u32,
    px_h: u32,
) -> Option<IndexedImage> {
    let dict = &stream.dict;
    let bpc = dict
        .get(b"BitsPerComponent")
        .ok()
        .map(|o| resolve(doc, o))
        .and_then(|o| o.as_i64().ok())?;
    if bpc != 8 || dict.get(b"Decode").is_ok() {
        return None;
    }
    let Object::Array(items) = resolve(doc, dict.get(b"ColorSpace").ok()?) else {
        return None;
    };
    let [family, base, hival, lookup] = items.as_slice() else {
        return None;
    };
    if !matches!(resolve(doc, family), Object::Name(n) if n == b"Indexed" || n == b"I") {
        return None;
    }
    let channels = colorspace_channels(doc, base)?;
    let hival = resolve(doc, hival).as_i64().ok()?;
    if !(0..=255).contains(&hival) {
        return None;
    }
    let entries = hival as usize + 1;
    let table_len = entries * channels;
    // Only the `table_len` prefix is ever read, so only that much is copied.
    let palette: Vec<u8> = match resolve(doc, lookup) {
        Object::String(bytes, _) => bytes.get(..table_len)?.to_vec(),
        Object::Stream(s) => match s.dict.get(b"Filter") {
            Err(_) if s.dict.get(b"DecodeParms").is_err() => s.content.get(..table_len)?.to_vec(),
            Ok(f)
                if classify_filter(doc, f) == FilterClass::FlateOnly
                    && s.dict.get(b"DecodeParms").is_err() =>
            {
                // A palette is at most 256 x 3 bytes; anything that inflates
                // further is not a lookup table we understand.
                inflate_capped(&s.content, 256 * 4)?
                    .get(..table_len)?
                    .to_vec()
            }
            _ => return None,
        },
        _ => return None,
    };

    // The expanded raster is `channels` times the index raster; budget it.
    if !raster_within_budget(u64::from(px_w), u64::from(px_h), channels as u64) {
        return None;
    }
    let indices = inflate_image_samples(stream, 1, px_w, px_h)?;
    if indices.iter().any(|&i| usize::from(i) >= entries) {
        return None;
    }
    let expanded_raw: Vec<u8> = indices
        .iter()
        .flat_map(|&i| {
            let start = usize::from(i) * channels;
            palette[start..start + channels].iter().copied()
        })
        .collect();
    let expanded = if channels == 3 {
        DynamicImage::ImageRgb8(image::RgbImage::from_raw(px_w, px_h, expanded_raw)?)
    } else {
        DynamicImage::ImageLuma8(image::GrayImage::from_raw(px_w, px_h, expanded_raw)?)
    };
    Some(IndexedImage {
        base: base.clone(),
        channels,
        palette,
        expanded,
    })
}

/// Map every pixel of a base-space raster back to a palette index — `None`
/// unless EVERY pixel is exactly some palette entry. A resampled raster
/// re-indexes losslessly only when the resampler produced no new colors (flat
/// regions, single-color palettes); then the index raster paints exactly the
/// same pixels as the expanded one at a third of the samples.
fn reindex_raster(raw: &[u8], palette: &[u8], channels: usize) -> Option<Vec<u8>> {
    let mut lookup: HashMap<&[u8], u8> = HashMap::new();
    for (i, entry) in palette.chunks_exact(channels).enumerate() {
        // First occurrence wins; duplicate entries are the same color.
        lookup.entry(entry).or_insert(u8::try_from(i).ok()?);
    }
    raw.chunks_exact(channels)
        .map(|px| lookup.get(px).copied())
        .collect()
}

/// D-M4: the D-M3 coupled downsample for an `/Indexed` FlateDecode base.
/// Palette indices are never interpolated (that invents wrong colors): the
/// base is expanded through its palette into the base color space
/// ([`decode_indexed_flate_image`] — exact for every accepted base), resampled
/// with the same Lanczos3 kernel as [`plan_flate`], and shipped as whichever
/// verified candidate is smallest:
///
/// - the resampled raster re-indexed into the ORIGINAL palette, `/ColorSpace`
///   unchanged — only possible when every resampled pixel is exactly a
///   palette entry ([`reindex_raster`]);
/// - the resampled raster itself, `/ColorSpace` rewritten to the base space;
/// - under `allow_lossy_reencode`, a JPEG of the same raster (the D-M3
///   Option B competitor, same no-compounding-losses gate).
///
/// The mask half is the unchanged [`plan_mask_resample`] raster at the same
/// target geometry, and the pair is judged by the same combined
/// [`pair_savings_declined`] guard as every other coupled downsample.
///
/// Text drawn as an image — one flat ink color whose letter shapes live in
/// the `/SMask` ([`mask_carries_flat_ink`]) — is left at full resolution:
/// resampling the mask would soften the glyphs next to real text.
fn plan_indexed_smask_pair_downsample(
    doc: &Document,
    id: ObjectId,
    mask_id: ObjectId,
    base_stream: &lopdf::Stream,
    geom: PairGeometry,
    options: OptimizeOptions,
) -> Option<Replacement> {
    let PairGeometry {
        px_w,
        px_h,
        target_w,
        target_h,
    } = geom;
    let indexed = decode_indexed_flate_image(doc, base_stream, px_w, px_h)?;
    let channels = indexed.channels;
    // The mask is read at the base's geometry, as `plan_mask_resample` reads
    // it; a mask that cannot be read that way leaves the pair untouched.
    let mask_stream = doc.get_object(mask_id).ok()?.as_stream().ok()?;
    if !has_dimensions(doc, &mask_stream.dict, px_w, px_h) {
        return None;
    }
    let mask_px = inflate_image_samples(mask_stream, 1, px_w, px_h)?;
    if mask_carries_flat_ink(indexed.expanded.as_bytes(), channels, &mask_px, px_w, px_h) {
        return None;
    }
    let resized =
        indexed
            .expanded
            .resize_exact(target_w, target_h, image::imageops::FilterType::Lanczos3);
    let raw = if channels == 3 {
        resized.into_rgb8().into_raw()
    } else {
        resized.into_luma8().into_raw()
    };

    // Candidate 1: the base-space raster, decode-back verified (inside
    // `encode_flate_raster`).
    let (expanded_out, expanded_parms) = encode_flate_raster(&raw, target_w, channels)?;
    let mut best = (
        expanded_out,
        DictUpdate::IndexedToFlate {
            decode_parms: expanded_parms,
            colorspace: indexed.base.clone(),
        },
    );

    // Candidate 2: exact re-indexing into the original palette. Verified by
    // decoding the index payload AND expanding it back to the base raster.
    if let Some(indices) = reindex_raster(&raw, &indexed.palette, channels) {
        if let Some((idx_out, idx_parms)) = encode_flate_raster(&indices, target_w, 1) {
            let expands_back = indices
                .iter()
                .flat_map(|&i| {
                    let start = usize::from(i) * channels;
                    indexed.palette[start..start + channels].iter().copied()
                })
                .eq(raw.iter().copied());
            if expands_back && idx_out.len() < best.0.len() {
                best = (
                    idx_out,
                    DictUpdate::Flate {
                        decode_parms: idx_parms,
                    },
                );
            }
        }
    }

    let mask_out = plan_mask_resample(doc, mask_stream, geom)?;

    // NO COMPOUNDING LOSSES (see `plan_flate_smask_pair_downsample`): the JPEG
    // competitor only runs when the lossless pair already pays for itself.
    let lossless_declined = pair_savings_declined(
        base_stream.content.len(),
        mask_stream.content.len(),
        best.0.len(),
        mask_out.len(),
    );
    if options.allow_lossy_reencode && !lossless_declined {
        if let Some(jpeg_out) = pixels_to_jpeg(
            indexed.expanded,
            channels,
            options,
            (px_w, px_h),
            (target_w, target_h),
        ) {
            if jpeg_out.len() < best.0.len() {
                best = (
                    jpeg_out,
                    DictUpdate::IndexedToJpeg {
                        colorspace: indexed.base,
                    },
                );
            }
        }
    }

    let (content, dict_update) = best;
    if pair_savings_declined(
        base_stream.content.len(),
        mask_stream.content.len(),
        content.len(),
        mask_out.len(),
    ) {
        return None;
    }
    Some(Replacement {
        id,
        content,
        width: target_w as i64,
        height: target_h as i64,
        dict_update,
        smask: Some(MaskReplacement {
            mask_id,
            content: mask_out,
            width: target_w as i64,
            height: target_h as i64,
        }),
    })
}

/// True when the image dict's `/ColorSpace` is an `/Indexed` array — the
/// dispatch test for [`plan_indexed_smask_pair_downsample`].
fn is_indexed_image(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    let Ok(cs) = dict.get(b"ColorSpace") else {
        return false;
    };
    let Object::Array(items) = resolve(doc, cs) else {
        return false;
    };
    items
        .first()
        .is_some_and(|f| matches!(resolve(doc, f), Object::Name(n) if n == b"Indexed" || n == b"I"))
}

/// Raw pixel budget above which a Flate image is never decoded: 256 MiB
/// (~9.5k x 9.5k RGB), far above anything legitimately placed on a page.
/// Guards against decompression bombs before any allocation happens.
const MAX_FLATE_PIXEL_BYTES: u64 = 256 * 1024 * 1024;

/// The Flate same-format path: inflate (hard-capped), un-apply any PNG
/// predictor, resize, and re-deflate at level 9 — trying both a PNG
/// Up-predictor variant and a plain no-predictor variant, keeping the smaller
/// ([`encode_flate_raster`]).
/// `/ColorSpace` is never touched, so no artifact-class change is possible.
/// `decoded` is what [`decode_flate_image`] gives for `stream`, if known.
///
/// Every eligibility gate returns `None` (image untouched) on doubt. Decoding
/// is done with our own capped inflate + spec-correct predictor inversion
/// instead of lopdf's `Stream::decompressed_content`, for three reasons
/// verified on lopdf 0.42: its `decode_row` mis-computed the PNG Avg filter
/// (`left + up/2` instead of `(left + up)/2` — silently wrong pixels with the
/// right length; fixed in 0.45), it swallows corrupt-zlib errors and returns
/// partial data as `Ok` (still so in 0.48), and `decompressed_content` has no
/// decompressed-size cap (`decompressed_content_with_limit` is a separate
/// call). The predictor-VALUE gates exist because our own decoder handles
/// only PNG predictors on a direct-dictionary `/DecodeParms`: TIFF Predictor 2
/// and the array form (which lopdf ignored up to 0.44 and 0.45 respectively)
/// stay out of M1 scope entirely.
fn plan_flate(
    doc: &Document,
    stream: &lopdf::Stream,
    px_w: u32,
    px_h: u32,
    target_w: u32,
    target_h: u32,
    decoded: Option<DynamicImage>,
) -> Option<(Vec<u8>, Option<lopdf::Dictionary>)> {
    let (img, channels) = match decoded {
        Some(img) => {
            let channels = usize::from(img.color().channel_count());
            (img, channels)
        }
        None => decode_flate_image(doc, stream, px_w, px_h)?,
    };
    let resized = img.resize_exact(target_w, target_h, image::imageops::FilterType::Lanczos3);
    let raw = if channels == 3 {
        resized.into_rgb8().into_raw()
    } else {
        resized.into_luma8().into_raw()
    };
    encode_flate_raster(&raw, target_w, channels)
}

/// Serialized cost charged to a PNG-predicted Flate image for the
/// `/DecodeParms` dict it forces into the image dictionary (~70 bytes for
/// `/Predictor 15 /Colors n /BitsPerComponent 8 /Columns w`). Every
/// predictor-vs-plain comparison in the crate charges exactly this.
const PARMS_OVERHEAD: usize = 70;

/// The PNG filters the final row-filter pass ([`refilter_flate_images`])
/// tries beside plain rows: Sub, Up, Avg, Paeth.
const REFILTER_TAGS: &[u8] = &[
    PNG_FILTERS[1],
    PNG_FILTERS[2],
    PNG_FILTERS[3],
    PNG_FILTERS[4],
];

/// The PNG filter the image PLANNERS try beside plain rows: Up only. Planner
/// output feeds never-larger guards that decide whether an image is
/// downsampled at all, so a better encoder there would flip decisions (on the
/// NASA reference, five images that were kept would be downsampled) — a
/// pixel change, not a lossless one. The planners keep this choice; the final
/// row-filter pass then re-encodes whatever they shipped under the best
/// filter.
const PLANNER_TAGS: &[u8] = &[PNG_FILTERS[2]];

/// The smallest zlib-level-9 encoding of an 8-bit raster of
/// `bytes_per_row`-byte rows among plain rows and the uniform PNG filters in
/// `tags` (every row tagged with the same type). A predicted candidate pays
/// [`PARMS_OVERHEAD`] for its `/DecodeParms`, and must be STRICTLY cheaper
/// than every earlier candidate to win, so ties go to plain rows, then the
/// earliest tag: the choice is a pure function of the samples (idempotent on
/// a re-run over its own output).
///
/// Returns the payload and the winning tag (`None` = plain rows). Per-row
/// adaptive filtering was measured at only 6 KB more over the corpus than
/// the uniform choice, and is deliberately not attempted.
fn best_flate_raster(
    raw: &[u8],
    bytes_per_row: usize,
    bytes_per_pixel: usize,
    tags: &[u8],
) -> Option<(Vec<u8>, Option<u8>)> {
    let mut best = (deflate_level9(raw)?, None);
    let mut best_cost = best.0.len();
    for &tag in tags {
        let filtered = png_filter(raw, bytes_per_row, bytes_per_pixel, tag);
        let payload = deflate_level9(&filtered)?;
        let cost = payload.len() + PARMS_OVERHEAD;
        if cost < best_cost {
            best_cost = cost;
            best = (payload, Some(tag));
        }
    }
    Some(best)
}

/// The `/DecodeParms` that describe a [`best_flate_raster`] payload encoded
/// under a PNG filter: `/Predictor 15` (per-row tags, so any tag decodes)
/// with the raster's own geometry.
fn png_decode_parms(channels: usize, width: u32) -> lopdf::Dictionary {
    dictionary! {
        "Predictor" => 15_i64,
        "Colors" => channels as i64,
        "BitsPerComponent" => 8_i64,
        "Columns" => width as i64,
    }
}

/// Deflate an 8-bit raster of `width`-pixel rows two ways — plain rows and
/// PNG Up-filtered rows ([`PLANNER_TAGS`]) — and keep the smaller, the
/// predicted variant paying for the `/DecodeParms` dict it forces into the
/// image dictionary. Returns the payload and the parms it needs (`None` =
/// plain rows). The final row-filter pass later revisits the choice with
/// every PNG filter.
///
/// The winner is decoded back ([`flate_raster_round_trips`]) before it is
/// returned: every caller gets a payload proven to reproduce `raw` exactly,
/// or `None`.
fn encode_flate_raster(
    raw: &[u8],
    width: u32,
    channels: usize,
) -> Option<(Vec<u8>, Option<lopdf::Dictionary>)> {
    let bytes_per_row = (width as usize).checked_mul(channels)?;
    let (payload, tag) = best_flate_raster(raw, bytes_per_row, channels, PLANNER_TAGS)?;
    flate_raster_round_trips(&payload, tag.is_some(), raw, width, channels)
        .then(|| (payload, tag.map(|_| png_decode_parms(channels, width))))
}

/// Decode-back for a payload [`encode_flate_raster`] produced: inflate it
/// (capped), undo the PNG predictor (any row tag) when `predicted`, and
/// require the result
/// to equal `raw` byte for byte. Flate is lossless, so anything short of
/// exact equality is a bug and declines the candidate.
fn flate_raster_round_trips(
    out: &[u8],
    predicted: bool,
    raw: &[u8],
    width: u32,
    channels: usize,
) -> bool {
    let bytes_per_row = width as usize * channels;
    if bytes_per_row == 0 || !raw.len().is_multiple_of(bytes_per_row) {
        return false;
    }
    let rows = raw.len() / bytes_per_row;
    let decoded = if predicted {
        let Some(filtered) = inflate_capped(out, (bytes_per_row + 1) * rows) else {
            return false;
        };
        png_defilter(&filtered, channels, bytes_per_row)
    } else {
        inflate_capped(out, raw.len())
    };
    decoded.is_some_and(|d| d == raw)
}

/// One planned RGB→Gray collapse: the gray payload plus the predictor parms
/// it was encoded under (`None` = plain rows). Applied by `try_optimize`
/// together with the `/ColorSpace /DeviceGray` rewrite.
struct GrayCollapse {
    id: ObjectId,
    content: Vec<u8>,
    decode_parms: Option<lopdf::Dictionary>,
}

/// Plan every eligible RGB→Gray collapse in parallel (read-only against the
/// document). See [`OptimizeOptions::collapse_gray_images`] for scope; every
/// gate declines on doubt, and a candidate is kept only when the gray stream
/// is strictly smaller than the RGB one it replaces.
fn plan_gray_collapses(doc: &Document) -> Vec<GrayCollapse> {
    let candidates: Vec<(ObjectId, &lopdf::Stream)> = doc
        .objects
        .iter()
        .filter_map(|(&id, obj)| {
            let Object::Stream(stream) = obj else {
                return None;
            };
            let dict = &stream.dict;
            if !matches!(dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                return None;
            }
            // A color-key /Mask is a range over the CURRENT color space's
            // components — collapsing under one would change what it masks.
            if dict.get(b"Mask").is_ok() {
                return None;
            }
            // A soft mask's /Matte is a colour in the image's own space.
            let matte = dict
                .get(b"SMask")
                .ok()
                .and_then(|m| resolve(doc, m).as_stream().ok())
                .is_some_and(|m| m.dict.has(b"Matte"));
            if matte {
                return None;
            }
            // Plain /DeviceRGB only: ICCBased color carries a profile that a
            // /DeviceGray rewrite would silently drop.
            if !matches!(
                dict.get(b"ColorSpace").map(|o| resolve(doc, o)),
                Ok(Object::Name(n)) if n == b"DeviceRGB"
            ) {
                return None;
            }
            let filter = dict.get(b"Filter").ok()?;
            matches!(classify_filter(doc, filter), FilterClass::FlateOnly).then_some((id, stream))
        })
        .collect();

    candidates
        .into_par_iter()
        .filter_map(|(id, stream)| {
            let px_w = u32::try_from(
                resolve(doc, stream.dict.get(b"Width").ok()?)
                    .as_i64()
                    .ok()?,
            )
            .ok()?;
            let px_h = u32::try_from(
                resolve(doc, stream.dict.get(b"Height").ok()?)
                    .as_i64()
                    .ok()?,
            )
            .ok()?;
            // A zero-dimension image has no pixels to collapse (and an empty
            // Flate stream would satisfy every length check below).
            if px_w == 0 || px_h == 0 {
                return None;
            }
            let (img, channels) = decode_flate_image(doc, stream, px_w, px_h)?;
            if channels != 3 {
                return None;
            }
            let rgb = img.into_rgb8().into_raw();
            if rgb
                .as_chunks::<3>()
                .0
                .iter()
                .any(|px| px[0] != px[1] || px[1] != px[2])
            {
                return None;
            }
            let gray: Vec<u8> = rgb.iter().step_by(3).copied().collect();

            // Same encoder choice as `plan_flate` (plain vs Up-filtered rows,
            // the predictor variant paying for the /DecodeParms it forces
            // in), decode-back verified inside `encode_flate_raster`.
            let (content, decode_parms) = encode_flate_raster(&gray, px_w, 1)?;
            (content.len() < stream.content.len()).then_some(GrayCollapse {
                id,
                content,
                decode_parms,
            })
        })
        .collect()
}

/// The shared decode stage of every unmasked-Flate transform: all of
/// `plan_flate`'s eligibility gates (8-bit only, no `/Decode`, handled color
/// space, decodable predictor layout), the decompression-bomb cap, capped
/// inflate + spec-correct PNG defiltering, and the exact decoded-length check.
/// Returns the decoded pixels and the channel count (1 or 3), or `None` on
/// any doubt (image untouched).
fn decode_flate_image(
    doc: &Document,
    stream: &lopdf::Stream,
    px_w: u32,
    px_h: u32,
) -> Option<(DynamicImage, usize)> {
    let dict = &stream.dict;

    // M1 scope: 8-bit only (Indexed/1/2/4/16-bit are skipped, never touched).
    let bpc = dict
        .get(b"BitsPerComponent")
        .ok()
        .map(|o| resolve(doc, o))
        .and_then(|o| o.as_i64().ok())?;
    if bpc != 8 {
        return None;
    }

    // A /Decode array remaps sample values; resizing under a remap is not
    // sample-preserving, so skip.
    if dict.get(b"Decode").is_ok() {
        return None;
    }

    let channels = flate_channels(doc, dict)?;
    let decoded = inflate_image_samples(stream, channels, px_w, px_h)?;

    let img = if channels == 3 {
        DynamicImage::ImageRgb8(image::RgbImage::from_raw(px_w, px_h, decoded)?)
    } else {
        DynamicImage::ImageLuma8(image::GrayImage::from_raw(px_w, px_h, decoded)?)
    };
    Some((img, channels))
}

/// Inflate an 8-bit FlateDecode image's samples: the `/DecodeParms` layout
/// gate, the decompression-bomb guard BEFORE decoding, capped inflate,
/// spec-correct PNG defiltering, and an EXACT length check after — any
/// mismatch (truncated stream, lying dimensions) means the pixel data cannot
/// be trusted. `samples` is the per-pixel sample count (1 for an `/Indexed`
/// index raster).
fn inflate_image_samples(
    stream: &lopdf::Stream,
    samples: usize,
    px_w: u32,
    px_h: u32,
) -> Option<Vec<u8>> {
    let encoding = flate_encoding(&stream.dict, samples, px_w)?;
    let expected = u64::from(px_w) * u64::from(px_h) * samples as u64;
    if expected > MAX_FLATE_PIXEL_BYTES {
        return None;
    }
    let bytes_per_row = px_w as usize * samples;
    let decoded = match encoding {
        FlateEncoding::Plain => inflate_capped(&stream.content, expected as usize)?,
        FlateEncoding::PngPredictor => {
            // Filtered layout: one leading tag byte per row.
            let filtered_len = (bytes_per_row + 1) * px_h as usize;
            let inflated = inflate_capped(&stream.content, filtered_len)?;
            if inflated.len() != filtered_len {
                return None;
            }
            png_defilter(&inflated, samples, bytes_per_row)?
        }
    };
    (decoded.len() as u64 == expected).then_some(decoded)
}

/// Phase 7 spike: the consent-gated lossy Flate→JPEG candidate. Decodes the
/// Flate pixels through the exact same gates as the format-preserving path
/// (`decode_flate_image`), optionally resizes to the target geometry
/// (Lanczos3 — the same kernel every resize path uses; a same-size target is
/// a pure re-encode), JPEG-encodes at `OptimizeOptions::jpeg_quality`
/// preserving the channel count, and decode-back-verifies the candidate
/// against the exact pixels handed to the encoder (geometry + channel count +
/// the D-M1 MAD ceiling). Returns the JPEG bytes, or `None` on any doubt.
/// Only reached when `allow_lossy_reencode` is true; size guards are the
/// caller's.
///
/// The [`looks_like_line_art`] content check runs on every candidate, always
/// against the DECODED SOURCE pixels — never resized ones, where the resampler
/// has already blurred the sharp edges and flat backgrounds the metrics key on.
/// Declining here removes only the JPEG candidate; on the over-resolution path
/// the format-preserving Flate downsample still competes and ships, so line art
/// keeps exactly the flag-off result.
fn plan_flate_to_jpeg(
    doc: &Document,
    stream: &lopdf::Stream,
    options: OptimizeOptions,
    px_w: u32,
    px_h: u32,
    target_w: u32,
    target_h: u32,
) -> Option<Vec<u8>> {
    let (img, channels) = decode_flate_image(doc, stream, px_w, px_h)?;
    pixels_to_jpeg(img, channels, options, (px_w, px_h), (target_w, target_h))
}

/// The pixel half of [`plan_flate_to_jpeg`], shared with the `/Indexed`
/// masked-pair path (which decodes through its palette instead): line-art
/// guard on the SOURCE pixels, optional Lanczos3 resize, JPEG encode, and
/// decode-back verification against the exact encoder input.
fn pixels_to_jpeg(
    img: DynamicImage,
    channels: usize,
    options: OptimizeOptions,
    (px_w, px_h): (u32, u32),
    (target_w, target_h): (u32, u32),
) -> Option<Vec<u8>> {
    let quality = options.jpeg_quality.clamp(1, 100);
    let is_gray = channels == 1;
    let source = if is_gray {
        img.to_luma8().into_raw()
    } else {
        img.to_rgb8().into_raw()
    };
    if looks_like_line_art(&source, channels, px_w, px_h) {
        return None;
    }
    let img = if (target_w, target_h) == (px_w, px_h) {
        img
    } else {
        img.resize_exact(target_w, target_h, image::imageops::FilterType::Lanczos3)
    };
    let reference = if is_gray {
        img.to_luma8().into_raw()
    } else {
        img.to_rgb8().into_raw()
    };
    let out = encode_jpeg(img, is_gray, quality)?;
    if !decode_back_matches(
        &out,
        &reference,
        is_gray,
        target_w,
        target_h,
        DECODE_BACK_MAX_MAD,
    ) {
        return None;
    }
    Some(out)
}

/// The dimension-preserving lossy Flate→JPEG conversion as a full
/// `Replacement` (Phase 7 spike): re-encode at the stream's own geometry,
/// then apply the strict-smaller AND 5% minimum-savings guard — the same
/// arithmetic as `plan_requant_replacement`, and for the same reason: once
/// converted, the payload is a DCTDecode stream whose second-pass requant
/// churn lands under 5% and is declined, keeping repeat passes byte-stable.
///
/// The [`looks_like_line_art`] content guard matters most here: a
/// dimension-preserving conversion competes against nothing, so without a
/// content check the 5% rule converts line art unconditionally (a q78 JPEG of
/// thin curves on white beats a mediocre deflate by ~50%) — and line art is
/// precisely the class DCT is worst at.
fn plan_flate_lossy_requant_replacement(
    doc: &Document,
    stream: &lopdf::Stream,
    options: OptimizeOptions,
    id: ObjectId,
    px_w: u32,
    px_h: u32,
) -> Option<Replacement> {
    let out = plan_flate_to_jpeg(doc, stream, options, px_w, px_h, px_w, px_h)?;
    if out.len() * 100 >= stream.content.len() * 95 {
        return None;
    }
    Some(Replacement {
        id,
        content: out,
        width: px_w as i64,
        height: px_h as i64,
        dict_update: DictUpdate::FlateToJpeg,
        smask: None,
    })
}

/// Resolve `/ColorSpace` to a component count the M1 Flate path handles:
/// DeviceRGB / ICCBased N=3 -> 3, DeviceGray / ICCBased N=1 -> 1. Anything
/// else (Indexed, Separation, Lab, CalRGB, ...) -> `None` (image untouched).
fn flate_channels(doc: &Document, dict: &lopdf::Dictionary) -> Option<usize> {
    colorspace_channels(doc, dict.get(b"ColorSpace").ok()?)
}

/// [`flate_channels`] for a bare color-space object rather than an image
/// dict — also the gate on an `/Indexed` palette's BASE space
/// ([`decode_indexed_flate_image`]), so both paths accept exactly the same
/// set of spaces.
fn colorspace_channels(doc: &Document, cs: &Object) -> Option<usize> {
    match resolve(doc, cs) {
        Object::Name(n) if n == b"DeviceRGB" => Some(3),
        Object::Name(n) if n == b"DeviceGray" => Some(1),
        Object::Array(items) if items.len() == 2 => {
            if !matches!(resolve(doc, &items[0]), Object::Name(n) if n == b"ICCBased") {
                return None;
            }
            let icc = resolve(doc, &items[1]).as_stream().ok()?;
            match resolve(doc, icc.dict.get(b"N").ok()?).as_i64().ok()? {
                1 => Some(1),
                3 => Some(3),
                _ => None,
            }
        }
        _ => None,
    }
}

/// How a Flate image's pixel data is laid out inside the deflate stream.
enum FlateEncoding {
    /// Raw pixel rows, no predictor.
    Plain,
    /// PNG-filtered rows (Predictor 10-15): a leading filter-type byte per row.
    PngPredictor,
}

/// Classify the stream's `/DecodeParms` (if any) into a layout the M1 path
/// decodes, or `None` (skip). Only the direct-dictionary form is accepted
/// (arrays and indirect references are out of scope — lopdf ignored arrays up
/// to 0.45 and still ignores a reference in 0.48, so such streams were never
/// reliably decodable here), the predictor must be 1 (none) or PNG 10-15
/// (TIFF Predictor 2 is out of scope), and for PNG predictors the declared
/// Colors/Columns/BitsPerComponent must match the image dictionary or the row
/// stride would be wrong. Defaults mirror the PDF spec (Predictor 1, Colors 1,
/// Columns 1, BitsPerComponent 8).
fn flate_encoding(dict: &lopdf::Dictionary, channels: usize, px_w: u32) -> Option<FlateEncoding> {
    let parms = match dict.get(b"DecodeParms") {
        Err(_) => return Some(FlateEncoding::Plain), // no parms: plain deflate
        Ok(Object::Dictionary(d)) => d,
        Ok(_) => return None, // array / reference form: out of M1 scope
    };
    let predictor = parms
        .get(b"Predictor")
        .and_then(Object::as_i64)
        .unwrap_or(1);
    match predictor {
        1 => Some(FlateEncoding::Plain),
        10..=15 => {
            let colors = parms.get(b"Colors").and_then(Object::as_i64).unwrap_or(1);
            let columns = parms.get(b"Columns").and_then(Object::as_i64).unwrap_or(1);
            let parms_bpc = parms
                .get(b"BitsPerComponent")
                .and_then(Object::as_i64)
                .unwrap_or(8);
            let matches_image =
                colors == channels as i64 && columns == i64::from(px_w) && parms_bpc == 8;
            matches_image.then_some(FlateEncoding::PngPredictor)
        }
        _ => None,
    }
}

/// The smallest `n/8` DCT scale whose output still covers the target in BOTH
/// axes (never upscale), so the caller's resampling step always downsamples.
/// Falls back to 8/8 — an unscaled decode — when no smaller scale covers the
/// target. Shared by both scaled decoders so the two stay in lockstep.
fn dct_scale_numerator(full_w: usize, full_h: usize, target_w: u32, target_h: u32) -> u8 {
    for n in 1..=8u8 {
        let scaled_w = (full_w * n as usize).div_ceil(8);
        let scaled_h = (full_h * n as usize).div_ceil(8);
        if scaled_w >= target_w as usize && scaled_h >= target_h as usize {
            return n;
        }
    }
    8
}

/// True when the raster libjpeg would hand back at scale `numerator/8` fits
/// inside the [`MAX_FLATE_PIXEL_BYTES`] budget. The scaled path is bounded by
/// the target geometry in the ordinary case, but its floor is 1/8 of the
/// source, and 1/8 of a bomb is still a bomb.
fn scaled_decode_within_budget(full_w: usize, full_h: usize, numerator: u8, channels: u64) -> bool {
    let scaled_w = (full_w as u64 * numerator as u64).div_ceil(8);
    let scaled_h = (full_h as u64 * numerator as u64).div_ceil(8);
    raster_within_budget(scaled_w, scaled_h, channels)
}

/// Decode a JPEG that we are about to shrink, using libjpeg's DCT-domain
/// scaled decoding so the full-resolution image is never materialized.
///
/// Decoding is done at the smallest `n/8` scale whose output still covers the
/// target in both axes, so the caller's Lanczos3 step always downsamples and
/// quality is preserved. A 4000x4000 source targeting 180px decodes at 1/8
/// (500x500, ~750 KB) instead of full size (~48 MB) — most of the IDCT work and
/// nearly all of the intermediate allocation disappear.
///
/// Returns `(image, is_grayscale)`, or `None` for anything that is not plain
/// RGB or grayscale (e.g. CMYK/YCCK) so the caller can fall back to the
/// general-purpose decoder rather than risk mis-handling color.
fn decode_jpeg_scaled(data: &[u8], target_w: u32, target_h: u32) -> Option<(DynamicImage, bool)> {
    let mut dec = mozjpeg::Decompress::new_mem(data).ok()?;
    let (full_w, full_h) = (dec.width(), dec.height());
    if full_w == 0 || full_h == 0 {
        return None;
    }

    let numerator = dct_scale_numerator(full_w, full_h, target_w, target_h);
    // Decide the channel count from the JPEG's OWN colorspace and then request
    // that output explicitly. Do NOT rely on `image()`/`out_color_space`: for a
    // grayscale JPEG libjpeg's default can still hand back RGB, which would
    // write 3-channel data into a stream whose PDF /ColorSpace is DeviceGray —
    // a corrupt image. `grayscale_stays_grayscale` pins this.
    use mozjpeg::ColorSpace;
    let is_gray = dec.color_space() == ColorSpace::JCS_GRAYSCALE;
    // CMYK/YCCK need a color conversion we don't want to hand-roll.
    if matches!(
        dec.color_space(),
        ColorSpace::JCS_CMYK | ColorSpace::JCS_YCCK
    ) {
        return None;
    }

    // Even the scaled path allocates: 1/8 of an absurd source is still absurd.
    if !scaled_decode_within_budget(full_w, full_h, numerator, if is_gray { 1 } else { 3 }) {
        return None;
    }

    dec.scale(numerator);

    let mut started = if is_gray {
        dec.grayscale().ok()?
    } else {
        dec.rgb().ok()?
    };
    let (w, h) = (started.width(), started.height());
    let buf: Vec<u8> = started.read_scanlines::<u8>().ok()?;
    started.finish().ok()?;

    let img = if is_gray {
        DynamicImage::ImageLuma8(image::GrayImage::from_raw(w as u32, h as u32, buf)?)
    } else {
        DynamicImage::ImageRgb8(image::RgbImage::from_raw(w as u32, h as u32, buf)?)
    };
    Some((img, is_gray))
}

/// Encode an image as JPEG using mozjpeg (optimized Huffman + trellis), which
/// produces substantially smaller files than the basic encoder at equal
/// quality. Channel count is preserved to match the unchanged PDF /ColorSpace.
///
/// Takes `img` **by value** so the pixel buffer can be moved out with `into_*`
/// instead of copied: `to_rgb8(&self)` always allocates a fresh buffer, while
/// `into_rgb8(self)` returns the existing one when the variant already matches
/// (which it does — `resize_exact` preserves the type).
fn encode_jpeg(img: DynamicImage, is_gray: bool, quality: u8) -> Option<Vec<u8>> {
    use mozjpeg::{ColorSpace, Compress};

    // Capture dimensions before the buffer is moved out.
    let (width, height) = (img.width() as usize, img.height() as usize);
    let (color_space, data) = if is_gray {
        (ColorSpace::JCS_GRAYSCALE, img.into_luma8().into_raw())
    } else {
        (ColorSpace::JCS_RGB, img.into_rgb8().into_raw())
    };

    let mut comp = Compress::new(color_space);
    comp.set_size(width, height);
    comp.set_quality(quality as f32);

    let mut started = comp.start_compress(Vec::new()).ok()?;
    started.write_scanlines(&data).ok()?;
    started.finish().ok()
}

/// A planned `/JPXDecode` → `/DCTDecode` conversion (strictly opt-in via
/// `--allow-lossy`, like every other encoding-class change).
struct JpxConversion {
    id: ObjectId,
    content: Vec<u8>,
    /// `DeviceRGB` or `DeviceGray` — the JPX stream may carry its color space
    /// inside the codestream with no `/ColorSpace` in the dict at all, so the
    /// replacement must write one explicitly for the JPEG payload.
    colorspace: &'static [u8],
    /// Codestream geometry. Written into the dict: PDF 32000 §7.4.9 requires
    /// dict `/Width`/`/Height` to match the codestream, but real files get
    /// this wrong, and viewers follow the self-framing codestream (the image
    /// maps to the unit square either way). The replacement normalizes the
    /// dict to the truth.
    width: u32,
    height: u32,
}

/// Plan lossy JPEG2000 → JPEG conversions for every eligible `/JPXDecode`
/// image. JPX is the one payload class where a *dimension-preserving* lossy
/// re-encode adds compatibility value beyond size: JPEG2000 support in
/// viewers is spotty, DCT support is universal.
///
/// Eligibility is deliberately narrow (any doubt → untouched):
/// - `/Subtype /Image`, scalar `/JPXDecode` filter, no `/DecodeParms`;
/// - no `/SMask`, `/Mask`, or `/Decode` (semantics we would have to carry);
/// - `/ColorSpace` absent (the JP2 box supplies it) or exactly the matching
///   `DeviceRGB`/`DeviceGray` name; anything else (ICC, Indexed, Lab) would
///   change appearance when re-tagged;
/// - 8-bit, no alpha, opaque Gray/RGB decode (the codestream's geometry is
///   authoritative and gets written back into the dict — see
///   [`JpxConversion::width`]);
/// - not line art (`looks_like_line_art`, same posture as Flate→JPEG);
/// - the JPEG re-decodes to the same pixels within `DECODE_BACK_MAX_MAD`;
/// - ≥5% smaller, the same arithmetic as `plan_requant_replacement` and for
///   the same reason: the output is a DCTDecode stream a second pass would
///   otherwise churn on, and the 5% floor keeps repeat passes byte-stable.
fn plan_jpx_conversions(doc: &Document, options: OptimizeOptions) -> Vec<JpxConversion> {
    use dicom_toolkit_jpeg2000::{ColorSpace, DecodeSettings, Image as JpxImage};

    let quality = options.jpeg_quality.clamp(1, 100);
    let mut plans = Vec::new();
    for (&id, obj) in doc.objects.iter() {
        let Object::Stream(stream) = obj else {
            continue;
        };
        if !matches!(stream.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
            continue;
        }
        let Ok(filter) = stream.dict.get(b"Filter") else {
            continue;
        };
        if classify_filter(doc, filter) != FilterClass::JpxOnly {
            continue;
        }
        if [&b"DecodeParms"[..], b"SMask", b"Mask", b"Decode"]
            .iter()
            .any(|k| !matches!(stream.dict.get(k), Err(_) | Ok(Object::Null)))
        {
            continue;
        }
        // Transparency stored inside the codestream.
        if !matches!(
            stream.dict.get(b"SMaskInData").map(|v| resolve(doc, v)),
            Err(_) | Ok(Object::Null | Object::Integer(0))
        ) {
            continue;
        }
        if !jpx::affordable(&stream.content) {
            continue;
        }
        let Ok(jpx) = JpxImage::new(&stream.content, &DecodeSettings::default()) else {
            continue;
        };
        if jpx.has_alpha() || jpx.original_bit_depth() != 8 {
            continue;
        }
        let (is_gray, cs_name): (bool, &'static [u8]) = match jpx.color_space() {
            ColorSpace::Gray => (true, b"DeviceGray"),
            ColorSpace::RGB => (false, b"DeviceRGB"),
            _ => continue,
        };
        match stream.dict.get(b"ColorSpace") {
            Err(_) | Ok(Object::Null) => {}
            Ok(cs) => match resolve(doc, cs) {
                Object::Name(n) if n.as_slice() == cs_name => {}
                _ => continue,
            },
        }
        let (w, h) = (jpx.width(), jpx.height());
        match stream.dict.get(b"BitsPerComponent") {
            Err(_) | Ok(Object::Null) => {}
            Ok(bpc) => {
                if bpc.as_i64().ok() != Some(8) {
                    continue;
                }
            }
        }
        let channels = if is_gray { 1usize } else { 3 };
        // Price the raster BEFORE decoding. `decode()` allocates whatever the
        // codestream header declares, so a JPEG2000 decompression bomb — a few
        // KB claiming 60000x60000 — is an OOM abort, and an abort is a process
        // kill no `catch_unwind` can contain. Same 256 MiB ceiling the Flate
        // and DCT paths apply, for the same reason. The length check below
        // stays: it catches a codestream that lied the other way.
        if !raster_within_budget(u64::from(w), u64::from(h), channels as u64) {
            continue;
        }
        let Ok(pixels) = jpx.decode() else {
            continue;
        };
        if pixels.len() != (w as usize) * (h as usize) * channels {
            continue;
        }
        if looks_like_line_art(&pixels, channels, w, h) {
            continue;
        }
        let img = if is_gray {
            image::GrayImage::from_raw(w, h, pixels.clone()).map(DynamicImage::ImageLuma8)
        } else {
            image::RgbImage::from_raw(w, h, pixels.clone()).map(DynamicImage::ImageRgb8)
        };
        let Some(img) = img else { continue };
        let Some(out) = encode_jpeg(img, is_gray, quality) else {
            continue;
        };
        if !decode_back_matches(&out, &pixels, is_gray, w, h, DECODE_BACK_MAX_MAD) {
            continue;
        }
        if out.len() * 100 >= stream.content.len() * 95 {
            continue;
        }
        plans.push(JpxConversion {
            id,
            content: out,
            colorspace: cs_name,
            width: w,
            height: h,
        });
    }
    plans
}

/// The exact bytes `obj` is written as, for use as a dedup key. `None` for a
/// stream. Not the `Debug` rendering: that prints names and literal strings
/// through `from_utf8_lossy`, where every invalid byte looks the same, so two
/// different palettes or UTF-16 titles would share a key and be merged.
fn serialize_object(obj: &Object) -> Option<Vec<u8>> {
    if matches!(obj, Object::Stream(_)) {
        return None;
    }
    let mut out = Vec::new();
    lopdf::Writer::write_object(&mut out, obj).ok()?;
    Some(out)
}

/// [`serialize_object`] for a stream's dictionary, without `skip`.
fn serialize_dict_without(dict: &lopdf::Dictionary, skip: &[u8]) -> Option<Vec<u8>> {
    let mut dict = dict.clone();
    dict.remove(skip);
    serialize_object(&Object::Dictionary(dict))
}

/// Recursively replace all `ObjectId` references in `obj` according to the
/// `remap` table. Streams are traversed (dict only; content bytes unchanged).
fn remap_references(obj: &mut Object, remap: &HashMap<ObjectId, ObjectId>) {
    match obj {
        Object::Reference(id) => {
            if let Some(&canonical) = remap.get(id) {
                *id = canonical;
            }
        }
        Object::Array(arr) => {
            for item in arr.iter_mut() {
                remap_references(item, remap);
            }
        }
        Object::Dictionary(dict) => {
            for (_, val) in dict.iter_mut() {
                remap_references(val, remap);
            }
        }
        Object::Stream(stream) => {
            for (_, val) in stream.dict.iter_mut() {
                remap_references(val, remap);
            }
        }
        _ => {}
    }
}

/// True for page-tree node dicts (`/Type /Page` or `/Type /Pages`), which
/// must never be deduplicated even when byte-identical. A page object has
/// IDENTITY semantics beyond its bytes: merging two identical blank pages
/// puts the same object id in `/Kids` twice, which (a) changes what GoTo
/// destinations and `/StructParents` resolve to, and (b) breaks lopdf 0.42's
/// `renumber_objects_with` — its page-reordering pass assumes `page_iter()`
/// yields distinct ids, and duplicated kids make it collide page objects onto
/// one id, silently overwriting OTHER pages (verified on the NASA repro:
/// merging two identical blank pages dropped a scanned page's dict and
/// orphaned its 1.37 MB image subtree).
fn is_page_node(obj: &Object) -> bool {
    let Object::Dictionary(dict) = obj else {
        return false;
    };
    matches!(dict.get(b"Type"), Ok(Object::Name(n)) if n == b"Page" || n == b"Pages")
}

/// Ids of the objects that mean more than their bytes, so that two identical
/// ones are still two things: annotations, form fields, structure elements
/// and optional-content groups (two layers may share a name while one is
/// off). `/Type` is optional on most of them, so they are found by where they
/// are referenced from as well.
fn identity_objects(doc: &Document) -> HashSet<ObjectId> {
    fn members(doc: &Document, value: &Object, out: &mut HashSet<ObjectId>) {
        if let Object::Reference(id) = value {
            // Many objects may name one long array.
            if !out.insert(*id) {
                return;
            }
        }
        if let Object::Array(items) = resolve(doc, value) {
            out.extend(items.iter().filter_map(|i| i.as_reference().ok()));
        }
    }
    fn visit(doc: &Document, obj: &Object, out: &mut HashSet<ObjectId>) {
        let dict = match obj {
            Object::Array(items) => return items.iter().for_each(|i| visit(doc, i, out)),
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => return,
        };
        for (key, value) in dict.iter() {
            // /K structure children, /Kids field children, /OCGs layers.
            if matches!(
                key.as_slice(),
                b"Annots" | b"Fields" | b"Kids" | b"K" | b"OCGs"
            ) {
                members(doc, value, out);
            }
            visit(doc, value, out);
        }
    }
    let mut out = HashSet::new();
    for (&id, obj) in &doc.objects {
        visit(doc, obj, &mut out);
        let kind = obj.as_dict().and_then(|d| d.get(b"Type"));
        if matches!(kind.map(|t| resolve(doc, t)), Ok(Object::Name(n))
            if matches!(n.as_slice(), b"Annot" | b"StructElem" | b"OCG"))
        {
            out.insert(id);
        }
    }
    out
}

/// Merge true duplicate non-stream objects. Two objects are duplicates when
/// their serialized bytes are identical. For each duplicate group the lowest
/// `ObjectId` is kept as canonical; all references to the others are
/// redirected, and the duplicates are removed from the document. Returns true
/// if anything merged, so the caller can iterate to a fixpoint.
///
/// Safe because identical objects produce identical results in all contexts —
/// EXCEPT those whose identity is load-bearing: page-tree nodes (see
/// [`is_page_node`]) and [`identity_objects`]; those are never merged. Reduces the object count before
/// packing. On sparse documents (a few dozen duplicates among a few hundred
/// objects) the gain is small; on denser documents it can be more significant.
fn dedup_objects(doc: &mut Document) -> bool {
    // Group non-stream objects by their exact serialized bytes. Keying the map
    // on the bytes themselves (not a 64-bit hash of them) means only genuinely
    // identical objects ever share a bucket, so a hash collision can never
    // cause two different objects to be merged.
    let mut by_bytes: HashMap<Vec<u8>, Vec<ObjectId>> = HashMap::new();
    let distinct = identity_objects(doc);
    for (&id, obj) in doc.objects.iter() {
        if is_page_node(obj) || distinct.contains(&id) {
            continue;
        }
        if let Some(bytes) = serialize_object(obj) {
            by_bytes.entry(bytes).or_default().push(id);
        }
    }

    // Build a remap table: non-canonical id -> canonical id.
    // Use the smallest id in each group as canonical (stable, deterministic).
    let mut remap: HashMap<ObjectId, ObjectId> = HashMap::new();
    for (_, mut ids) in by_bytes {
        if ids.len() < 2 {
            continue;
        }
        ids.sort_unstable();
        let canonical = ids[0];
        for duplicate in &ids[1..] {
            remap.insert(*duplicate, canonical);
        }
    }

    if remap.is_empty() {
        return false;
    }

    // Rewrite all references throughout the document.
    for obj in doc.objects.values_mut() {
        remap_references(obj, &remap);
    }

    // Also fix any references in the trailer dict.
    for (_, val) in doc.trailer.iter_mut() {
        remap_references(val, &remap);
    }

    // Remove the now-redundant duplicate objects. prune_objects() would also
    // clean them up, but removing them explicitly here keeps the object table
    // consistent before renumber_objects().
    for id in remap.keys() {
        doc.objects.remove(id);
    }
    true
}

/// Run [`dedup_objects`] and [`dedup_streams`] until neither merges anything.
/// False when that takes too long: two parallel chains of references merge one
/// link per round, and every round reads the whole document. Stopping early
/// would leave the rest to the next run, so the document is given up instead.
fn dedup_to_fixpoint(doc: &mut Document) -> bool {
    const FREE_ROUNDS: usize = 100;
    const MAX_VISITS: usize = 4_000_000;
    let mut visits = 0usize;
    for round in 0.. {
        if round >= FREE_ROUNDS {
            visits += doc.objects.len();
            if visits > MAX_VISITS {
                return false;
            }
        }
        if !(dedup_objects(doc) | dedup_streams(doc)) {
            break;
        }
    }
    true
}

/// Merge `FlateDecode` streams that decode to **byte-identical** payloads,
/// even when their on-disk (compressed) bytes differ. `dedup_streams` keys on
/// the raw stream bytes + dict, so it catches only exact restatements; this
/// second pass catches the more common case where a producer (pdfTeX, zlib)
/// wrote the *same* embedded font program or bitmap through independent
/// inflate calls — the stored zlib streams and their `/Length` differ, but the
/// decoded bytes a viewer actually consumes are identical. Down the pipeline
/// those N copies collapse to one object, removing every duplicate's bytes.
///
/// Why this is lossless: for two streams with the same decoded payload AND the
/// same dictionary, the only observable effect is that decoded payload — they
/// render identically and extract identically, so merging merely changes which
/// object a reference points at.
///
/// The dictionary is part of the key, minus `/Length` (which is a property of
/// the *stored* bytes, and differing `/Length` is the whole point of this
/// pass). Decoded bytes alone are NOT a render equivalence: the same payload
/// under a different dictionary is a different image. On the 756-page Adobe
/// spec, keying on the payload alone merged five image pairs that must stay
/// distinct — two with transposed dimensions (65x66 vs 66x65, identical index
/// bytes), and three sharing index bytes under *different* `/Indexed` palette
/// objects, which silently recolored the overprint figure on page 752.
///
/// Fail-safe: only scalar `FlateDecode` with no `/DecodeParms` is considered
/// (the shape whose decode is a pure byte-for-byte inflate, so decoded
/// equality is exactly the equivalence a viewer renders); any inflate error,
/// oversize output, or unsupported shape is skipped. The merge is keyed on the
/// full decoded bytes (not a hash), so a collision cannot cause a false merge.
/// Dictionaries are compared as written, matching [`dedup_objects`]: differing key order or differing
/// spelling of an equivalent value simply declines the merge.
fn dedup_decoded_streams(doc: &mut Document) -> bool {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    // (decoded length, decoded hash, dict minus /Length) -> object ids.
    // The decoded bytes themselves are NOT kept: the per-stream inflate cap
    // is 128 MiB, so holding every payload at once would let a document of
    // many small bomb streams allocate N x 128 MiB before any bucket is
    // examined (an OOM abort escapes `catch_unwind`). Candidates in a bucket
    // of two or more are re-inflated and compared byte-for-byte below, the
    // same verify-before-merge shape `dedup_streams` uses.
    let mut buckets: HashMap<(usize, u64, Vec<u8>), Vec<ObjectId>> = HashMap::new();
    for (&id, obj) in doc.objects.iter() {
        if let Object::Stream(s) = obj {
            // DecodeParms imply a non-trivial decode (PNG/tiff predictors)
            // whose bytes are format-specific; decoded equality would not be a
            // clean render equivalence for those shapes, so skip them.
            if !matches!(s.dict.get(b"DecodeParms"), Err(_) | Ok(Object::Null)) {
                continue;
            }
            let filter = match s.dict.get(b"Filter") {
                Ok(f) => f,
                Err(_) => continue,
            };
            if classify_filter(doc, filter) != FilterClass::FlateOnly {
                continue;
            }
            if let Some(decoded) = inflate_capped(&s.content, MAX_REDEFLATE_BYTES) {
                let Some(dict) = serialize_dict_without(&s.dict, b"Length") else {
                    continue;
                };
                let mut hasher = DefaultHasher::new();
                decoded.hash(&mut hasher);
                buckets
                    .entry((decoded.len(), hasher.finish(), dict))
                    .or_default()
                    .push(id);
            }
        }
    }

    // Lowest object id wins as canonical; everything else redirects to it —
    // after its decoded bytes are confirmed equal (a hash is a hint, not a
    // proof). One inflate of the canonical per bucket, one per candidate.
    let mut remap: HashMap<ObjectId, ObjectId> = HashMap::new();
    for ids in buckets.values() {
        if ids.len() < 2 {
            continue;
        }
        let mut ids = ids.clone();
        ids.sort_unstable();
        let canonical = ids[0];
        let Some(Object::Stream(canon)) = doc.objects.get(&canonical) else {
            continue;
        };
        let Some(canon_decoded) = inflate_capped(&canon.content, MAX_REDEFLATE_BYTES) else {
            continue;
        };
        for dup in &ids[1..] {
            let Some(Object::Stream(other)) = doc.objects.get(dup) else {
                continue;
            };
            let same = inflate_capped(&other.content, MAX_REDEFLATE_BYTES)
                .is_some_and(|decoded| decoded == canon_decoded);
            if same {
                remap.insert(*dup, canonical);
            }
        }
    }
    if remap.is_empty() {
        return false;
    }
    for obj in doc.objects.values_mut() {
        remap_references(obj, &remap);
    }
    for (_, val) in doc.trailer.iter_mut() {
        remap_references(val, &remap);
    }
    for id in remap.keys() {
        doc.objects.remove(id);
    }
    true
}

/// Decoded bytes of a content stream, accepting only shapes whose decode is
/// beyond doubt: no filter at all, or scalar/array `FlateDecode` with no
/// `/DecodeParms`. Anything else (LZW, predictors, exotic filters, inflate
/// failure) returns `None` and the stream is left untouched.
fn content_stream_plain(doc: &Document, stream: &lopdf::Stream) -> Option<Vec<u8>> {
    match stream.dict.get(b"Filter") {
        Err(_) | Ok(Object::Null) => Some(stream.content.clone()),
        Ok(filter) => {
            if classify_filter(doc, filter) != FilterClass::FlateOnly {
                return None;
            }
            if !matches!(stream.dict.get(b"DecodeParms"), Err(_) | Ok(Object::Null)) {
                return None;
            }
            inflate_capped(&stream.content, MAX_REDEFLATE_BYTES)
        }
    }
}

/// Remove `key`, `/Metadata` or `/PieceInfo`, from every dictionary. True when
/// there was one.
///
/// Inside an object the name may also be someone's choice, as for a font or an
/// image in a resource dictionary. Those are kept: neither a metadata stream
/// nor a page-piece dictionary has their `/Type` or `/Subtype`.
fn strip_key(doc: &mut Document, key: &[u8]) -> bool {
    fn named(dict: &lopdf::Dictionary) -> bool {
        let name = |key: &[u8]| dict.get(key).and_then(Object::as_name).ok();
        matches!(name(b"Subtype"), Some(n) if n != b"XML")
            || matches!(name(b"Type"), Some(n) if n != b"Metadata")
    }
    fn visit(obj: &mut Object, key: &[u8], kept: &HashSet<ObjectId>, top: bool) -> bool {
        let dict = match obj {
            Object::Array(items) => {
                return items
                    .iter_mut()
                    .fold(false, |found, item| visit(item, key, kept, false) | found)
            }
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &mut stream.dict,
            _ => return false,
        };
        let keep = !top
            && match dict.get(key) {
                Ok(Object::Reference(id)) => kept.contains(id),
                Ok(Object::Dictionary(value)) => named(value),
                _ => false,
            };
        let mut found = !keep && dict.remove(key).is_some();
        for (_, value) in dict.iter_mut() {
            found |= visit(value, key, kept, false);
        }
        found
    }
    let kept: HashSet<ObjectId> = doc
        .objects
        .iter()
        .filter(|(_, obj)| match obj {
            Object::Dictionary(dict) => named(dict),
            Object::Stream(stream) => named(&stream.dict),
            // Such as the colour space `[/ICCBased 5 0 R]`.
            _ => true,
        })
        .map(|(&id, _)| id)
        .collect();
    doc.objects
        .values_mut()
        .fold(false, |found, obj| visit(obj, key, &kept, true) | found)
}

/// Remove the links into the structure tree that would keep it, and its
/// alternate texts, alive: `/SE` of outline items, and `/SD` wherever the
/// ordinary destination `/D` is beside it.
fn strip_structure_links(doc: &mut Document) {
    fn visit(obj: &mut Object) {
        let dict = match obj {
            Object::Array(items) => return items.iter_mut().for_each(visit),
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &mut stream.dict,
            _ => return,
        };
        if dict.has(b"Title") {
            dict.remove(b"SE");
        }
        if dict.has(b"D") {
            dict.remove(b"SD");
        }
        dict.iter_mut().for_each(|(_, value)| visit(value));
    }
    doc.objects.values_mut().for_each(visit);
}

/// Whether the document holds page templates (ISO 32000-1 12.7.6): pages
/// outside the page tree, which scripts copy into it and no walk here reads.
fn has_page_templates(doc: &Document) -> bool {
    doc.catalog()
        .and_then(|catalog| catalog.get(b"Names"))
        .and_then(|names| resolve(doc, names).as_dict())
        .is_ok_and(|names| names.has(b"Templates"))
}

/// Count how many `Object::Reference`s point at each object id, across every
/// object body and the trailer. Used by the content minifier to prove a
/// multi-stream page's content objects are referenced ONLY by that page before
/// replacing the array with a single merged stream.
fn count_object_references(doc: &Document) -> HashMap<ObjectId, usize> {
    fn walk(obj: &Object, counts: &mut HashMap<ObjectId, usize>) {
        match obj {
            Object::Reference(id) => *counts.entry(*id).or_insert(0) += 1,
            Object::Array(items) => items.iter().for_each(|o| walk(o, counts)),
            Object::Dictionary(d) => d.iter().for_each(|(_, v)| walk(v, counts)),
            Object::Stream(s) => s.dict.iter().for_each(|(_, v)| walk(v, counts)),
            _ => {}
        }
    }
    let mut counts = HashMap::new();
    for obj in doc.objects.values() {
        walk(obj, &mut counts);
    }
    for (_, v) in doc.trailer.iter() {
        walk(v, &mut counts);
    }
    counts
}

/// Semantic equality for re-parsed content operands. Plain `PartialEq` is too
/// strict for one deliberate case: `Real(1.0)` re-emits as `1` (Rust's
/// shortest round-trip formatting), which re-parses as `Integer(1)`. The
/// number a viewer computes is identical, so Integer/Real pairs compare by
/// value. The integer side always came from re-parsing the Real's exact
/// printed digits, so the `as f32` conversion reproduces the original bit
/// pattern — there is no precision loophole. Everything else (names, strings
/// with their format, booleans, references) must match exactly.
fn objects_equivalent(a: &Object, b: &Object) -> bool {
    match (a, b) {
        (Object::Integer(i), Object::Real(r)) | (Object::Real(r), Object::Integer(i)) => {
            *i as f64 == *r
        }
        (Object::Array(x), Object::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| objects_equivalent(p, q))
        }
        (Object::Dictionary(x), Object::Dictionary(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).map(|w| objects_equivalent(v, w)).unwrap_or(false))
        }
        _ => a == b,
    }
}

/// The numeric literals of a content stream, in order, as f64 — the precision
/// a real viewer parses at. lopdf held operands as f32 until 0.48, so its re-emit could
/// print a *shorter* decimal that maps to the same f32 but a different f64
/// (e.g. `0.30000001` -> `0.3`), and that sub-1e-7 drift is enough to flip an
/// antialiased pixel in a strict render-hash comparison. The minifier
/// therefore requires the original and re-emitted number sequences to be
/// f64-identical; trailing-zero/whitespace rewrites pass (same decimal value),
/// true precision changes don't. `None` = lexing confusion; caller must skip.
///
/// The lexer only needs to be exact about what can HIDE digits: literal
/// strings (with escapes and balanced parens), hex strings, names (regular
/// chars include digits), and comments. Numbers are `[+-]?[0-9.]+`; a token
/// like `1.2.3` (two PDF numbers) fails the f64 parse and returns `None`,
/// erring toward keeping the original bytes.
fn content_number_values(bytes: &[u8]) -> Option<Vec<f64>> {
    let tokens = content_number_tokens(bytes)?;
    let mut out = Vec::with_capacity(tokens.len());
    for span in tokens {
        let text = std::str::from_utf8(&bytes[span])
            .ok()
            .filter(|t| t.bytes().filter(|&b| b == b'.').count() <= 1)?;
        out.push(text.parse::<f64>().ok()?);
    }
    Some(out)
}

/// Byte spans of every numeric literal in a content stream, in order. See
/// `content_number_values` for the lexer's scope and failure posture.
fn content_number_tokens(bytes: &[u8]) -> Option<Vec<std::ops::Range<usize>>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\0' | b'\t' | b'\n' | b'\x0C' | b'\r' | b' ' => i += 1,
            b'%' => {
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                let mut depth = 1usize;
                i += 1;
                while i < bytes.len() && depth > 0 {
                    match bytes[i] {
                        b'\\' => i += 1, // skip the escaped byte too
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                if depth > 0 {
                    return None;
                }
            }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'<') {
                    i += 2;
                } else {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'>' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'/' => {
                i += 1;
                while i < bytes.len() && is_regular_content_char(bytes[i]) {
                    i += 1;
                }
            }
            b'+' | b'-' | b'.' | b'0'..=b'9' => {
                let start = i;
                i += 1;
                while i < bytes.len() && matches!(bytes[i], b'0'..=b'9' | b'.') {
                    i += 1;
                }
                out.push(start..i);
            }
            b'>' | b']' | b'[' | b'{' | b'}' | b')' => i += 1,
            _ => {
                i += 1;
                while i < bytes.len() && is_regular_content_char(bytes[i]) {
                    i += 1;
                }
            }
        }
    }
    Some(out)
}

/// Shortest decimal-EXACT form of a PDF number literal: drop a `+` sign,
/// leading integer zeros, trailing fraction zeros, and a bare trailing `.`.
/// Never changes the decimal value, so the f64 a viewer parses is identical —
/// unlike shortest-f32 re-printing. `-0`/`-0.000` normalize to `0`.
fn minify_number_literal(text: &str) -> String {
    let (neg, rest) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let (int, frac) = match rest.split_once('.') {
        Some((i, f)) => (i, f),
        None => (rest, ""),
    };
    let int = int.trim_start_matches('0');
    let frac = frac.trim_end_matches('0');
    let sign = if neg && !(int.is_empty() && frac.is_empty()) {
        "-"
    } else {
        ""
    };
    if frac.is_empty() {
        if int.is_empty() {
            "0".to_string()
        } else {
            format!("{sign}{int}")
        }
    } else {
        format!("{sign}{int}.{frac}")
    }
}

fn is_regular_content_char(b: u8) -> bool {
    !matches!(
        b,
        b'\0'
            | b'\t'
            | b'\n'
            | b'\x0C'
            | b'\r'
            | b' '
            | b'('
            | b')'
            | b'<'
            | b'>'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'/'
            | b'%'
    )
}

/// Whether two operation sequences mean the same. Reads both one operation
/// at a time, and each to its end when they agree.
fn operations_equivalent(
    a: impl Iterator<Item = lopdf::content::Operation>,
    mut b: impl Iterator<Item = lopdf::content::Operation>,
) -> bool {
    for x in a {
        let Some(y) = b.next() else { return false };
        if x.operator != y.operator
            || x.operands.len() != y.operands.len()
            || !x
                .operands
                .iter()
                .zip(&y.operands)
                .all(|(p, q)| objects_equivalent(p, q))
        {
            return false;
        }
    }
    b.next().is_none()
}

/// Dict-text cost charged to a candidate that adds `/Filter/FlateDecode` to a
/// previously unfiltered stream.
const FILTER_DICT_COST: usize = b"/Filter/FlateDecode".len();

/// Re-emit one decoded content payload compactly; `None` unless every guard
/// passes. Returns the winning stored bytes and whether they are deflated.
///
/// Guards, in order:
/// - `Content::decode_strict` — the lenient decoder silently TRUNCATES
///   malformed input, which re-encoding would turn into dropped operators.
///   Strict parsing errors instead, and we skip the stream.
/// - No `BI` operator: lopdf represents an unparseable inline image as a bare
///   `BI` with the binary data dropped, so any stream carrying inline images
///   is left untouched wholesale.
/// - Re-parse equality: the re-emitted bytes must strict-parse back to
///   operations semantically identical to the original (see
///   `objects_equivalent`) — the emit is verified, not trusted.
/// - `encoded < plain_stored`: the pass claims work only for TRUE text
///   minification. A stream whose text merely re-deflates smaller is the
///   final serialization pass's business and must not, on its own, cause an
///   otherwise-untouched file to be rewritten.
/// - `best < disk_stored`: whatever we store must be strictly smaller than
///   the caller's bar — the smaller of the stored bytes and the redeflated
///   original text, i.e. what the pipeline would produce with no minify.
///   When the original had no `/Filter` and the winner is deflated, the
///   19 bytes of `/Filter/FlateDecode` dict text the rewrite adds are charged
///   to the candidate (measured: without this, ~350 tiny uncompressed Form
///   XObjects each "won" by 2 stream bytes while growing 17 on disk).
fn replan_content(
    decoded: &[u8],
    plain_stored: usize,
    disk_stored: usize,
    gains_filter_cost: bool,
    backend: DeflateBackend,
) -> Option<(Vec<u8>, bool)> {
    let original = limits::StrictContent::new(decoded)?;
    let mut ops = original.ops();
    let mut emitted = Vec::with_capacity(decoded.len());
    for op in ops.by_ref() {
        if op.operator == "BI" {
            return None;
        }
        if !emitted.is_empty() {
            emitted.push(b'\n');
        }
        let one = lopdf::content::Content { operations: [op] };
        emitted.extend_from_slice(&one.encode().ok()?);
    }
    if !ops.complete() {
        return None;
    }
    // The value a viewer parses must not move (see `content_number_values`)
    // and lopdf writes `0.5` where `.5` is shorter. Splice the
    // ORIGINAL literals back in, in their shortest decimal-exact form: the
    // token sequences correspond 1:1 because the operations are the same.
    let original_tokens = content_number_tokens(decoded)?;
    let emitted_tokens = content_number_tokens(&emitted)?;
    if original_tokens.len() != emitted_tokens.len() {
        return None;
    }
    let mut encoded = Vec::with_capacity(emitted.len());
    let mut cursor = 0usize;
    for (orig, emit) in original_tokens.iter().zip(&emitted_tokens) {
        let literal = std::str::from_utf8(&decoded[orig.clone()]).ok()?;
        encoded.extend_from_slice(&emitted[cursor..emit.start]);
        encoded.extend_from_slice(minify_number_literal(literal).as_bytes());
        cursor = emit.end;
    }
    encoded.extend_from_slice(&emitted[cursor..]);
    if encoded.len() >= plain_stored {
        return None;
    }
    #[cfg(test)]
    let encoded = tests::faulty("minify", encoded);
    let reparsed = limits::StrictContent::new(&encoded)?;
    let mut reparsed = reparsed.ops();
    if !operations_equivalent(original.ops(), reparsed.by_ref()) || !reparsed.complete() {
        return None;
    }
    // Belt and braces: the spliced stream's numbers must be f64-identical to
    // the original's. Holds by construction; verified anyway because this is
    // the guard the render-hash contract rests on.
    if content_number_values(decoded)? != content_number_values(&encoded)? {
        return None;
    }
    let (best, is_deflated) = match deflate_backend(&encoded, backend) {
        Some(d) if d.len() < encoded.len() => (d, true),
        _ => (encoded, false),
    };
    let cost = best.len()
        + if is_deflated && gains_filter_cost {
            FILTER_DICT_COST
        } else {
            0
        };
    (cost < disk_stored).then_some((best, is_deflated))
}

/// Minify page content streams and Form XObject content: decode the operator
/// stream, re-emit it with single-space operand separation and Rust's
/// shortest-round-trip float formatting, and keep the result only when it is
/// strictly smaller (see `replan_content` for the full guard list). A page
/// whose `/Contents` is an array is re-emitted as ONE merged stream — the
/// array elements are concatenated before parsing (operators may span element
/// boundaries, so per-element parsing would be wrong), and the merge is
/// applied only when every element is referenced solely by this page.
///
/// Why this is render-equivalent: the operations a viewer executes are the
/// parsed ones, and the re-parse-equality guard proves the new bytes parse to
/// the same operations. Comments and redundant whitespace are the only
/// casualties. Prior spike measurements showed the effect is CONDITIONAL
/// per file (some producers already emit compactly; floats like `.1531`
/// re-print longer as `0.1531`), which is exactly why every stream keeps its
/// original bytes unless the rewrite wins.
///
/// Declined wholesale for PDF/A-declared documents: under a PDF/A claim
/// the decoded content is never re-emitted (re-spelling `1.0` as `1` can
/// push a PDF/A-2 real past the integer limit; see
/// docs/hunts/pdfa-content-redeflate-notes.md), and only
/// `redeflate_flate_streams` may re-deflate the page content's payload.
fn minify_content_streams(doc: &mut Document, backend: DeflateBackend, pdfa: bool) -> bool {
    if pdfa {
        return false;
    }
    let refcounts = count_object_references(doc);
    let mut changed = false;

    struct PageRewrite {
        page_id: ObjectId,
        ids: Vec<ObjectId>,
        content: Vec<u8>,
        deflated: bool,
    }
    let mut rewrites: Vec<PageRewrite> = Vec::new();
    // Pages may share content, and one page may name a stream many times, so
    // the per-stream inflate cap bounds neither the page nor the document.
    let mut total = 0usize;
    for (_, page_id) in doc.get_pages() {
        if total > limits::MAX_WALK_BYTES {
            break;
        }
        let ids = doc.get_page_contents(page_id);
        if ids.is_empty() {
            continue;
        }
        let mut plain_stored = 0usize;
        let mut disk_stored = 0usize;
        let mut decoded = Vec::new();
        let mut eligible = true;
        let mut any_unfiltered = false;
        for &sid in &ids {
            let Ok(stream) = doc.get_object(sid).and_then(Object::as_stream) else {
                eligible = false;
                break;
            };
            let Some(bytes) = content_stream_plain(doc, stream) else {
                // It may have been inflated up to the cap to find out.
                total = total.saturating_add(MAX_REDEFLATE_BYTES);
                eligible = false;
                break;
            };
            total = total.saturating_add(bytes.len());
            if decoded.len() + bytes.len() > MAX_REDEFLATE_BYTES {
                eligible = false;
                break;
            }
            let has_filter = !matches!(stream.dict.get(b"Filter"), Err(_) | Ok(Object::Null));
            any_unfiltered |= !has_filter;
            plain_stored += bytes.len();
            // The bar to beat is not what the file stores today but what the
            // final redeflate pass would store WITHOUT minification — else a
            // weakly-deflated original lets a longer-but-freshly-deflated
            // re-emit "win" while losing to the counterfactual (measured:
            // +8 KB on a pdfTeX file whose floats mostly re-print longer). An
            // unfiltered original that the pipeline would compress also pays
            // the filter-name dict cost in that counterfactual.
            let redeflated = deflate_backend(&bytes, backend)
                .map(|d| d.len() + if has_filter { 0 } else { FILTER_DICT_COST });
            disk_stored += match redeflated {
                Some(n) => n.min(stream.content.len()),
                None => stream.content.len(),
            };
            decoded.extend_from_slice(&bytes);
            // Separator between elements, per spec concatenation semantics.
            decoded.push(b'\n');
        }
        if !eligible {
            continue;
        }
        let Some((content, deflated)) =
            replan_content(&decoded, plain_stored, disk_stored, any_unfiltered, backend)
        else {
            continue;
        };
        // Merging an array into one stream deletes the elements (via the later
        // orphan prune); that is only sound — and only the size win we
        // measured — when nothing else references them.
        if ids.len() > 1 && ids.iter().any(|id| refcounts.get(id) != Some(&1)) {
            continue;
        }
        rewrites.push(PageRewrite {
            page_id,
            ids,
            content,
            deflated,
        });
    }
    for r in rewrites {
        if let [only] = r.ids[..] {
            if let Ok(Object::Stream(s)) = doc.get_object_mut(only) {
                s.set_content(r.content);
                if r.deflated {
                    s.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
                } else {
                    s.dict.remove(b"Filter");
                }
                s.dict.remove(b"DecodeParms");
                changed = true;
            }
        } else {
            let mut dict = lopdf::Dictionary::new();
            if r.deflated {
                dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            }
            let new_id = doc.add_object(Object::Stream(lopdf::Stream::new(dict, r.content)));
            if let Ok(Object::Dictionary(page)) = doc.get_object_mut(r.page_id) {
                page.set("Contents", Object::Reference(new_id));
                changed = true;
                // The replaced elements go orphan; prune_objects drops them.
            }
        }
    }

    // Form XObjects are self-contained content streams (their own /Resources,
    // never split), so each is minified independently, in place — safe even if
    // shared across pages, since the semantics are proven unchanged.
    let form_ids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter_map(|(&id, obj)| {
            let Object::Stream(s) = obj else { return None };
            matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Form").then_some(id)
        })
        .collect();
    for id in form_ids {
        let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else {
            continue;
        };
        let Some(plain) = content_stream_plain(doc, stream) else {
            continue;
        };
        // Same counterfactual bar as the page pass: beat the redeflated
        // original, not merely the (possibly weakly-deflated) stored bytes.
        let has_filter = !matches!(stream.dict.get(b"Filter"), Err(_) | Ok(Object::Null));
        let bar = match deflate_backend(&plain, backend) {
            Some(d) => {
                (d.len() + if has_filter { 0 } else { FILTER_DICT_COST }).min(stream.content.len())
            }
            None => stream.content.len(),
        };
        let Some((content, deflated)) =
            replan_content(&plain, plain.len(), bar, !has_filter, backend)
        else {
            continue;
        };
        if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
            s.set_content(content);
            if deflated {
                s.dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
            } else {
                s.dict.remove(b"Filter");
            }
            s.dict.remove(b"DecodeParms");
            changed = true;
        }
    }
    changed
}

/// Merge byte-identical **stream** objects — in practice repeated images: a logo
/// or product shot re-embedded once per page. Returns true if anything merged.
///
/// Run *before* image planning, so a repeated image is decoded, resized and
/// re-encoded exactly **once** instead of once per copy, and stored once in the
/// output. [`dedup_objects`] deliberately skips streams (Debug-formatting
/// multi-megabyte content into a map key would be enormous), so this is the
/// stream-shaped counterpart.
///
/// Safety: buckets are keyed on a cheap `(dict, len, content-hash)` triple, then
/// full byte equality is verified before merging — so a hash collision can never
/// cause a false merge, matching `dedup_objects`' conservative stance.
fn dedup_streams(doc: &mut Document) -> bool {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut buckets: HashMap<(Vec<u8>, usize, u64), Vec<ObjectId>> = HashMap::new();
    for (&id, obj) in doc.objects.iter() {
        if let Object::Stream(s) = obj {
            let mut hasher = DefaultHasher::new();
            s.content.hash(&mut hasher);
            // `/Length` follows from the content, which is part of the key.
            let Some(dict) = serialize_dict_without(&s.dict, b"Length") else {
                continue;
            };
            let key = (dict, s.content.len(), hasher.finish());
            buckets.entry(key).or_default().push(id);
        }
    }

    // Build the remap under immutable borrows only, verifying real equality.
    let mut remap: HashMap<ObjectId, ObjectId> = HashMap::new();
    for ids in buckets.values() {
        if ids.len() < 2 {
            continue;
        }
        let mut ids = ids.clone();
        ids.sort_unstable();
        let canonical = ids[0];
        let Some(Object::Stream(canon)) = doc.objects.get(&canonical) else {
            continue;
        };
        for dup in &ids[1..] {
            if let Some(Object::Stream(other)) = doc.objects.get(dup) {
                // Same bucket already implies an equal dict; confirm the bytes.
                if other.content == canon.content {
                    remap.insert(*dup, canonical);
                }
            }
        }
    }

    if remap.is_empty() {
        return false;
    }

    for obj in doc.objects.values_mut() {
        remap_references(obj, &remap);
    }
    for (_, val) in doc.trailer.iter_mut() {
        remap_references(val, &remap);
    }
    for id in remap.keys() {
        doc.objects.remove(id);
    }
    true
}

/// Visit every reference in `obj`, streams' dictionaries included.
fn for_each_reference(obj: &mut Object, visit: &mut impl FnMut(&mut Object)) {
    match obj {
        Object::Reference(_) => visit(obj),
        Object::Array(items) => items.iter_mut().for_each(|o| for_each_reference(o, visit)),
        Object::Dictionary(d) => d.iter_mut().for_each(|(_, v)| for_each_reference(v, visit)),
        Object::Stream(s) => s
            .dict
            .iter_mut()
            .for_each(|(_, v)| for_each_reference(v, visit)),
        _ => {}
    }
}

/// True when something the document uses did not load: a reference, reachable
/// from the trailer, to an object the cross-reference data lists as in use
/// but lopdf skipped as unreadable. Another reader may recover that object;
/// a rewrite would lose it for good.
fn lost_objects(doc: &Document, input: &[u8]) -> bool {
    use lopdf::xref::XrefEntry;
    fn refs(obj: &Object, out: &mut Vec<ObjectId>) {
        match obj {
            Object::Reference(id) => out.push(*id),
            Object::Array(items) => items.iter().for_each(|o| refs(o, out)),
            Object::Dictionary(d) => d.iter().for_each(|(_, v)| refs(v, out)),
            Object::Stream(s) => s.dict.iter().for_each(|(_, v)| refs(v, out)),
            _ => {}
        }
    }
    let mut pending = Vec::new();
    for (_, value) in doc.trailer.iter() {
        refs(value, &mut pending);
    }
    let mut seen: HashSet<ObjectId> = HashSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        match doc.objects.get(&id) {
            Some(Object::Stream(s)) if !intake::stream_loaded(doc, s, input) => return true,
            Some(obj) => refs(obj, &mut pending),
            // Offset 0 is how some producers write an unused entry.
            None => match doc.reference_table.get(id.0) {
                Some(XrefEntry::Normal { offset, .. }) if *offset != 0 => return true,
                Some(XrefEntry::Compressed { .. }) => return true,
                _ => {}
            },
        }
    }
    false
}

/// Write references to objects that do not exist as `null`, which is what
/// they mean (ISO 32000-1 7.3.10). Left alone they would keep their number
/// through `renumber_objects`, and that number then belongs to some other
/// object.
fn null_dangling_references(doc: &mut Document) {
    let ids: HashSet<ObjectId> = doc.objects.keys().copied().collect();
    let mut visit = |obj: &mut Object| {
        if matches!(obj, Object::Reference(id) if !ids.contains(id)) {
            *obj = Object::Null;
        }
    };
    for obj in doc.objects.values_mut() {
        for_each_reference(obj, &mut visit);
    }
    for (_, value) in doc.trailer.iter_mut() {
        for_each_reference(value, &mut visit);
    }
}

/// The rewritten document and the signatures detected in the *input*, or why
/// there is no rewrite. The caller compares sizes.
///
/// The signatures travel out rather than being reported here so that the
/// caller — which is the only place that knows whether the rewrite was
/// actually kept — decides whether anyone hears about it.
fn try_optimize(
    input: &[u8],
    options: OptimizeOptions,
) -> Result<(Vec<u8>, Vec<SignatureInfo>), UnchangedReason> {
    #[cfg(test)]
    tests::panic_if_armed();
    let deadline = Deadline::after(options.time_limit);
    let Some(load_limit) = limits::load_limit(input) else {
        // Parsing them could exhaust memory, which nothing below could turn
        // into a pass-through.
        return Err(UnchangedReason::OverLimits);
    };
    deadline.check()?;
    let mut doc = Document::load_mem_with_options(
        input,
        lopdf::LoadOptions::with_max_decompressed_size(load_limit),
    )
    .map_err(|error| match error {
        lopdf::Error::Decryption(_) | lopdf::Error::InvalidPassword => UnchangedReason::Encrypted,
        _ => UnchangedReason::Unreadable,
    })?;

    // Signature detection. Every save path re-serializes from scratch, so a
    // /ByteRange digest is invalidated whether or not any pass touches the
    // signature objects themselves. Detection happens HERE, before the dedup
    // passes, so the findings name the input's signature objects rather than
    // whatever survives dedup — but they are only *returned*, never
    // announced: the decision to keep the rewrite is made in
    // `optimize_with_report`, and on every other path the caller gets the
    // input back and nothing was invalidated at all.
    //
    // Gated so `Silence` pays literally nothing — the walk does not run.
    let signatures = if options.on_signature == SignatureHandling::Warn {
        detect_signatures(&doc)
    } else {
        Vec::new()
    };

    // Encryption, decided ONCE here on the input (src/encrypt.rs). lopdf has
    // already decrypted a document whose user password is empty, so from
    // here on every pass sees plaintext; the finished output is re-encrypted
    // with the input's own `/Encrypt` dictionary at the very end. A document
    // lopdf could not decrypt (a user password is needed) or an encryption
    // variant `encrypt::reencrypt` does not cover comes back unchanged —
    // never as an unencrypted file. This is the only encryption check: the
    // per-pass `is_encrypted()` declines it replaces could never fire, as
    // lopdf removes `/Encrypt` from the trailer when it decrypts.
    let encryption = match encrypt::decide(&doc, input) {
        encrypt::Decision::Plain => None,
        encrypt::Decision::Decline => return Err(UnchangedReason::Encrypted),
        encrypt::Decision::Reencrypt(plan) => Some(plan),
    };

    // Fail-safe: if any page's /Contents cannot be resolved to stream objects
    // lopdf actually LOADED, the parse lost content — seen in the wild with a
    // malformed /Length whose recovery scan swallowed the whole object.
    // Viewers with more forgiving recovery still render such files; a rewrite
    // from our (lossy) parse would serialize the loss as a blank page. The
    // whole document is declined, byte-identical passthrough.
    //
    // Declined as well: a page the tree lists twice, because lopdf renumbers
    // pages by their position and one copy would replace another page; and
    // pages that name the same streams over and over, because every walk below
    // expands each page's list.
    let mut pages: HashSet<ObjectId> = HashSet::new();
    let mut content_ids: HashSet<ObjectId> = HashSet::new();
    let mut repeats = 0usize;
    for (_, page_id) in doc.get_pages() {
        if !pages.insert(page_id) {
            return Err(UnchangedReason::Damaged);
        }
        let has_contents = doc
            .get_object(page_id)
            .and_then(Object::as_dict)
            .map(|d| d.has(b"Contents"))
            .unwrap_or(false);
        if !has_contents {
            continue;
        }
        let ids = doc.get_page_contents(page_id);
        if ids.is_empty()
            || ids
                .iter()
                .any(|&id| !matches!(doc.get_object(id), Ok(Object::Stream(_))))
        {
            return Err(UnchangedReason::Damaged);
        }
        repeats += ids.iter().filter(|&&id| !content_ids.insert(id)).count();
        if repeats > limits::MAX_REPEATED_CONTENTS {
            return Err(UnchangedReason::OverLimits);
        }
    }

    if lost_objects(&doc, input) || intake::doubtful(&doc, input) {
        return Err(UnchangedReason::Damaged);
    }

    // The PDF/A decline, decided ONCE here on the input and passed to every
    // pass that honors it. Deciding per pass let passes disagree within one
    // run AND across runs: `--strip-metadata` removes the claim, so a second
    // pass over our own output ran what the first had declined (the content
    // minifier on PDF/A scans) — not idempotent. See `fonts::pdfa_declined`.
    let pdfa = fonts::pdfa_declined(&doc, options.strip_metadata);
    // PDF/A-1 (ISO 19005-1) forbids two things the default output would
    // otherwise introduce: cross-reference/object streams (6.1.4) and a
    // filtered catalog /Metadata stream (6.7.2). When the output keeps a
    // PDF/A-1 claim, the catalog XMP stays as it arrived and the file is
    // saved with a classic xref table. Decided here, once, for the same
    // reason as `pdfa`: the claim must not be re-read mid-run.
    let pdfa1 = fonts::pdfa1_kept(&doc, options.strip_metadata);
    // The Form XObject passes (src/formslim.rs) decide, also once and on the
    // input, whether they may run at all: never on signed or PDF/A-claiming
    // documents, and the invisible-paint removal never where
    // a knockout group or an XObject-invoking Type 3 glyph exists.
    let form_gate = formslim::Gate::decide(&doc, pdfa);

    // Legacy-filter transcode (LZW / ASCII85 / ASCIIHex / RunLength chains →
    // one FlateDecode, src/legacy.rs), lossless. Non-image streams are
    // rewritten HERE, before the dedup passes and the content minifier, so
    // a transcoded content stream is then deduplicated, minified and
    // re-deflated like any other Flate stream. Image XObjects are planned
    // now but applied only AFTER the image planners have run: the planners
    // never see an LZW image as Flate, so this pass never newly hands an
    // image to a resampling path — it stays a pure re-encode. Counts as
    // work (it is a real size win on files nothing else touches).
    let legacy_plan = |images| {
        legacy::plan(
            &doc,
            options.deflate_backend,
            images,
            pdfa,
            MAX_REDEFLATE_BYTES,
            deadline,
        )
    };
    let legacy_images = legacy_plan(true);
    let legacy_streams = legacy_plan(false);
    deadline.check()?;
    let transcoded = !legacy_images.is_empty() || !legacy_streams.is_empty();
    legacy::apply(&mut doc, legacy_streams);

    // Remove paints that cannot change a pixel: a transparency-group form
    // painted at alpha constant exactly 0 (src/formslim.rs has the spec
    // argument and the declines). HERE — after the legacy transcode, so an
    // LZW content stream is readable, and before the dedup passes, the
    // content minifier and the placement walk, which then see the smaller
    // content and never the orphaned forms. Counts as work: it is a real size
    // win (2,167 of arxiv-attention's 2,555 heat-map cells).
    let invisible_dropped = formslim::drop_invisible_group_paints(&mut doc, form_gate);

    // Collapse repeated images first: every downstream step (placement
    // collection, decode/resize/re-encode, and the final write) then sees one
    // object instead of N identical ones.
    let merged_streams = dedup_streams(&mut doc);
    // A second, decoded-payload dedup collapses embedded font programs /
    // bitmaps that were written with differing (but decoded-identical) zlib
    // streams — the dominant duplication on text-heavy LaTeX exports. Neither
    // pass can undo the other's merges, so both run and both count as work.
    let merged_decoded = dedup_decoded_streams(&mut doc);
    deadline.check()?;

    // Opt-in form flattening, BEFORE every other planner: the appearance
    // streams it moves into page content must then be minified, re-deflated
    // and (if they carry images) planned like any other page content, and the
    // XFA / field-tree objects it orphans must already be unreferenced when
    // `prune_objects()` runs. A `None` plan is a decline — the document is
    // optimized exactly as it would have been with the flag off. Counts as
    // work: dropping a megabyte of XFA is the whole point.
    let flattened = options.flatten_forms
        && match forms::plan_flatten(&doc, pdfa) {
            Some(plan) => {
                forms::apply_flatten(&mut doc, plan);
                true
            }
            None => false,
        };

    // Minify page/Form content streams before anything parses them: the
    // planners below then read the same (verified-equivalent) operations from
    // smaller bytes. Counts as work — a file whose only win is a genuinely
    // smaller content re-emit deserves the rewrite (guarded so that pure
    // re-serialization does NOT count; see `replan_content`).
    let minified = minify_content_streams(&mut doc, options.deflate_backend, pdfa);
    deadline.check()?;

    // Plan every image in parallel: each is an independent decode -> resize ->
    // re-encode against an immutable &Document, so there is no shared mutable
    // state. Rayon propagates a worker panic to this thread, so the
    // `catch_unwind` boundary in `optimize_with_options` still holds
    // (`panic_in_the_pipeline_returns_the_input` pins that).
    let placements = collect_placements(&doc);
    let mut replacements: Vec<Replacement> = Vec::new();
    let mut sized: Vec<(ObjectId, (f32, f32))> = placements.into_iter().collect();
    sized.sort_unstable_by_key(|(id, _)| *id);
    for batch in budget_batches(sized, IMAGE_PLAN_BUDGET, |(id, _)| {
        plan_memory_estimate(&doc, *id)
    }) {
        let done: Vec<Replacement> = batch
            .into_par_iter()
            .filter(|_| !deadline.passed())
            .filter_map(|(id, rendered)| plan_replacement(&doc, id, rendered, options))
            .collect();
        replacements.extend(done);
    }
    deadline.check()?;

    // Plan font subsets on the still-immutable document (read-only; empty
    // when the option is off or anything at all disqualified the document —
    // see src/fonts.rs for the eligibility posture). Applied further down,
    // after the image replacements.
    let font_plans = if options.subset_fonts || options.convert_type1 {
        fonts::plan_font_subsets(
            &doc,
            options.subset_fonts,
            options.convert_type1,
            options.strip_hinting,
            pdfa,
        )
    } else {
        Vec::new()
    };

    // Plan lossless same-family Type1C union merges (read-only; empty unless
    // at least one family clears every byte-conservative precondition).
    let t1c_merge_plans = if options.subset_fonts {
        fonts::plan_type1c_merges(&doc, pdfa)
    } else {
        Vec::new()
    };

    // Plan lossless bitonal re-encodes — opt-in G4, default-on JBIG2
    // (read-only; empty when nothing qualified). No overlap with
    // `replacements`: the downsample paths require 8-bit samples or DCT
    // payloads, the bitonal pass requires 1-bit ones. JBIG2, unlike every
    // other `pdfa`-gated pass, runs on PDF/A claims: it re-stores the same samples under a filter PDF/A-1 and
    // PDF/A-2 both allow, and veraPDF raises no new rule on the PDF/A scans
    // it rewrites (docs/hunts/pdfa-jbig2-notes.md). The G4 opt-in was never
    // PDF/A-gated.
    deadline.check()?;
    let bitonal_plans = bitonal::plan_bitonal_recompressions(
        &doc,
        bitonal::BitonalTargets {
            g4: options.recompress_bitonal_images,
            jbig2: options.jbig2_bitonal_images,
        },
        deadline,
    );
    deadline.check()?;

    // Plan JPX (JPEG2000) → JPEG conversions; empty unless --allow-lossy
    // consented to encoding-class changes. Read-only planning, applied below.
    let jpx_plans = if options.allow_lossy_reencode {
        plan_jpx_conversions(&doc, options)
    } else {
        Vec::new()
    };

    // Gray-collapse work detection runs on the ORIGINAL document (the real
    // plan runs later, against post-replacement pixels, because a downsampled
    // candidate must be collapsed at its new geometry — and a downsample of a
    // channel-identical image is itself channel-identical). Only the yes/no
    // matters here: it decides whether a file with no other work still gets
    // rewritten.
    let gray_work = options.collapse_gray_images && !plan_gray_collapses(&doc).is_empty();

    // If we have no work to do at all, hand back the original bytes.
    // Note: the serialization-time passes — pack_object_streams, the
    // row-filter choice for Flate images, the final re-deflate, and the
    // xref-stream compression — are deliberately NOT counted as work here
    // (`refilter_alone_does_not_rewrite_an_otherwise_unchanged_file` pins the
    // row-filter case). Rewriting a file we otherwise decided not to touch
    // would break the "declined everything ⇒ your exact bytes back" property
    // that `flate_ineligible_images_are_untouched` and friends pin; they only
    // apply to files we were already going to rewrite. Pinned by
    // `serialization_wins_do_not_rewrite_an_otherwise_unchanged_file`.
    // `merged_streams` and `merged_decoded` count as work: the dedup passes
    // may have collapsed repeated images or identical embedded font programs
    // even when nothing needed downsampling, and discarding that would throw
    // away a real size win.
    //
    // The strips count too: whoever asks for them wants the data gone.
    let stripped = (options.strip_metadata && strip_key(&mut doc, b"Metadata"))
        | (options.strip_private_data && strip_key(&mut doc, b"PieceInfo"));
    let nothing_else_qualified = replacements.is_empty()
        && font_plans.is_empty()
        && t1c_merge_plans.is_empty()
        && bitonal_plans.is_empty()
        && jpx_plans.is_empty()
        && !options.strip_accessibility
        && !stripped
        && !merged_streams
        && !merged_decoded
        && !minified
        && !flattened
        && !transcoded
        && !invisible_dropped
        && !gray_work;

    // The JPEG Huffman re-optimizer normally runs at the end of the pipeline,
    // after every stream this pass replaces is in place. But for a document
    // nothing else qualified to touch there is nothing to wait for, and the
    // question "is there any work at all" can only be answered by doing the
    // entropy analysis anyway — so run the real pass here and keep its answer,
    // instead of probing with a throwaway analysis and then redoing it below.
    // It has to be asked: a PDF whose only win is pass-through JPEGs with
    // unoptimized Huffman tables is a real win, not a serialization detail,
    // and must not be declined.
    let jpeg_huffman_done = nothing_else_qualified;
    let jpeg_huffman_work = jpeg_huffman_done && reoptimize_jpeg_streams(&mut doc, pdfa, deadline);
    deadline.check()?;

    if nothing_else_qualified
        && !jpeg_huffman_work
        // Same story for the opt-in Type1C hint strip: it is real work, and
        // it is the only thing that happens in a `--strip-hinting` run over a
        // document whose fonts nothing else qualifies to touch.
        && !(options.strip_hinting && fonts::any_type1c_hint_work(&doc, pdfa))
    {
        return Err(UnchangedReason::NothingToGain);
    }

    for r in replacements {
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(r.id) {
            stream.set_content(r.content);
            stream.dict.set("Width", Object::Integer(r.width));
            stream.dict.set("Height", Object::Integer(r.height));
            match r.dict_update {
                DictUpdate::Dct => {}
                DictUpdate::Flate { decode_parms } => {
                    // Normalize /Filter to the scalar name (the array form was
                    // accepted on input) and write parms matching the new payload.
                    stream
                        .dict
                        .set("Filter", Object::Name(b"FlateDecode".to_vec()));
                    match decode_parms {
                        Some(parms) => stream.dict.set("DecodeParms", Object::Dictionary(parms)),
                        None => {
                            stream.dict.remove(b"DecodeParms");
                        }
                    }
                }
                DictUpdate::FlateToJpeg => {
                    // Phase 7 spike: the payload is now a raw JPEG. Any
                    // /DecodeParms belonged to the old Flate encoding and
                    // must go; /ColorSpace and /BitsPerComponent still match
                    // (see the variant's doc — channel count is preserved).
                    stream
                        .dict
                        .set("Filter", Object::Name(b"DCTDecode".to_vec()));
                    stream.dict.remove(b"DecodeParms");
                }
                DictUpdate::IndexedToFlate {
                    decode_parms,
                    colorspace,
                } => {
                    stream.dict.set("ColorSpace", colorspace);
                    stream
                        .dict
                        .set("Filter", Object::Name(b"FlateDecode".to_vec()));
                    match decode_parms {
                        Some(parms) => stream.dict.set("DecodeParms", Object::Dictionary(parms)),
                        None => {
                            stream.dict.remove(b"DecodeParms");
                        }
                    }
                }
                DictUpdate::IndexedToJpeg { colorspace } => {
                    stream.dict.set("ColorSpace", colorspace);
                    stream
                        .dict
                        .set("Filter", Object::Name(b"DCTDecode".to_vec()));
                    stream.dict.remove(b"DecodeParms");
                }
            }
            // D-M2: the paired /SMask is applied atomically with the base —
            // never one side alone. The mask stream keeps /ColorSpace
            // /DeviceGray and /BitsPerComponent 8; it gains the new
            // /Width//Height, the scalar /Filter /FlateDecode, and drops any
            // stale /DecodeParms its old encoding carried.
            if let Some(smask) = r.smask {
                if let Ok(Object::Stream(mask_stream)) = doc.get_object_mut(smask.mask_id) {
                    mask_stream.set_content(smask.content);
                    mask_stream.dict.set("Width", Object::Integer(smask.width));
                    mask_stream
                        .dict
                        .set("Height", Object::Integer(smask.height));
                    mask_stream
                        .dict
                        .set("Filter", Object::Name(b"FlateDecode".to_vec()));
                    mask_stream.dict.remove(b"DecodeParms");
                }
            }
        }
    }

    // Apply bitonal replacements: new payload plus its filter — G4 with
    // normalized parms, or JBIG2, which needs none. `/Width`/`/Height` are
    // untouched — neither transform resamples.
    for r in bitonal_plans {
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(r.id) {
            stream.set_content(r.content);
            match r.encoding {
                bitonal::BitonalEncoding::G4 { columns, rows } => {
                    stream
                        .dict
                        .set("Filter", Object::Name(b"CCITTFaxDecode".to_vec()));
                    stream.dict.set(
                        "DecodeParms",
                        Object::Dictionary(dictionary! {
                            "K" => -1_i64,
                            "Columns" => columns,
                            "Rows" => rows,
                            "BlackIs1" => false,
                        }),
                    );
                }
                bitonal::BitonalEncoding::Jbig2 => {
                    stream
                        .dict
                        .set("Filter", Object::Name(b"JBIG2Decode".to_vec()));
                    stream.dict.remove(b"DecodeParms");
                }
            }
        }
    }
    // `/JBIG2Decode` is PDF 1.4: `serialize::save_document` raises the
    // header for it (and every other feature the output uses) at save time.

    // Apply JPX→JPEG conversions: raw JPEG payload, explicit /ColorSpace
    // (the JP2 box that used to supply it is gone with the old payload),
    // /BitsPerComponent, and the codestream's authoritative geometry.
    for p in jpx_plans {
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(p.id) {
            stream.set_content(p.content);
            stream
                .dict
                .set("Filter", Object::Name(b"DCTDecode".to_vec()));
            stream
                .dict
                .set("ColorSpace", Object::Name(p.colorspace.to_vec()));
            stream.dict.set("BitsPerComponent", Object::Integer(8));
            stream.dict.set("Width", Object::Integer(p.width as i64));
            stream.dict.set("Height", Object::Integer(p.height as i64));
            stream.dict.remove(b"DecodeParms");
        }
    }

    // Legacy-filter image transcodes, planned before the image planners
    // (see the top of this function). No overlap with the replacements
    // above: every image planner declines non-Flate/DCT/JPX/CCITT filters.
    legacy::apply(&mut doc, legacy_images);

    // Collapse channel-identical DeviceRGB Flate images to DeviceGray.
    // Planned HERE — after the image replacements above are applied — so a
    // just-downsampled candidate is collapsed at its final geometry rather
    // than racing the downsample for the same stream.
    if options.collapse_gray_images {
        for g in plan_gray_collapses(&doc) {
            if let Ok(Object::Stream(stream)) = doc.get_object_mut(g.id) {
                stream.set_content(g.content);
                stream
                    .dict
                    .set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
                stream
                    .dict
                    .set("Filter", Object::Name(b"FlateDecode".to_vec()));
                match g.decode_parms {
                    Some(parms) => stream.dict.set("DecodeParms", Object::Dictionary(parms)),
                    None => {
                        stream.dict.remove(b"DecodeParms");
                    }
                }
            }
        }
    }

    fonts::apply_font_subsets(&mut doc, font_plans);
    fonts::apply_type1c_merges(&mut doc, t1c_merge_plans);

    // Type1C (CFF) hint stripping, under the same `--strip-hinting` consent as
    // the TrueType path. Runs after the font plans are applied so it also
    // covers the programs this run just produced — union merges and
    // Type1 → Type1C conversions — not only the ones nothing else touched.
    if options.strip_hinting {
        fonts::strip_type1c_hints(&mut doc, pdfa);
    }

    // Optionally strip the PDF's structure tree (accessibility metadata). This
    // is what Ghostscript's /ebook and /screen presets do silently: removes
    // /StructTreeRoot (the tree of StructElem objects screen readers navigate),
    // /MarkInfo, and /Lang from the catalog. Visually lossless; the resulting
    // PDF degrades from "tagged" to "untagged" and is no longer PDF/UA.
    // `prune_objects()` below drops the now-orphaned StructElem subtree.
    if options.strip_accessibility {
        if let Ok(catalog) = doc.catalog_mut() {
            catalog.remove(b"StructTreeRoot");
            catalog.remove(b"MarkInfo");
            catalog.remove(b"Lang");
        }
        strip_structure_links(&mut doc);
    }

    // Optionally drop every XMP packet. Producers that stamp a full packet on
    // each page and XObject can spend a double-digit percentage of the file on
    // metadata no viewer reads to render (adobe-spec: 134 packets, 860 KB,
    // 12% of the optimized output). The reference is what costs bytes; the
    // orphaned streams themselves go in `prune_objects()` below. It runs above,
    // before the check for any work at all.

    // Optionally drop every page-piece dictionary (ISO 32000-1 14.5): private
    // data an authoring application keeps beside the page it rendered.
    // Illustrator's is the extreme case — the entire editable artwork,
    // PostScript-encoded, next to the flattened page that draws it (295 KB of
    // a 374 KB corpus file). No conforming reader consults it to render;
    // dropping it costs round-trip editability in the producing application
    // and nothing else, which is why it is opt-in. As with `/Metadata`, only
    // the reference is removed here — `prune_objects()` below collects the
    // orphaned streams. It runs above as well.

    // Drop Form XObject keys that only restate their default (`/Matrix
    // [1 0 0 1 0 0]`, `/FormType 1`). Before the dedup fixpoint, so two forms
    // that differed only in spelling a default merge in THIS run rather than
    // the next one. Not counted as work: a serialization-level saving.
    formslim::slim_form_dicts(&mut doc, form_gate);

    // Merge true duplicate objects (identical serialized bytes -> same
    // canonical id, references redirected, duplicates removed) — iterated to a
    // FIXPOINT, alternating the non-stream and stream passes. One generation
    // is not enough: merging duplicate leaves remaps references, which can
    // make their *parents* newly byte-identical. Real-world shape (the NASA
    // repro): N byte-identical image streams that each referenced their own
    // copy of a duplicated ColorSpace object — the streams' dicts only become
    // identical after dedup_objects collapses the ColorSpaces, and merging the
    // streams can in turn make dicts referencing them identical. A single
    // generation per call left that cascade to the NEXT optimize call,
    // breaking idempotence. Terminates: every iteration that continues has
    // strictly removed at least one object. Runs before prune so the orphan
    // cleanup sees an already-compacted object set.
    if !dedup_to_fixpoint(&mut doc) {
        return Err(UnchangedReason::OverLimits);
    }
    // Share byte-identical direct `/Resources` dicts of forms through one
    // indirect object. AFTER the fixpoint, so the dicts' references are
    // already canonical (see `formslim::share_form_resources`); a shared dict
    // equal to an existing object then merges in the fixpoint re-run.
    if formslim::share_form_resources(&mut doc, form_gate) && !dedup_to_fixpoint(&mut doc) {
        return Err(UnchangedReason::OverLimits);
    }

    // Drop orphaned objects, then Flate-compress any uncompressed content
    // streams (DCTDecode images are skipped — Stream::compress only touches
    // streams without a /Filter).
    doc.prune_objects();
    if pdfa1 {
        keep_catalog_metadata_unfiltered(&mut doc);
    }
    doc.compress();

    // Rebuild the Huffman tables of every JPEG payload from its own symbol
    // statistics. Strictly lossless (the DCT coefficients never move; see
    // src/jpeghuff.rs), so it needs no consent flag and runs unconditionally.
    // Placed here, after every image decision, for the same reason as the
    // re-deflate below: it is a pure re-serialization of bytes already chosen.
    // Skipped when the "is there any work at all" check above already ran it —
    // which it only does for a document where nothing else qualified, so no
    // image decision came after it there either.
    if !jpeg_huffman_done {
        reoptimize_jpeg_streams(&mut doc, pdfa, deadline);
    }

    // Last planning-free pass: re-deflate every already-Flate stream with the
    // configured backend (zlib level 9, or zopfli when opted in). Under a
    // PDF/A claim, page content streams only.
    // Runs after EVERY other decision (images, fonts, bitonal, lossy, dedup,
    // prune, compress) so it is purely a serialization improvement and can
    // never influence, or be influenced by, what the planners chose.
    //
    // Right before it, the lossless row-filter choice for Flate images
    // (plain or the best uniform PNG filter over the same samples). Same
    // posture: after every decision, after `doc.compress()` (an image it
    // just deflated would otherwise first qualify on the NEXT run), a pure
    // re-encoding. Two images with identical samples but differently
    // predicted rows can come out byte-identical, so the dedup fixpoint runs
    // again when anything changed — otherwise the next run would merge them.
    // Not counted as work, like the re-deflate itself: a file nothing else
    // touches keeps the "declined everything => your exact bytes" contract.
    let refiltered = refilter_flate_images(&mut doc, options.deflate_backend, pdfa, deadline);
    deadline.check()?;
    if !refiltered.is_empty() {
        if !dedup_to_fixpoint(&mut doc) {
            return Err(UnchangedReason::OverLimits);
        }
        doc.prune_objects();
    }
    redeflate_flate_streams(
        &mut doc,
        options.deflate_backend,
        pdfa,
        &refiltered,
        deadline,
    );
    deadline.check()?;

    // Renumber to a contiguous id space so the saved trailer /Size matches the
    // highest object number. Without this, lopdf 0.41's classic save emits a
    // /Size that's slightly too high, which `qpdf --check` flags (benign, but
    // we want strictly clean output for email recipients / strict readers).
    null_dangling_references(&mut doc);
    doc.renumber_objects();

    strip_stale_xref_trailer_keys(&mut doc);

    let handler_floor = encryption.as_ref().map(|plan| plan.min_version);
    let out = save_document(&mut doc, options, pdfa1, handler_floor)?;
    // Re-encryption loads the finished file twice; the working document is
    // done and must not sit in memory beside those copies.
    drop(doc);
    deadline.check()?;
    match encryption {
        None => Ok((out, signatures)),
        // The proof failed somewhere: the input comes back unchanged rather
        // than as an unencrypted or unproven file.
        Some(plan) => encrypt::reencrypt(&out, &plan, options.deflate_backend)
            .map(|out| (out, signatures))
            .ok_or(UnchangedReason::Encrypted),
    }
}

/// Exempt the catalog `/Metadata` stream from `doc.compress()`, so a PDF/A-1
/// file keeps the unfiltered XMP packet ISO 19005-1 6.7.2 requires (the rule
/// exists so non-PDF tools can find the packet by scanning the raw bytes).
/// The stream keeps the exact bytes it arrived with: it is never decoded
/// here, and the passes that rewrite filtered streams already decline a
/// PDF/A document (`pdfa`), so an input whose XMP was filtered keeps that
/// filter too. Called only when `fonts::pdfa1_kept` said yes on the input.
fn keep_catalog_metadata_unfiltered(doc: &mut Document) {
    let Some(mut id) = doc
        .catalog()
        .ok()
        .and_then(|catalog| catalog.get(b"Metadata").ok())
        .and_then(|meta| meta.as_reference().ok())
    else {
        return;
    };
    // Follow a reference chain the same 8 links `fonts::pdfa1_kept` does.
    for _ in 0..8 {
        match doc.get_object(id) {
            Ok(Object::Reference(next)) => id = *next,
            _ => break,
        }
    }
    if let Ok(Object::Stream(stream)) = doc.get_object_mut(id) {
        stream.allows_compression = false;
    }
}

/// Drop trailer entries that describe the *input's* cross-reference section.
///
/// lopdf seeds `Document::trailer` from the file's last trailer dictionary and
/// copies whatever survives into the cross-reference stream it synthesizes at
/// save time. Most xref keys are overwritten there (`/Type`, `/Size`, `/W`,
/// `/Index`, `/Length`), but `/DecodeParms`, `/Filter`, `/Prev` and `/XRefStm`
/// are not — they leak through and describe bytes that no longer exist.
///
/// This is not hypothetical. `corpus/adobe-spec.pdf` (Distiller 8.1.0) ends in
/// a *classic* `trailer` dictionary that nonetheless carries a full xref-stream
/// key set, including `/DecodeParms<</Columns 5/Predictor 12>>`. Carried into
/// picamatl's output that predictor declaration sat on top of the unpredicted
/// 7-bytes-per-row payload `compress_xref_stream` had just deflated, so every
/// strict reader failed to decode the table and fell back to reconstruction
/// (Ghostscript: "The /Prev entry in an XrefStm dictionary did not point to an
/// XrefStm" / "xref table was repaired").
///
/// The generic stream keys `/F`, `/FFilter`, `/FDecodeParms` and `/DL`
/// (ISO 32000-1 Table 5) go too: they are never trailer keys, and copied onto
/// the output's xref stream `/F` would declare its data external.
///
/// The writer owns the cross-reference section; nothing the reader saw about
/// the old one may survive into the new one. The stream-only keys a CLASSIC
/// trailer must not carry (`/Type /XRef`, `/W`, `/Index`) are dropped at save
/// time, once the xref form is known (`serialize::save_document`).
fn strip_stale_xref_trailer_keys(doc: &mut Document) {
    for key in [
        b"DecodeParms".as_slice(),
        b"Filter",
        b"Prev",
        b"XRefStm",
        b"Length",
        b"F",
        b"FFilter",
        b"FDecodeParms",
        b"DL",
    ] {
        doc.trailer.remove(key);
    }
}

/// Inflation ceiling for the final re-deflate pass. A stream that expands past
/// this is left exactly as it arrived — the same decompression-bomb posture
/// `inflate_capped` enforces everywhere else in the crate.
const MAX_REDEFLATE_BYTES: usize = 128 * 1024 * 1024;

/// Memory budget for concurrent lossless JPEG re-tabling. Each call needs up
/// to ~72x its JPEG's size (see `jpeghuff::memory_estimate`); running every
/// JPEG at once peaked at 2 GB on a 32 MB PDF of eight photos. Within the
/// budget the work still runs in parallel; past it, JPEGs wait for a later
/// batch. Nothing is skipped: a single JPEG whose estimate alone exceeds the
/// budget runs in a batch by itself.
const JPEG_REWRITE_BUDGET: usize = 1 << 30;

/// Split `items` into batches whose summed `cost` stays within `budget`
/// (first-fit, largest first). An item costing more than the whole budget
/// gets a batch of its own — it is never dropped. Batches only change WHEN
/// work runs, never WHAT it computes, so output bytes are unaffected.
fn budget_batches<T>(mut items: Vec<T>, budget: usize, cost: impl Fn(&T) -> usize) -> Vec<Vec<T>> {
    let mut costed: Vec<(usize, T)> = items.drain(..).map(|t| (cost(&t), t)).collect();
    costed.sort_by_key(|c| std::cmp::Reverse(c.0));
    let mut batches: Vec<(usize, Vec<T>)> = Vec::new();
    for (c, item) in costed {
        match batches
            .iter_mut()
            .find(|(used, _)| used.saturating_add(c) <= budget)
        {
            Some((used, batch)) => {
                *used += c;
                batch.push(item);
            }
            None => batches.push((c, vec![item])),
        }
    }
    batches.into_iter().map(|(_, b)| b).collect()
}

/// Re-optimize the Huffman tables of every raw `/DCTDecode` payload in the
/// document. Returns true when at least one stream was replaced — the answer
/// `try_optimize` needs for a document nothing else qualified to touch, where
/// this pass is the only thing standing between "hand back the input bytes"
/// and a real win.
///
/// This is the JPEG analogue of [`redeflate_flate_streams`]: an entropy-coding
/// improvement over bytes whose *content* is already decided. It is strictly
/// lossless — [`jpeghuff::optimize`] never touches a DCT coefficient and
/// verifies its own output decodes back to the identical token sequence — so
/// unlike the image paths it needs no pixel contract and no opt-in.
///
/// Streams picamatl re-encoded itself carry mozjpeg's already-optimal tables and
/// simply decline (nothing is smaller). The headroom is in the JPEGs the image
/// path passes through untouched: CMYK/Separation payloads, and any image
/// whose effective DPI is already at target.
fn reoptimize_jpeg_streams(doc: &mut Document, pdfa: bool, deadline: Deadline) -> bool {
    if pdfa {
        return false;
    }

    // Collect first (classification resolves references against the immutable
    // document), then do the entropy work off-document, in parallel batches
    // that fit the memory budget.
    let candidates: Vec<(ObjectId, &[u8])> = doc
        .objects
        .iter()
        .filter_map(|(&id, obj)| {
            let Object::Stream(stream) = obj else {
                return None;
            };
            let filter = stream.dict.get(b"Filter").ok()?;
            matches!(classify_filter(doc, filter), FilterClass::DctOnly)
                .then_some((id, stream.content.as_slice()))
        })
        .collect();

    let mut shrunk: Vec<(ObjectId, Vec<u8>)> = Vec::new();
    for batch in budget_batches(candidates, JPEG_REWRITE_BUDGET, |(_, data)| {
        jpeghuff::memory_estimate(data)
    }) {
        let done: Vec<(ObjectId, Vec<u8>)> = batch
            .into_par_iter()
            .filter(|_| !deadline.passed())
            .filter_map(|(id, data)| jpeghuff::optimize(data).map(|out| (id, out)))
            .collect();
        shrunk.extend(done);
    }

    let mut changed = false;
    for (id, content) in shrunk {
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(id) {
            stream.set_content(content); // keeps /Length in sync
                                         // Counted only when a stream really was rewritten: an id that no
                                         // longer resolves is not work done.
            changed = true;
        }
    }
    changed
}

/// Final lossless re-deflate pass: every stream whose `/Filter` is exactly
/// `FlateDecode` is inflated and re-deflated at zlib level 9, keeping the
/// result only when it is STRICTLY smaller and verified to inflate back to the
/// original bytes.
///
/// This is a serialization change and nothing else. `/Filter` and
/// `/DecodeParms` are untouched, so any PNG/TIFF predictor still applies to
/// exactly the same post-inflate bytes: every reader decodes what it decoded
/// before, byte for byte. No pixel is resampled and no encoding class moves,
/// which is why it needs no consent flag — it is the same class of work
/// `doc.compress()` already does by default, extended to streams that arrived
/// with a producer's (often weaker) deflate output.
///
/// Idempotent: a second pass re-deflates already-level-9 output to the same
/// size, which fails the strictly-smaller test and changes nothing.
///
/// On a PDF/A-declared document (`pdfa`) only page content streams — every
/// stream a page names in `/Contents` — are re-deflated: same decoded bytes,
/// same `/Filter` and `/DecodeParms`, and Flate is allowed by every PDF/A
/// part, so veraPDF raises nothing new (see
/// docs/hunts/pdfa-content-redeflate-notes.md). Every other stream of such a
/// document, Form XObjects and the catalog XMP included, is left exactly as
/// it arrived. Signed documents are NOT declined: see the module header of
/// `src/signatures.rs` for why a signature guard here protects nothing.
///
/// `skip` holds the images [`refilter_flate_images`] just re-encoded with this
/// same backend, whose re-deflate could only reproduce the payload they
/// already have (empty everywhere else).
fn redeflate_flate_streams(
    doc: &mut Document,
    backend: DeflateBackend,
    pdfa: bool,
    skip: &HashSet<ObjectId>,
    deadline: Deadline,
) {
    // Under a PDF/A claim only page content streams are re-deflated: their
    // decoded bytes stay identical, `/Filter` and `/DecodeParms` stay as
    // they are, and Flate is allowed by every PDF/A part, so nothing a
    // validator checks moves (docs/hunts/pdfa-content-redeflate-notes.md).
    // Every other stream of a PDF/A document is still left as it arrived.
    let pdfa_contents: Option<HashSet<ObjectId>> = pdfa.then(|| page_content_ids(doc));

    // Collect first: classification resolves references against the immutable
    // document, while the deflate work itself happens off the document
    // entirely, in parallel.
    let candidates: Vec<(ObjectId, Vec<u8>)> = doc
        .objects
        .iter()
        .filter_map(|(&id, obj)| {
            let Object::Stream(stream) = obj else {
                return None;
            };
            if skip.contains(&id) {
                return None;
            }
            if pdfa_contents.as_ref().is_some_and(|ids| !ids.contains(&id)) {
                return None;
            }
            // Object and cross-reference streams are the writer's business:
            // lopdf rebuilds both from scratch at save time (and the xref
            // stream is deflated by `compress_xref_stream` afterwards).
            if matches!(stream.dict.get(b"Type"),
                Ok(Object::Name(n)) if n == b"ObjStm" || n == b"XRef")
            {
                return None;
            }
            let filter = stream.dict.get(b"Filter").ok()?;
            matches!(classify_filter(doc, filter), FilterClass::FlateOnly)
                .then(|| (id, stream.content.clone()))
        })
        .collect();

    let shrunk: Vec<(ObjectId, Vec<u8>)> = candidates
        .into_par_iter()
        .filter(|_| !deadline.passed())
        .filter_map(|(id, content)| replan_deflate(&content, backend).map(|out| (id, out)))
        .collect();

    for (id, content) in shrunk {
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(id) {
            stream.set_content(content); // keeps /Length in sync
        }
    }
}

/// Every stream some page names in its `/Contents` (a single stream or the
/// elements of an array), as `Document::get_page_contents` resolves them.
fn page_content_ids(doc: &Document) -> HashSet<ObjectId> {
    doc.get_pages()
        .into_values()
        .flat_map(|page_id| doc.get_page_contents(page_id))
        .collect()
}

/// Inflate and re-deflate one Flate payload. `None` (leave the stream exactly
/// as it is) unless the new payload is strictly smaller AND inflates back
/// byte-identically — deflate is lossless, so that equality must be exact.
fn replan_deflate(content: &[u8], backend: DeflateBackend) -> Option<Vec<u8>> {
    let plain = inflate_capped(content, MAX_REDEFLATE_BYTES)?;
    let out = deflate_backend(&plain, backend)?;
    #[cfg(test)]
    let out = tests::faulty("redeflate", out);
    if out.len() >= content.len() {
        return None;
    }
    (inflate_capped(&out, plain.len())? == plain).then_some(out)
}

/// Memory budget for concurrent PNG re-filtering ([`refilter_flate_images`]).
/// One image holds its stored payload, the inflated rows, the defiltered
/// samples, one filtered candidate and two deflate outputs at once — priced
/// at six times the inflated size. Within the budget images run in parallel;
/// past it they wait for a later batch, and an image over budget on its own
/// runs alone. Nothing is skipped.
const REFILTER_BUDGET: usize = 1 << 30;

/// One Flate image XObject [`refilter_flate_images`] may re-encode: its
/// geometry, its channel count (the PNG predictor's `/Colors`) and whether
/// the stored rows are PNG-predicted today.
struct RefilterJob<'a> {
    id: ObjectId,
    content: &'a [u8],
    width: u32,
    height: u32,
    channels: usize,
    predicted: bool,
}

/// A planned re-encode. `parms` is `Some(new /DecodeParms or None)` when the
/// row filter changed (the dict is rewritten to match), `None` when only the
/// payload changed under the SAME row bytes (a zopfli re-deflate of the
/// stored rows, dict untouched — exactly what the final re-deflate would
/// have shipped).
struct Refilter {
    id: ObjectId,
    content: Vec<u8>,
    parms: Option<Option<lopdf::Dictionary>>,
}

/// Lossless row-filter selection for Flate images picamatl otherwise keeps:
/// every 8-bit, single-`FlateDecode` image XObject (and `/SMask`) is decoded
/// to its raw samples and re-encoded under plain rows or the best uniform PNG
/// filter ([`best_flate_raster`] over [`REFILTER_TAGS`]) — including the
/// images the downsample planners just re-encoded under plain-vs-Up. The samples never change — only how the
/// rows are predicted before deflate — so, like the re-deflate pass, this
/// needs no consent flag; `/Decode`, a color-key `/Mask` and every other dict
/// key still apply to identical samples and are preserved. Only `/Filter`
/// (normalized to the scalar name) and `/DecodeParms` (`/Predictor 15` with
/// the image's geometry, or removed for plain rows) are rewritten.
///
/// Scope (anything else is left exactly as it is): `/BitsPerComponent 8`, no
/// `/ImageMask`, a color space with a certain component count of 1-4
/// (Gray/RGB/CMYK, ICCBased N, Indexed, Cal*, Lab, Separation, DeviceN of up
/// to four) or none at all for an image some image uses as its `/SMask`, and
/// stored rows that are either plain or PNG-predicted with parms matching
/// the image ([`flate_encoding`]: TIFF Predictor 2, parms arrays/references
/// and mismatched `/Colors`/`/Columns` decline). The inflated length must be
/// exact.
///
/// A new encoding ships only when it is STRICTLY cheaper — with the
/// predictor paying [`PARMS_OVERHEAD`] — than both the stored payload and a
/// level-9 re-deflate of the stored rows (what the final re-deflate would
/// ship anyway), and only after it decodes back to the identical samples.
/// Under [`DeflateBackend::Zopfli`] the filter is still chosen on zlib level
/// 9 (zopfli per candidate would be ~5x the zopfli bill for a choice zlib
/// already ranks), then the winner AND the stored rows are both zopflied and
/// the smaller ships, so the zopfli lane is never larger than the final
/// re-deflate alone would make it.
///
/// Idempotent: the choice is a pure function of the samples, and on a re-run
/// the stored rows ARE the winner's rows, so nothing is strictly cheaper.
///
/// Returns the ids it rewrote; the final re-deflate skips them (their
/// payload is already the backend's output for these rows). Declined
/// wholesale for PDF/A documents.
fn refilter_flate_images(
    doc: &mut Document,
    backend: DeflateBackend,
    pdfa: bool,
    deadline: Deadline,
) -> HashSet<ObjectId> {
    let planned = plan_refilters(doc, backend, pdfa, deadline);
    let mut written = HashSet::new();
    for r in planned {
        if let Ok(Object::Stream(stream)) = doc.get_object_mut(r.id) {
            stream.set_content(r.content); // keeps /Length in sync
            if let Some(parms) = r.parms {
                stream
                    .dict
                    .set("Filter", Object::Name(b"FlateDecode".to_vec()));
                match parms {
                    Some(p) => stream.dict.set("DecodeParms", Object::Dictionary(p)),
                    None => {
                        stream.dict.remove(b"DecodeParms");
                    }
                }
            }
            written.insert(r.id);
        }
    }
    written
}

/// The read-only planning half of [`refilter_flate_images`]: every planned
/// re-encode, computed in memory-budgeted parallel batches.
fn plan_refilters(
    doc: &Document,
    backend: DeflateBackend,
    pdfa: bool,
    deadline: Deadline,
) -> Vec<Refilter> {
    if pdfa {
        return Vec::new();
    }
    let is_image =
        |s: &lopdf::Stream| matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image");
    let smask_ids: HashSet<ObjectId> = doc
        .objects
        .values()
        .filter_map(|obj| match obj {
            Object::Stream(s) if is_image(s) => match s.dict.get(b"SMask") {
                Ok(Object::Reference(r)) => Some(*r),
                _ => None,
            },
            _ => None,
        })
        .collect();

    let jobs: Vec<RefilterJob> = doc
        .objects
        .iter()
        .filter_map(|(&id, obj)| {
            let Object::Stream(stream) = obj else {
                return None;
            };
            if !is_image(stream) {
                return None;
            }
            refilter_job(doc, id, stream, &smask_ids)
        })
        .collect();

    let mut planned: Vec<Refilter> = Vec::new();
    for batch in budget_batches(jobs, REFILTER_BUDGET, |j| {
        let stored = (j.width as usize * j.channels + usize::from(j.predicted))
            .saturating_mul(j.height as usize);
        stored.saturating_mul(6).saturating_add(j.content.len())
    }) {
        let done: Vec<Refilter> = batch
            .into_par_iter()
            .filter(|_| !deadline.passed())
            .filter_map(|j| plan_refilter(&j, backend))
            .collect();
        planned.extend(done);
    }
    planned
}

/// The eligibility gates of [`refilter_flate_images`] for one image stream.
/// `None` on any doubt (stream untouched).
fn refilter_job<'a>(
    doc: &Document,
    id: ObjectId,
    stream: &'a lopdf::Stream,
    smask_ids: &HashSet<ObjectId>,
) -> Option<RefilterJob<'a>> {
    let dict = &stream.dict;
    if !matches!(
        classify_filter(doc, dict.get(b"Filter").ok()?),
        FilterClass::FlateOnly
    ) {
        return None;
    }
    if dict
        .get(b"ImageMask")
        .is_ok_and(|o| matches!(resolve(doc, o), Object::Boolean(true)))
    {
        return None;
    }
    let int = |key: &[u8]| resolve(doc, dict.get(key).ok()?).as_i64().ok();
    if int(b"BitsPerComponent")? != 8 {
        return None;
    }
    let width = u32::try_from(int(b"Width")?).ok().filter(|&w| w > 0)?;
    let height = u32::try_from(int(b"Height")?).ok().filter(|&h| h > 0)?;
    let channels = if dict.get(b"ColorSpace").is_ok() {
        colorspace_component_count(doc, dict)?
    } else if smask_ids.contains(&id) {
        1
    } else {
        return None;
    };
    if !(1..=4).contains(&channels)
        || !raster_within_budget(u64::from(width), u64::from(height), channels as u64)
    {
        return None;
    }
    let predicted = match flate_encoding(dict, channels, width)? {
        FlateEncoding::Plain => false,
        FlateEncoding::PngPredictor => true,
    };
    Some(RefilterJob {
        id,
        content: &stream.content,
        width,
        height,
        channels,
        predicted,
    })
}

/// Plan one [`refilter_flate_images`] re-encode (pure; see there for the
/// cost rule and the zopfli handling). Every shipped payload is decoded back
/// and must reproduce the stored samples (or, for a payload-only change, the
/// stored rows) exactly.
fn plan_refilter(job: &RefilterJob, backend: DeflateBackend) -> Option<Refilter> {
    let channels = job.channels;
    let bytes_per_row = (job.width as usize).checked_mul(channels)?;
    let stored_row = bytes_per_row + usize::from(job.predicted);
    let stored_len = stored_row.checked_mul(job.height as usize)?;
    let rows = inflate_capped(job.content, stored_len)?;
    if rows.len() != stored_len {
        return None;
    }
    let defiltered;
    let raw: &[u8] = if job.predicted {
        defiltered = png_defilter(&rows, channels, bytes_per_row)?;
        &defiltered
    } else {
        &rows
    };
    let stored_parms = if job.predicted { PARMS_OVERHEAD } else { 0 };
    let parms_cost = |tag: Option<u8>| if tag.is_some() { PARMS_OVERHEAD } else { 0 };

    // What the pipeline ships for this stream without this pass: the stored
    // payload, or the final re-deflate's level-9 output when smaller.
    let reflated = deflate_level9(&rows)?;
    let baseline = job.content.len().min(reflated.len()) + stored_parms;
    drop(reflated);
    let (payload, tag) = best_flate_raster(raw, bytes_per_row, channels, REFILTER_TAGS)?;
    if payload.len() + parms_cost(tag) >= baseline {
        return None;
    }

    let (content, new_rows) = match backend {
        DeflateBackend::Zlib => (payload, true),
        DeflateBackend::Zopfli => {
            drop(payload);
            let winner_rows = match tag {
                Some(t) => png_filter(raw, bytes_per_row, channels, t),
                None => raw.to_vec(),
            };
            let new_z = deflate_zopfli(&winner_rows)?;
            drop(winner_rows);
            let stored_z = deflate_zopfli(&rows)?;
            let stored_best = job.content.len().min(stored_z.len()) + stored_parms;
            if new_z.len() + parms_cost(tag) < stored_best {
                (new_z, true)
            } else if stored_z.len() < job.content.len() {
                (stored_z, false)
            } else {
                return None;
            }
        }
    };

    if new_rows {
        flate_raster_round_trips(&content, tag.is_some(), raw, job.width, channels).then(|| {
            Refilter {
                id: job.id,
                content,
                parms: Some(tag.map(|_| png_decode_parms(channels, job.width))),
            }
        })
    } else {
        (inflate_capped(&content, stored_len)? == rows).then_some(Refilter {
            id: job.id,
            content,
            parms: None,
        })
    }
}

#[cfg(test)]
mod tests;
