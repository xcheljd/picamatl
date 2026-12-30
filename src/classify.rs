//! Image content classification: line art, and the `--figure-dpi` figure gate.
//!
//! Both classifiers are heuristics over one histogram pass ([`LineArtMetrics`])
//! computed on DECODED SOURCE pixels. They only ever answer "leave today's
//! behavior in place" or "do the thing the option asked for"; every decode
//! failure fails open. The tuning constants and their calibration corpora are
//! documented on the constants themselves.

use image::DynamicImage;
use lopdf::Document;

use crate::cmyk::decode_cmyk_jpeg_scaled;
use crate::{
    decode_flate_image, decode_indexed_flate_image, decode_jpeg, is_indexed, jpeg_route,
    FilterClass, JpegRoute,
};

/// Metrics behind the line-art guard, computed in a single pass over decoded
/// 8-bit samples. See [`looks_like_line_art`] for the thresholds and the
/// measured per-class values.
pub(crate) struct LineArtMetrics {
    /// Fraction of pixels sharing the single most common quantized color.
    pub(crate) background: f64,
    /// Fraction of pixels covered by the 8 most common quantized colors.
    pub(crate) palette: f64,
    /// Fraction of pixels whose right or lower neighbor differs by more than
    /// `EDGE_STEP` in any channel.
    pub(crate) edges: f64,
}

/// Channel step that counts as a sharp edge between neighboring samples.
const EDGE_STEP: u8 = 48;

/// Widest buffer [`line_art_metrics`] will histogram. The quantized key packs
/// 5 bits per channel, so four channels — CMYK, the widest thing any decode
/// route in this crate produces — is a 20-bit key, i.e. a 4 MiB `Vec<u32>`
/// that `calloc` hands back as zero pages. Nothing here decodes wider.
const METRICS_MAX_CHANNELS: usize = 4;

/// Compute the [`LineArtMetrics`] of an interleaved 8-bit buffer (`channels`
/// samples per pixel, `w * h * channels` bytes). Colors are quantized to 5 bits
/// per channel before histogramming, so anti-aliasing fringes and mild noise do
/// not shatter a flat region into thousands of distinct "colors".
pub(crate) fn line_art_metrics(pixels: &[u8], channels: usize, w: u32, h: u32) -> LineArtMetrics {
    // A channel count outside the key width has no metrics we can compute, so
    // report the all-zero shape — which fails every gate built on top of this
    // ([`looks_like_line_art`] needs a HIGH background, [`image_is_figure_like`]
    // a mid-band one). Unreachable today (callers pass 1, 3, or 4); it is the
    // "any doubt declines" default the rest of the pipeline uses.
    if channels == 0 || channels > METRICS_MAX_CHANNELS {
        return LineArtMetrics {
            background: 0.0,
            palette: 0.0,
            edges: 0.0,
        };
    }
    let total = (w as usize) * (h as usize);
    // Callers hand over buffers they have already sized exactly; a short one
    // would index past the end, so it reports the all-zero shape instead.
    if pixels.len() < total.saturating_mul(channels) {
        return LineArtMetrics {
            background: 0.0,
            palette: 0.0,
            edges: 0.0,
        };
    }
    // Direct-indexed array rather than a `HashMap`: the quantized key is dense
    // and bounded (5 bits per channel), so the counts are byte-identical at a
    // fraction of the cost. Worth doing because this runs over every decoded
    // pixel of every candidate on the `--allow-lossy` and `--figure-dpi` paths.
    let mut histogram = vec![0u32; 1usize << (5 * channels)];
    let quantized = |i: usize| -> u32 {
        let px = &pixels[i * channels..i * channels + channels];
        px.iter()
            .fold(0u32, |acc, s| (acc << 5) | u32::from(s >> 3))
    };
    let mut edges = 0usize;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let i = y * w as usize + x;
            histogram[quantized(i) as usize] += 1;
            let here = &pixels[i * channels..i * channels + channels];
            let step = |other: &[u8]| {
                here.iter()
                    .zip(other)
                    .any(|(a, b)| a.abs_diff(*b) > EDGE_STEP)
            };
            let right = (x + 1 < w as usize)
                .then(|| (i + 1) * channels)
                .is_some_and(|j| step(&pixels[j..j + channels]));
            let down = (y + 1 < h as usize)
                .then(|| (i + w as usize) * channels)
                .is_some_and(|j| step(&pixels[j..j + channels]));
            if right || down {
                edges += 1;
            }
        }
    }
    // Only the top-1 and top-8 sums are ever needed, so keep a descending
    // 8-slot ladder in one linear scan instead of sorting a table that is
    // mostly zeros (and, for CMYK, a million entries long). Equal counts may
    // land in either order; the SUM of the top n does not care.
    let mut top = [0u32; 8];
    for &count in &histogram {
        if count <= top[7] {
            continue;
        }
        top[7] = count;
        let mut k = 7;
        while k > 0 && top[k] > top[k - 1] {
            top.swap(k, k - 1);
            k -= 1;
        }
    }
    let sum_top = |n: usize| -> u64 { top.iter().take(n).map(|c| u64::from(*c)).sum() };
    let total_f = total.max(1) as f64;
    LineArtMetrics {
        background: sum_top(1) as f64 / total_f,
        palette: sum_top(8) as f64 / total_f,
        edges: edges as f64 / total_f,
    }
}

/// Phase 7 (post-spike human review): decline the lossy Flate→JPEG conversion
/// for line-art-like content — thin curves/dashes on a flat background, few
/// distinct colors, sharp edges. On this class DCT produces exactly the defects
/// the side-by-side review flagged (background mottling, muddied dash-dot
/// lines, hairline color shift), and the 5%-savings guard is no protection: a
/// JPEG of line art beats a mediocre deflate almost every time, so savings
/// alone always says "convert".
///
/// The signature is "mostly one flat background color, a handful of ink colors
/// on top, and only a thin scattering of sharp transitions": a dominant
/// background covering ≥ 75% of the image, the top 8 quantized colors covering
/// ≥ 90%, and fewer than 8% of pixels sitting on a sharp edge. Rasterized
/// plots/photographs fail the first two by a wide margin — their color mass is
/// spread across gradients — and dense high-contrast raster content fails the
/// third.
///
/// Measured values on the Phase 7 review corpus (`target/spike/nasa.off.pdf`
/// and `sample.off.pdf`, the flag-OFF outputs the census diffed):
///
/// | class | objs | background | palette(8) | edges | verdict |
/// | --- | --- | ---: | ---: | ---: | --- |
/// | line-art plug profiles (p12) | 59–61 | 0.909–0.930 | 0.946–0.956 | 0.061–0.065 | DECLINE |
/// | CFD velocity fields (p8/p10) | 36, 46 | 0.201, 0.413 | 0.425, 0.568 | 0.092, 0.138 | convert |
/// | 3D PSD surface plots (p39/40) | 248–255 | 0.522–0.538 | 0.747–0.778 | 0.152–0.183 | convert |
/// | synthetic noise stripes | sample 4–5 | 0.001–0.008 | 0.007–0.057 | 0.104–0.363 | convert |
///
/// The background metric alone separates the classes by a factor of two; the
/// palette and edge conditions are belt-and-braces so a near-flat *photograph*
/// (say a product shot on white) with real tonal content is still converted.
pub(crate) fn looks_like_line_art(pixels: &[u8], channels: usize, w: u32, h: u32) -> bool {
    let m = line_art_metrics(pixels, channels, w, h);
    m.background >= LINE_ART_MIN_BACKGROUND
        && m.palette >= LINE_ART_MIN_PALETTE
        && m.edges <= LINE_ART_MAX_EDGES
}

const LINE_ART_MIN_BACKGROUND: f64 = 0.75;
const LINE_ART_MIN_PALETTE: f64 = 0.90;
const LINE_ART_MAX_EDGES: f64 = 0.08;

/// Lower background bound for the `--figure-dpi` promotion. Below this the
/// image's color mass is spread across gradients — a photograph, a rendered
/// 3D surface, a filled velocity field — and there is no flat paper for
/// rendered text to sit on. Measured on the NASA reference (2026-08-25):
/// photographic objs 100/133/47 land at background ≤ 0.077.
pub(crate) const FIGURE_MIN_BACKGROUND: f64 = 0.25;

/// Upper background bound, deliberately equal to [`LINE_ART_MIN_BACKGROUND`]:
/// at/above 0.75 the image is [`looks_like_line_art`] territory — sparse ink
/// on flat paper, which the resampler already handles well at the ordinary
/// target — so the promotion defers rather than overlapping.
pub(crate) const FIGURE_MAX_BACKGROUND: f64 = 0.75;

/// Minimum fraction of pixels sitting on a sharp transition. Rendered text and
/// plot rules are exactly this: many short high-contrast runs. NASA's largest
/// worst offenders (objs 353/336/343 — charts whose axis labels turned to mush
/// at 130 DPI) sit at background 0.49-0.67 with edges above this line.
pub(crate) const FIGURE_MIN_EDGES: f64 = 0.10;

/// Decode a candidate's SOURCE pixels for [`image_is_figure_like`], at FULL
/// resolution. Returns `(pixels, channels, w, h)` for the interleaved 8-bit
/// buffer, or `None` when the stream cannot be decoded with confidence.
///
/// Full resolution is not negotiable here. A DCT-scaled decode at `n/8` divides
/// the pixel count by `(8/n)²` while preserving nearly every edge, which
/// inflates `LineArtMetrics::edges` several-fold and blows straight through the
/// calibrated [`FIGURE_MIN_EDGES`] gate. Hence `u32::MAX` as the requested
/// geometry: it pins [`crate::dct_scale_numerator`] at 8/8 no matter what the dict
/// claims, so a dict/frame-header disagreement cannot quietly shrink the
/// decode either. The decompression-bomb budgets inside each decoder still
/// apply — they are what bounds this.
///
/// Three routes, because the JPEG decoders are not interchangeable:
/// [`crate::decode_jpeg_scaled`] hard-declines CMYK/YCCK, so four-component payloads
/// go to [`decode_cmyk_jpeg_scaled`] and come back as an interleaved 4-channel
/// buffer that [`line_art_metrics`] handles via its `channels` parameter.
fn figure_metrics_source(
    doc: &Document,
    stream: &lopdf::Stream,
    class: &FilterClass,
    px_w: u32,
    px_h: u32,
) -> Option<(DynamicImage, usize, u32, u32)> {
    match class {
        FilterClass::DctOnly => match jpeg_route(&stream.content) {
            JpegRoute::Cmyk => {
                let img = decode_cmyk_jpeg_scaled(&stream.content, u32::MAX, u32::MAX)?;
                // Four plain channels; that the last one is no alpha does not
                // matter to the metrics.
                let (w, h) = (img.width, img.height);
                let img = image::RgbaImage::from_raw(w, h, img.data)?;
                Some((DynamicImage::ImageRgba8(img), 4, w, h))
            }
            JpegRoute::GrayOrRgb => {
                let (img, is_gray) = decode_jpeg(&stream.content, u32::MAX, u32::MAX)?;
                let (w, h) = (img.width(), img.height());
                Some(if is_gray {
                    (DynamicImage::ImageLuma8(img.into_luma8()), 1, w, h)
                } else {
                    (DynamicImage::ImageRgb8(img.into_rgb8()), 3, w, h)
                })
            }
            JpegRoute::Decline => None,
        },
        // `decode_flate_image` already guarantees the buffer is exactly
        // `px_w * px_h * channels` bytes, so the dict geometry is the truth here.
        // An `/Indexed` base (D-M4) is classified on its palette-expanded
        // pixels — the colors a viewer paints, exactly the raster the coupled
        // downsample resamples.
        FilterClass::FlateOnly => {
            let (img, channels) = decode_flate_image(doc, stream, px_w, px_h).or_else(|| {
                decode_indexed_flate_image(doc, stream, px_w, px_h)
                    .map(|i| (i.expanded, i.channels))
            })?;
            Some((img, channels, px_w, px_h))
        }
        _ => None,
    }
}

/// The `--figure-dpi` classifier: does this image look like a chart, graph, or
/// diagram with rendered text in it, rather than a photograph?
///
/// Heuristic only — no OCR, no new dependencies, and it reuses the
/// [`line_art_metrics`] pass that already exists for the line-art guard. The
/// signature is "meaningful flat background, but not ONLY background, with a
/// dense scattering of sharp transitions on top": rendered axis labels, tick
/// marks, and plot rules produce many short high-contrast runs, while a
/// photograph's tonal gradients produce almost no flat background at all.
///
/// Calibrated 2026-08-25 against 85 hand-labelled images from the NASA
/// reference and cross-checked on `arxiv-diffusion` / `arxiv-gpt4`. The
/// operating point below is FALSE-POSITIVE-FREE on that labelled set — no
/// photograph is promoted — which is the property that matters: a false
/// positive spends bytes on content that gains nothing, a false negative just
/// leaves today's behavior in place.
///
/// KNOWN LIMITATION, accepted for v1: a chart drawn over a busy colored
/// background (background < [`FIGURE_MIN_BACKGROUND`]) is not promoted. Closing
/// that band needs word boxes, i.e. OCR, which is deliberately out of scope.
///
/// FAIL-OPEN: every decode failure, unsupported filter class, and unreadable
/// payload returns `false`, which means "use the ordinary `--target-dpi`" —
/// exactly today's behavior. Classification never produces an error, and it
/// adds no new exposure to hostile payloads: it decodes the SAME bytes the
/// over-resolution branch below was already going to hand the same decoders,
/// under the same [`crate::optimize_with_options`] `catch_unwind` boundary.
///
/// Also returns the image when it is what `decode_flate_image` gives, which
/// saves decoding it again. Never for a palette image: the metrics look at its
/// colors, not at what the stream holds.
#[cfg(test)]
pub(crate) fn image_is_figure_like(
    doc: &Document,
    stream: &lopdf::Stream,
    class: &FilterClass,
    px_w: u32,
    px_h: u32,
) -> (bool, Option<DynamicImage>) {
    let (kind, img) = image_kind(doc, stream, class, px_w, px_h, true, None);
    (kind == ImageKind::Figure, img)
}

/// What an image shows, as far as its target resolution depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageKind {
    /// See [`image_is_figure_like`].
    Figure,
    /// See [`is_text_page`].
    Text,
    Other,
}

/// Tells the kinds apart with one decode. Figures are looked for only if
/// `figures`, text only if `text` holds the arguments for [`is_text_page`].
/// A figure wins, as its target is the higher one by default.
pub(crate) fn image_kind(
    doc: &Document,
    stream: &lopdf::Stream,
    class: &FilterClass,
    px_w: u32,
    px_h: u32,
    figures: bool,
    text: Option<(f32, f64)>,
) -> (ImageKind, Option<DynamicImage>) {
    match figure_metrics_source(doc, stream, class, px_w, px_h) {
        Some((img, channels, w, h)) => {
            let kind = if figures && is_figure_like(img.as_bytes(), channels, w, h) {
                ImageKind::Figure
            } else if text.is_some_and(|(dpi, share)| {
                is_text_page(img.as_bytes(), channels, w as usize, h as usize, dpi, share)
            }) {
                ImageKind::Text
            } else {
                ImageKind::Other
            };
            let reusable =
                matches!(class, FilterClass::FlateOnly) && !is_indexed(doc, &stream.dict);
            (kind, reusable.then_some(img))
        }
        None => (ImageKind::Other, None),
    }
}

/// Smallest share of a page's busy tiles that must look like text.
pub(crate) const TEXT_MIN_SHARE: f64 = 0.8;
/// The same for an image already at the text target, so that a page near the
/// limit does not lose its status to the resampling of the first run.
pub(crate) const TEXT_MIN_SHARE_SETTLED: f64 = 0.7;

/// Is this a scanned page of text?
///
/// Text is two-toned at close range: dark strokes on lighter paper, the paper
/// about as light everywhere, and more paper than ink. So the page is cut into
/// tiles of about 4 mm, a line or two of print. Tiles without contrast are
/// margins. Of the others, the given share must look like that. Pictures fail
/// on the paper (theirs differs from tile to tile) or on the two tones.
///
/// Brightness is averaged down to about 150 DPI first, which removes noise and
/// makes the answer much the same at any scan resolution. `dpi` is that of the
/// image on the page.
fn is_text_page(px: &[u8], channels: usize, w: usize, h: usize, dpi: f32, share: f64) -> bool {
    const TILE: usize = 24;
    const CELLS: usize = TILE * TILE;
    let complete = w
        .checked_mul(h)
        .and_then(|n| n.checked_mul(channels))
        .is_some_and(|need| px.len() >= need);
    if !complete || !matches!(channels, 1 | 3) {
        return false;
    }
    let step = (dpi / 150.0).round().clamp(1.0, 16.0) as usize;
    let side = TILE * step;
    let (cols, rows) = (w / side, h / side);
    // Per busy tile: brightness of the paper, and whether the rest fits.
    let mut busy: Vec<(u8, u8, bool)> = Vec::new();
    for ty in 0..rows {
        for tx in 0..cols {
            let mut cells = [0u8; CELLS];
            for (i, cell) in cells.iter_mut().enumerate() {
                let (x, y) = ((tx * TILE + i % TILE) * step, (ty * TILE + i / TILE) * step);
                let mut sum = 0u32;
                for row in y..y + step {
                    let at = (row * w + x) * channels;
                    let part = &px[at..at + step * channels];
                    sum += if channels == 1 {
                        part.iter().map(|&v| 4 * u32::from(v)).sum::<u32>()
                    } else {
                        // Green counts double, close enough to luma.
                        part.as_chunks::<3>()
                            .0
                            .iter()
                            .map(|&[r, g, b]| u32::from(r) + 2 * u32::from(g) + u32::from(b))
                            .sum()
                    };
                }
                *cell = (sum / (4 * step * step) as u32) as u8;
            }
            cells.sort_unstable();
            // Paper is the lighter part, bar the brightest specks.
            let (ink, paper) = (cells[CELLS / 100], cells[CELLS * 9 / 10]);
            if paper - ink <= 50 {
                continue;
            }
            let middle = (u32::from(ink) + u32::from(paper)).div_ceil(2) as u8;
            let dark = cells.partition_point(|&v| v < middle);
            let two_toned = (CELLS * 3 / 100..CELLS * 45 / 100).contains(&dark)
                && separation(&cells, dark) >= 0.6;
            busy.push((paper, cells[CELLS / 2], two_toned));
        }
    }
    // Too few to tell, or a nearly empty page.
    if busy.len() < 50 || busy.len() * 20 < cols * rows {
        return false;
    }
    let mut papers: Vec<u8> = busy.iter().map(|t| t.0).collect();
    papers.sort_unstable();
    let paper = papers[papers.len() / 2];
    let text = busy
        .iter()
        .filter(|&&(p, median, two_toned)| {
            two_toned && p.abs_diff(paper) < 45 && u32::from(median) + 60 > u32::from(paper)
        })
        .count();
    text as f64 >= share * busy.len() as f64
}

/// How much of the variance the split of sorted `cells` at `dark` explains:
/// 1 for two pure tones, less the more there is in between.
fn separation(cells: &[u8], dark: usize) -> f64 {
    let sums = |part: &[u8]| {
        part.iter().fold((0.0, 0.0), |(sum, squares), &v| {
            let v = f64::from(v);
            (sum + v, squares + v * v)
        })
    };
    let (lower, upper) = cells.split_at(dark);
    let ((s1, q1), (s2, q2)) = (sums(lower), sums(upper));
    let (n1, n2) = (lower.len() as f64, upper.len() as f64);
    let n = n1 + n2;
    let variance = (q1 + q2) / n - ((s1 + s2) / n).powi(2);
    if n1 == 0.0 || n2 == 0.0 || variance <= 0.0 {
        return 0.0;
    }
    (n1 / n) * (n2 / n) * (s2 / n2 - s1 / n1).powi(2) / variance
}

fn is_figure_like(pixels: &[u8], channels: usize, w: u32, h: u32) -> bool {
    // `line_art_metrics` indexes `w * h * channels` bytes unconditionally; a
    // decoder that returned a shorter buffer than its own reported geometry
    // would panic there. Decline instead.
    if (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(channels))
        .is_none_or(|need| pixels.len() < need)
    {
        return false;
    }
    // The background rules out most photographs, and is the cheaper half.
    let total = (w as usize * h as usize).max(1) as f64;
    let background = match histogram(pixels, channels).iter().max() {
        Some(&count) => f64::from(count) / total,
        None => return false,
    };
    (FIGURE_MIN_BACKGROUND..FIGURE_MAX_BACKGROUND).contains(&background)
        && line_art_metrics(pixels, channels, w, h).edges >= FIGURE_MIN_EDGES
}

/// How often each color occurs, quantized as in [`line_art_metrics`]. Empty
/// for a channel count that has no metrics.
fn histogram(pixels: &[u8], channels: usize) -> Vec<u32> {
    fn count<const N: usize>(pixels: &[u8]) -> Vec<u32> {
        let mut histogram = vec![0u32; 1 << (5 * N)];
        for px in pixels.as_chunks::<N>().0 {
            let key = px.iter().fold(0, |key, s| (key << 5) | usize::from(s >> 3));
            histogram[key] += 1;
        }
        histogram
    }
    match channels {
        1 => count::<1>(pixels),
        3 => count::<3>(pixels),
        4 => count::<4>(pixels),
        _ => Vec::new(),
    }
}

/// Largest per-channel spread (max − min sample) that still counts as ONE
/// flat ink color. 8 absorbs the 254/255 near-white pair the nist-ssdf
/// white headings carry; a figure's palette spans far more.
const FLAT_INK_MAX_SPREAD: u8 = 8;

/// The D-M4 text guard: is this soft-masked pair TEXT DRAWN AS AN IMAGE —
/// one flat ink color whose shapes live entirely in the `/SMask`? Such a
/// pair is left at full resolution, because downsampling the mask turns
/// crisp letters soft next to real text, and `--figure-dpi` cannot rescue
/// them (the shape is in the mask, not the base it classifies).
///
/// `base` is the palette-expanded base and `mask` the 8-bit mask, both
/// `w * h` pixels (`channels` samples per base pixel). The rule has two
/// parts, and only both together say "text":
///
/// - the mask carries hard shapes: [`line_art_metrics`] finds at least one
///   sharp transition (`edges > 0`, a step above `EDGE_STEP`). A constant or
///   smoothly varying mask (opaque figures, feathered vignettes, soft
///   shadows) has none, so the shape is in the base and the pair proceeds;
/// - the base, where the mask paints it (alpha ≥ 128), is one flat color:
///   every channel's spread is at most [`FLAT_INK_MAX_SPREAD`]. A pair with
///   no such pixel at all counts as flat too.
///
/// Conservative by construction — any doubt keeps the full resolution: a
/// buffer shorter than its geometry answers `true`, and the edge gate is the
/// loosest one possible. Measured on the 17-file corpus (2026-11-08): every
/// nist-ssdf heading (6 pairs, 1315-1317 x 188-190, mask edges 0.040-0.042)
/// and nist-sp800-63b section number (58 pairs, 60-95 x 38-41, mask edges
/// 0.144-0.247) paints one color (black, or white/254-white) through a
/// hard-edged mask -> kept; all 23 NASA pairs (mostly 15-256-color plots)
/// sit under a constant opaque mask (edges 0) -> handled as before.
pub(crate) fn mask_carries_flat_ink(
    base: &[u8],
    channels: usize,
    mask: &[u8],
    w: u32,
    h: u32,
) -> bool {
    let px = (w as usize).saturating_mul(h as usize);
    if !(1..=METRICS_MAX_CHANNELS).contains(&channels)
        || mask.len() < px
        || base.len() < px.saturating_mul(channels)
    {
        return true;
    }
    if line_art_metrics(mask, 1, w, h).edges <= 0.0 {
        return false;
    }
    let mut lo = [u8::MAX; METRICS_MAX_CHANNELS];
    let mut hi = [u8::MIN; METRICS_MAX_CHANNELS];
    for (color, _) in base
        .chunks_exact(channels)
        .zip(mask)
        .filter(|(_, &alpha)| alpha >= 128)
    {
        for (c, &s) in color.iter().enumerate() {
            lo[c] = lo[c].min(s);
            hi[c] = hi[c].max(s);
        }
    }
    (0..channels).all(|c| hi[c].saturating_sub(lo[c]) <= FLAT_INK_MAX_SPREAD)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use lopdf::{Object, ObjectId, Stream};

    use crate::cmyk::jpeg_frame_info;
    use crate::cmyk::tests::{build_pdf_cmyk, jpeg_fixture};
    use crate::tests::{build_pdf_flate_raw, line_art_pixels, photo_pixels};

    /// Chart pixels: a flat plot panel on flat paper, gridlines, and dense
    /// rendered-text-like ink — the `--figure-dpi` class. Two large flat
    /// fields rather than one keep the dominant-color share in the mid band
    /// (no single color owns ≥ 75% of the image, so this is NOT line art),
    /// while the text rows push the sharp-edge fraction well past
    /// `FIGURE_MIN_EDGES`.
    pub(crate) fn chart_pixels(w: u32, h: u32) -> Vec<u8> {
        let mut buf = vec![255u8; (w * h * 3) as usize];
        let idx = |x: u32, y: u32| ((y * w + x) * 3) as usize;
        // Plot panel over the lower ~45%: a second flat field, far enough from
        // white to land in its own 5-bit quantization bucket. Every flat value
        // here is ≡ 7 (mod 8), i.e. at the TOP of its bucket, so the paper
        // grain applied at the end (≤ 6 counts down) cannot split a field
        // across two buckets and move the background metric.
        let panel_top = h * 55 / 100;
        for y in panel_top..h {
            for x in 0..w {
                buf[idx(x, y)..idx(x, y) + 3].copy_from_slice(&[231, 231, 239]);
            }
        }
        // Gridlines inside the panel.
        for y in panel_top..h {
            for x in 0..w {
                if x % 17 == 0 || y % 13 == 0 {
                    buf[idx(x, y)..idx(x, y) + 3].copy_from_slice(&[151, 151, 159]);
                }
            }
        }
        // Rendered text: bands of 1-2 px high-contrast strokes at irregular
        // spacing, the way axis labels, tick numbers, and a legend read to a
        // per-pixel edge count.
        let mut state = 0x1357_9BDF_u32;
        for band in 0..h / 5 {
            let y0 = band * 5 + 1;
            if y0 + 2 >= h {
                break;
            }
            for x in 0..w {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                if state % 5 < 2 {
                    continue; // inter-glyph and inter-word gaps
                }
                for y in y0..y0 + 2 {
                    buf[idx(x, y)..idx(x, y) + 3].copy_from_slice(&[15, 15, 15]);
                }
            }
        }
        // Faint deterministic paper grain, the same trick `line_art_pixels`
        // uses: ≤ 6 counts below each flat value, so it is invisible to all
        // three metrics (same quantization bucket, far below `EDGE_STEP`) but
        // deflate-hostile. Without it the full-size stream compresses so well
        // that the never-larger guard declines the downsample outright and the
        // fixture proves nothing about targets.
        for (i, byte) in buf.iter_mut().enumerate() {
            let mut x = i as u32 ^ 0x9E37_79B9;
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *byte -= (x % 7) as u8;
        }
        buf
    }

    /// The classifier's operating point, stated as metrics rather than as a
    /// bare boolean: charts sit in the mid background band with dense edges,
    /// photographs have no flat background at all, and line art is above the
    /// upper bound where `looks_like_line_art` already owns it.
    #[test]
    fn figure_metrics_separate_charts_from_photos_and_line_art() {
        let chart = line_art_metrics(&chart_pixels(400, 400), 3, 400, 400);
        assert!(
            chart.background >= FIGURE_MIN_BACKGROUND
                && chart.background < FIGURE_MAX_BACKGROUND
                && chart.edges >= FIGURE_MIN_EDGES,
            "chart fixture must sit in the figure band (bg {:.3} edge {:.4})",
            chart.background,
            chart.edges
        );

        let photo = line_art_metrics(&photo_pixels(400, 400, 3), 3, 400, 400);
        assert!(
            photo.background < FIGURE_MIN_BACKGROUND,
            "photographic content must fail the background floor (bg {:.3})",
            photo.background
        );

        // Line art is vetoed by the upper bound, not by the edge floor — the
        // two gates deliberately meet at 0.75 with no overlap and no gap.
        let art = line_art_metrics(&line_art_pixels(400, 400), 3, 400, 400);
        assert!(
            art.background >= FIGURE_MAX_BACKGROUND,
            "line art must be above the figure band, not inside it (bg {:.3})",
            art.background
        );
    }

    /// The array histogram must reproduce the `HashMap` + sort it replaced.
    /// Recomputed here the slow, obvious way on a buffer with a known answer.
    #[test]
    fn line_art_metrics_histogram_matches_the_reference_computation() {
        for (pixels, channels, w, h) in [
            (chart_pixels(64, 64), 3, 64u32, 64u32),
            (photo_pixels(64, 64, 3), 3, 64, 64),
            (photo_pixels(64, 64, 1), 1, 64, 64),
        ] {
            let mut reference: std::collections::HashMap<u32, u32> =
                std::collections::HashMap::new();
            for i in 0..(w as usize * h as usize) {
                let key = pixels[i * channels..i * channels + channels]
                    .iter()
                    .fold(0u32, |acc, s| (acc << 5) | u32::from(s >> 3));
                *reference.entry(key).or_insert(0) += 1;
            }
            let mut counts: Vec<u32> = reference.into_values().collect();
            counts.sort_unstable_by(|a, b| b.cmp(a));
            let total = (w as usize * h as usize) as f64;
            let sum: u64 = counts.iter().take(8).map(|c| u64::from(*c)).sum();

            let m = line_art_metrics(&pixels, channels, w, h);
            assert_eq!(m.background, u64::from(counts[0]) as f64 / total);
            assert_eq!(m.palette, sum as f64 / total);
        }
    }

    /// A four-channel buffer is a real input now (CMYK JPEGs route through
    /// `decode_cmyk_jpeg_scaled`), so the 20-bit key width has to work; and a
    /// width the histogram cannot represent must decline rather than panic.
    #[test]
    fn line_art_metrics_handles_cmyk_width_and_declines_beyond_it() {
        let flat = vec![7u8; 32 * 32 * 4];
        let m = line_art_metrics(&flat, 4, 32, 32);
        assert_eq!(m.background, 1.0, "a flat CMYK field is all background");
        assert_eq!(m.edges, 0.0);

        for channels in [0usize, METRICS_MAX_CHANNELS + 1] {
            let m = line_art_metrics(&flat, channels, 32, 32);
            assert_eq!((m.background, m.palette, m.edges), (0.0, 0.0, 0.0));
            assert!(!looks_like_line_art(&flat, channels, 32, 32));
        }
    }

    /// The single image stream of a single-image PDF, as a `(dict, content)`
    /// pair, for the classifier tests below.
    fn only_image_of(pdf: &[u8]) -> (Document, ObjectId) {
        let doc = Document::load_mem(pdf).unwrap();
        let id = doc
            .objects
            .iter()
            .find(|(_, o)| {
                matches!(o, Object::Stream(s)
                    if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image"))
            })
            .map(|(id, _)| *id)
            .expect("an image stream");
        (doc, id)
    }

    #[test]
    fn mask_carries_flat_ink_needs_a_hard_mask_over_one_painted_color() {
        let (w, h) = (8u32, 8u32);
        // Columns 0-3 opaque, 4-7 transparent: one hard edge per row.
        let hard: Vec<u8> = (0..64).map(|i| if i % 8 < 4 { 255 } else { 0 }).collect();
        let black = vec![0u8; 64 * 3];
        assert!(
            mask_carries_flat_ink(&black, 3, &hard, w, h),
            "one ink color through a hard mask"
        );
        assert!(
            !mask_carries_flat_ink(&black, 3, &[255; 64], w, h),
            "a constant mask: the shape lives in the base"
        );
        let smooth: Vec<u8> = (0..64).map(|i| (i % 8 * 30) as u8).collect();
        assert!(
            !mask_carries_flat_ink(&black, 3, &smooth, w, h),
            "steps of 30 stay under EDGE_STEP: a soft mask"
        );
        // Spread is measured only where alpha >= 128, inclusive at 8.
        let mut base = vec![200u8; 64 * 3];
        base[0] = 200 + FLAT_INK_MAX_SPREAD;
        base[4 * 3] = 0; // pixel 4 is transparent: ignored
        assert!(
            mask_carries_flat_ink(&base, 3, &hard, w, h),
            "spread 8 is flat"
        );
        base[0] += 1;
        assert!(
            !mask_carries_flat_ink(&base, 3, &hard, w, h),
            "spread 9 is not"
        );
        // A gray base works the same way.
        assert!(mask_carries_flat_ink(&[9; 64], 1, &hard, w, h));
        // No painted pixel at all, but a sharp edge (0 -> 127): vacuously flat.
        let faint: Vec<u8> = (0..64).map(|i| if i % 2 == 0 { 127 } else { 0 }).collect();
        assert!(mask_carries_flat_ink(&base, 3, &faint, w, h));
        // Any doubt keeps the full resolution.
        assert!(
            mask_carries_flat_ink(&black[..10], 3, &hard, w, h),
            "short base"
        );
        assert!(
            mask_carries_flat_ink(&black, 3, &hard[..10], w, h),
            "short mask"
        );
        assert!(
            mask_carries_flat_ink(&[0; 64 * 5], 5, &hard, w, h),
            "5 channels"
        );
    }

    #[test]
    fn figure_dpi_classifies_indexed_flate_images_on_their_expanded_pixels() {
        // A chart stored as an 8-bit `/Indexed` FlateDecode image must classify
        // exactly as the same pixels stored as DeviceRGB: the classifier sees
        // the palette-expanded raster, not the raw indices. Quantizing to the
        // top of each 5-bit bucket keeps every metric bucket unchanged while
        // bringing the color count under 256.
        use lopdf::dictionary;
        let (w, h) = (200u32, 200u32);
        let rgb: Vec<u8> = chart_pixels(w, h).iter().map(|v| v | 7).collect();
        let mut palette: Vec<[u8; 3]> = Vec::new();
        let mut indices = Vec::with_capacity((w * h) as usize);
        for px in rgb.as_chunks::<3>().0 {
            let c = *px;
            let i = palette.iter().position(|p| *p == c).unwrap_or_else(|| {
                palette.push(c);
                palette.len() - 1
            });
            indices.push(u8::try_from(i).expect("chart fixture must fit a palette"));
        }
        let lookup: Vec<u8> = palette.iter().flatten().copied().collect();
        let mut doc = Document::with_version("1.5");
        let image = |cs: Object, data: &[u8]| {
            Stream::new(
                dictionary! {
                    "Type" => "XObject", "Subtype" => "Image",
                    "Width" => i64::from(w), "Height" => i64::from(h),
                    "ColorSpace" => cs, "BitsPerComponent" => 8_i64,
                    "Filter" => "FlateDecode",
                },
                crate::deflate::deflate_level9(data).unwrap(),
            )
        };
        let indexed = image(
            Object::Array(vec![
                Object::Name(b"Indexed".to_vec()),
                Object::Name(b"DeviceRGB".to_vec()),
                Object::Integer(palette.len() as i64 - 1),
                Object::String(lookup, lopdf::StringFormat::Hexadecimal),
            ]),
            &indices,
        );
        let direct = image(Object::Name(b"DeviceRGB".to_vec()), &rgb);
        let rgb_verdict = image_is_figure_like(&doc, &direct, &FilterClass::FlateOnly, w, h).0;
        assert!(rgb_verdict, "control: the RGB chart is figure-like");
        let id = doc.add_object(indexed);
        let stream = doc.get_object(id).unwrap().as_stream().unwrap();
        assert_eq!(
            image_is_figure_like(&doc, stream, &FilterClass::FlateOnly, w, h).0,
            rgb_verdict,
            "an /Indexed chart classifies like its expanded pixels"
        );
    }

    #[test]
    fn figure_dpi_classifies_cmyk_jpegs_through_the_four_channel_route() {
        // `decode_jpeg_scaled` hard-declines CMYK/YCCK, so the classifier has
        // its own route to `decode_cmyk_jpeg_scaled`. Pin that it produces a
        // FULL-RESOLUTION four-channel buffer — the DCT-scaled shortcut would
        // quarter the pixel count while preserving the edges, which is exactly
        // what breaks the calibrated edge gate.
        for name in ["cmyk_plain.jpg", "cmyk_ycck.jpg", "cmyk_large.jpg"] {
            let src = jpeg_fixture(name);
            let (w, h) = {
                let f = jpeg_frame_info(&src).unwrap();
                (u32::from(f.width), u32::from(f.height))
            };
            let pdf = build_pdf_cmyk(src, w, h, 144, 108, None);
            let (doc, id) = only_image_of(&pdf);
            let stream = doc.get_object(id).unwrap().as_stream().unwrap();
            let (pixels, channels, dw, dh) =
                figure_metrics_source(&doc, stream, &FilterClass::DctOnly, w, h)
                    .unwrap_or_else(|| panic!("{name} must decode for classification"));
            assert_eq!(channels, 4, "{name} keeps its four components");
            assert_eq!((dw, dh), (w, h), "{name} must decode at full resolution");
            assert_eq!(
                pixels.as_bytes().len(),
                (w as usize) * (h as usize) * 4,
                "{name}"
            );
            // The gate itself must run without panicking on a 20-bit key.
            let _ = image_is_figure_like(&doc, stream, &FilterClass::DctOnly, w, h);
        }
    }

    #[test]
    fn figure_dpi_classification_is_fail_open_on_undecodable_payloads() {
        // Every decode failure means "not figure-like", i.e. the ordinary
        // target — never an error, never a panic.
        let pdf = build_pdf_flate_raw(&chart_pixels(64, 64), 64, 100, 3);
        let (doc, id) = only_image_of(&pdf);
        let stream = doc.get_object(id).unwrap().as_stream().unwrap();
        // Right stream, wrong class: JPX/JBIG2/CCITT/Other have no route.
        for class in [
            FilterClass::CcittOnly,
            FilterClass::JpxOnly,
            FilterClass::Jbig2Only,
            FilterClass::Other,
        ] {
            assert!(!image_is_figure_like(&doc, stream, &class, 64, 64).0);
        }
        // Right class, undecodable payload — on both routes.
        let junk = Stream::new(
            stream.dict.clone(),
            b"\xff\xd8\xff not a real jpeg payload".to_vec(),
        );
        assert!(!image_is_figure_like(&doc, &junk, &FilterClass::FlateOnly, 64, 64).0);
        // (The DCT route's malformed-payload behavior is covered end-to-end by
        // `figure_dpi_returns_the_original_bytes_on_a_corrupt_over_resolution_jpeg`
        // instead: mozjpeg PANICS on a malformed stream rather than returning
        // an error, so `decode_jpeg` is only safe to exercise from inside the
        // `optimize_with_options` `catch_unwind` boundary — which is equally
        // true of the `plan_dct_resize_verified` call this classifier sits next to.)
        //
        // Lying geometry: the dict claims a size the payload cannot fill.
        assert!(!image_is_figure_like(&doc, stream, &FilterClass::FlateOnly, 4096, 4096).0);
    }
}
