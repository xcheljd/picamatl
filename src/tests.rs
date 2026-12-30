//! Tests of the whole pipeline and of the planners in `lib.rs`, and the
//! PDF builders other modules' tests share.

use super::*;
use lopdf::content::Content;
use lopdf::content::Operation;
use lopdf::{dictionary, Stream};

use crate::classify::tests::chart_pixels;
use crate::classify::{
    line_art_metrics, FIGURE_MAX_BACKGROUND, FIGURE_MIN_BACKGROUND, FIGURE_MIN_EDGES,
};
use crate::cmyk::tests::jpeg_fixture;
use crate::deflate::{paeth_predict, PNG_UP};
use crate::serialize::find_sub;

/// Build a one-page PDF embedding a `px`×`px` RGB JPEG drawn into a
/// `draw_pts`×`draw_pts` box, i.e. at an effective DPI of px/(draw_pts/72).
pub(crate) fn build_pdf(px: u32, draw_pts: i64) -> Vec<u8> {
    build_pdf_placed(px, draw_pts, draw_pts)
}

/// Same, but with an independent width/height placement box so a
/// NON-UNIFORMLY scaled image can be exercised.
fn build_pdf_placed(px: u32, draw_w_pts: i64, draw_h_pts: i64) -> Vec<u8> {
    // A non-flat gradient so JPEG has real content to compress.
    let mut img = image::RgbImage::new(px, px);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
    }
    let mut jpeg: Vec<u8> = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 92)
        .encode_image(&img)
        .unwrap();

    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
            "Filter" => "DCTDecode",
        },
        jpeg,
    ));

    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    draw_w_pts.into(),
                    0.into(),
                    0.into(),
                    draw_h_pts.into(),
                    0.into(),
                    0.into(),
                ],
            ),
            Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
            Operation::new("Q", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));

    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Im0" => img_id },
        },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);

    let mut out: Vec<u8> = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

/// One page holding `copies` SEPARATE image objects that all contain the
/// same JPEG bytes — what you get when a logo or product shot is
/// re-embedded per page. Pins the `dedup_streams` behavior.
pub(crate) fn build_pdf_duplicate_images(copies: usize, px: u32) -> Vec<u8> {
    let mut img = image::RgbImage::new(px, px);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
    }
    let mut jpeg: Vec<u8> = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 92)
        .encode_image(&img)
        .unwrap();

    let mut doc = Document::with_version("1.5");
    let mut ops = vec![];
    let mut xobjs = lopdf::Dictionary::new();
    for i in 0..copies {
        let id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image",
                "Width" => px as i64, "Height" => px as i64,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8,
                "Filter" => "DCTDecode",
            },
            jpeg.clone(),
        ));
        let name = format!("Im{i}");
        xobjs.set(name.as_bytes().to_vec(), id);
        ops.push(Operation::new("q", vec![]));
        ops.push(Operation::new(
            "cm",
            vec![
                100.into(),
                0.into(),
                0.into(),
                100.into(),
                0.into(),
                0.into(),
            ],
        ));
        ops.push(Operation::new("Do", vec![Object::Name(name.into_bytes())]));
        ops.push(Operation::new("Q", vec![]));
    }
    let content_id = doc.add_object(Stream::new(
        dictionary! {},
        Content { operations: ops }.encode().unwrap(),
    ));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages_id, "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! { "XObject" => xobjs },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut out: Vec<u8> = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

fn count_image_streams(pdf: &[u8]) -> usize {
    let doc = Document::load_mem(pdf).unwrap();
    doc.objects
        .values()
        .filter(|o| {
            matches!(o, Object::Stream(s)
                    if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image"))
        })
        .count()
}

fn image_dims(pdf: &[u8]) -> (i64, i64) {
    let doc = Document::load_mem(pdf).unwrap();
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                let w = s.dict.get(b"Width").unwrap().as_i64().unwrap();
                let h = s.dict.get(b"Height").unwrap().as_i64().unwrap();
                return (w, h);
            }
        }
    }
    panic!("no image found");
}

// ---- Flate-path fixtures ----------------------------------------------

/// Deterministic xorshift noise. Noise is essentially incompressible, so a
/// downsampled re-encode is reliably smaller than the original — unlike a
/// regular gradient, whose predictor-filtered rows deflate to almost
/// nothing and (correctly) trip the never-larger guard.
fn flate_pixels(px_w: u32, px_h: u32, channels: usize) -> Vec<u8> {
    let mut state = 0x2545_F491_u32;
    (0..px_w as usize * px_h as usize * channels)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect()
}

/// Apply one PNG row filter to every row, producing the tagged row stream
/// (`[tag][filtered row]...`) that FlateDecode + PNG predictors expect.
/// Spec-correct forward filtering (PNG spec §9), hand-rolled: lopdf's
/// `encode_row` mis-computed Avg up to 0.44 (`(left wrapping+ up)/2`
/// overflows), so fixtures built with it would not have exercised the
/// real-world byte shape.
fn png_filter_rows(raw: &[u8], px_w: u32, channels: usize, tag: u8) -> Vec<u8> {
    let bpr = px_w as usize * channels;
    let bpp = channels;
    let mut out = Vec::with_capacity(raw.len() + raw.len() / bpr);
    let mut previous = vec![0u8; bpr];
    for row in raw.chunks_exact(bpr) {
        out.push(tag);
        for i in 0..bpr {
            let x = row[i];
            let left = if i >= bpp { row[i - bpp] } else { 0 };
            let up = previous[i];
            let upper_left = if i >= bpp { previous[i - bpp] } else { 0 };
            let filtered = match tag {
                0 => x,
                1 => x.wrapping_sub(left),
                2 => x.wrapping_sub(up),
                3 => x.wrapping_sub(((u16::from(left) + u16::from(up)) / 2) as u8),
                4 => x.wrapping_sub(paeth_predict(left, up, upper_left)),
                _ => unreachable!("bad filter tag"),
            };
            out.push(filtered);
        }
        previous.copy_from_slice(row);
    }
    out
}

/// Wrap a prepared image XObject stream in a one-page document drawing it
/// into a `draw_pts` square box.
fn wrap_image_pdf(doc: &mut Document, img_id: ObjectId, draw_pts: i64) -> Vec<u8> {
    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    draw_pts.into(),
                    0.into(),
                    0.into(),
                    draw_pts.into(),
                    0.into(),
                    0.into(),
                ],
            ),
            Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
            Operation::new("Q", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => img_id } },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut out: Vec<u8> = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

/// Build a one-page PDF embedding a `px`x`px` FlateDecode image drawn into
/// a `draw_pts` square. `predictor: Some(f)` stores PNG-filtered rows with
/// a `/DecodeParms << /Predictor 15 ... >>`; `None` stores plain deflate
/// with no DecodeParms. `filter_as_array`/`parms_as_array` exercise the
/// array dictionary forms.
fn build_pdf_flate_ext(
    px: u32,
    draw_pts: i64,
    channels: usize,
    predictor: Option<u8>,
    filter_as_array: bool,
    parms_as_array: bool,
) -> Vec<u8> {
    let raw = flate_pixels(px, px, channels);
    let (payload, parms) = match predictor {
        Some(tag) => {
            let filtered = png_filter_rows(&raw, px, channels, tag);
            let parms = dictionary! {
                "Predictor" => 15_i64,
                "Colors" => channels as i64,
                "BitsPerComponent" => 8_i64,
                "Columns" => px as i64,
            };
            (deflate_level9(&filtered).unwrap(), Some(parms))
        }
        None => (deflate_level9(&raw).unwrap(), None),
    };

    let mut dict = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Image",
        "Width" => px as i64,
        "Height" => px as i64,
        "ColorSpace" => if channels == 1 { "DeviceGray" } else { "DeviceRGB" },
        "BitsPerComponent" => 8_i64,
    };
    if filter_as_array {
        dict.set("Filter", vec![Object::Name(b"FlateDecode".to_vec())]);
    } else {
        dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
    }
    if let Some(parms) = parms {
        if parms_as_array {
            dict.set("DecodeParms", vec![Object::Dictionary(parms)]);
        } else {
            dict.set("DecodeParms", Object::Dictionary(parms));
        }
    }

    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(dict, payload));
    wrap_image_pdf(&mut doc, img_id, draw_pts)
}

fn build_pdf_flate(px: u32, draw_pts: i64, predictor: Option<u8>) -> Vec<u8> {
    build_pdf_flate_ext(px, draw_pts, 3, predictor, false, false)
}

/// The single image stream's decompressed pixel bytes.
fn flate_image_pixels(pdf: &[u8]) -> Vec<u8> {
    let doc = Document::load_mem(pdf).unwrap();
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                return s.decompressed_content().unwrap();
            }
        }
    }
    panic!("no image stream");
}

// ---- Flate-path tests --------------------------------------------------

#[test]
fn flate_predictor_variants_are_downsampled() {
    // 400px drawn into 100pt => ~288 DPI, over target. Every PNG row
    // filter plus the no-DecodeParms form must decode, downsample to
    // ~181px, and still yield consistent pixel data.
    let variants: [(Option<u8>, &str); 6] = [
        (None, "no DecodeParms"),
        (Some(0), "Predictor 15 / rows None"),
        (Some(1), "Predictor 15 / rows Sub"),
        (Some(2), "Predictor 15 / rows Up"),
        (Some(3), "Predictor 15 / rows Avg"),
        (Some(4), "Predictor 15 / rows Paeth"),
    ];
    for (predictor, label) in variants {
        let pdf = build_pdf_flate(400, 100, predictor);
        let out = optimize(&pdf);
        let (w, h) = image_dims(&out);
        assert!(
            (150..=210).contains(&w) && w == h,
            "{label}: unexpected dims {w}x{h}"
        );
        assert!(out.len() < pdf.len(), "{label}: output must be smaller");
        // The rewritten stream, decoded through lopdf's own filter path,
        // must equal a direct Lanczos3 resize of the source pixels EXACTLY
        // (both sides run the same deterministic resize) — this pins the
        // whole predictor decode chain, not just the byte count.
        let pixels = flate_image_pixels(&out);
        let reference = DynamicImage::ImageRgb8(
            image::RgbImage::from_raw(400, 400, flate_pixels(400, 400, 3)).unwrap(),
        )
        .resize_exact(w as u32, h as u32, image::imageops::FilterType::Lanczos3)
        .into_rgb8()
        .into_raw();
        assert_eq!(
            pixels, reference,
            "{label}: decoded pixels must match a direct resize of the source"
        );
    }
}

#[test]
fn flate_filter_array_form_is_downsampled() {
    // Day-1 probe, kept as a regression test: /Filter [/FlateDecode] with
    // a SCALAR /DecodeParms dict decodes fine and must be handled like
    // the scalar-name form.
    let pdf = build_pdf_flate_ext(400, 100, 3, Some(2), true, false);
    let out = optimize(&pdf);
    let (w, h) = image_dims(&out);
    assert!(
        (150..=210).contains(&w) && w == h,
        "unexpected dims {w}x{h}"
    );
    assert!(out.len() < pdf.len());
    assert!(Document::load_mem(&out).is_ok());
}

#[test]
fn flate_decode_parms_array_form_is_skipped() {
    // Day-1 probe result: lopdf 0.42 only read the direct-dict form of
    // /DecodeParms — the array form was silently NOT applied, which would
    // hand us predictor-filtered rows as if they were pixels. The M1
    // decoder reads only the dict form too (lopdf 0.47 reads both), so the
    // gate must skip such images entirely (original bytes returned).
    let pdf = build_pdf_flate_ext(400, 100, 3, Some(2), false, true);
    let out = optimize(&pdf);
    assert_eq!(
        out, pdf,
        "array-form DecodeParms must leave the file untouched"
    );
}

#[test]
fn flate_tiff_predictor_2_is_skipped() {
    // Day-1 probe result: lopdf up to 0.44 silently IGNORED TIFF
    // Predictor 2 — the decoded bytes are wrong but the length is right, so
    // the length check alone cannot catch it. The M1 decoder does not undo
    // Predictor 2 either, so the explicit predictor-value gate must skip.
    let px = 400u32;
    let mut raw = flate_pixels(px, px, 3);
    let bpr = px as usize * 3;
    for row in raw.chunks_exact_mut(bpr) {
        for i in (3..bpr).rev() {
            row[i] = row[i].wrapping_sub(row[i - 3]);
        }
    }
    let payload = deflate_level9(&raw).unwrap();
    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
            "DecodeParms" => dictionary! {
                "Predictor" => 2_i64,
                "Colors" => 3_i64,
                "BitsPerComponent" => 8_i64,
                "Columns" => px as i64,
            },
        },
        payload,
    ));
    let pdf = wrap_image_pdf(&mut doc, img_id, 100);

    let out = optimize(&pdf);
    assert_eq!(out, pdf, "TIFF Predictor 2 must leave the file untouched");
}

#[test]
fn flate_grayscale_stays_single_channel() {
    let pdf = build_pdf_flate_ext(400, 100, 1, Some(2), false, false);
    let out = optimize(&pdf);
    let (w, h) = image_dims(&out);
    assert!(
        (150..=210).contains(&w) && w == h,
        "unexpected dims {w}x{h}"
    );
    assert!(out.len() < pdf.len());
    // 1 channel in, 1 channel out — the DeviceGray /ColorSpace is unchanged
    // so 3-channel data here would be a corrupt image.
    let pixels = flate_image_pixels(&out);
    assert_eq!(
        pixels.len(),
        (w * h) as usize,
        "grayscale must stay 1-channel"
    );
}

#[test]
fn flate_iccbased_n3_is_accepted() {
    // ICCBased with /N 3 is component-count-equivalent to DeviceRGB, which
    // is all the same-format path needs (the color space is never touched).
    let px = 400u32;
    let raw = flate_pixels(px, px, 3);
    let payload = deflate_level9(&raw).unwrap();
    let mut doc = Document::with_version("1.5");
    // A stand-in ICC profile stream: /N is what matters to the gate.
    let icc_id = doc.add_object(Stream::new(dictionary! { "N" => 3_i64 }, vec![0u8; 128]));
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => vec![Object::Name(b"ICCBased".to_vec()), icc_id.into()],
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        payload,
    ));
    let pdf = wrap_image_pdf(&mut doc, img_id, 100);

    let out = optimize(&pdf);
    let (w, h) = image_dims(&out);
    assert!(
        (150..=210).contains(&w) && w == h,
        "unexpected dims {w}x{h}"
    );
    assert!(out.len() < pdf.len());
    assert!(Document::load_mem(&out).is_ok());
}

/// Build an over-resolution Flate image PDF whose dict is customized by
/// `mutate` before saving — for the "provably untouched" gate tests.
fn build_flate_pdf_with_dict(
    px: u32,
    channels: usize,
    mutate: impl FnOnce(&mut Document, &mut lopdf::Dictionary),
) -> Vec<u8> {
    let raw = flate_pixels(px, px, channels);
    let payload = deflate_level9(&raw).unwrap();
    let mut doc = Document::with_version("1.5");
    let mut dict = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Image",
        "Width" => px as i64,
        "Height" => px as i64,
        "ColorSpace" => if channels == 1 { "DeviceGray" } else { "DeviceRGB" },
        "BitsPerComponent" => 8_i64,
        "Filter" => "FlateDecode",
    };
    mutate(&mut doc, &mut dict);
    let img_id = doc.add_object(Stream::new(dict, payload));
    wrap_image_pdf(&mut doc, img_id, 100)
}

/// Build a one-page PDF embedding an image whose `/Filter` is one of the
/// exotic, undeclared-decoder classes (`/JPXDecode`, `/JBIG2Decode`), with
/// `payload` left as opaque bytes (no decoder is linked, so the exact
/// bytes must never be parsed or touched). `as_array` exercises the
/// one-element `/Filter [<name>]` form, which `classify_filter` must also
/// recognize.
fn build_exotic_pdf(filter: &[u8], payload: &[u8], as_array: bool) -> Vec<u8> {
    let mut dict = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Image",
        "Width" => 400_i64,
        "Height" => 400_i64,
        "ColorSpace" => "DeviceRGB",
        "BitsPerComponent" => 8_i64,
    };
    if as_array {
        dict.set("Filter", vec![Object::Name(filter.to_vec())]);
    } else {
        dict.set("Filter", Object::Name(filter.to_vec()));
    }
    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(dict, payload.to_vec()));
    wrap_image_pdf(&mut doc, img_id, 100)
}

#[test]
fn classify_recognizes_exotic_filter_names() {
    // The leading-line seam for the exotic conversions: /JPXDecode and
    // /JBIG2Decode must classify distinctly (never fall into DctOnly /
    // FlateOnly, which is what would let a re-encode path corrupt them).
    let doc = Document::with_version("1.5");
    let cases: [(String, Vec<u8>, FilterClass); 2] = [
        (
            "JPXDecode".to_owned(),
            b"JPXDecode".to_vec(),
            FilterClass::JpxOnly,
        ),
        (
            "JBIG2Decode".to_owned(),
            b"JBIG2Decode".to_vec(),
            FilterClass::Jbig2Only,
        ),
    ];
    for (label, name, want) in cases {
        let scalar = Object::Name(name.to_vec());
        assert_eq!(
            classify_filter(&doc, &scalar),
            want,
            "{label}: scalar-name form must classify as {want:?}"
        );
        // The one-element-array form is the other spelling the PDF spec
        // permits for a single filter.
        let array = Object::Array(vec![Object::Name(name.to_vec())]);
        assert_eq!(
            classify_filter(&doc, &array),
            want,
            "{label}: one-element-array form must classify as {want:?}"
        );
    }
}

#[test]
fn exotic_filter_images_are_left_byte_identical() {
    // No JP2 or JBIG2 decoder is linked (the image crate build is
    // JPEG-only), so any re-encode of these would corrupt them. The
    // fail-safe contract therefore demands the ORIGINAL bytes come back —
    // whole-file equality — for both filter names and both spellings.
    let payload = vec![0x1Au8; 96];
    let cases: Vec<(String, &[u8], bool)> = vec![
        ("JPXDecode scalar".to_owned(), b"JPXDecode", false),
        ("JPXDecode array".to_owned(), b"JPXDecode", true),
        ("JBIG2Decode scalar".to_owned(), b"JBIG2Decode", false),
        ("JBIG2Decode array".to_owned(), b"JBIG2Decode", true),
    ];
    for (label, name, as_array) in cases {
        let pdf = build_exotic_pdf(name, &payload, as_array);
        let out = optimize(&pdf);
        assert_eq!(
            out, pdf,
            "{label}: exotic-filter image must be left byte-identical"
        );
        // The filter name must survive verbatim (never relabeled DCT/Flate).
        let reloaded = Document::load_mem(&out).unwrap();
        let mut has_exotic = false;
        for obj in reloaded.objects.values() {
            let exotic = match obj {
                Object::Stream(s) => {
                    let is_image = matches!(
                        s.dict.get(b"Subtype"),
                        Ok(Object::Name(n)) if n == b"Image"
                    );
                    is_image
                        && match s.dict.get(b"Filter") {
                            // Both the scalar /Name and the PDF-spec
                            // one-element-array spelling count.
                            Ok(Object::Name(n)) => n == name,
                            Ok(Object::Array(items)) if items.len() == 1 => {
                                matches!(&items[0], Object::Name(n) if n == name)
                            }
                            _ => false,
                        }
                }
                _ => false,
            };
            has_exotic |= exotic;
        }
        assert!(has_exotic, "{label}: filter name must be preserved");
    }
}

/// Every stream's `/Filter` names in the document, flattened.
fn filter_names(doc: &Document) -> Vec<Vec<u8>> {
    let mut names = Vec::new();
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj {
            match s.dict.get(b"Filter") {
                Ok(Object::Name(n)) => names.push(n.clone()),
                Ok(Object::Array(items)) => names.extend(
                    items
                        .iter()
                        .filter_map(|o| o.as_name().ok().map(<[u8]>::to_vec)),
                ),
                _ => {}
            }
        }
    }
    names
}

/// One-page document whose content stream is `/LZWDecode` (returned
/// with its decoded payload); `pdfa` adds a PDF/A-1B XMP claim.
fn build_lzw_content_pdf(pdfa: bool) -> (Vec<u8>, Vec<u8>) {
    let mut payload = Vec::new();
    for i in 0..3_000u32 {
        payload.extend_from_slice(
            format!(
                "BT /F1 {} Tf {} {} Td (line {i}) Tj ET\n",
                9 + i % 4,
                72 + i % 7,
                700 - i % 600
            )
            .as_bytes(),
        );
    }
    let mut doc = Document::with_version("1.4");
    let content_id = doc.add_object(Stream::new(
        dictionary! { "Filter" => "LZWDecode" },
        crate::lzw::tests::lzw_encode(&payload, true, true),
    ));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    if pdfa {
        let xmp = doc.add_object(Stream::new(
                dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
                b"<x:xmpmeta><rdf:Description xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\"><pdfaid:part>1</pdfaid:part></rdf:Description></x:xmpmeta>".to_vec(),
            ));
        if let Ok(Object::Dictionary(cat)) = doc.get_object_mut(catalog_id) {
            cat.set("Metadata", xmp);
        }
    }
    doc.trailer.set("Root", catalog_id);
    let mut pdf = Vec::new();
    doc.save_to(&mut pdf).unwrap();
    (pdf, payload)
}

#[test]
fn lzw_content_stream_is_transcoded_to_flate() {
    // Acrobat Capture-era shape: page content stored as /LZWDecode,
    // which zlib stores far smaller. Before the legacy pass picamatl
    // returned such a file byte-for-byte unchanged.
    let (pdf, payload) = build_lzw_content_pdf(false);
    let out = optimize(&pdf);
    assert!(out.len() < pdf.len(), "{} -> {}", pdf.len(), out.len());
    let reloaded = Document::load_mem(&out).unwrap();
    assert!(
        !filter_names(&reloaded).iter().any(|n| n == b"LZWDecode"),
        "no LZW stream may survive"
    );
    // Same operations (the minifier may re-space them).
    let (_, page) = reloaded.get_pages().into_iter().next().unwrap();
    let new_ops = Content::decode(&reloaded.get_page_content(page)).unwrap();
    let old_ops = Content::decode(&payload).unwrap();
    assert_eq!(
        format!("{:?}", new_ops.operations),
        format!("{:?}", old_ops.operations)
    );
    // Idempotent: a second pass has nothing left to do here.
    assert_eq!(optimize(&out), out);
}

#[test]
fn lzw_transcode_follows_the_pdfa_claim_the_output_will_carry() {
    // PDF/A-declared: declined by default (the minifier's posture) ...
    let (pdf, _) = build_lzw_content_pdf(true);
    let kept = optimize(&pdf);
    assert!(filter_names(&Document::load_mem(&kept).unwrap())
        .iter()
        .any(|n| n == b"LZWDecode"));
    // ... but --strip-metadata removes the claim, so the transcode runs
    // on pass 1 — otherwise pass 2 (XMP already gone) would do it, and
    // the output would not be idempotent.
    let opts = OptimizeOptions::default().with_strip_metadata(true);
    let once = optimize_with_options(&pdf, opts);
    assert!(!filter_names(&Document::load_mem(&once).unwrap())
        .iter()
        .any(|n| n == b"LZWDecode"));
    assert_eq!(
        optimize_with_options(&once, opts),
        once,
        "pass 2 must be a no-op"
    );
}

/// One-page PDF/A-1B-declared document whose content stream is spelled
/// loosely (`0.50000`, runs of spaces — the minifier's target) and stored
/// at deflate level 0 (the final re-deflate's target).
fn build_loose_pdfa_pdf() -> Vec<u8> {
    use std::io::Write;
    let mut payload = Vec::new();
    for i in 0..2_000u32 {
        payload.extend_from_slice(
            format!(
                "q   0.50000 0 0 0.50000 {}.00000 {}.00000 cm   BT /F1 12 Tf (row {i}) Tj ET   Q\n",
                i % 97,
                i % 89
            )
            .as_bytes(),
        );
    }
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
    enc.write_all(&payload).unwrap();
    let mut doc = Document::with_version("1.4");
    let content_id = doc.add_object(Stream::new(
        dictionary! { "Filter" => "FlateDecode" },
        enc.finish().unwrap(),
    ));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }),
    );
    let xmp = doc.add_object(Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            b"<x:xmpmeta><rdf:Description xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\"><pdfaid:part>1</pdfaid:part></rdf:Description></x:xmpmeta>".to_vec(),
        ));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog", "Pages" => pages_id, "Metadata" => xmp,
    });
    doc.trailer.set("Root", catalog_id);
    let mut pdf = Vec::new();
    doc.save_to(&mut pdf).unwrap();
    pdf
}

#[test]
fn pdfa_decline_is_decided_once_from_the_claim_the_output_carries() {
    let pdf = build_loose_pdfa_pdf();
    // Defaults: the PDF/A claim is kept, so every structural pass
    // declines and nothing else qualifies — the exact input comes back.
    assert_eq!(optimize(&pdf), pdf, "default PDF/A protection");

    // Kitchen-lane shape: --strip-metadata removes the claim. Before the
    // decision was made once per run, pass 1 still saw the claim in the
    // minifier (it runs before the strip) and declined it, while the
    // re-deflate (after the strip) did not; pass 2 then saw no claim and
    // minified the content stream — pass 2 != pass 1. Now pass 1 already
    // minifies and pass 2 has nothing left to do.
    let opts = OptimizeOptions::default()
        .with_strip_metadata(true)
        .with_strip_accessibility(true);
    let once = optimize_with_options(&pdf, opts);
    assert!(once.len() < pdf.len(), "{} -> {}", pdf.len(), once.len());
    let reloaded = Document::load_mem(&once).unwrap();
    let (_, page) = reloaded.get_pages().into_iter().next().unwrap();
    let content = reloaded.get_page_content(page);
    assert!(
        !contains_subslice(&content, b"0.50000"),
        "pass 1 must already minify the content stream"
    );
    assert_eq!(
        optimize_with_options(&once, opts),
        once,
        "pass 2 must be a no-op"
    );
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// A PDF/A-`part` document (`part` 0: no claim) the default run
/// rewrites: a loosely spelled page content stream stored at deflate
/// level 0 (the re-deflate's target, and the minifier's), two
/// byte-identical image XObjects and a Form XObject with the same loose
/// content, all also stored at level 0. Merging the image pair is work no
/// PDF/A claim gates, so the file is rewritten rather than handed back;
/// the slack in the image and the form belongs to passes a claim still
/// declines (the re-deflate of every other stream, the row-filter choice,
/// the minifier). Returns the file, the decoded page content and the
/// stored content length.
fn build_pdfa_content_fixture(part: u8) -> (Vec<u8>, Vec<u8>, usize) {
    use std::io::Write;
    let level0 = |data: &[u8]| {
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    };
    let mut payload = Vec::new();
    for i in 0..2_000u32 {
        payload.extend_from_slice(
            format!(
                "q   0.50000 0 0 0.50000 {}.00000 {}.00000 cm   BT /F1 12 Tf (row {i}) Tj ET   Q\n",
                i % 97,
                i % 89
            )
            .as_bytes(),
        );
    }
    let stored = level0(&payload);
    let stored_len = stored.len();
    let mut doc = Document::with_version("1.4");
    let content_id = doc.add_object(Stream::new(
        dictionary! { "Filter" => "FlateDecode" },
        stored,
    ));
    let image = || {
        Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 32_i64,
                "Height" => 32_i64,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8_i64,
                "Filter" => "FlateDecode",
            },
            // A smooth ramp: plenty of slack a level-9 re-deflate or a row
            // filter would take, if the claim did not decline them.
            level0(
                &(0..32 * 32 * 3)
                    .map(|i| (i % 251) as u8)
                    .collect::<Vec<u8>>(),
            ),
        )
    };
    let im0 = doc.add_object(image());
    let im1 = doc.add_object(image());
    let fm0 = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Filter" => "FlateDecode",
        },
        level0(&payload[..payload.len() / 4]),
    ));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Im0" => im0, "Im1" => im1, "Fm0" => fm0 },
        },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    if part != 0 {
        let xmp = doc.add_object(Stream::new(
                dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
                format!(
                    "<x:xmpmeta><rdf:Description xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\"><pdfaid:part>{part}</pdfaid:part><pdfaid:conformance>B</pdfaid:conformance></rdf:Description></x:xmpmeta>"
                )
                .into_bytes(),
            ));
        if let Ok(Object::Dictionary(cat)) = doc.get_object_mut(catalog_id) {
            cat.set("Metadata", xmp);
        }
    }
    doc.trailer.set("Root", catalog_id);
    let mut pdf = Vec::new();
    doc.save_to(&mut pdf).unwrap();
    (pdf, payload, stored_len)
}

/// The page content stream of a one-page document: (dict, stored bytes).
fn only_page_content(doc: &Document) -> (lopdf::Dictionary, Vec<u8>) {
    let (_, page) = doc.get_pages().into_iter().next().unwrap();
    let ids = doc.get_page_contents(page);
    assert_eq!(ids.len(), 1, "/Contents must stay a single stream");
    let s = doc.get_object(ids[0]).unwrap().as_stream().unwrap();
    (s.dict.clone(), s.content.clone())
}

/// Stored bytes of the first stream of `doc` whose `/Subtype` is `subtype`.
fn stored_of_subtype(doc: &Document, subtype: &[u8]) -> Vec<u8> {
    doc.objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .find(|s| matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == subtype))
        .unwrap()
        .content
        .clone()
}

/// The options of every opt-in except `--strip-metadata` (which removes
/// the claim): the "all options, label kept" lane.
fn all_options_label_kept() -> OptimizeOptions {
    OptimizeOptions::default()
        .with_strip_accessibility(true)
        .with_strip_private_data(true)
        .with_convert_type1(true)
        .with_strip_hinting(true)
        .with_recompress_bitonal_images(true)
        .with_allow_lossy_reencode(true)
        .with_collapse_gray_images(true)
        .with_flatten_forms(true)
}

/// Under a PDF/A-`part` claim the page content stream is re-deflated —
/// smaller stored bytes, the same decoded bytes (so not minified), same
/// `/Filter`, no `/DecodeParms` — while every other stream (the image,
/// the Form XObject) keeps its stored bytes and the label survives.
/// Idempotent.
fn assert_pdfa_content_redeflated(part: u8) {
    let (pdf, payload, stored_len) = build_pdfa_content_fixture(part);
    let input = Document::load_mem(&pdf).unwrap();
    let image_bytes = stored_of_subtype(&input, b"Image");
    let form_bytes = stored_of_subtype(&input, b"Form");
    let xmp_in = {
        let id = input.catalog().unwrap().get(b"Metadata").unwrap();
        let s = input.get_object(id.as_reference().unwrap()).unwrap();
        s.as_stream().unwrap().content.clone()
    };
    for opts in [OptimizeOptions::default(), all_options_label_kept()] {
        let out = optimize_with_options(&pdf, opts);
        assert!(out.len() < pdf.len(), "{} -> {}", pdf.len(), out.len());
        let doc = Document::load_mem(&out).unwrap();
        let (dict, stored) = only_page_content(&doc);
        assert!(
            stored.len() < stored_len,
            "PDF/A-{part}: the content stream must be re-deflated: {stored_len} -> {}",
            stored.len()
        );
        assert_eq!(
            inflate_capped(&stored, payload.len()).unwrap(),
            payload,
            "PDF/A-{part}: decoded content must be byte-identical (never minified)"
        );
        assert_eq!(
            dict.get(b"Filter").unwrap(),
            &Object::Name(b"FlateDecode".to_vec())
        );
        assert!(dict.get(b"DecodeParms").is_err());
        // The surviving image of the merged pair keeps its level-0
        // bytes: the claim still declines every other stream.
        let images: Vec<&Stream> = doc
            .objects
            .values()
            .filter_map(|o| o.as_stream().ok())
            .filter(|s| matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image"))
            .collect();
        assert_eq!(images.len(), 1, "the identical pair must merge");
        assert_eq!(images[0].content, image_bytes);
        assert_eq!(stored_of_subtype(&doc, b"Form"), form_bytes);
        // The label survives; under PDF/A-1 the XMP stays unfiltered and
        // the file keeps a classic cross-reference table.
        let meta = doc.catalog().unwrap().get(b"Metadata").unwrap();
        let meta = doc.get_object(meta.as_reference().unwrap()).unwrap();
        let meta = meta.as_stream().unwrap();
        if part == 1 {
            assert_eq!(meta.content, xmp_in);
            assert!(meta.dict.get(b"Filter").is_err());
            assert!(!contains_subslice(&out, b"/XRef"));
            assert!(!contains_subslice(&out, b"/ObjStm"));
        } else {
            let xmp = meta
                .decompressed_content()
                .unwrap_or_else(|_| meta.content.clone());
            assert_eq!(xmp, xmp_in);
        }
        assert_eq!(
            optimize_with_options(&out, opts),
            out,
            "PDF/A-{part}: a second pass must be byte-identical"
        );
    }
}

#[test]
fn pdfa1_page_content_is_redeflated_losslessly() {
    assert_pdfa_content_redeflated(1);
}

#[test]
fn pdfa2_page_content_is_redeflated_losslessly() {
    assert_pdfa_content_redeflated(2);
}

/// Control for the two tests above: without a claim the same fixture's
/// image and Form XObject ARE rewritten (and the page content minified),
/// so their unchanged bytes under a claim are the PDF/A gates at work,
/// not a fixture nothing would touch.
#[test]
fn pdfa_content_fixture_without_a_claim_rewrites_every_stream() {
    let (pdf, payload, stored_len) = build_pdfa_content_fixture(0);
    let input = Document::load_mem(&pdf).unwrap();
    for opts in [OptimizeOptions::default(), all_options_label_kept()] {
        let out = optimize_with_options(&pdf, opts);
        let doc = Document::load_mem(&out).unwrap();
        assert_ne!(
            stored_of_subtype(&doc, b"Image"),
            stored_of_subtype(&input, b"Image")
        );
        assert_ne!(
            stored_of_subtype(&doc, b"Form"),
            stored_of_subtype(&input, b"Form")
        );
        let (_, stored) = only_page_content(&doc);
        assert!(stored.len() < stored_len);
        assert_ne!(
            inflate_capped(&stored, payload.len()).unwrap(),
            payload,
            "without a claim the minifier runs"
        );
    }
}

#[test]
fn lzw_image_is_transcoded_but_never_resampled() {
    // A 400 px image drawn into 100 pt (288 ppi) is over-resolved: as
    // Flate it would be downsampled. Stored as LZW it is re-encoded
    // losslessly AFTER the image planners ran, so geometry and every
    // sample survive — the pass never newly exposes an image to a lossy
    // path.
    let raw = flate_pixels(400, 400, 3);
    let mut doc = Document::with_version("1.4");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 400_i64,
            "Height" => 400_i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "LZWDecode",
        },
        crate::lzw::tests::lzw_encode(&raw, true, true),
    ));
    let pdf = wrap_image_pdf(&mut doc, img_id, 100);
    let out = optimize(&pdf);
    assert!(out.len() < pdf.len(), "{} -> {}", pdf.len(), out.len());
    let reloaded = Document::load_mem(&out).unwrap();
    let img = reloaded
        .objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .find(|s| matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image"))
        .unwrap();
    assert_eq!(
        img.dict.get(b"Filter").unwrap(),
        &Object::Name(b"FlateDecode".to_vec())
    );
    assert_eq!(img.dict.get(b"Width").unwrap(), &Object::Integer(400));
    assert_eq!(img.dict.get(b"Height").unwrap(), &Object::Integer(400));
    assert_eq!(inflate_capped(&img.content, raw.len()).unwrap(), raw);
}

#[test]
fn flate_ineligible_images_are_untouched() {
    // Each ineligible shape must return the ORIGINAL bytes — dims and
    // stream bytes provably unchanged (whole-file equality implies both).
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "Indexed color space",
            build_flate_pdf_with_dict(400, 3, |_, d| {
                d.set(
                    "ColorSpace",
                    vec![
                        Object::Name(b"Indexed".to_vec()),
                        Object::Name(b"DeviceRGB".to_vec()),
                        Object::Integer(255),
                        Object::String(vec![0u8; 768], lopdf::StringFormat::Hexadecimal),
                    ],
                );
            }),
        ),
        (
            "1-bit",
            build_flate_pdf_with_dict(400, 1, |_, d| {
                d.set("BitsPerComponent", 1_i64);
            }),
        ),
        (
            "16-bit",
            build_flate_pdf_with_dict(400, 3, |_, d| {
                d.set("BitsPerComponent", 16_i64);
            }),
        ),
        // (An eligible "/SMask present" shape used to sit in this list;
        // since D-M3 it is a POSITIVE case — see the masked-Flate battery.)
        (
            "/Decode array present",
            build_flate_pdf_with_dict(400, 3, |_, d| {
                d.set(
                    "Decode",
                    vec![1.into(), 0.into(), 1.into(), 0.into(), 1.into(), 0.into()],
                );
            }),
        ),
    ];
    for (label, pdf) in cases {
        let out = optimize(&pdf);
        assert_eq!(out, pdf, "{label}: must be byte-identical to the input");
    }
}

#[test]
fn flate_corrupt_streams_return_original_bytes() {
    // Degradation contract: corruption must yield the EXACT original
    // bytes, never a partially rewritten document.
    // (a) Truncated zlib body — lopdf returns partial data as Ok, so the
    //     exact-length check is what catches this.
    let pdf = build_pdf_flate(400, 100, None);
    let mut doc = Document::load_mem(&pdf).unwrap();
    for obj in doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                let half = s.content.len() / 2;
                let truncated = s.content[..half].to_vec();
                s.set_content(truncated);
            }
        }
    }
    let mut truncated_pdf: Vec<u8> = Vec::new();
    doc.save_to(&mut truncated_pdf).unwrap();
    let out = optimize(&truncated_pdf);
    assert_eq!(
        out, truncated_pdf,
        "truncated zlib must return original bytes"
    );

    // (b) Decoded-length mismatch: dict claims 400x400 but the stream
    //     holds 200x200 worth of pixels.
    let small = deflate_level9(&flate_pixels(200, 200, 3)).unwrap();
    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 400_i64,
            "Height" => 400_i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        small,
    ));
    let mismatched = wrap_image_pdf(&mut doc, img_id, 100);
    let out = optimize(&mismatched);
    assert_eq!(
        out, mismatched,
        "length mismatch must return original bytes"
    );

    // (c) A predictor value lopdf rejects/ignores (99).
    let bad_pred = build_flate_pdf_with_dict(400, 3, |_, d| {
        d.set(
            "DecodeParms",
            dictionary! { "Predictor" => 99_i64, "Colors" => 3_i64, "Columns" => 400_i64 },
        );
    });
    let out = optimize(&bad_pred);
    assert_eq!(
        out, bad_pred,
        "unknown predictor must return original bytes"
    );
}

#[test]
fn flate_optimize_is_idempotent() {
    // Characterization: a second pass over already-optimized output must
    // be byte-stable — the downsampled image sits at the target DPI
    // (inside the margin), so no further work is planned and the fail-safe
    // path hands back the input unchanged.
    let pdf = build_pdf_flate(400, 100, Some(2));
    let once = optimize(&pdf);
    assert!(once.len() < pdf.len(), "first pass must shrink");
    let twice = optimize(&once);
    assert_eq!(twice, once, "second pass must be byte-stable");
}

#[test]
fn flate_under_resolution_is_untouched() {
    // 120px drawn into 100pt => ~86 DPI, below target: exact original bytes.
    let pdf = build_pdf_flate(120, 100, None);
    let out = optimize(&pdf);
    assert_eq!(out, pdf, "under-resolution Flate image must be untouched");
}

#[test]
fn downsample_flate_images_off_leaves_flate_untouched() {
    let pdf = build_pdf_flate(400, 100, Some(2));
    let opts = OptimizeOptions::default().with_downsample_flate_images(false);
    let out = optimize_with_options(&pdf, opts);
    assert_eq!(out, pdf, "flag off must leave Flate images untouched");
}

// ---- Phase 7 spike: consent-gated lossy Flate→JPEG re-encode -----------

/// Smooth sinusoidal shading plus low-amplitude deterministic noise — a
/// stand-in for photographic content: the noise floor keeps deflate
/// mediocre (like a real photo's sensor grain) while JPEG's DCT
/// quantization absorbs it, so the lossy candidate genuinely wins. Line
/// art is the opposite shape (see the checkerboard fixture below).
pub(crate) fn photo_pixels(px_w: u32, px_h: u32, channels: usize) -> Vec<u8> {
    let mut state = 0x2545_F491_u32;
    let mut out = Vec::with_capacity(px_w as usize * px_h as usize * channels);
    for y in 0..px_h {
        for x in 0..px_w {
            for c in 0..channels {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let noise = (state >> 28) as i32 - 8; // [-8, 7]
                let phase = (x as f32 / 23.0) + (y as f32 / 17.0) + c as f32;
                let base = 128.0 + 96.0 * phase.sin();
                out.push((base as i32 + noise).clamp(0, 255) as u8);
            }
        }
    }
    out
}

/// Build a one-page PDF embedding the given raw pixels as a plain-deflate
/// FlateDecode image drawn into a `draw_pts` square.
pub(crate) fn build_pdf_flate_raw(raw: &[u8], px: u32, draw_pts: i64, channels: usize) -> Vec<u8> {
    let payload = deflate_level9(raw).unwrap();
    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => if channels == 1 { "DeviceGray" } else { "DeviceRGB" },
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        payload,
    ));
    wrap_image_pdf(&mut doc, img_id, draw_pts)
}

/// The (single) image stream's `/Filter` name (scalar or first array
/// element), plus whether the dict still carries `/DecodeParms`.
fn image_filter_info(pdf: &[u8]) -> (Vec<u8>, bool) {
    let doc = Document::load_mem(pdf).unwrap();
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                let name = match s.dict.get(b"Filter").unwrap() {
                    Object::Name(n) => n.clone(),
                    Object::Array(items) => match &items[0] {
                        Object::Name(n) => n.clone(),
                        other => panic!("unexpected filter element {other:?}"),
                    },
                    other => panic!("unexpected filter {other:?}"),
                };
                return (name, s.dict.get(b"DecodeParms").is_ok());
            }
        }
    }
    panic!("no image stream");
}

/// A 200 px photographic Flate image drawn into 200 pt: 72 effective DPI,
/// safely under the 130×1.15 threshold — the under-resolution shape.
fn build_photo_flate_under_res() -> Vec<u8> {
    build_pdf_flate_raw(&photo_pixels(200, 200, 3), 200, 200, 3)
}

#[test]
fn lossy_reencode_cannot_fire_without_consent() {
    // The consent pin (Phase 7). Default options: an under-resolution
    // photographic Flate image — exactly the shape the lossy path targets
    // — must come back byte-identical...
    let pdf = build_photo_flate_under_res();
    let out = optimize(&pdf);
    assert_eq!(
        out, pdf,
        "without allow_lossy_reencode the Flate payload must be untouched"
    );

    // ...and an over-resolution one must stay a FlateDecode stream (the
    // lossless downsample may fire; the encoding class must not change).
    let over = build_pdf_flate_raw(&photo_pixels(400, 400, 3), 400, 100, 3);
    let out = optimize(&over);
    let (filter, _) = image_filter_info(&out);
    assert_eq!(
        filter, b"FlateDecode",
        "without consent the encoding class must never change"
    );
}

#[test]
fn lossy_reencode_converts_photographic_flate() {
    // Flag on, under-resolution photographic image: the payload converts
    // to a strictly smaller DCTDecode stream at UNCHANGED geometry, the
    // stale /DecodeParms is gone, the JPEG decodes back to nearby pixels,
    // and a second optimize call is byte-stable (requant guards see a
    // fresh q78 payload and decline the <5% churn).
    let pdf = build_photo_flate_under_res();
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let out = optimize_with_options(&pdf, opts);
    assert!(out.len() < pdf.len(), "conversion must shrink the file");

    let (filter, has_parms) = image_filter_info(&out);
    assert_eq!(filter, b"DCTDecode", "payload must now be a JPEG");
    assert!(!has_parms, "Flate /DecodeParms must be dropped");
    assert_eq!(image_dims(&out), (200, 200), "geometry must be unchanged");

    let jpeg = image_stream_bytes(&out);
    let decoded = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)
        .expect("converted payload must decode as a JPEG");
    assert_eq!((decoded.width(), decoded.height()), (200, 200));
    let actual = decoded.to_rgb8().into_raw();
    let reference = photo_pixels(200, 200, 3);
    let sad: u64 = reference
        .iter()
        .zip(&actual)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    let mad = sad as f64 / reference.len() as f64;
    assert!(
        mad <= 24.0,
        "decode-back must reproduce nearby pixels (MAD {mad:.1})"
    );

    let twice = optimize_with_options(&out, opts);
    assert_eq!(twice, out, "second pass must be byte-stable");
}

/// Mean absolute difference between a reference RGB buffer and a JPEG's
/// decode-back, in 0..=255 units — the quantity `decode_back_matches`
/// thresholds against `DECODE_BACK_MAX_MAD`.
fn jpeg_mad(jpeg: &[u8], reference: &[u8], w: u32, h: u32) -> f64 {
    let (decoded, _) = decode_jpeg(jpeg, w, h).expect("candidate must decode");
    let actual = decoded.to_rgb8().into_raw();
    assert_eq!(actual.len(), reference.len());
    let sad: u64 = reference
        .iter()
        .zip(&actual)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    sad as f64 / reference.len() as f64
}

/// HUNT4 item 11 — is the "retry at a higher quality after a MAD decline"
/// ladder reachable at all?
///
/// Feeds the encoder the worst case a JPEG can be handed: per-channel
/// independent uniform noise, which has no spatial correlation for the DCT
/// to exploit. Two facts get pinned down:
///
/// 1. even here the q78 MAD lands *far* below `DECODE_BACK_MAX_MAD`, so no
///    real image can trip the guard — the ladder has no reachable trigger;
/// 2. the ladder's *premise* is still sound: at a threshold between the two
///    measured MADs, q78 declines where q90 passes. The mechanism works;
///    it simply never fires at the shipped ceiling.
#[test]
fn lossy_quality_ladder_has_no_reachable_trigger() {
    let (w, h) = (128u32, 128u32);
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut pixels = Vec::with_capacity((w * h * 3) as usize);
    for _ in 0..w * h * 3 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        pixels.push((state >> 33) as u8);
    }
    let img =
        |p: &Vec<u8>| DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, p.clone()).unwrap());
    let q78 = encode_jpeg(img(&pixels), false, 78).expect("q78 must encode");
    let q90 = encode_jpeg(img(&pixels), false, 90).expect("q90 must encode");

    let mad78 = jpeg_mad(&q78, &pixels, w, h);
    let mad90 = jpeg_mad(&q90, &pixels, w, h);

    eprintln!("HUNT4 item 11: noise q78 MAD {mad78:.2}, q90 MAD {mad90:.2}, ceiling {DECODE_BACK_MAX_MAD}");
    // (1) The shipped ceiling is unreachable: pure noise still passes.
    assert!(
        mad78 < DECODE_BACK_MAX_MAD,
        "adversarial noise must still pass the shipped MAD ceiling \
             (q78 MAD {mad78:.1} vs ceiling {DECODE_BACK_MAX_MAD}) — if this \
             ever fails, the ladder has become reachable and is worth building"
    );
    assert!(
        decode_back_matches(&q78, &pixels, false, w, h, DECODE_BACK_MAX_MAD),
        "the guard itself must agree"
    );

    // (2) The ladder would work if a decline existed: pick a threshold
    // between the two MADs and watch q78 fail where q90 passes.
    assert!(
        mad90 < mad78,
        "higher quality must reduce MAD (q90 {mad90:.1} vs q78 {mad78:.1})"
    );
    let between = f64::midpoint(mad90, mad78);
    assert!(
        !decode_back_matches(&q78, &pixels, false, w, h, between),
        "forced-decline scenario: q78 must fail at MAD {between:.1}"
    );
    assert!(
        decode_back_matches(&q90, &pixels, false, w, h, between),
        "forced-decline scenario: q90 must pass at MAD {between:.1}"
    );
}

#[test]
fn lossy_reencode_over_resolution_jpeg_candidate_competes() {
    // Flag on, over-resolution photographic image (400 px into 100 pt ≈
    // 288 DPI): the JPEG candidate at the SAME target geometry as the
    // lossless downsample wins on noisy content, and beats the flag-off
    // output.
    let pdf = build_pdf_flate_raw(&photo_pixels(400, 400, 3), 400, 100, 3);
    let flag_off = optimize(&pdf);
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let flag_on = optimize_with_options(&pdf, opts);

    let (filter, has_parms) = image_filter_info(&flag_on);
    assert_eq!(filter, b"DCTDecode", "JPEG candidate must win on a photo");
    assert!(!has_parms);
    let (w, h) = image_dims(&flag_on);
    assert!(
        (150..=210).contains(&w) && w == h,
        "must land at the downsample's target geometry, got {w}x{h}"
    );
    assert!(
        flag_on.len() < flag_off.len(),
        "lossy candidate must beat the lossless downsample ({} !< {})",
        flag_on.len(),
        flag_off.len()
    );
}

#[test]
fn lossy_reencode_line_art_never_larger() {
    // Sharp-edged flat-color content: deflate is near-optimal, the JPEG
    // candidate cannot save 5% — the guard declines and the file comes
    // back byte-identical (never-larger holds trivially).
    let pdf = build_pdf_flate_raw(&checkerboard_pixels(200, 8, 3), 200, 200, 3);
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let out = optimize_with_options(&pdf, opts);
    assert!(out.len() <= pdf.len(), "never-larger must hold");
    assert_eq!(
        out, pdf,
        "line art must decline conversion (5% guard / strict-smaller)"
    );

    // Over-resolution line art: whatever happens (lossless downsample or
    // nothing), the encoding class must not flip to JPEG — the Flate
    // candidate is smaller on this content.
    let over = build_pdf_flate_raw(&checkerboard_pixels(400, 8, 3), 400, 100, 3);
    let out = optimize_with_options(&over, opts);
    let (filter, _) = image_filter_info(&out);
    assert_eq!(
        filter, b"FlateDecode",
        "line art must keep its lossless encoding even with consent"
    );
}

#[test]
fn lossy_reencode_skips_ineligible_color_shapes() {
    // Indexed, 16-bit, and CMYK Flate images are outside the conversion's
    // vetted scope: byte-identical output even with the flag on. All are
    // under-resolution (120 px into 100 pt ≈ 86 DPI) so the lossy requant
    // branch — not the downsample — is what gets exercised.
    let indexed = build_pdf_flate_raw(&photo_pixels(120, 120, 3), 120, 100, 3);
    let mut doc = Document::load_mem(&indexed).unwrap();
    for obj in doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                s.dict.set(
                    "ColorSpace",
                    vec![
                        Object::Name(b"Indexed".to_vec()),
                        Object::Name(b"DeviceRGB".to_vec()),
                        Object::Integer(255),
                        Object::String(vec![0u8; 768], lopdf::StringFormat::Hexadecimal),
                    ],
                );
            }
        }
    }
    let mut indexed_pdf: Vec<u8> = Vec::new();
    doc.save_to(&mut indexed_pdf).unwrap();

    let mut sixteen_doc = Document::load_mem(&indexed).unwrap();
    for obj in sixteen_doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                s.dict.set("BitsPerComponent", 16_i64);
            }
        }
    }
    let mut sixteen_pdf: Vec<u8> = Vec::new();
    sixteen_doc.save_to(&mut sixteen_pdf).unwrap();

    let mut cmyk_doc = Document::load_mem(&indexed).unwrap();
    for obj in cmyk_doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                s.dict
                    .set("ColorSpace", Object::Name(b"DeviceCMYK".to_vec()));
            }
        }
    }
    let mut cmyk_pdf: Vec<u8> = Vec::new();
    cmyk_doc.save_to(&mut cmyk_pdf).unwrap();

    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    for (label, pdf) in [
        ("Indexed", indexed_pdf),
        ("16-bit", sixteen_pdf),
        ("DeviceCMYK", cmyk_pdf),
    ] {
        let out = optimize_with_options(&pdf, opts);
        assert_eq!(out, pdf, "{label}: must never convert, even with consent");
    }
}

#[test]
fn lossy_reencode_corrupt_flate_returns_exact_original_bytes() {
    // Degradation contract with the flag ON: a truncated zlib payload
    // must yield the EXACT original bytes, never a partial rewrite.
    let pdf = build_photo_flate_under_res();
    let mut doc = Document::load_mem(&pdf).unwrap();
    for obj in doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                let half = s.content.len() / 2;
                let truncated = s.content[..half].to_vec();
                s.set_content(truncated);
            }
        }
    }
    let mut corrupt: Vec<u8> = Vec::new();
    doc.save_to(&mut corrupt).unwrap();

    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let out = optimize_with_options(&corrupt, opts);
    assert_eq!(
        out, corrupt,
        "corrupt input must return exact original bytes"
    );
}

#[test]
fn requant_declines_payload_already_at_target_quality() {
    // Exact idempotence guard (Phase 7): a JPEG that mozjpeg itself
    // encoded at the configured quality carries byte-identical
    // quantization tables to the requant candidate — re-encoding it is
    // pure generation-loss churn even when trellis could still shave ≥5%
    // (graphics-heavy content, the NASA banner repro). Must be declined
    // outright, leaving the file byte-identical.
    let raw = checkerboard_pixels(300, 8, 3);
    let img = DynamicImage::ImageRgb8(image::RgbImage::from_raw(300, 300, raw).unwrap());
    let jpeg = encode_jpeg(img, false, 78).unwrap();
    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 300_i64,
            "Height" => 300_i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "DCTDecode",
        },
        jpeg,
    ));
    // 300 px into 300 pt ⇒ 72 DPI, under-threshold: the P-M2 requant is
    // the branch that would otherwise fire.
    let pdf = wrap_image_pdf(&mut doc, img_id, 300);
    let out = optimize(&pdf);
    assert_eq!(
        out, pdf,
        "a payload already at the target quality must never be requantized"
    );
}

/// A one-page PDF holding a `px`-square FlateDecode RGB base with an
/// eligible plain 8-bit DeviceGray `/SMask`, drawn into `draw_pts`.
/// `base` supplies the base pixels so callers can vary the content class.
fn build_pdf_masked_flate(base: &[u8], px: u32, draw_pts: i64) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let mask_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        deflate_level9(&photo_pixels(px, px, 1)).unwrap(),
    ));
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
            "SMask" => mask_id,
        },
        deflate_level9(base).unwrap(),
    ));
    wrap_image_pdf(&mut doc, img_id, draw_pts)
}

/// Every masked image stream as `(filter name, /SMask target, w, h)`.
fn masked_bases(pdf: &[u8]) -> Vec<(Vec<u8>, ObjectId, i64, i64)> {
    let doc = Document::load_mem(pdf).unwrap();
    let mut out: Vec<_> = doc
        .objects
        .iter()
        .filter_map(|(id, obj)| match obj {
            Object::Stream(s)
                if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image")
                    && s.dict.get(b"SMask").is_ok() =>
            {
                let filter = match s.dict.get(b"Filter").unwrap() {
                    Object::Name(n) => n.clone(),
                    Object::Array(items) => match &items[0] {
                        Object::Name(n) => n.clone(),
                        other => panic!("unexpected filter element {other:?}"),
                    },
                    other => panic!("unexpected filter {other:?}"),
                };
                let mask = match s.dict.get(b"SMask").unwrap() {
                    Object::Reference(r) => *r,
                    other => panic!("fixture uses indirect masks, got {other:?}"),
                };
                let w = s.dict.get(b"Width").unwrap().as_i64().unwrap();
                let h = s.dict.get(b"Height").unwrap().as_i64().unwrap();
                Some((*id, (filter, mask, w, h)))
            }
            _ => None,
        })
        .collect();
    out.sort_by_key(|(id, _)| *id);
    out.into_iter().map(|(_, v)| v).collect()
}

/// A mask stream's `(decoded samples, width, height)`. Samples, not
/// stored bytes: the lossless row-filter pass may re-encode a mask it
/// otherwise leaves alone (same samples, different PNG predictor).
fn mask_shape(pdf: &[u8], mask_id: ObjectId) -> (Vec<u8>, i64, i64) {
    let doc = Document::load_mem(pdf).unwrap();
    let s = doc.get_object(mask_id).unwrap().as_stream().unwrap();
    (
        stream_samples(s),
        s.dict.get(b"Width").unwrap().as_i64().unwrap(),
        s.dict.get(b"Height").unwrap().as_i64().unwrap(),
    )
}

/// A Flate image stream's decoded samples (inflate, then the crate's own
/// spec-correct PNG defilter when `/DecodeParms` carries a predictor).
fn stream_samples(s: &lopdf::Stream) -> Vec<u8> {
    let rows = inflate_capped(&s.content, 1 << 26).unwrap();
    match s.dict.get(b"DecodeParms") {
        Ok(Object::Dictionary(p)) if p.get(b"Predictor").unwrap().as_i64().unwrap() >= 10 => {
            let colors = p.get(b"Colors").unwrap().as_i64().unwrap() as usize;
            let cols = p.get(b"Columns").unwrap().as_i64().unwrap() as usize;
            png_defilter(&rows, colors, cols * colors).unwrap()
        }
        _ => rows,
    }
}

#[test]
fn lossy_reencode_converts_masked_flate_base_keeps_mask() {
    // A Flate base carrying an eligible /SMask, under-resolution (200 px
    // into 200 pt ⇒ 72 DPI, so the D-M3 coupled downsample does not
    // apply). With consent it takes the DIMENSION-PRESERVING Flate→JPEG
    // conversion: the base becomes DCTDecode at the same geometry and the
    // mask stream is not touched at all — same bytes, same /Width//Height
    // — which is what keeps base and mask aligned (mask-alignment
    // experiment: hard-edged and antialiased masks alike show no
    // misregistration over a q78 4:2:0 base).
    let px = 200u32;
    let pdf = build_pdf_masked_flate(&photo_pixels(px, px, 3), px, 200);
    let before = masked_bases(&pdf);
    assert_eq!(before.len(), 1, "fixture holds one masked base");
    let mask_id = before[0].1;
    let mask_before = mask_shape(&pdf, mask_id);

    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let out = optimize_with_options(&pdf, opts);
    assert!(out.len() < pdf.len(), "the conversion must shrink the file");

    let after = masked_bases(&out);
    assert_eq!(after.len(), 1, "the masked base must survive");
    let (filter, mask_after_id, w, h) = &after[0];
    assert_eq!(filter.as_slice(), b"DCTDecode", "base converted to JPEG");
    assert_eq!(
        (*w, *h),
        (px as i64, px as i64),
        "the conversion is dimension-preserving"
    );
    assert_eq!(*mask_after_id, mask_id, "the /SMask reference is intact");
    assert_eq!(
        mask_shape(&out, mask_id),
        mask_before,
        "the mask samples must be identical, same dimensions"
    );
    assert!(Document::load_mem(&out).is_ok(), "output must load back");

    // Flag off, same fixture: nothing at all happens (the pre-consent
    // behavior of this branch is unchanged).
    assert_eq!(
        optimize(&pdf),
        pdf,
        "without consent the masked Flate pair stays untouched"
    );
}

#[test]
fn lossy_reencode_shared_mask_bases_convert_mask_untouched() {
    // Two under-resolution Flate bases sharing ONE /SMask object. The
    // conversion never modifies a mask stream, so a shared mask does not
    // block it (exactly the P-M1 argument that lets shared-mask DCT pairs
    // requantize): both bases convert, the single mask stays byte-identical
    // at the same dimensions, and both /SMask refs still point at it.
    let px = 200u32;
    let mut doc = Document::with_version("1.5");
    let mask_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        deflate_level9(&photo_pixels(px, px, 1)).unwrap(),
    ));
    let pixels_a = photo_pixels(px, px, 3);
    // Inverted pixels: still photographic, but different bytes, so
    // `dedup_streams` cannot merge the two BASES into one object.
    let pixels_b: Vec<u8> = pixels_a.iter().map(|b| 255 - b).collect();
    let base_dict = |mask: ObjectId| {
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
            "SMask" => mask,
        }
    };
    let img_a = doc.add_object(Stream::new(
        base_dict(mask_id),
        deflate_level9(&pixels_a).unwrap(),
    ));
    let img_b = doc.add_object(Stream::new(
        base_dict(mask_id),
        deflate_level9(&pixels_b).unwrap(),
    ));
    let content_id = doc.add_object(Stream::new(
        dictionary! {},
        b"q 200 0 0 200 0 0 cm /Im0 Do Q q 200 0 0 200 250 0 cm /Im1 Do Q".to_vec(),
    ));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! {
            "XObject" => dictionary! {
                "Im0" => Object::Reference(img_a),
                "Im1" => Object::Reference(img_b),
            },
        },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut pdf: Vec<u8> = Vec::new();
    doc.save_to(&mut pdf).unwrap();

    let before = masked_bases(&pdf);
    assert_eq!(before.len(), 2, "fixture holds two masked bases");
    assert_eq!(before[0].1, before[1].1, "both share one mask object");
    let mask_before = mask_shape(&pdf, before[0].1);

    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let out = optimize_with_options(&pdf, opts);

    let after = masked_bases(&out);
    assert_eq!(after.len(), 2, "both masked bases must survive");
    for (filter, mask, w, h) in &after {
        assert_eq!(filter.as_slice(), b"DCTDecode", "both bases convert");
        assert_eq!((*w, *h), (px as i64, px as i64), "geometry preserved");
        assert_eq!(*mask, before[0].1, "/SMask still points at the shared mask");
    }
    assert_eq!(
        mask_shape(&out, before[0].1),
        mask_before,
        "the shared mask samples must be identical, same dimensions"
    );
    assert!(Document::load_mem(&out).is_ok(), "output must load back");
}

#[test]
fn lossy_reencode_masked_line_art_is_declined() {
    // The line-art content guard runs on the SOURCE pixels inside
    // `plan_flate_to_jpeg`, so it protects the masked branch too: a masked
    // line-art base is left completely untouched even with consent.
    let px = 200u32;
    let pdf = build_pdf_masked_flate(&line_art_pixels(px, px), px, 200);
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    assert_eq!(
        optimize_with_options(&pdf, opts),
        pdf,
        "masked line art must not be converted even with --allow-lossy"
    );
}

/// Line-art pixels: sharp 1 px black lines on a white background — the p12
/// class the Phase 7 human review rejected (dashes muddy, background
/// mottles, hairlines shift color under DCT).
pub(crate) fn line_art_pixels(w: u32, h: u32) -> Vec<u8> {
    let mut buf = vec![255u8; (w * h * 3) as usize];
    // Faint deterministic paper grain (≤ 6 counts below white): invisible
    // to all three guard metrics (same >>3 quantization bucket, far below
    // EDGE_STEP) but deflate-hostile and DCT-cheap — this is what keeps
    // the JPEG candidate clearing the 5% size bar "by a wide margin"
    // below, even against the zlib-rs deflate backend.
    for (i, byte) in buf.iter_mut().enumerate() {
        let mut x = i as u32 ^ 0x9E37_79B9;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *byte -= (x % 7) as u8;
    }
    let palette = [
        [20u8, 40, 190],
        [10, 10, 10],
        [180, 30, 40],
        [20, 120, 60],
        [90, 30, 150],
    ];
    // Anti-aliased dash-dot curves at irregular (non-periodic) positions:
    // sparse ink, sharp black/white transitions, a handful of colors — and
    // deliberately NOT deflate-friendly, so the size guard alone would
    // convert it. (The curve frequency is tuned so that holds with margin
    // under the zlib-rs deflate backend, which out-compresses the old
    // miniz_oxide baseline.)
    for (k, color) in palette.iter().enumerate() {
        for x in 0..w {
            if (x as usize / (5 + k)) % 3 == 2 {
                continue; // dash gaps
            }
            let f = x as f32 * (0.013 + k as f32 * 0.0037) + k as f32 * 0.7;
            let y = h as f32 / 2.0 + (h as f32 / 2.6) * f.sin();
            let yi = y.floor();
            if yi < 0.0 || yi as u32 + 1 >= h {
                continue;
            }
            let frac = y - yi;
            for (row, cover) in [(yi as u32, 1.0 - frac), (yi as u32 + 1, frac)] {
                let i = ((row * w + x) * 3) as usize;
                for c in 0..3 {
                    let bg = buf[i + c] as f32;
                    buf[i + c] = (bg + (color[c] as f32 - bg) * cover).round() as u8;
                }
            }
        }
    }
    // Plot frame: one-pixel black rules.
    for x in 0..w {
        for row in [0u32, h - 1] {
            let i = ((row * w + x) * 3) as usize;
            buf[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
    }
    for y in 0..h {
        for col in [0u32, w - 1] {
            let i = ((y * w + col) * 3) as usize;
            buf[i..i + 3].copy_from_slice(&[0, 0, 0]);
        }
    }
    buf
}

#[test]
fn lossy_reencode_declines_line_art() {
    // FIX 1 (Phase 7 post-review): the under-threshold lossy path must
    // decline line-art content even though the size guard would happily
    // convert it. 200 px into 200 pt ⇒ 72 DPI, the dimension-preserving
    // shape.
    let raw = line_art_pixels(200, 200);
    let m = line_art_metrics(&raw, 3, 200, 200);
    assert!(
        looks_like_line_art(&raw, 3, 200, 200),
        "fixture must trip the content guard (bg {:.3} pal {:.3} edge {:.4})",
        m.background,
        m.palette,
        m.edges
    );
    assert!(
        !looks_like_line_art(&photo_pixels(200, 200, 3), 3, 200, 200),
        "photographic content must NOT trip the guard"
    );

    let pdf = build_pdf_flate_raw(&raw, 200, 200, 3);
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let out = optimize_with_options(&pdf, opts);
    assert_eq!(
        out, pdf,
        "line art must not be converted even with --allow-lossy"
    );

    // And prove the guard is what declined it: without the content check
    // the JPEG candidate clears the 5% savings bar by a wide margin.
    let doc = Document::load_mem(&pdf).unwrap();
    let stream = doc
            .objects
            .values()
            .find_map(|o| match o {
                Object::Stream(s)
                    if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") =>
                {
                    Some(s)
                }
                _ => None,
            })
            .unwrap();
    let (img, _) = decode_flate_image(&doc, stream, 200, 200).unwrap();
    let unguarded = encode_jpeg(img, false, opts.jpeg_quality).unwrap();
    assert!(
        unguarded.len() * 100 < stream.content.len() * 95,
        "without the guard this fixture would convert ({} -> {})",
        stream.content.len(),
        unguarded.len()
    );
}

#[test]
fn figure_dpi_defaults_on_and_validates_at_the_setter() {
    assert_eq!(OptimizeOptions::default().figure_dpi, Some(195.0));
    // <= 0 and non-finite mean "off".
    for bad in [0.0f32, -1.0, -195.0, f32::NAN, f32::INFINITY] {
        assert_eq!(
            OptimizeOptions::default().with_figure_dpi(bad).figure_dpi,
            None,
            "{bad} must disable the knob"
        );
    }
    assert_eq!(
        OptimizeOptions::default().with_figure_dpi(195.0).figure_dpi,
        Some(195.0)
    );
}

#[test]
fn figure_dpi_promotes_a_chart_to_the_higher_target() {
    // 400 px into 100 pt ⇒ 288 effective DPI, over-resolution at both the
    // 130 default (181 px) and a 195 figure target (271 px).
    let pdf = build_pdf_flate_raw(&chart_pixels(400, 400), 400, 100, 3);
    let off = OptimizeOptions::default().with_figure_dpi(0.0);
    assert_eq!(
        image_dims(&optimize_with_options(&pdf, off)),
        (181, 181),
        "the flag-off shape"
    );
    let out = optimize(&pdf);
    assert_eq!(
        image_dims(&out),
        (271, 271),
        "a chart must land at the figure target, not the ordinary one"
    );
    assert_eq!(optimize(&out), out, "and stay there");
}

#[test]
fn figure_dpi_leaves_photographic_content_at_the_ordinary_target() {
    // The false-positive case, which is the one that matters: promoting a
    // photograph spends bytes on content that gains nothing from them.
    let pdf = build_pdf_flate_raw(&photo_pixels(400, 400, 3), 400, 100, 3);
    let opts = OptimizeOptions::default().with_figure_dpi(195.0);
    assert_eq!(
        optimize_with_options(&pdf, opts),
        optimize_with_options(&pdf, opts.with_figure_dpi(0.0)),
        "a photograph must get byte-identical output with the flag on"
    );
}

#[test]
fn figure_dpi_at_or_below_the_ordinary_target_is_inert() {
    // Documented contract: the knob only ever RAISES a target. At or below
    // `target_dpi` it must not fire at all — not even to re-derive the same
    // geometry — so the output stays byte-identical AND the classifier's
    // full-resolution decode is never paid for.
    let pdf = build_pdf_flate_raw(&chart_pixels(400, 400), 400, 100, 3);
    let baseline = optimize_with_options(&pdf, OptimizeOptions::default().with_figure_dpi(0.0));
    for dpi in [1.0f32, 72.0, 129.9, 130.0] {
        let opts = OptimizeOptions::default().with_figure_dpi(dpi);
        assert_eq!(
            optimize_with_options(&pdf, opts),
            baseline,
            "--figure-dpi {dpi} is at or below the 130 target and must be inert"
        );
    }
}

#[test]
fn figure_dpi_needs_a_positive_target_dpi() {
    // `target_dpi <= 0` means "do not downsample", and it returns before
    // the promotion is consulted. A figure target cannot revive it.
    let pdf = build_pdf_flate_raw(&chart_pixels(400, 400), 400, 100, 3);
    let opts = OptimizeOptions::default()
        .with_target_dpi(0.0)
        .with_figure_dpi(195.0);
    assert_eq!(
        optimize_with_options(&pdf, opts),
        optimize_with_options(&pdf, OptimizeOptions::default().with_target_dpi(0.0)),
        "--figure-dpi must not downsample when --target-dpi is disabled"
    );
}

#[test]
fn figure_dpi_promotes_a_masked_chart_pair_to_one_geometry() {
    // D-M3 interaction: classification reads the BASE image only, and the
    // /SMask follows the base's target exactly as it does today — both
    // streams land on the SAME promoted geometry, atomically.
    let base = chart_pixels(400, 400);
    let mask = flate_pixels(400, 400, 1);
    let pdf = build_pdf_smask_flate_ext(400, 100, &base, &mask, |_| {}, |_| {});

    let off = OptimizeOptions::default().with_figure_dpi(0.0);
    let plain = optimize_with_options(&pdf, off);
    let (_, dw, dh, dmask) = smask_base_info(&plain);
    assert_eq!((dw, dh), (181, 181), "the flag-off pair shape");
    assert_eq!(mask_shape(&plain, dmask).1, 181);

    let opts = OptimizeOptions::default().with_figure_dpi(195.0);
    let out = optimize_with_options(&pdf, opts);
    let (_, w, h, mask_id) = smask_base_info(&out);
    assert_eq!((w, h), (271, 271), "the base takes the figure target");
    let (_, mw, mh) = mask_shape(&out, mask_id);
    assert_eq!((mw, mh), (271, 271), "the mask follows its base, as always");
}

#[test]
fn figure_dpi_never_grows_a_stream() {
    // The never-larger contract is unchanged by construction: the higher
    // target only changes the geometry fed to the existing candidates, and
    // the per-stream strictly-smaller guard still decides. A checkerboard
    // is figure-like by the metrics (mid background, dense edges) but
    // deflates to almost nothing at full size and far worse resampled, so
    // BOTH targets are declined and the image is left untouched.
    let raw = checkerboard_pixels(400, 4, 3);
    let m = line_art_metrics(&raw, 3, 400, 400);
    assert!(
        m.background >= FIGURE_MIN_BACKGROUND
            && m.background < FIGURE_MAX_BACKGROUND
            && m.edges >= FIGURE_MIN_EDGES,
        "fixture must be classified as figure-like (bg {:.3} edge {:.4})",
        m.background,
        m.edges
    );
    let pdf = build_pdf_flate_raw(&raw, 400, 100, 3);
    let opts = OptimizeOptions::default().with_figure_dpi(195.0);
    let out = optimize_with_options(&pdf, opts);
    assert_eq!(
        image_dims(&out),
        (400, 400),
        "declined ⇒ untouched geometry"
    );
    assert!(
        out.len() <= pdf.len(),
        "output must never exceed the input ({} -> {})",
        pdf.len(),
        out.len()
    );
}

#[test]
fn figure_dpi_returns_the_original_bytes_on_a_corrupt_over_resolution_jpeg() {
    // The classifier decodes the same bytes the JPEG planner was already going to
    // decode, so it adds no new exposure — but pin the end-to-end contract
    // anyway: with the flag on, a corrupt over-resolution DCT stream still
    // yields the exact input bytes.
    let mut doc = Document::load_mem(&build_pdf(400, 100)).unwrap();
    for obj in doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                s.set_content(b"\xff\xd8\xff not a real jpeg payload".to_vec());
            }
        }
    }
    let mut input: Vec<u8> = Vec::new();
    doc.save_to(&mut input).unwrap();

    let opts = OptimizeOptions::default().with_figure_dpi(195.0);
    assert_eq!(optimize_with_options(&input, opts), input);
}

#[test]
fn lossy_reencode_declines_over_resolution_line_art() {
    // The p12 shape as it actually occurs: the line-art profiles are
    // OVER-RESOLUTION in the source PDF, so they reach the JPEG-vs-Flate
    // competition, not the dimension-preserving branch. The content guard
    // (evaluated on the source pixels) removes the JPEG candidate, leaving
    // the lossless downsample to ship — so the flag-on output is exactly
    // the flag-off output.
    let pdf = build_pdf_flate_raw(&line_art_pixels(400, 400), 400, 100, 3);
    let flag_off = optimize(&pdf);
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let flag_on = optimize_with_options(&pdf, opts);
    assert_eq!(
        flag_on, flag_off,
        "line art must never convert, whatever its resolution"
    );
    let (filter, _) = image_filter_info(&flag_on);
    assert_eq!(filter, b"FlateDecode", "encoding class must not change");
}

/// Periodic banner content: a stepped color ramp under a fine 1 px grid.
/// Deflate exploits the exact periodicity at full resolution; resampling
/// destroys it, so the LOSSLESS downsample of this image is *larger* than
/// the original stream while a JPEG of the same target geometry is much
/// smaller — the compounding-loss trap FIX 2 closes.
fn periodic_banner_pixels(px: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((px * px * 3) as usize);
    for y in 0..px {
        for x in 0..px {
            let base = [
                (60 + (x / 3) % 190) as u8,
                (200 - (y / 4) % 150) as u8,
                (120 + ((x + y) / 5) % 120) as u8,
            ];
            if x % 7 == 0 || y % 11 == 0 {
                out.extend_from_slice(&[25, 25, 25]);
            } else {
                out.extend_from_slice(&base);
            }
        }
    }
    out
}

#[test]
fn lossy_reencode_never_compounds_a_declined_downsample() {
    // FIX 2 (Phase 7 post-review): 400 px drawn into 140 pt ⇒ ~206 DPI,
    // over-resolution, target ≈ 253 px. On this content the lossless Flate
    // downsample GROWS the stream (periodicity destroyed by resampling) and
    // is declined by the never-larger guard; a JPEG at the same target
    // geometry would be far smaller. Consent to re-encode must not
    // resurrect the resample the lossless path rejected: the image keeps
    // its ORIGINAL bytes.
    let raw = periodic_banner_pixels(400);
    let pdf = build_pdf_flate_raw(&raw, 400, 140, 3);

    // Pin the premise: at the target geometry the Flate candidate is not
    // smaller than the original, while the JPEG candidate is.
    let doc = Document::load_mem(&pdf).unwrap();
    let stream = doc
            .objects
            .values()
            .find_map(|o| match o {
                Object::Stream(s)
                    if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") =>
                {
                    Some(s)
                }
                _ => None,
            })
            .unwrap();
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let (target_w, target_h) = (253u32, 253u32);
    let (flate_out, _) = plan_flate(&doc, stream, 400, 400, target_w, target_h, None).unwrap();
    assert!(
        flate_out.len() >= stream.content.len(),
        "premise: the lossless downsample must grow ({} -> {})",
        stream.content.len(),
        flate_out.len()
    );
    let jpeg_out = plan_flate_to_jpeg(&doc, stream, opts, 400, 400, target_w, target_h).unwrap();
    assert!(
        jpeg_out.len() < stream.content.len(),
        "premise: the JPEG-at-target candidate must shrink ({} -> {})",
        stream.content.len(),
        jpeg_out.len()
    );

    let out = optimize_with_options(&pdf, opts);
    assert_eq!(
        out, pdf,
        "a resample the lossless path declined must not return via the lossy path"
    );
    let (filter, _) = image_filter_info(&out);
    assert_eq!(filter, b"FlateDecode", "encoding class must be unchanged");
    assert_eq!(image_dims(&out), (400, 400), "geometry must be unchanged");
}

/// The bytes of the cross-reference object a saved file's `startxref`
/// points at, up to (and excluding) the payload. Panics if the file does
/// not end in the shape lopdf's writer produces.
pub(crate) fn xref_object_header(pdf: &[u8]) -> Vec<u8> {
    let sx = pdf.windows(9).rposition(|w| w == b"startxref").unwrap();
    let digits: Vec<u8> = pdf[sx + 9..]
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .take_while(u8::is_ascii_digit)
        .collect();
    let start: usize = String::from_utf8(digits).unwrap().parse().unwrap();
    let end = find_sub(pdf, b">>stream\n", start).unwrap();
    pdf[start..end].to_vec()
}

/// A producer's trailer can carry cross-reference-stream keys that describe
/// the *input's* table (`corpus/adobe-spec.pdf` ends in a classic `trailer`
/// holding `/DecodeParms<</Columns 5/Predictor 12>>`). lopdf copies the
/// trailer into the xref stream it synthesizes, so those keys would sit on
/// top of picamatl's freshly deflated, unpredicted payload and make every
/// strict reader repair the file. None may survive.
#[test]
fn stale_xref_keys_in_the_input_trailer_do_not_reach_the_output() {
    // Every key the strip covers must go, whatever the input put there.
    let mut doc = Document::load_mem(&build_pdf_duplicate_images(6, 400)).unwrap();
    for key in ["DecodeParms", "Filter", "Prev", "XRefStm", "Length"] {
        doc.trailer.set(key, 16i64);
    }
    strip_stale_xref_trailer_keys(&mut doc);
    for key in [b"DecodeParms".as_slice(), b"Filter", b"Prev", b"XRefStm"] {
        assert!(
            doc.trailer.get(key).is_err(),
            "{} must not survive in the trailer",
            String::from_utf8_lossy(key)
        );
    }

    // End to end, with the shape adobe-spec.pdf actually ships: a stale
    // predictor declaration. It is inert in the staged input (no /Filter
    // there), and must stay out of the output, where a /Filter IS added.
    let mut doc = Document::load_mem(&build_pdf_duplicate_images(6, 400)).unwrap();
    doc.trailer.set(
        "DecodeParms",
        dictionary! { "Columns" => 5, "Predictor" => 12 },
    );
    let mut staged: Vec<u8> = Vec::new();
    doc.save_to(&mut staged).unwrap();
    assert!(
        find_sub(&staged, b"/Predictor", 0).is_some(),
        "premise: the staged input must actually carry the stale key"
    );

    for pack in [true, false] {
        let opts = OptimizeOptions::default().with_pack_object_streams(pack);
        let out = optimize_with_options(&staged, opts);
        let header = xref_object_header(&out);
        let shown = String::from_utf8_lossy(&header).to_string();
        for key in [b"/Prev".as_slice(), b"/XRefStm"] {
            assert!(
                find_sub(&header, key, 0).is_none(),
                "pack={pack}: stale {} leaked into the xref stream: {shown}",
                String::from_utf8_lossy(key)
            );
        }
        // A `/DecodeParms` may appear only as the one the xref patch writes
        // for its own predicted payload: `/Columns` = the `/W` sum (never
        // the stale 5), declared exactly once.
        let at = find_sub(&header, b"/W[", 0).unwrap() + 3;
        let close = find_sub(&header, b"]", at).unwrap();
        let row: usize = std::str::from_utf8(&header[at..close])
            .unwrap()
            .split_ascii_whitespace()
            .map(|t| t.parse::<usize>().unwrap())
            .sum();
        assert_ne!(row, 5, "premise: the stale /Columns differs from ours");
        let ours = format!("/DecodeParms<</Columns {row}/Predictor 12>>");
        let decls = header.windows(12).filter(|w| w == b"/DecodeParms").count();
        assert!(
            decls == 0 || (decls == 1 && find_sub(&header, ours.as_bytes(), 0).is_some()),
            "pack={pack}: stale /DecodeParms leaked into the xref stream: {shown}"
        );
        // The dictionary must describe the payload it actually ships: one
        // /Filter (ours) and a table that reads back.
        assert!(
            find_sub(&header, b"/Filter/FlateDecode", 0).is_some(),
            "pack={pack}: xref stream must be deflated, got {shown}"
        );
        let reloaded = Document::load_mem(&out)
            .unwrap_or_else(|e| panic!("pack={pack}: output must load: {e}"));
        assert!(
            !reloaded.get_pages().is_empty(),
            "pack={pack}: pages must survive"
        );
    }
}

/// Build a one-page PDF whose image stream is FlateDecode at level 1 —
/// i.e. what a careless producer ships, which is exactly what the final
/// re-deflate pass exists to improve on.
fn build_pdf_weakly_deflated(px: u32, draw_pts: i64) -> Vec<u8> {
    use std::io::Write;
    let raw = flate_pixels(px, px, 3);
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(1));
    enc.write_all(&raw).unwrap();
    let payload = enc.finish().unwrap();

    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        payload,
    ));
    wrap_image_pdf(&mut doc, img_id, draw_pts)
}

/// Task 2: the pass must shrink a weakly-deflated stream while decoding to
/// byte-identical pixels. Exercised directly on the document, because the
/// pass deliberately runs at serialization time — see
/// `serialization_wins_do_not_rewrite_an_otherwise_unchanged_file` for the
/// end-to-end consequence of that placement.
#[test]
fn redeflate_shrinks_weakly_compressed_streams_losslessly() {
    // Drawn at its own size, so nothing else in the pipeline would touch
    // this stream even if it ran.
    let pdf = build_pdf_weakly_deflated(120, 120);
    let before_pixels = flate_image_pixels(&pdf);
    let before_len = image_stream_len(&pdf);

    let mut doc = Document::load_mem(&pdf).unwrap();
    let pdfa = fonts::pdfa_blocked(&doc);
    redeflate_flate_streams(
        &mut doc,
        DeflateBackend::Zlib,
        pdfa,
        &HashSet::new(),
        Deadline::NONE,
    );
    let mut out: Vec<u8> = Vec::new();
    doc.save_to(&mut out).unwrap();

    assert!(
        image_stream_len(&out) < before_len,
        "level-9 must beat level-1: {before_len} -> {}",
        image_stream_len(&out)
    );
    assert_eq!(
        flate_image_pixels(&out),
        before_pixels,
        "decoded samples must be byte-identical"
    );
}

/// Pins the placement decision: the re-deflate pass and ObjStm packing are
/// serialization-time work, so a document where NOTHING semantic was
/// planned still comes back byte-identical. That is the crate's existing
/// "declined everything ⇒ your exact bytes" contract (see the early return
/// in `try_optimize`), and it bounds when the re-deflate win is realized.
#[test]
fn serialization_wins_do_not_rewrite_an_otherwise_unchanged_file() {
    let pdf = build_pdf_weakly_deflated(120, 120);
    assert_eq!(
        optimize_with_options(&pdf, OptimizeOptions::default()),
        pdf,
        "no planned work ⇒ input returned unchanged"
    );
}

/// The payload byte length of the (single) image stream.
fn image_stream_len(pdf: &[u8]) -> usize {
    let doc = Document::load_mem(pdf).unwrap();
    doc.objects
            .values()
            .find_map(|o| match o {
                Object::Stream(s)
                    if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") =>
                {
                    Some(s.content.len())
                }
                _ => None,
            })
            .expect("no image stream")
}

/// Task 2 gates: never-larger per stream, and idempotent across passes —
/// checked on every stream of a document that exercises several classes.
#[test]
fn redeflate_is_never_larger_and_idempotent() {
    for pdf in [
        build_pdf_flate(400, 100, Some(2)),
        build_pdf_flate(400, 100, None),
        build_pdf_duplicate_images(4, 400),
    ] {
        let once = optimize_with_options(&pdf, OptimizeOptions::default());
        let twice = optimize_with_options(&once, OptimizeOptions::default());
        assert_eq!(once, twice, "a second pass must be byte-identical");

        // Never-larger, per stream: every Flate stream in the output is at
        // most the size of its decoded content's level-9 re-deflate.
        let doc = Document::load_mem(&once).unwrap();
        for obj in doc.objects.values() {
            let Object::Stream(s) = obj else { continue };
            if !matches!(s.dict.get(b"Filter"), Ok(Object::Name(n)) if n == b"FlateDecode") {
                continue;
            }
            assert!(
                replan_deflate(&s.content, DeflateBackend::Zlib).is_none(),
                "a shipped stream still had slack: {} bytes",
                s.content.len()
            );
        }
    }
}

/// Build a one-page PDF with a channel-identical RGB Flate image (every
/// pixel R==G==B), drawn at its own size so downsampling never fires.
fn build_pdf_gray_in_rgb(px: u32) -> Vec<u8> {
    let gray = flate_pixels(px, px, 1);
    let rgb: Vec<u8> = gray.iter().flat_map(|&g| [g, g, g]).collect();
    let payload = deflate_level9(&rgb).unwrap();
    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        payload,
    ));
    wrap_image_pdf(&mut doc, img_id, px as i64)
}

/// The collapse must rewrite /ColorSpace to DeviceGray, keep the decoded
/// samples byte-identical to the shared channel, and be idempotent.
#[test]
fn gray_collapse_rewrites_channel_identical_rgb() {
    let px = 64;
    let pdf = build_pdf_gray_in_rgb(px);
    let opts = OptimizeOptions::default().with_collapse_gray_images(true);
    let out = optimize_with_options(&pdf, opts);
    assert!(out.len() < pdf.len(), "the gray stream must be smaller");

    let doc = Document::load_mem(&out).unwrap();
    let stream = doc
            .objects
            .values()
            .find_map(|o| match o {
                Object::Stream(s)
                    if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") =>
                {
                    Some(s)
                }
                _ => None,
            })
            .expect("no image stream");
    assert!(
        matches!(stream.dict.get(b"ColorSpace"), Ok(Object::Name(n)) if n == b"DeviceGray"),
        "/ColorSpace must be DeviceGray after the collapse"
    );
    let (img, channels) = decode_flate_image(&doc, stream, px, px).unwrap();
    assert_eq!(channels, 1);
    assert_eq!(
        img.into_luma8().into_raw(),
        flate_pixels(px, px, 1),
        "decoded samples must equal the shared channel exactly"
    );

    assert_eq!(
        optimize_with_options(&out, opts),
        out,
        "a second pass must be byte-identical"
    );
}

/// Off by default (the /ColorSpace rewrite is consent-gated), and a true
/// color image must never be touched even with the flag on.
#[test]
fn gray_collapse_is_opt_in_and_declines_true_color() {
    let pdf = build_pdf_gray_in_rgb(64);
    assert_eq!(
        optimize_with_options(&pdf, OptimizeOptions::default()),
        pdf,
        "collapse must be opt-in"
    );

    let color = build_pdf_flate(64, 64, None);
    assert_eq!(
        optimize_with_options(
            &color,
            OptimizeOptions::default().with_collapse_gray_images(true)
        ),
        color,
        "distinct channels must pass through untouched"
    );
}

/// The zopfli backend must honor the same contract as zlib: never larger
/// than what zlib ships, decoded samples byte-identical, and a second
/// zopfli pass byte-stable (zopfli is deterministic, so re-deflating its
/// own output fails the strictly-smaller test and changes nothing).
#[test]
fn zopfli_backend_is_smaller_lossless_and_idempotent() {
    let pdf = build_pdf_weakly_deflated(120, 120);
    let before_pixels = flate_image_pixels(&pdf);

    let mut doc = Document::load_mem(&pdf).unwrap();
    let pdfa = fonts::pdfa_blocked(&doc);
    redeflate_flate_streams(
        &mut doc,
        DeflateBackend::Zlib,
        pdfa,
        &HashSet::new(),
        Deadline::NONE,
    );
    let mut zlib_out: Vec<u8> = Vec::new();
    doc.save_to(&mut zlib_out).unwrap();

    let mut doc = Document::load_mem(&pdf).unwrap();
    let pdfa = fonts::pdfa_blocked(&doc);
    redeflate_flate_streams(
        &mut doc,
        DeflateBackend::Zopfli,
        pdfa,
        &HashSet::new(),
        Deadline::NONE,
    );
    let mut zopfli_out: Vec<u8> = Vec::new();
    doc.save_to(&mut zopfli_out).unwrap();

    assert!(
        image_stream_len(&zopfli_out) <= image_stream_len(&zlib_out),
        "zopfli must never lose to zlib under the strictly-smaller guard: \
             zlib {} vs zopfli {}",
        image_stream_len(&zlib_out),
        image_stream_len(&zopfli_out)
    );
    assert_eq!(
        flate_image_pixels(&zopfli_out),
        before_pixels,
        "decoded samples must be byte-identical"
    );

    // Idempotence of the PASS itself: on reload, a second zopfli run must
    // leave every stream untouched (deterministic zopfli re-produces the
    // same bytes, which fails the strictly-smaller test). Baseline and
    // second pass both go through the same load+save round trip so lopdf's
    // re-serialization cannot masquerade as a pass effect.
    let mut doc = Document::load_mem(&zopfli_out).unwrap();
    let mut reloaded: Vec<u8> = Vec::new();
    doc.save_to(&mut reloaded).unwrap();
    let mut doc = Document::load_mem(&zopfli_out).unwrap();
    let pdfa = fonts::pdfa_blocked(&doc);
    redeflate_flate_streams(
        &mut doc,
        DeflateBackend::Zopfli,
        pdfa,
        &HashSet::new(),
        Deadline::NONE,
    );
    let mut twice: Vec<u8> = Vec::new();
    doc.save_to(&mut twice).unwrap();
    assert_eq!(reloaded, twice, "a second zopfli pass must change nothing");
}

/// Stored length of the (single) image stream in a loaded document.
fn image_stream_len_of(doc: &Document) -> usize {
    doc.objects
            .values()
            .find_map(|o| match o {
                Object::Stream(s)
                    if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") =>
                {
                    Some(s.content.len())
                }
                _ => None,
            })
            .unwrap()
}

/// A PDF/A conformance claim disables the pass wholesale (same posture as
/// font subsetting), so a weakly-deflated stream ships untouched.
#[test]
fn redeflate_declines_pdfa_documents() {
    let pdf = build_pdf_weakly_deflated(120, 120);
    let before = image_stream_len(&pdf);
    let mut doc = Document::load_mem(&pdf).unwrap();
    let meta = doc.add_object(Stream::new(
        dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
        b"<x:xmpmeta><pdfaid:part>2</pdfaid:part></x:xmpmeta>".to_vec(),
    ));
    doc.catalog_mut().unwrap().set("Metadata", meta);
    let mut marked: Vec<u8> = Vec::new();
    doc.save_to(&mut marked).unwrap();

    let mut reloaded = Document::load_mem(&marked).unwrap();
    let pdfa = fonts::pdfa_blocked(&reloaded);
    redeflate_flate_streams(
        &mut reloaded,
        DeflateBackend::Zlib,
        pdfa,
        &HashSet::new(),
        Deadline::NONE,
    );
    assert_eq!(
        image_stream_len_of(&reloaded),
        before,
        "PDF/A: stream must be untouched"
    );
}

/// A signature is NOT a reason to decline: picamatl re-serializes the whole
/// document either way, so the `/ByteRange` digest is already broken by
/// the passes that were never gated. Declining here only cost bytes.
#[test]
fn redeflate_runs_on_signed_documents_and_keeps_the_signature_object() {
    let pdf = build_pdf_weakly_deflated(120, 120);
    let before = image_stream_len(&pdf);
    let mut doc = Document::load_mem(&pdf).unwrap();
    let sig = doc.add_object(dictionary! {
        "Type" => "Sig",
        "ByteRange" => vec![0.into(), 0.into(), 0.into(), 0.into()],
    });
    doc.catalog_mut().unwrap().set("Perms", sig);
    doc.catalog_mut().unwrap().set(
        "AcroForm",
        dictionary! { "SigFlags" => 3, "Fields" => Object::Array(vec![]) },
    );
    let mut marked: Vec<u8> = Vec::new();
    doc.save_to(&mut marked).unwrap();

    let mut reloaded = Document::load_mem(&marked).unwrap();
    let pdfa = fonts::pdfa_blocked(&reloaded);
    redeflate_flate_streams(
        &mut reloaded,
        DeflateBackend::Zlib,
        pdfa,
        &HashSet::new(),
        Deadline::NONE,
    );
    assert!(
        image_stream_len_of(&reloaded) < before,
        "signed: the weakly-deflated stream must still be re-deflated"
    );
    // The signature dictionary itself is data like any other: carried
    // through untouched, never rewritten or dropped.
    assert!(
        reloaded.objects.values().any(|o| matches!(
            o,
            Object::Dictionary(d) if matches!(d.get(b"Type"), Ok(Object::Name(n)) if n == b"Sig")
        )),
        "the /Sig object must survive"
    );
}

/// Task 3: the flipped default really produces ObjStm-packed output, and
/// the escape hatch really produces the old flat layout.
#[test]
fn default_packs_object_streams_and_opt_out_does_not() {
    let pdf = build_pdf_duplicate_images(6, 400);
    let packed = optimize_with_options(&pdf, OptimizeOptions::default());
    let flat = optimize_with_options(
        &pdf,
        OptimizeOptions::default().with_pack_object_streams(false),
    );

    assert!(
        find_sub(&packed, b"/Type/ObjStm", 0).is_some(),
        "default output must be ObjStm-packed"
    );
    assert!(
        find_sub(&flat, b"/Type/ObjStm", 0).is_none(),
        "--no-pack-object-streams must produce the flat layout"
    );
    assert!(
        packed.len() < flat.len(),
        "packing must win on an object-heavy document: {} vs {}",
        packed.len(),
        flat.len()
    );
    assert!(Document::load_mem(&packed).is_ok());
    assert!(Document::load_mem(&flat).is_ok());
}

#[test]
fn downsamples_over_resolution_image() {
    // 400px drawn into 100pt box => ~288 DPI, well above the 130 target.
    let pdf = build_pdf(400, 100);
    let out = optimize(&pdf);

    assert!(out.len() < pdf.len(), "expected smaller output");
    let (w, h) = image_dims(&out);
    // Target ≈ 100/72 * 130 ≈ 180px.
    assert!(w < 400 && w > 120, "unexpected downsampled width: {w}");
    assert_eq!(w, h, "aspect ratio should be preserved");
    // Output must still be a loadable PDF.
    assert!(Document::load_mem(&out).is_ok());
}

/// Pull the (single) image stream's JPEG bytes out of a PDF.
fn image_stream_bytes(pdf: &[u8]) -> Vec<u8> {
    let doc = Document::load_mem(pdf).unwrap();
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                return s.content.clone();
            }
        }
    }
    panic!("no image stream");
}

#[test]
fn non_uniform_placement_is_downsampled() {
    // 1000x1000 px drawn into a 500x100 pt box:
    //   horizontal effective DPI = 1000 / (500/72) = 144  (under 130*1.15)
    //   vertical   effective DPI = 1000 / (100/72) = 720  (~6x over target)
    // Testing width alone skipped this image entirely. Both axes must be
    // considered, so the vertically over-resolved image gets downsampled.
    let pdf = build_pdf_placed(1000, 500, 100);
    let out = optimize(&pdf);

    let (w, h) = image_dims(&out);
    assert!(
        (w, h) != (1000, 1000),
        "vertically over-resolved image must not be skipped"
    );
    // Target is sized per axis: 500pt -> ~903px wide, 100pt -> ~181px tall.
    assert!((850..=950).contains(&w), "unexpected width: {w}");
    assert!((150..=210).contains(&h), "unexpected height: {h}");
    assert!(out.len() < pdf.len(), "output must be smaller");
    assert!(Document::load_mem(&out).is_ok(), "output must still load");
}

#[test]
fn uniformly_low_resolution_image_still_skipped() {
    // Guard the other direction: considering both axes must not cause
    // already-adequate images to be RESIZED. (The q92 payload itself may
    // shrink via the P-M2 dimension-preserving requantization — geometry
    // is what this test pins.)
    let pdf = build_pdf_placed(120, 100, 100);
    let out = optimize(&pdf);
    assert_eq!(image_dims(&out), (120, 120), "must never be resized");
}

#[test]
fn under_threshold_unmasked_jpeg_is_requantized() {
    // Phase 6 P-M2: 400px drawn into a 240pt box ≈ 120 DPI — under the
    // 130 x 1.15 over-resolution threshold, so the resize pipeline never
    // fires. The scanner-quality q92 payload must instead be requantized
    // at jpeg_quality (78) in place: strictly smaller, exact same
    // geometry.
    let pdf = build_pdf(400, 240);
    let before = image_stream_bytes(&pdf);
    let out = optimize(&pdf);

    assert!(out.len() < pdf.len(), "requantized output must be smaller");
    assert_eq!(image_dims(&out), (400, 400), "dimensions must be identical");
    let after = image_stream_bytes(&out);
    assert!(
        after.len() < before.len(),
        "the payload must be strictly smaller"
    );
    assert!(Document::load_mem(&out).is_ok());
}

#[test]
fn under_threshold_requant_is_idempotent() {
    // P-M2 idempotence: the second pass re-attempts the requant and the
    // 5% minimum-savings guard declines the generation-loss churn.
    let pdf = build_pdf(400, 240);
    let once = optimize(&pdf);
    assert!(once.len() < pdf.len(), "first pass must shrink");
    let twice = optimize(&once);
    assert_eq!(twice, once, "second pass must be byte-stable");
}

#[test]
fn under_threshold_requant_growth_is_discarded() {
    // The unmasked analogue of the D-M1 never-larger guard: the first
    // pass downsamples to ~130 DPI q78; a second pass at quality 100 hits
    // the P-M2 requant path, must grow the stream, and the guard discards
    // it — the exact baseline bytes come back.
    let pdf = build_pdf(400, 100);
    let baseline = optimize(&pdf);
    assert!(baseline.len() < pdf.len(), "baseline must be smaller");
    let opts = OptimizeOptions::default().with_jpeg_quality(100);
    let out = optimize_with_options(&baseline, opts);
    assert_eq!(out, baseline, "growing requantization must be discarded");
}

#[test]
fn corrupt_under_threshold_jpeg_returns_exact_original_bytes() {
    // Structurally valid PDF, garbage JPEG bytes, UNDER the threshold: the
    // P-M2 requant attempts a decode, fails, and the fail-safe returns
    // the exact input bytes.
    let mut doc = Document::load_mem(&build_pdf(400, 240)).unwrap();
    for obj in doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                s.set_content(b"\xff\xd8\xff not a real jpeg payload".to_vec());
            }
        }
    }
    let mut input: Vec<u8> = Vec::new();
    doc.save_to(&mut input).unwrap();

    let out = optimize(&input);
    assert_eq!(out, input, "corrupt under-threshold JPEG must be untouched");
}

#[test]
fn scaled_decode_matches_full_decode_pixels() {
    // The scaled-decode fast path must be visually equivalent to the old
    // full-decode-then-resize path, not merely the right dimensions.
    let pdf = build_pdf(800, 100);
    let out = optimize(&pdf);
    let produced = image::load_from_memory(&image_stream_bytes(&out))
        .unwrap()
        .to_rgb8();

    let src = image::load_from_memory(&image_stream_bytes(&pdf)).unwrap();
    let reference = src
        .resize_exact(
            produced.width(),
            produced.height(),
            image::imageops::FilterType::Lanczos3,
        )
        .to_rgb8();

    assert_eq!(produced.dimensions(), reference.dimensions());
    let sad: f64 = produced
        .as_raw()
        .iter()
        .zip(reference.as_raw().iter())
        .map(|(a, b)| (*a as f64 - *b as f64).abs())
        .sum();
    let mad = sad / produced.as_raw().len() as f64;
    assert!(
        mad < 12.0,
        "scaled decode diverges from full decode: MAD={mad}"
    );
}

#[test]
fn scaled_decode_never_undershoots_target() {
    // Decoding must always cover the target so the final Lanczos3 step
    // downsamples; undershooting would silently upscale and blur.
    let mut img = image::RgbImage::new(4000, 4000);
    for (x, y, p) in img.enumerate_pixels_mut() {
        *p = image::Rgb([(x % 256) as u8, (y % 256) as u8, 0]);
    }
    let mut jpeg: Vec<u8> = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode_image(&DynamicImage::ImageRgb8(img))
        .unwrap();
    for target in [180u32, 500, 1000, 2500, 3999] {
        let (d, _) = decode_jpeg_scaled(&jpeg, target, target).unwrap();
        assert!(
            d.width() >= target && d.height() >= target,
            "target {target}: decoded {}x{} undershoots",
            d.width(),
            d.height()
        );
    }
}

#[test]
fn grayscale_jpeg_round_trips_as_grayscale() {
    // A true JCS_GRAYSCALE JPEG must decode back as 1-channel, so the
    // re-encode matches a DeviceGray /ColorSpace. Encoding 3-channel data
    // into a DeviceGray stream would corrupt the image.
    //
    // NOTE: build the fixture with picamatl's own encoder. image's JpegEncoder
    // writes a Luma8 buffer as a 3-component YCbCr JPEG, which is NOT a
    // grayscale JPEG and would not exercise this path.
    let mut gray = image::GrayImage::new(600, 600);
    for (x, y, p) in gray.enumerate_pixels_mut() {
        *p = image::Luma([((x + y) % 256) as u8]);
    }
    let jpeg = encode_jpeg(DynamicImage::ImageLuma8(gray), true, 90).unwrap();

    let (decoded, is_gray) = decode_jpeg_scaled(&jpeg, 100, 100).expect("should decode");
    assert!(is_gray, "true grayscale JPEG must report is_gray");
    assert!(
        matches!(decoded, DynamicImage::ImageLuma8(_)),
        "must decode as single-channel Luma8"
    );
    assert!(decoded.width() >= 100 && decoded.height() >= 100);
}

#[test]
fn duplicate_image_streams_are_merged() {
    // Eight byte-identical images must collapse to ONE stream: decoded and
    // re-encoded once instead of eight times, and stored once. Before
    // dedup_streams this produced 8 separate (identical) image streams.
    let pdf = build_pdf_duplicate_images(8, 400);
    assert_eq!(count_image_streams(&pdf), 8, "fixture should start with 8");

    let out = optimize(&pdf);
    assert_eq!(
        count_image_streams(&out),
        1,
        "identical images must be merged into a single stream"
    );
    assert!(out.len() < pdf.len(), "output must be smaller");
    assert!(Document::load_mem(&out).is_ok(), "output must still load");
}

#[test]
fn distinct_image_streams_are_not_merged() {
    // Guard against over-merging: differing bytes must never collapse.
    let mut doc = Document::load_mem(&build_pdf_duplicate_images(2, 400)).unwrap();
    let ids: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter(|(_, o)| {
            matches!(o, Object::Stream(s)
                    if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image"))
        })
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(ids.len(), 2);
    if let Ok(Object::Stream(s)) = doc.get_object_mut(ids[1]) {
        s.content.push(0x00);
    }
    assert!(!dedup_streams(&mut doc), "differing bytes must not merge");
}

/// The decoded-payload dedup must key on the dictionary too. Identical
/// index/sample bytes under a different `/Width`-`/Height` (or a different
/// `/Indexed` palette) are a DIFFERENT image; merging them silently
/// transposed and recolored figures in the Adobe PDF spec (page 752's
/// overprint illustration among them).
#[test]
fn decoded_dedup_respects_the_dictionary() {
    // A 6x4 gray raster: the same 24 sample bytes also describe a 4x6 one.
    let plain: Vec<u8> = (0..24u8).collect();
    // Independently deflated bytes for the two copies — the case this pass
    // exists for: same payload, same dict, different /Length and content.
    let deflate_at = |level: u32| {
        use std::io::Write;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(level));
        enc.write_all(&plain).unwrap();
        enc.finish().unwrap()
    };
    let mut doc = Document::with_version("1.5");
    let ids: Vec<ObjectId> = [9, 1]
        .into_iter()
        .map(|level| {
            let content = deflate_at(level);
            doc.add_object(Stream::new(
                dictionary! {
                    "Type" => "XObject", "Subtype" => "Image",
                    "Width" => 6i64, "Height" => 4i64,
                    "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8,
                    "Filter" => "FlateDecode",
                },
                content,
            ))
        })
        .collect();
    assert_ne!(
        match doc.get_object(ids[0]) {
            Ok(Object::Stream(s)) => s.content.clone(),
            _ => unreachable!(),
        },
        match doc.get_object(ids[1]) {
            Ok(Object::Stream(s)) => s.content.clone(),
            _ => unreachable!(),
        },
        "the fixture must differ in its STORED bytes, else dedup_streams would do"
    );
    let mut same = doc.clone();
    assert!(
        dedup_decoded_streams(&mut same),
        "same payload + same dict must merge even when the stored bytes differ"
    );

    // Now transpose the second image's dimensions. The decoded bytes are
    // untouched, so a payload-only key would still merge — it must not.
    if let Ok(Object::Stream(s)) = doc.get_object_mut(ids[1]) {
        let w = s.dict.get(b"Width").unwrap().as_i64().unwrap();
        let h = s.dict.get(b"Height").unwrap().as_i64().unwrap();
        s.dict.set("Width", h + 1);
        s.dict.set("Height", w);
    }
    assert!(
        !dedup_decoded_streams(&mut doc),
        "identical payload under a different dictionary must NOT merge"
    );
}

#[test]
fn default_options_match_documented_sweet_spot() {
    // Pins the manual Default impl: adding numeric fields must NOT regress
    // the measured 130 DPI / Q78 / 1.15 sweet spot downstream consumers
    // depend on. A derived Default would zero these and collapse to ~1px.
    let d = OptimizeOptions::default();
    assert_eq!(d.target_dpi, 130.0);
    assert_eq!(d.jpeg_quality, 78);
    assert_eq!(d.dpi_margin, 1.15);
    assert!(!d.strip_accessibility);
    assert!(
        d.pack_object_streams,
        "ObjStm packing is default-ON (measured −162,069 B / 3.27% on NASA)"
    );
    assert!(
        d.downsample_flate_images,
        "Flate downsampling is default-ON (0.2.0)"
    );
    assert!(
        d.subset_fonts,
        "font subsetting is default-ON (rendering-preserving, verified; \
             measured −124,486 B on NASA vs --no-subset-fonts)"
    );
    assert!(
        !d.recompress_bitonal_images,
        "bitonal G4 recompression is opt-in (B-M1)"
    );
    assert!(
        !d.allow_lossy_reencode,
        "lossy Flate→JPEG re-encode is consent-gated (Phase 7 spike)"
    );
    assert_eq!(
        d.deflate_backend,
        DeflateBackend::Zlib,
        "zopfli is opt-in: ~30× the CPU belongs behind a flag"
    );
    assert!(
        !d.collapse_gray_images,
        "RGB→Gray collapse rewrites /ColorSpace, so it is opt-in \
             (same posture as bitonal G4)"
    );
    assert!(
        !d.flatten_forms,
        "form flattening is a semantic change (the output is no longer a \
             form) and must stay opt-in"
    );
}

#[test]
fn builder_methods_set_each_field() {
    let o = OptimizeOptions::default()
        .with_target_dpi(96.0)
        .with_jpeg_quality(60)
        .with_dpi_margin(1.5)
        .with_strip_accessibility(true)
        .with_pack_object_streams(false)
        .with_downsample_flate_images(false)
        .with_subset_fonts(true)
        .with_recompress_bitonal_images(true)
        .with_allow_lossy_reencode(true)
        .with_flatten_forms(true);
    assert_eq!(o.target_dpi, 96.0);
    assert_eq!(o.jpeg_quality, 60);
    assert_eq!(o.dpi_margin, 1.5);
    assert!(o.strip_accessibility);
    assert!(!o.pack_object_streams);
    assert!(!o.downsample_flate_images);
    assert!(o.subset_fonts);
    assert!(o.recompress_bitonal_images);
    assert!(o.allow_lossy_reencode);
    assert!(o.flatten_forms);
}

#[test]
fn custom_target_dpi_downsamples_more_aggressively() {
    // Same input, lower target DPI => smaller downsampled pixel dimensions.
    // 400px drawn into a 100pt box is ~288 DPI, above both targets.
    let pdf = build_pdf(400, 100);

    let at_130 = optimize_with_options(&pdf, OptimizeOptions::default());
    let opts_72 = OptimizeOptions::default().with_target_dpi(72.0);
    let at_72 = optimize_with_options(&pdf, opts_72);

    let (w130, _) = image_dims(&at_130);
    let (w72, _) = image_dims(&at_72);
    assert!(
        w72 < w130,
        "lower target DPI must yield fewer pixels: {w72} !< {w130}"
    );
    // 100pt / 72 * 72 DPI = 100px target.
    assert!((90..=110).contains(&w72), "unexpected 72-DPI width: {w72}");
}

#[test]
fn zero_target_dpi_leaves_images_untouched() {
    // Defensive-clamp regression: target_dpi <= 0 must mean "no
    // downsampling", NOT "downsample to ~1px".
    let pdf = build_pdf(400, 100);
    let opts = OptimizeOptions::default().with_target_dpi(0.0);
    let out = optimize_with_options(&pdf, opts);

    // No image work and no strip => fail-safe path returns the original bytes.
    let (w, h) = image_dims(&out);
    assert_eq!(
        (w, h),
        (400, 400),
        "zero target DPI must not resize the image"
    );
}

#[test]
fn leaves_low_resolution_image_untouched() {
    // 120px drawn into 100pt box => ~86 DPI, below target: never resized.
    // (P-M2 may still requantize the q92 payload in place — the geometry
    // is the contract here.)
    let pdf = build_pdf(120, 100);
    let out = optimize(&pdf);

    let (w, h) = image_dims(&out);
    assert_eq!((w, h), (120, 120), "low-res image must not be resized");
}

#[test]
fn invalid_pdf_falls_back_to_original() {
    let garbage = b"this is not a pdf at all";
    let out = optimize(garbage);
    assert_eq!(out, garbage, "must return original bytes on failure");
}

thread_local! {
    static PANIC_IN_PIPELINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Called at the top of `try_optimize` in test builds only.
pub(crate) fn panic_if_armed() {
    if PANIC_IN_PIPELINE.with(std::cell::Cell::get) {
        panic!("injected by a test");
    }
}

thread_local! {
    static FAULT: std::cell::RefCell<Option<(&'static str, Vec<u8>)>> =
        const { std::cell::RefCell::new(None) };
}

/// What the encoder at `site` produced, or the bytes a test armed in its place.
/// Test builds only.
pub(crate) fn faulty(site: &str, encoded: Vec<u8>) -> Vec<u8> {
    FAULT.with_borrow(|fault| match fault {
        Some((armed, bytes)) if *armed == site => bytes.clone(),
        _ => encoded,
    })
}

/// Runs `pass` as if the encoder at `site` had a bug and wrote `bytes`. Only
/// the calling thread sees it, so `pass` must not hand the work to rayon.
pub(crate) fn with_fault<T>(site: &'static str, bytes: &[u8], pass: impl FnOnce() -> T) -> T {
    FAULT.set(Some((site, bytes.to_vec())));
    let result = pass();
    FAULT.set(None);
    result
}

/// A panic inside the pipeline must come back as the input. The panic is
/// injected, so this fails if the `catch_unwind` in `optimize_with_report`
/// ever goes away.
#[test]
fn panic_in_the_pipeline_returns_the_input() {
    let input = build_pdf(400, 100);
    assert_ne!(optimize(&input), input, "the fixture must be rewritable");
    PANIC_IN_PIPELINE.with(|p| p.set(true));
    let caught = std::panic::catch_unwind(|| {
        crate::optimize_with_report(&input, OptimizeOptions::default())
    });
    PANIC_IN_PIPELINE.with(|p| p.set(false));
    let (out, report) = caught.expect("the panic escaped");
    assert_eq!(out, input);
    assert_eq!(
        report.unchanged,
        Some(crate::UnchangedReason::InternalError)
    );
}

/// A truncated JPEG is an ordinary decode error: the input comes back.
#[test]
fn truncated_jpeg_returns_the_input() {
    let pdf = build_pdf(400, 100);
    let mut doc = Document::load_mem(&pdf).unwrap();
    for obj in doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                s.set_content(b"\xff\xd8\xff\xe0".to_vec());
            }
        }
    }
    let mut input: Vec<u8> = Vec::new();
    doc.save_to(&mut input).unwrap();

    let out = optimize(&input);
    assert_eq!(
        out, input,
        "an undecodable image must leave the file unchanged"
    );
}

/// Fail-safe contract regression: empty and near-empty inputs must not
/// panic on index/slice operations. The library must be safe to call with
/// any `&[u8]`, including the degenerate cases a fuzzer would find first.
#[test]
fn degenerate_inputs_do_not_panic() {
    for input in [&b""[..], &[0u8], b"%", b"%P", b"%PDF"] {
        let out = optimize(input);
        assert_eq!(
            out, input,
            "degenerate input ({:?}) must pass through unchanged",
            input
        );
    }
}

#[test]
fn minify_number_literal_is_decimal_exact() {
    for (input, want) in [
        ("+3", "3"),
        ("007", "7"),
        ("0.5000", ".5"),
        ("-0.000", "0"),
        ("-0", "0"),
        ("10.", "10"),
        ("0.0", "0"),
        ("-.12", "-.12"),
        ("1.25", "1.25"),
        ("0.30000001", ".30000001"),
    ] {
        assert_eq!(minify_number_literal(input), want, "literal {input:?}");
        // The transform's whole contract: identical f64.
        assert_eq!(
            input.parse::<f64>().unwrap(),
            minify_number_literal(input).parse::<f64>().unwrap(),
            "f64 drift on {input:?}"
        );
    }
}

#[test]
fn replan_content_minifies_sloppy_streams() {
    let sloppy = b"1.000  0.000 0.000   1.000 100.00 700.00 cm\n% a comment\nq   Q";
    let (out, deflated) = replan_content(
        sloppy,
        sloppy.len(),
        sloppy.len(),
        false,
        DeflateBackend::Zlib,
    )
    .expect("sloppy content must minify");
    let stored = if deflated {
        inflate_capped(&out, 1 << 16).unwrap()
    } else {
        out.clone()
    };
    assert!(out.len() < sloppy.len());
    // Values a viewer parses are identical at f64.
    assert_eq!(
        content_number_values(sloppy).unwrap(),
        content_number_values(&stored).unwrap()
    );
    // And the operations are semantically unchanged.
    let a = Content::decode_strict(sloppy).unwrap();
    let b = Content::decode_strict(&stored).unwrap();
    assert!(operations_equivalent(
        a.operations.into_iter(),
        b.operations.into_iter()
    ));
}

#[test]
fn replan_content_preserves_f64_of_long_literals() {
    // 0.30000001 is NOT the shortest print of its f32 (that would be 0.3),
    // so a naive f32 re-emit would move the f64 a viewer parses. The
    // splice must keep the original decimal digits.
    let sloppy = b"0.30000001  0.000 0.000 0.30000001   0.000 0.000 cm  q   Q";
    let (out, deflated) = replan_content(
        sloppy,
        sloppy.len(),
        sloppy.len(),
        false,
        DeflateBackend::Zlib,
    )
    .expect("must minify");
    let stored = if deflated {
        inflate_capped(&out, 1 << 16).unwrap()
    } else {
        out
    };
    let text = String::from_utf8(stored).unwrap();
    assert!(
        text.contains(".30000001"),
        "original digits must survive: {text}"
    );
}

#[test]
fn replan_content_declines_inline_images_and_garbage() {
    // Inline image: lopdf drops the binary data of an unparseable BI and
    // represents a parseable one as an operand it re-serializes in a
    // DIFFERENT (dict + stream) form — either way, hands off.
    let bi = b"BI /W 1 /H 1 /BPC 8 /CS /G ID x EI\nq Q";
    assert!(replan_content(bi, bi.len(), bi.len(), false, DeflateBackend::Zlib).is_none());
    // Truncated garbage must fail strict parsing, not silently truncate.
    let garbage = b"1.000 0.000 zzz <malformed  ";
    assert!(replan_content(
        garbage,
        garbage.len(),
        garbage.len(),
        false,
        DeflateBackend::Zlib
    )
    .is_none());
}

#[test]
fn replan_content_declines_already_minimal_streams() {
    let minimal = b"1 0 0 1 5 5 cm";
    assert!(replan_content(
        minimal,
        minimal.len(),
        minimal.len(),
        false,
        DeflateBackend::Zlib
    )
    .is_none());
}

#[test]
fn minify_merges_multi_stream_page_contents() {
    // A /Contents ARRAY whose operator spans the element boundary: the
    // page must be minified as one unit and re-emitted as a single stream.
    let body: String = "0.100 0.200 0.300 0.400 0.500 0.600 cm\n".repeat(60);
    let c1 = Stream::new(
        dictionary! {},
        format!("{body}1.000 0.000 0.000").into_bytes(),
    );
    let c2 = Stream::new(dictionary! {}, b" 1.000 5.000 7.000 cm\nq Q".to_vec());
    let mut doc = Document::with_version("1.5");
    let c1_id = doc.add_object(c1);
    let c2_id = doc.add_object(c2);
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages_id,
        "Contents" => vec![c1_id.into(), c2_id.into()],
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog", "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let before = doc.get_and_decode_page_content(page_id).unwrap();

    let pdfa = fonts::pdfa_blocked(&doc);
    let changed = minify_content_streams(&mut doc, DeflateBackend::Zlib, pdfa);
    assert!(changed, "sloppy multi-stream page must minify");
    let ids = doc.get_page_contents(page_id);
    assert_eq!(ids.len(), 1, "array must merge to a single stream");
    let after = doc.get_and_decode_page_content(page_id).unwrap();
    assert!(operations_equivalent(
        before.operations.into_iter(),
        after.operations.into_iter()
    ));
}

#[test]
fn default_options_preserve_accessibility() {
    // Default options must NOT strip the structure tree. A fixture WITH a
    // StructTreeRoot is mandatory here: the survival claim ("accessibility
    // tags survive optimization") is only evidenced if the tree existed on
    // input and is verifiably present on output. Mirrors the injection
    // setup of strip_accessibility_runs_even_without_image_work.
    let pdf = build_pdf(400, 100);
    let mut doc = Document::load_mem(&pdf).unwrap();
    let struct_id = doc.add_object(dictionary! {
        "Type" => "StructTreeRoot",
        "RoleMap" => dictionary!{},
    });
    if let Ok(catalog) = doc.catalog_mut() {
        catalog.set("StructTreeRoot", Object::Reference(struct_id));
        catalog.set("MarkInfo", dictionary! { "Marked" => true });
    }
    let mut reencoded: Vec<u8> = Vec::new();
    doc.save_to(&mut reencoded).unwrap();

    let out = optimize_with_options(&reencoded, OptimizeOptions::default());
    assert!(
        out.len() < reencoded.len(),
        "expected shrink from downsampling"
    );
    let out_doc = Document::load_mem(&out).expect("output must load");
    let catalog = out_doc.catalog().expect("catalog present");
    assert!(
        catalog.get(b"StructTreeRoot").is_ok(),
        "defaults must preserve /StructTreeRoot"
    );
    assert!(
        catalog.get(b"MarkInfo").is_ok(),
        "defaults must preserve /MarkInfo"
    );
}

#[test]
fn strip_accessibility_runs_even_without_image_work() {
    // A doc with no over-resolution images would normally be a no-op, but
    // strip_accessibility should still produce (smaller) output. Build a
    // tiny PDF with a low-res image and an explicit StructTreeRoot entry.
    let pdf = build_pdf(80, 100); // 80px @ 100pt ≈ 58 DPI, won't downsample
                                  // Inject a fake structure tree so stripping has something to remove.
                                  // We reload, add the entries, re-save, then run the optimizer.
    let mut doc = Document::load_mem(&pdf).unwrap();
    let struct_id = doc.add_object(dictionary! {
        "Type" => "StructTreeRoot",
        "RoleMap" => dictionary!{},
    });
    if let Ok(catalog) = doc.catalog_mut() {
        catalog.set("StructTreeRoot", Object::Reference(struct_id));
        catalog.set("MarkInfo", dictionary! { "Marked" => true });
    }
    let mut reencoded: Vec<u8> = Vec::new();
    doc.save_to(&mut reencoded).unwrap();

    let opts = OptimizeOptions::default().with_strip_accessibility(true);
    let out = optimize_with_options(&reencoded, opts);
    assert!(
        out.len() < reencoded.len(),
        "strip path must produce smaller output even with no image work"
    );
    let out_doc = Document::load_mem(&out).expect("stripped output must load");
    let catalog = out_doc.catalog().expect("catalog present");
    assert!(
        catalog.get(b"StructTreeRoot").is_err(),
        "StructTreeRoot must be removed"
    );
    assert!(
        catalog.get(b"MarkInfo").is_err(),
        "MarkInfo must be removed"
    );
}

/// Page-piece dictionaries hold private authoring data no reader renders.
/// Opt-in, and the flag must take the referenced private stream with it.
#[test]
fn strip_private_data_drops_piece_info_and_is_opt_in() {
    let pdf = build_pdf(80, 100);
    let mut doc = Document::load_mem(&pdf).unwrap();
    let page_id = doc.get_pages().values().copied().next().unwrap();
    // Incompressible payload, so its removal cannot be confused with a
    // deflate improvement elsewhere.
    let private: Vec<u8> = (0..8192u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
        .collect();
    let blob = doc.add_object(Stream::new(dictionary! {}, private));
    let piece = dictionary! {
        "Illustrator" => dictionary! {
            "LastModified" => Object::string_literal("D:20260101000000Z"),
            "Private" => Object::Reference(blob),
        },
    };
    if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
        page.set("PieceInfo", piece.clone());
    }
    doc.catalog_mut().unwrap().set("PieceInfo", piece);
    let mut reencoded: Vec<u8> = Vec::new();
    doc.save_to(&mut reencoded).unwrap();

    let kept = optimize_with_options(&reencoded, OptimizeOptions::default());
    let kept_doc = Document::load_mem(&kept).expect("default output must load");
    assert!(
        kept_doc.catalog().unwrap().get(b"PieceInfo").is_ok(),
        "default must keep /PieceInfo"
    );

    let opts = OptimizeOptions::default().with_strip_private_data(true);
    let out = optimize_with_options(&reencoded, opts);
    let out_doc = Document::load_mem(&out).expect("stripped output must load");
    for object in out_doc.objects.values() {
        let dict = match object {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => continue,
        };
        assert!(dict.get(b"PieceInfo").is_err(), "no /PieceInfo may survive");
    }
    // The private payload itself must be gone, not merely unreferenced.
    assert!(
        !out_doc
            .objects
            .values()
            .any(|o| matches!(o, Object::Stream(s) if s.content.len() > 4096)),
        "the orphaned private stream must be pruned"
    );
    assert!(out.len() < kept.len(), "stripping must shrink the output");

    // Page content is untouched: same page count, same content bytes.
    assert_eq!(kept_doc.get_pages().len(), out_doc.get_pages().len());
}

#[test]
fn strip_metadata_drops_xmp_packets_and_is_opt_in() {
    // A catalog-level and a page-level XMP packet, both large enough that
    // removing them must shrink the file.
    let pdf = build_pdf(80, 100);
    let mut doc = Document::load_mem(&pdf).unwrap();
    let packet = vec![b'x'; 4096];
    let page_id = doc.get_pages().values().copied().next().unwrap();
    let meta_a = doc.add_object(Stream::new(
        dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
        packet.clone(),
    ));
    let meta_b = doc.add_object(Stream::new(
        dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
        packet,
    ));
    doc.catalog_mut()
        .unwrap()
        .set("Metadata", Object::Reference(meta_a));
    if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
        page.set("Metadata", Object::Reference(meta_b));
    }
    let mut reencoded: Vec<u8> = Vec::new();
    doc.save_to(&mut reencoded).unwrap();

    let kept = optimize_with_options(&reencoded, OptimizeOptions::default());
    let kept_doc = Document::load_mem(&kept).expect("default output must load");
    assert!(
        kept_doc.catalog().unwrap().get(b"Metadata").is_ok(),
        "default must keep XMP"
    );

    let opts = OptimizeOptions::default().with_strip_metadata(true);
    let out = optimize_with_options(&reencoded, opts);
    let out_doc = Document::load_mem(&out).expect("stripped output must load");
    assert!(
        out_doc.catalog().unwrap().get(b"Metadata").is_err(),
        "catalog /Metadata must be removed"
    );
    for object in out_doc.objects.values() {
        if let Object::Dictionary(d) = object {
            assert!(d.get(b"Metadata").is_err(), "no /Metadata may survive");
        }
    }
    assert!(out.len() < kept.len(), "stripping must shrink the output");
}

#[test]
fn dedup_merges_identical_objects() {
    // Two structurally identical dictionaries plus an object referencing both.
    // dedup must collapse them to one and redirect both references to it.
    let mut doc = Document::with_version("1.5");
    let a = doc.add_object(dictionary! { "Type" => "ExtGState", "ca" => 1 });
    let b = doc.add_object(dictionary! { "Type" => "ExtGState", "ca" => 1 });
    let holder = doc.add_object(dictionary! { "First" => a, "Second" => b });

    let before = doc.objects.len();
    dedup_objects(&mut doc);

    assert_eq!(
        doc.objects.len(),
        before - 1,
        "exactly one duplicate object should be removed"
    );
    let dict = doc.get_object(holder).unwrap().as_dict().unwrap();
    let first = dict.get(b"First").unwrap();
    let second = dict.get(b"Second").unwrap();
    assert_eq!(
        first, second,
        "both references must point at the single surviving object"
    );
}

/// A pass-through JPEG — one the image path never re-encodes — must still
/// come out with rebuilt Huffman tables: strictly smaller bytes that decode
/// to exactly the same pixels. The `image` crate's encoder emits the fixed
/// T.81 Annex K tables, which is the real-world shape this pass targets.
#[test]
fn pass_through_jpeg_gets_optimized_huffman_tables() {
    // Big enough that the entropy saving clears the cost of carrying the
    // rebuilt tables; a smooth ramp keeps the coefficient alphabet small,
    // so the flat Annex K tables are a long way from this image's own
    // statistics.
    let mut img = image::RgbImage::new(256, 256);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgb([x as u8, y as u8, 128]);
    }
    let mut jpeg: Vec<u8> = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(&img)
        .unwrap();

    let mut doc = Document::with_version("1.5");
    // Never painted by the content stream, so no planner touches it; the
    // only pass that can change these bytes is the Huffman re-optimization.
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 256_i64,
            "Height" => 256_i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "DCTDecode",
        },
        jpeg.clone(),
    ));
    let content = Content {
        operations: vec![Operation::new("q", vec![]), Operation::new("Q", vec![])],
    };
    let c1 = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => c1,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => img_id } },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut pdf: Vec<u8> = Vec::new();
    doc.save_to(&mut pdf).unwrap();

    let out = optimize(&pdf);
    let doc = Document::load_mem(&out).unwrap();
    let payload = doc
            .objects
            .values()
            .find_map(|o| match o {
                Object::Stream(s)
                    if matches!(s.dict.get(b"Filter"), Ok(Object::Name(n)) if n == b"DCTDecode") =>
                {
                    Some(s.content.clone())
                }
                _ => None,
            })
            .expect("the JPEG must still be there");
    assert!(
        payload.len() < jpeg.len(),
        "Huffman re-optimization must shrink the pass-through JPEG: {} vs {}",
        payload.len(),
        jpeg.len()
    );
    let before = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap();
    let after = image::load_from_memory_with_format(&payload, image::ImageFormat::Jpeg).unwrap();
    assert_eq!(
        before.to_rgb8().into_raw(),
        after.to_rgb8().into_raw(),
        "the rebuild must be pixel-identical"
    );
}

#[test]
fn dedup_keeps_distinct_objects() {
    // Same shape, but the two dictionaries differ by one value. They must NOT
    // be merged: distinct content stays distinct.
    let mut doc = Document::with_version("1.5");
    let a = doc.add_object(dictionary! { "Type" => "ExtGState", "ca" => 1 });
    let b = doc.add_object(dictionary! { "Type" => "ExtGState", "ca" => 2 });
    let holder = doc.add_object(dictionary! { "First" => a, "Second" => b });

    let before = doc.objects.len();
    dedup_objects(&mut doc);

    assert_eq!(doc.objects.len(), before, "no object should be removed");
    let dict = doc.get_object(holder).unwrap().as_dict().unwrap();
    let first = dict.get(b"First").unwrap();
    let second = dict.get(b"Second").unwrap();
    assert_ne!(
        first, second,
        "distinct objects must keep distinct references"
    );
}

#[test]
fn cascaded_duplicate_merges_reach_fixpoint_in_one_call() {
    // Trimmed-down NASA repro (16 MB scanned doc, 2202 objects after one
    // pass): byte-identical image streams that each reference their OWN
    // copy of a duplicated ColorSpace object. The stream dedup pass alone
    // cannot merge the images — their dicts differ until dedup_objects
    // collapses the ColorSpace copies and remaps the references — so a
    // single dedup generation per call left the stream merge to the NEXT
    // optimize call, and optimize(optimize(x)) kept shrinking. The merge
    // cascade must reach its fixpoint inside ONE call.
    let mut img = image::RgbImage::new(16, 16);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgb([(x * 16) as u8, (y * 16) as u8, 0]);
    }
    let mut jpeg: Vec<u8> = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 92)
        .encode_image(&img)
        .unwrap();

    let mut doc = Document::with_version("1.5");
    // Two identical indirect ColorSpace objects — first-generation dupes.
    let cs1 = doc.add_object(Object::Name(b"DeviceRGB".to_vec()));
    let cs2 = doc.add_object(Object::Name(b"DeviceRGB".to_vec()));
    // Two image streams with identical bytes whose dicts differ ONLY in
    // which ColorSpace copy they reference — mergeable one generation
    // AFTER the ColorSpaces collapse. Never painted, so the downsample
    // planner ignores them; reachable via /Resources, so prune keeps them.
    let image_dict = |cs: ObjectId| {
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 16_i64,
            "Height" => 16_i64,
            "ColorSpace" => cs,
            "BitsPerComponent" => 8_i64,
            "Filter" => "DCTDecode",
        }
    };
    let img1 = doc.add_object(Stream::new(image_dict(cs1), jpeg.clone()));
    let img2 = doc.add_object(Stream::new(image_dict(cs2), jpeg));
    // Two byte-identical content streams (a /Contents array is legal PDF):
    // merged by the FIRST dedup_streams pass, which is what marks the
    // document as having work to do at all (merged_streams == true).
    let content = Content {
        operations: vec![Operation::new("q", vec![]), Operation::new("Q", vec![])],
    };
    let c1 = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let c2 = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));

    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => vec![c1.into(), c2.into()],
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Im0" => img1, "Im1" => img2 },
        },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut pdf: Vec<u8> = Vec::new();
    doc.save_to(&mut pdf).unwrap();

    let once = optimize(&pdf);
    assert!(once.len() < pdf.len(), "first pass must shrink");
    assert_eq!(
        count_image_streams(&once),
        1,
        "the second-generation image-stream merge must happen in pass one"
    );
    let twice = optimize(&once);
    assert_eq!(twice, once, "second pass must be byte-stable");
    assert_eq!(
        twice.len(),
        once.len(),
        "single-pass output must already be the two-pass size"
    );
}

#[test]
fn identical_blank_pages_are_never_merged() {
    // NASA repro, part two: two blank pages with byte-identical content
    // streams and shared resources. Once the content streams merge, the
    // page dicts become byte-identical — and merging THEM corrupts the
    // document: the same object id lands in /Kids twice, and lopdf's
    // renumber page-reordering pass then collides page objects onto one
    // id, silently overwriting other pages (a scanned page went blank and
    // its 1.37 MB image subtree was orphaned). Page-tree nodes must
    // survive dedup even when byte-identical.
    let mut doc = Document::with_version("1.5");
    let content = Content {
        operations: vec![Operation::new("q", vec![]), Operation::new("Q", vec![])],
    };
    // Separate but byte-identical content streams: their merge is both the
    // work trigger (merged_streams == true) and what makes the page dicts
    // identical.
    let c1 = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let c2 = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));

    let pages_id = doc.new_object_id();
    let blank_page = |contents: ObjectId| {
        dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => contents,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        }
    };
    let p1 = doc.add_object(blank_page(c1));
    let p2 = doc.add_object(blank_page(c2));
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![p1.into(), p2.into()],
            "Count" => 2,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut pdf: Vec<u8> = Vec::new();
    doc.save_to(&mut pdf).unwrap();

    let once = optimize(&pdf);
    let out_doc = Document::load_mem(&once).expect("output must load");
    let pages: Vec<ObjectId> = out_doc.get_pages().into_values().collect();
    assert_eq!(pages.len(), 2, "both pages must survive");
    assert_ne!(
        pages[0], pages[1],
        "identical pages must stay distinct objects, never merged"
    );
    let twice = optimize(&once);
    assert_eq!(twice, once, "second pass must be byte-stable");
}

/// Real-file check. Defaults to the committed fixture
/// (`fixtures/sample.pdf`, regenerable via `tests/generate_fixture.rs`);
/// set PICAMATL_TEST_PDF to run against another PDF instead. Uses a typical
/// size-focused configuration (strip the accessibility tree). Asserts the
/// output is smaller and remains a valid, loadable PDF.
#[test]
fn real_file_shrinks_when_present() {
    let path = std::env::var("PICAMATL_TEST_PDF").unwrap_or_else(|_| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/sample.pdf").to_string()
    });
    let input = std::fs::read(&path).expect("failed to read real-file test input");
    // Opt in to object-stream packing for this run via PICAMATL_TEST_PACK=1.
    let opts = OptimizeOptions::default()
        .with_strip_accessibility(true)
        .with_pack_object_streams(std::env::var("PICAMATL_TEST_PACK").is_ok());
    let out = optimize_with_options(&input, opts);
    println!(
        "{path}: {} -> {} bytes ({}%)",
        input.len(),
        out.len(),
        out.len() * 100 / input.len()
    );
    assert!(out.len() < input.len(), "expected real file to shrink");
    assert!(
        Document::load_mem(&out).is_ok(),
        "output must be a valid PDF"
    );
    if let Ok(dest) = std::env::var("PICAMATL_TEST_OUT") {
        std::fs::write(&dest, &out).unwrap();
    }
}

// ---- D-M1: SMask-aware JPEG requantization (Phase 5) -------------------

/// Build a one-page PDF embedding a `px`×`px` RGB JPEG WITH a plain 8-bit
/// DeviceGray `/SMask` soft mask, drawn into a `draw_pts` square — the
/// D-M1 positive fixture shape.
fn build_pdf_smask(px: u32, draw_pts: i64, jpeg_quality: u8) -> Vec<u8> {
    build_pdf_smask_ext(px, draw_pts, jpeg_quality, |_| {}, |_| {})
}

/// The same, with `base_mutate`/`mask_mutate` applied to the base and mask
/// stream dicts before draw — for the ineligible-mask skip cases.
fn build_pdf_smask_ext(
    px: u32,
    draw_pts: i64,
    jpeg_quality: u8,
    base_mutate: impl FnOnce(&mut lopdf::Dictionary),
    mask_mutate: impl FnOnce(&mut lopdf::Dictionary),
) -> Vec<u8> {
    let mut img = image::RgbImage::new(px, px);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
    }
    let mut jpeg: Vec<u8> = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, jpeg_quality)
        .encode_image(&img)
        .unwrap();
    // The `image` crate ships the fixed T.81 Annex K Huffman tables, which
    // the (lossless, unconditional) re-optimization pass would rebuild.
    // Fixture JPEGs come in with optimal tables already so the skip tests
    // below can still assert exact byte-for-byte passthrough.
    let jpeg = jpeghuff::optimize(&jpeg).unwrap_or(jpeg);
    let mask_payload = deflate_level9(&flate_pixels(px, px, 1)).unwrap();

    let mut doc = Document::with_version("1.5");
    let mask_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        mask_payload,
    ));
    if let Ok(Object::Stream(s)) = doc.get_object_mut(mask_id) {
        mask_mutate(&mut s.dict);
    }
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "DCTDecode",
            "SMask" => mask_id,
        },
        jpeg,
    ));
    if let Ok(Object::Stream(s)) = doc.get_object_mut(img_id) {
        base_mutate(&mut s.dict);
    }
    wrap_image_pdf(&mut doc, img_id, draw_pts)
}

/// (base stream content, width, height, /SMask target object id) for the
/// single image stream carrying an /SMask in `pdf`.
fn smask_base_info(pdf: &[u8]) -> (Vec<u8>, i64, i64, ObjectId) {
    let doc = Document::load_mem(pdf).unwrap();
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image")
                && s.dict.get(b"SMask").is_ok()
            {
                let w = s.dict.get(b"Width").unwrap().as_i64().unwrap();
                let h = s.dict.get(b"Height").unwrap().as_i64().unwrap();
                let smask = match s.dict.get(b"SMask").unwrap() {
                    Object::Reference(r) => *r,
                    _ => panic!("SMask must be a reference in the fixture"),
                };
                return (s.content.clone(), w, h, smask);
            }
        }
    }
    panic!("no smask-carrying image stream found");
}

/// The `/Filter` name of the single `/SMask`-carrying image stream in `pdf`
/// — which encoding the masked base ended up in.
fn smask_base_filter(pdf: &[u8]) -> Vec<u8> {
    let doc = Document::load_mem(pdf).unwrap();
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image")
                && s.dict.get(b"SMask").is_ok()
            {
                return match s.dict.get(b"Filter").unwrap() {
                    Object::Name(n) => n.clone(),
                    other => panic!("fixture uses scalar filters, got {other:?}"),
                };
            }
        }
    }
    panic!("no smask-carrying image stream found");
}

fn smask_stream_bytes(pdf: &[u8], smask_id: ObjectId) -> Vec<u8> {
    let doc = Document::load_mem(pdf).unwrap();
    match doc.get_object(smask_id) {
        Ok(Object::Stream(s)) => s.content.clone(),
        _ => panic!("smask id is not a stream"),
    }
}

#[test]
fn smask_masked_jpeg_requantizes_smaller_dimensions_identical() {
    // Positive D-M1 case: a q92 RGB JPEG with a plain 8-bit DeviceGray
    // /SMask placed at 240 pt (~120 DPI — UNDER the D-M2 over-resolution
    // threshold, so the pair is not eligible for the coupled downsample
    // and D-M1 remains the transform that applies). The base must be
    // re-encoded at jpeg_quality (78) WITHOUT resizing, replaced only
    // because it is strictly smaller, and the /SMask must survive
    // byte-for-byte pointing at the same mask stream.
    let pdf = build_pdf_smask(400, 240, 92);
    let (base_before, iw, ih, smask_before) = smask_base_info(&pdf);
    let mask_before = smask_stream_bytes(&pdf, smask_before);
    assert_eq!((iw, ih), (400, 400), "fixture base must be 400x400");

    let out = optimize(&pdf);

    assert!(out.len() < pdf.len(), "requantized output must be smaller");
    let (base_after, aw, ah, smask_after) = smask_base_info(&out);
    assert_eq!(
        (aw, ah),
        (iw, ih),
        "base dimensions must be identical after D-M1"
    );
    assert_ne!(
        base_after, base_before,
        "the base must actually be re-encoded, not passed through"
    );
    assert_eq!(
        smask_after, smask_before,
        "/SMask reference must stay intact"
    );
    assert_eq!(
        smask_stream_bytes(&out, smask_after),
        mask_before,
        "the /SMask stream itself must be untouched"
    );
    assert!(Document::load_mem(&out).is_ok());
}

#[test]
fn smask_masked_optimize_is_idempotent() {
    // Over-resolution masked pair: the first pass is a D-M2 coupled
    // downsample (base + mask to 181 px). The second pass sees the pair at
    // ~130 DPI, under the margin, so the coupled downsample is declined by
    // the `target_* >= px_*` gate; the D-M1 requant that then applies is
    // a byte-identical no-op (5% guard). Byte-stable.
    let pdf = build_pdf_smask(400, 100, 92);
    let once = optimize(&pdf);
    assert!(once.len() < pdf.len(), "first pass must shrink");
    let twice = optimize(&once);
    assert_eq!(twice, once, "second pass must be byte-stable");
}

/// Two 400x400 q92 JPEG bases sharing ONE eligible `/SMask` object (the
/// NASA dedup shape: byte-identical masks merged into a single id before
/// planning), each drawn `draw_pts` square on one page. The bases carry
/// DIFFERENT pixels so dedup never merges them — only the mask is shared.
fn build_pdf_shared_smask(draw_pts: i64) -> Vec<u8> {
    let mut doc = Document::load_mem(&build_pdf_smask(400, draw_pts, 92)).unwrap();
    // Locate the original image id + its mask id.
    let (img_a_id, mask_a) = doc
        .objects
        .iter()
        .find_map(|(id, obj)| match obj {
            Object::Stream(s)
                if matches!(
                    s.dict.get(b"Subtype"),
                    Ok(Object::Name(n)) if n == b"Image"
                ) && s.dict.get(b"SMask").is_ok() =>
            {
                let mask = match s.dict.get(b"SMask").unwrap() {
                    Object::Reference(r) => *r,
                    _ => panic!("fixture uses direct refs"),
                };
                Some((*id, mask))
            }
            _ => None,
        })
        .expect("fixture has one masked image");
    // Second image: same geometry class (over-res when drawn), DIFFERENT
    // pixels so dedup does not merge the BASES — only the masks merge.
    let mut img_b = image::RgbImage::new(400, 400);
    for (x, y, pixel) in img_b.enumerate_pixels_mut() {
        *pixel = image::Rgb([255 - (x % 256) as u8, (y % 256) as u8, 128]);
    }
    let mut jpeg_b: Vec<u8> = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_b, 92)
        .encode_image(&img_b)
        .unwrap();
    let img_b_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 400_i64,
            "Height" => 400_i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "DCTDecode",
            "SMask" => mask_a,
        },
        jpeg_b,
    ));
    // Draw both on one page at draw_pts each.
    let content_id = doc.add_object(Stream::new(
        dictionary! {},
        format!(
            "q {d} 0 0 {d} 0 0 cm /Im0 Do Q q {d} 0 0 {d} {off} 0 cm /Im1 Do Q",
            d = draw_pts,
            off = draw_pts + 50
        )
        .into_bytes(),
    ));
    let page_resources = dictionary! {
        "XObject" => dictionary! {
            "Im0" => Object::Reference(img_a_id),
            "Im1" => Object::Reference(img_b_id),
        },
    };
    // Point the fixture's single-image page at our two-image content.
    for obj in doc.objects.values_mut() {
        if let Object::Dictionary(d) = obj {
            if matches!(
                d.get(b"Type").map(|t| t.as_name()),
                Ok(Ok(name)) if name == b"Page"
            ) {
                d.set("Resources", page_resources.clone());
                d.set("Contents", Object::Reference(content_id));
            }
        }
    }
    let mut input: Vec<u8> = Vec::new();
    doc.save_to(&mut input).unwrap();
    input
}

/// Every image stream carrying an `/SMask` in `pdf`, as
/// `(content, width, height, mask_id)` sorted by object id.
fn shared_smask_bases(pdf: &[u8]) -> Vec<(Vec<u8>, i64, i64, ObjectId)> {
    let doc = Document::load_mem(pdf).unwrap();
    let mut ids: Vec<ObjectId> = doc.objects.keys().copied().collect();
    ids.sort();
    ids.iter()
        .filter_map(|id| match doc.get_object(*id) {
            Ok(Object::Stream(s))
                if matches!(
                    s.dict.get(b"Subtype"),
                    Ok(Object::Name(n)) if n == b"Image"
                ) && s.dict.get(b"SMask").is_ok() =>
            {
                let mask = match s.dict.get(b"SMask").unwrap() {
                    Object::Reference(r) => *r,
                    _ => panic!("fixture uses direct refs"),
                };
                let w = s.dict.get(b"Width").unwrap().as_i64().unwrap();
                let h = s.dict.get(b"Height").unwrap().as_i64().unwrap();
                Some((s.content.clone(), w, h, mask))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn shared_smask_is_never_resized() {
    // NASA-derived corruption repro: two over-resolution masked images
    // whose masks are byte-identical. dedup merges the masks into ONE
    // object BEFORE planning, so both bases reference a single /SMask id.
    // Resizing that shared mask for one base's geometry would break the
    // other's alpha alignment (real page-33 corruption caught live). At
    // 100pt the pairs are OVER-resolution (400px ≈ 288 DPI), so the
    // coupled downsample must be declined — but the P-M1 split allows the
    // DIMENSION-PRESERVING requant (mask untouched): both q92 bases get
    // re-encoded at jpeg_quality in place. Geometry stays 400x400, both
    // /SMask refs still point at the same unmodified mask object, and the
    // mask's bytes are byte-identical before/after.
    let input = build_pdf_shared_smask(100);
    let out = optimize(&input);
    assert!(out.len() < input.len(), "requant must shrink the bases");
    let pairs = shared_smask_bases(&out);
    assert_eq!(pairs.len(), 2);
    for (content, w, h, _mask) in &pairs {
        assert_eq!((*w, *h), (400, 400), "dims must be unchanged");
        let img = image::load_from_memory_with_format(content, image::ImageFormat::Jpeg)
            .expect("base is still a decodable JPEG");
        assert_eq!((img.width(), img.height()), (400, 400));
    }
    assert_eq!(pairs[0].3, pairs[1].3, "both refs point at one mask");
    // The shared mask itself is byte-identical to its pre-optimization form.
    let in_pairs = shared_smask_bases(&input);
    let input_doc = Document::load_mem(&input).unwrap();
    let mask_before = input_doc
        .get_object(in_pairs[0].3)
        .unwrap()
        .as_stream()
        .unwrap()
        .content
        .clone();
    let mask_after = Document::load_mem(&out)
        .unwrap()
        .get_object(pairs[0].3)
        .unwrap()
        .as_stream()
        .unwrap()
        .content
        .clone();
    assert_eq!(mask_before, mask_after, "shared mask must be untouched");
}

#[test]
fn shared_smask_under_threshold_bases_are_requantized() {
    // Phase 6 P-M1: the same shared-mask shape drawn at 240pt (~120 DPI,
    // UNDER the over-resolution threshold). Requantization never touches
    // the mask, so the shared mask no longer blocks it: BOTH q92 bases
    // must be re-encoded at jpeg_quality (78) in place — smaller, exact
    // same 400x400 geometry, both /SMask refs still pointing at the SAME
    // untouched mask object.
    let input = build_pdf_shared_smask(240);
    let before = shared_smask_bases(&input);
    assert_eq!(before.len(), 2, "fixture must hold two masked bases");
    assert_eq!(
        before[0].3, before[1].3,
        "fixture masks must be merged into one object"
    );
    let mask_bytes_before = smask_stream_bytes(&input, before[0].3);

    let out = optimize(&input);
    assert!(
        out.len() < input.len(),
        "requantized output must be smaller"
    );

    let after = shared_smask_bases(&out);
    assert_eq!(after.len(), 2, "both masked bases must survive");
    assert_eq!(
        after[0].3, after[1].3,
        "both /SMask refs must still point at the same mask object"
    );
    for ((base_before, ..), (base_after, w, h, _)) in before.iter().zip(&after) {
        assert_eq!((*w, *h), (400, 400), "base dimensions must be identical");
        assert!(
            base_after.len() < base_before.len(),
            "each base must be strictly smaller"
        );
    }
    assert_eq!(
        smask_stream_bytes(&out, after[0].3),
        mask_bytes_before,
        "the shared mask stream must be byte-identical"
    );
    assert!(Document::load_mem(&out).is_ok());
}

#[test]
fn shared_smask_requant_is_idempotent() {
    // P-M1 idempotence: the first pass requantizes both shared-mask bases;
    // the second pass re-attempts the requant and the 5% minimum-savings
    // guard declines the generation-loss churn. Byte-stable.
    let input = build_pdf_shared_smask(240);
    let once = optimize(&input);
    assert!(once.len() < input.len(), "first pass must shrink");
    let twice = optimize(&once);
    assert_eq!(twice, once, "second pass must be byte-stable");
}

#[test]
fn corrupt_masked_jpeg_returns_exact_original_bytes() {
    // Structurally valid PDF, corrupt base JPEG bytes, eligible /SMask:
    // the decode fails → fail-safe returns the exact input bytes.
    let mut doc = Document::load_mem(&build_pdf_smask(400, 100, 92)).unwrap();
    for obj in doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image")
                && s.dict.get(b"SMask").is_ok()
            {
                s.set_content(b"\xff\xd8\xff not a real jpeg payload".to_vec());
            }
        }
    }
    let mut input: Vec<u8> = Vec::new();
    doc.save_to(&mut input).unwrap();

    let out = optimize(&input);
    assert_eq!(out, input, "corrupt masked JPEG must return original bytes");
    assert!(Document::load_mem(&out).is_ok());
}

#[test]
fn smask_requantization_never_larger_guard_holds() {
    // First pass D-M2-downsamples the over-resolution pair to 181 px. The
    // second pass (quality 100) then sees an under-resolution pair, so the
    // D-M1 dimension-preserving path applies: re-encoding the base UP to
    // quality 100 from its q78 payload must grow the stream, and the
    // per-stream never-larger guard must discard it — the exact baseline
    // bytes (and untouched mask) come back.
    let pdf = build_pdf_smask(400, 100, 92);
    let baseline = optimize(&pdf); // D-M2'd: pair sits at ~130 DPI after this
    assert!(baseline.len() < pdf.len(), "baseline must be smaller");
    let opts = OptimizeOptions::default().with_jpeg_quality(100);
    let out = optimize_with_options(&baseline, opts);
    assert_eq!(out, baseline, "growing requantization must be discarded");
}

#[test]
fn smask_matte_anywhere_skips_the_pair() {
    // /Matte (premultiplied background color) on either side of the pair
    // is a hard skip in D-M1.
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "/Matte on the mask",
            build_pdf_smask_ext(
                400,
                100,
                92,
                |_| {},
                |m| {
                    m.set("Matte", vec![23.into(), 128.into(), 240.into()]);
                },
            ),
        ),
        (
            "/Matte on the base",
            build_pdf_smask_ext(
                400,
                100,
                92,
                |b| {
                    b.set("Matte", vec![23.into(), 128.into(), 240.into()]);
                },
                |_| {},
            ),
        ),
    ];
    for (label, pdf) in cases {
        let out = optimize(&pdf);
        assert_eq!(out, pdf, "{label}: must leave the masked pair untouched");
    }
}

#[test]
fn stencil_and_colorkey_masks_are_skipped() {
    // An /ImageMask stencil used as the /SMask, and a /Mask color-key on
    // the base: both remain hard skips in D-M1.
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "/ImageMask stencil as the /SMask",
            build_pdf_smask_ext(
                400,
                100,
                92,
                |_| {},
                |m| {
                    m.set("ImageMask", Object::Boolean(true));
                },
            ),
        ),
        (
            "/Mask color-key on the base",
            build_pdf_smask_ext(
                400,
                100,
                92,
                |b| {
                    b.set("Mask", vec![Object::Integer(1), Object::Integer(255)]);
                },
                |_| {},
            ),
        ),
    ];
    for (label, pdf) in cases {
        let out = optimize(&pdf);
        assert_eq!(out, pdf, "{label}: must leave the masked pair untouched");
    }
}

#[test]
fn ineligible_smask_variants_are_skipped() {
    // Every mask-shape doubt rolls back to the untouched original:
    // unresolvable reference, non-image SMask object, non-DeviceGray
    // color space, and non-8-bit samples.
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "unresolvable /SMask reference",
            build_pdf_smask_ext(
                400,
                100,
                92,
                |b| {
                    b.set("SMask", 9_999_999_i64);
                },
                |_| {},
            ),
        ),
        (
            "/SMask that is not an image object",
            build_pdf_smask_ext(
                400,
                100,
                92,
                |b| {
                    b.set("SMask", dictionary! { "Type" => "AnyObject" });
                },
                |_| {},
            ),
        ),
        (
            "mask color space /DeviceRGB",
            build_pdf_smask_ext(
                400,
                100,
                92,
                |_| {},
                |m| {
                    m.set("ColorSpace", "DeviceRGB");
                },
            ),
        ),
        (
            "mask /BitsPerComponent 1 (not 8)",
            build_pdf_smask_ext(
                400,
                100,
                92,
                |_| {},
                |m| {
                    m.set("BitsPerComponent", 1_i64);
                },
            ),
        ),
    ];
    for (label, pdf) in cases {
        let out = optimize(&pdf);
        assert_eq!(out, pdf, "{label}: must leave the image untouched");
    }
}

// ---- D-M3: SMask-coupled Flate-base downsampling (Phase 5) -------------

/// Build a one-page PDF embedding a `px`×`px` FlateDecode RGB noise image
/// WITH a plain 8-bit DeviceGray FlateDecode `/SMask`, drawn into a
/// `draw_pts` square — the D-M3 positive fixture shape (noise, so the
/// downsampled re-encode is reliably smaller; see `flate_pixels`).
fn build_pdf_smask_flate(px: u32, draw_pts: i64) -> Vec<u8> {
    let base = flate_pixels(px, px, 3);
    let mask = flate_pixels(px, px, 1);
    build_pdf_smask_flate_ext(px, draw_pts, &base, &mask, |_| {}, |_| {})
}

/// The same, with explicit raw pixel buffers and `base_mutate`/`mask_mutate`
/// dict hooks — for the combined-guard and skip cases.
fn build_pdf_smask_flate_ext(
    px: u32,
    draw_pts: i64,
    base_raw: &[u8],
    mask_raw: &[u8],
    base_mutate: impl FnOnce(&mut lopdf::Dictionary),
    mask_mutate: impl FnOnce(&mut lopdf::Dictionary),
) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let mask_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        deflate_level9(mask_raw).unwrap(),
    ));
    if let Ok(Object::Stream(s)) = doc.get_object_mut(mask_id) {
        mask_mutate(&mut s.dict);
    }
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
            "SMask" => mask_id,
        },
        deflate_level9(base_raw).unwrap(),
    ));
    if let Ok(Object::Stream(s)) = doc.get_object_mut(img_id) {
        base_mutate(&mut s.dict);
    }
    wrap_image_pdf(&mut doc, img_id, draw_pts)
}

/// A `px`-square checkerboard with `cell`-pixel cells: perfectly periodic
/// input that deflates to almost nothing, while its Lanczos-downsampled
/// counterpart (non-integer scale → aperiodic anti-aliased edges) deflates
/// far worse — reliably tripping the combined never-larger/5% guard.
fn checkerboard_pixels(px: u32, cell: u32, channels: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(px as usize * px as usize * channels);
    for y in 0..px {
        for x in 0..px {
            let v = if ((x / cell) + (y / cell)).is_multiple_of(2) {
                0u8
            } else {
                255u8
            };
            out.extend(std::iter::repeat_n(v, channels));
        }
    }
    out
}

#[test]
fn smask_flate_pair_downsamples_atomically_dimensions_identical() {
    // Positive D-M3 case: a 400px FlateDecode RGB base with a plain 8-bit
    // DeviceGray Flate /SMask drawn at 100 pt (≈288 DPI, over-resolution).
    // Both streams must land at the SAME target geometry (181 px at the
    // default 130 DPI), the base must still be FlateDecode (format
    // preserved), and the /SMask reference must stay intact.
    let pdf = build_pdf_smask_flate(400, 100);
    let (base_before, iw, ih, smask_before) = smask_base_info(&pdf);
    let mask_before = smask_stream_bytes(&pdf, smask_before);
    assert_eq!((iw, ih), (400, 400), "fixture base must be 400x400");

    let out = optimize(&pdf);

    assert!(out.len() < pdf.len(), "downsampled output must be smaller");
    let (base_after, aw, ah, smask_after) = smask_base_info(&out);
    assert_eq!((aw, ah), (181, 181), "base must land at the 130-DPI target");
    assert_ne!(base_after, base_before, "the base must be re-encoded");
    assert_eq!(
        smask_after, smask_before,
        "/SMask reference must stay intact"
    );
    assert_ne!(
        smask_stream_bytes(&out, smask_after),
        mask_before,
        "the mask must be re-encoded alongside the base"
    );
    let doc = Document::load_mem(&out).unwrap();
    let mask_dict = &doc
        .get_object(smask_after)
        .unwrap()
        .as_stream()
        .unwrap()
        .dict;
    assert_eq!(
        (
            mask_dict.get(b"Width").unwrap().as_i64().unwrap(),
            mask_dict.get(b"Height").unwrap().as_i64().unwrap(),
        ),
        (aw, ah),
        "mask geometry must be identical to the base's (the unit rule)"
    );
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj {
            if s.dict.get(b"SMask").is_ok() {
                assert!(
                    matches!(s.dict.get(b"Filter"), Ok(Object::Name(n)) if n == b"FlateDecode"),
                    "base must remain FlateDecode (format-preserving path)"
                );
            }
        }
    }
}

#[test]
fn smask_flate_under_resolution_pair_is_untouched() {
    // 400px drawn at 240 pt ≈ 120 DPI — inside the threshold. There is no
    // requantization analogue for lossless Flate bases in D-M3, so the
    // pair must come back byte-for-byte.
    let pdf = build_pdf_smask_flate(400, 240);
    let out = optimize(&pdf);
    assert_eq!(
        out, pdf,
        "under-resolution masked Flate pair must be untouched"
    );
}

#[test]
fn corrupt_masked_flate_streams_return_exact_original_bytes() {
    // Atomicity under corruption: truncating EITHER half of the pair must
    // return the exact input bytes — never a one-sided replacement.
    for corrupt_mask in [false, true] {
        let mut doc = Document::load_mem(&build_pdf_smask_flate(400, 100)).unwrap();
        for obj in doc.objects.values_mut() {
            if let Object::Stream(s) = obj {
                // The base carries /SMask; the mask is the image without it.
                if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image")
                    && s.dict.get(b"SMask").is_ok() != corrupt_mask
                {
                    let half = s.content.len() / 2;
                    let truncated = s.content[..half].to_vec();
                    s.set_content(truncated);
                }
            }
        }
        let mut input: Vec<u8> = Vec::new();
        doc.save_to(&mut input).unwrap();
        let out = optimize(&input);
        assert_eq!(
            out,
            input,
            "corrupt {} must return original bytes for the whole pair",
            if corrupt_mask { "mask" } else { "base" }
        );
    }
}

#[test]
fn smask_flate_combined_guard_skips_never_larger_pair() {
    // A periodic checkerboard deflates to almost nothing, but its
    // downsampled (aperiodic, anti-aliased) counterpart deflates far
    // worse: the combined candidate cannot beat the pair's original size
    // by 5%, so the guard must skip the whole pair byte-for-byte.
    let base = checkerboard_pixels(400, 8, 3);
    let mask = checkerboard_pixels(400, 8, 1);
    let pdf = build_pdf_smask_flate_ext(400, 100, &base, &mask, |_| {}, |_| {});
    let out = optimize(&pdf);
    assert_eq!(out, pdf, "never-larger pair must be skipped atomically");
}

#[test]
fn smask_flate_optimize_is_idempotent() {
    // First pass: coupled downsample to 181 px. Second pass: the pair sits
    // at ~130 DPI (inside the margin) and Flate has no dimension-preserving
    // transform, so nothing is planned — byte-stable.
    let pdf = build_pdf_smask_flate(400, 100);
    let once = optimize(&pdf);
    assert!(once.len() < pdf.len(), "first pass must shrink");
    let twice = optimize(&once);
    assert_eq!(twice, once, "second pass must be byte-stable");
}

// ---- D-M3 + Phase 7 Option B: the coupled downsample's JPEG competitor ---

/// The over-resolution masked-Flate shape the competitor targets: a 400px
/// photographic RGB base with a plain 8-bit DeviceGray Flate `/SMask`,
/// drawn at 100 pt (≈288 DPI ⇒ over-resolution, 181 px at the default 130
/// DPI target). Photographic content, so the JPEG candidate is genuinely
/// smaller than the format-preserving deflate at that geometry.
fn build_pdf_smask_flate_photo() -> Vec<u8> {
    let base = photo_pixels(400, 400, 3);
    let mask = photo_pixels(400, 400, 1);
    build_pdf_smask_flate_ext(400, 100, &base, &mask, |_| {}, |_| {})
}

#[test]
fn smask_flate_lossy_pair_is_idempotent_in_one_pass() {
    // The whole point of Option B. Without the competitor, pass 1 produced
    // an at-target masked FLATE pair and pass 2 then converted it through
    // the dimension-preserving fall-through — one harvest split across two
    // passes, breaking optimize(optimize(x)) == optimize(x). With the
    // competitor the base lands as DCTDecode at the target geometry in
    // pass 1, so pass 2 sees an at-target masked JPEG whose only remaining
    // transform is the D-M1 requant — declined by its own 5% guard.
    let pdf = build_pdf_smask_flate_photo();
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);

    let once = optimize_with_options(&pdf, opts);
    assert!(once.len() < pdf.len(), "first pass must shrink");
    let (_, w, h, mask_id) = smask_base_info(&once);
    assert_eq!(
        smask_base_filter(&once).as_slice(),
        b"DCTDecode",
        "the JPEG competitor must win on photographic content"
    );
    assert_eq!((w, h), (181, 181), "base at the 130-DPI target geometry");
    let doc = Document::load_mem(&once).unwrap();
    let mask_dict = &doc.get_object(mask_id).unwrap().as_stream().unwrap().dict;
    assert_eq!(
        (
            mask_dict.get(b"Width").unwrap().as_i64().unwrap(),
            mask_dict.get(b"Height").unwrap().as_i64().unwrap(),
        ),
        (w, h),
        "the mask must be resampled to the base's geometry (the unit rule)"
    );

    let twice = optimize_with_options(&once, opts);
    assert_eq!(twice, once, "second pass must be BYTE-IDENTICAL");
}

/// A smooth diagonal ramp: no sharp edges and no flat background, so the
/// line-art guard passes it (it is "photographic" by the metrics), but it
/// is far more deflate-friendly than any JPEG at any quality — the
/// competitor must lose on it.
fn smooth_ramp_pixels(px: u32, channels: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(px as usize * px as usize * channels);
    for y in 0..px {
        for x in 0..px {
            let v = ((x + y) as f32 / (2.0 * px as f32) * 255.0) as u8;
            out.extend(std::iter::repeat_n(v, channels));
        }
    }
    out
}

#[test]
fn smask_flate_lossy_competitor_wins_only_when_smaller() {
    // Competitor selection is a pure size comparison of the two base
    // candidates at ONE fixed target geometry — the mask half is identical
    // either way, so comparing the bases IS comparing the pairs. A smooth
    // ramp puts the two candidates within a factor of two of each other at
    // the 181-px target (measured: deflate 1,780 B; JPEG 1,027 B at q78,
    // 4,028 B at q100), so `jpeg_quality` flips the winner with the content
    // held fixed. Losing must leave exactly the flag-off pair, byte for
    // byte — not a "close enough" re-encode.
    let ramp = build_pdf_smask_flate_ext(
        400,
        100,
        &smooth_ramp_pixels(400, 3),
        &photo_pixels(400, 400, 1),
        |_| {},
        |_| {},
    );
    let flag_off = optimize(&ramp);

    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let jpeg_wins = optimize_with_options(&ramp, opts);
    assert_eq!(
        smask_base_filter(&jpeg_wins).as_slice(),
        b"DCTDecode",
        "q78: the smaller JPEG candidate must win"
    );
    assert!(
        jpeg_wins.len() < flag_off.len(),
        "and it must actually beat the flag-off pair on size"
    );

    let lossless_wins = optimize_with_options(&ramp, opts.with_jpeg_quality(100));
    assert_eq!(
        smask_base_filter(&lossless_wins).as_slice(),
        b"FlateDecode",
        "q100: the larger JPEG candidate must lose to the deflate"
    );
    assert_eq!(
        lossless_wins, flag_off,
        "losing the competition must leave exactly the flag-off pair"
    );
}

#[test]
fn smask_flate_lossy_competitor_declines_line_art() {
    // The line-art content guard runs inside `plan_flate_to_jpeg` on the
    // decoded SOURCE pixels, so it protects the coupled path too: an
    // over-resolution masked line-art pair still downsamples losslessly and
    // must come out byte-identical to the flag-off result — never
    // DCT-mottled.
    let base = line_art_pixels(400, 400);
    let mask = photo_pixels(400, 400, 1);
    let pdf = build_pdf_smask_flate_ext(400, 100, &base, &mask, |_| {}, |_| {});
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let out = optimize_with_options(&pdf, opts);
    assert_eq!(
        smask_base_filter(&out).as_slice(),
        b"FlateDecode",
        "masked line art must keep the format-preserving downsample"
    );
    assert_eq!(
        out,
        optimize(&pdf),
        "masked line art must get exactly the flag-off result"
    );
}

#[test]
fn smask_flate_lossy_competitor_never_compounds_a_declined_downsample() {
    // No compounding losses, the pair's form: a checkerboard base whose
    // Lanczos-downsampled deflate GROWS past the combined 5% guard. The
    // lossless path therefore declines the resample, and a JPEG candidate
    // must not resurrect it by hiding the resolution loss behind a DCT win
    // — the pair comes back byte-for-byte even with consent.
    let base = checkerboard_pixels(400, 4, 3);
    let mask = checkerboard_pixels(400, 4, 1);
    let pdf = build_pdf_smask_flate_ext(400, 100, &base, &mask, |_| {}, |_| {});
    assert_eq!(optimize(&pdf), pdf, "the lossless pair must decline first");
    let opts = OptimizeOptions::default().with_allow_lossy_reencode(true);
    assert_eq!(
        optimize_with_options(&pdf, opts),
        pdf,
        "a declined resample must not be resurrected by a JPEG candidate"
    );
}

#[test]
fn shared_smask_flate_pair_is_never_resized() {
    // Two DIFFERENT Flate bases referencing one /SMask id: the refcount
    // guard in eligible_smask must disqualify both pairs (resizing the
    // shared mask for one base's geometry would break the other's).
    let mut doc = Document::load_mem(&build_pdf_smask_flate(400, 100)).unwrap();
    let (img_a_id, mask_a) = doc
        .objects
        .iter()
        .find_map(|(id, obj)| match obj {
            Object::Stream(s)
                if matches!(
                    s.dict.get(b"Subtype"),
                    Ok(Object::Name(n)) if n == b"Image"
                ) && s.dict.get(b"SMask").is_ok() =>
            {
                let mask = match s.dict.get(b"SMask").unwrap() {
                    Object::Reference(r) => *r,
                    _ => panic!("fixture uses direct refs"),
                };
                Some((*id, mask))
            }
            _ => None,
        })
        .expect("fixture has one masked image");
    // Different pixels, so dedup does not merge the BASES.
    let mut raw_b = flate_pixels(400, 400, 3);
    for b in &mut raw_b {
        *b = !*b;
    }
    let img_b_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 400_i64,
            "Height" => 400_i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
            "SMask" => mask_a,
        },
        deflate_level9(&raw_b).unwrap(),
    ));
    let content_id = doc.add_object(Stream::new(
        dictionary! {},
        b"q 100 0 0 100 0 0 cm /Im0 Do Q q 100 0 0 100 150 0 cm /Im1 Do Q".to_vec(),
    ));
    let page_resources = dictionary! {
        "XObject" => dictionary! {
            "Im0" => Object::Reference(img_a_id),
            "Im1" => Object::Reference(img_b_id),
        },
    };
    for obj in doc.objects.values_mut() {
        if let Object::Dictionary(d) = obj {
            if matches!(
                d.get(b"Type").map(|t| t.as_name()),
                Ok(Ok(name)) if name == b"Page"
            ) {
                d.set("Resources", page_resources.clone());
                d.set("Contents", Object::Reference(content_id));
            }
        }
    }
    let mut input: Vec<u8> = Vec::new();
    doc.save_to(&mut input).unwrap();

    let out = optimize(&input);
    assert_eq!(out.len(), input.len(), "shared-mask pairs must not change");
}

#[test]
fn smask_flate_matte_and_stencil_are_skipped() {
    // The D-M1 skip rules carry over unchanged to Flate bases: /Matte on
    // either side of the pair, and an /ImageMask stencil as the /SMask,
    // all leave the pair byte-for-byte untouched.
    let base = flate_pixels(400, 400, 3);
    let mask = flate_pixels(400, 400, 1);
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "/Matte on the mask",
            build_pdf_smask_flate_ext(
                400,
                100,
                &base,
                &mask,
                |_| {},
                |m| {
                    m.set("Matte", vec![23.into(), 128.into(), 240.into()]);
                },
            ),
        ),
        (
            "/Matte on the base",
            build_pdf_smask_flate_ext(
                400,
                100,
                &base,
                &mask,
                |b| {
                    b.set("Matte", vec![23.into(), 128.into(), 240.into()]);
                },
                |_| {},
            ),
        ),
        (
            "/ImageMask stencil as the /SMask",
            build_pdf_smask_flate_ext(
                400,
                100,
                &base,
                &mask,
                |_| {},
                |m| {
                    m.set("ImageMask", Object::Boolean(true));
                },
            ),
        ),
    ];
    for (label, pdf) in cases {
        let out = optimize(&pdf);
        assert_eq!(out, pdf, "{label}: must leave the masked pair untouched");
    }
}

#[test]
fn downsample_flate_images_off_leaves_masked_pair_untouched() {
    // The masked-Flate coupled downsample honors the same consent flag as
    // the unmasked Flate path.
    let pdf = build_pdf_smask_flate(400, 100);
    let opts = OptimizeOptions::default().with_downsample_flate_images(false);
    let out = optimize_with_options(&pdf, opts);
    assert_eq!(out, pdf, "flag off must leave the masked pair untouched");
}

#[test]
fn corrupt_jpeg_stream_falls_back_without_crashing() {
    // Structurally valid PDF, but the image's "JPEG" bytes are garbage. The
    // effective DPI (400px drawn into a 100pt box ≈ 288 DPI) is above target,
    // so plan_replacement attempts to decode — and must fail gracefully,
    // leaving the document untouched and returning the original bytes.
    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 400_i64,
            "Height" => 400_i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
            "Filter" => "DCTDecode",
        },
        b"\xff\xd8\xff not a real jpeg payload".to_vec(),
    ));
    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    100.into(),
                    0.into(),
                    0.into(),
                    100.into(),
                    0.into(),
                    0.into(),
                ],
            ),
            Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
            Operation::new("Q", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => img_id } },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut input: Vec<u8> = Vec::new();
    doc.save_to(&mut input).unwrap();

    let out = optimize(&input);
    assert_eq!(
        out, input,
        "corrupt image must leave the document unchanged"
    );
    assert!(
        Document::load_mem(&out).is_ok(),
        "output must remain a valid PDF"
    );
}

/// Routing is decided from the frame header alone, and it must not have
/// moved for the gray/RGB fixtures the untouched pipeline owns.
#[test]
fn jpeg_route_reads_the_frame_header() {
    assert_eq!(jpeg_route(&jpeg_fixture("cmyk_plain.jpg")), JpegRoute::Cmyk);
    assert_eq!(jpeg_route(&jpeg_fixture("cmyk_ycck.jpg")), JpegRoute::Cmyk);
    assert_eq!(jpeg_route(&jpeg_fixture("cmyk_large.jpg")), JpegRoute::Cmyk);
    for rgb in ["seq_color.jpg", "prog_color.jpg", "prog_color444.jpg"] {
        assert_eq!(jpeg_component_count(&jpeg_fixture(rgb)), Some(3), "{rgb}");
        assert_eq!(
            jpeg_route(&jpeg_fixture(rgb)),
            JpegRoute::GrayOrRgb,
            "{rgb}"
        );
    }
    assert_eq!(
        jpeg_component_count(&jpeg_fixture("prog_gray.jpg")),
        Some(1)
    );
    assert_eq!(
        jpeg_route(&jpeg_fixture("prog_gray.jpg")),
        JpegRoute::GrayOrRgb
    );
    // Garbage never routes to CMYK, and an unparseable header keeps the
    // historical gray/RGB behaviour rather than declining outright.
    assert_eq!(jpeg_component_count(b"not a jpeg"), None);
    assert_eq!(jpeg_route(b"not a jpeg"), JpegRoute::GrayOrRgb);
}

/// The declared-component-count reader, over the colour-space shapes a
/// four-component JPEG realistically appears under.
#[test]
fn colorspace_component_counts() {
    let doc = Document::with_version("1.5");
    let count = |cs: Object| {
        let mut d = lopdf::Dictionary::new();
        d.set("ColorSpace", cs);
        colorspace_component_count(&doc, &d)
    };
    assert_eq!(count(Object::Name(b"DeviceCMYK".to_vec())), Some(4));
    assert_eq!(count(Object::Name(b"DeviceRGB".to_vec())), Some(3));
    assert_eq!(count(Object::Name(b"DeviceGray".to_vec())), Some(1));
    assert_eq!(count(Object::Name(b"Pattern".to_vec())), None);
    assert_eq!(
        count(Object::Array(vec![
            Object::Name(b"DeviceN".to_vec()),
            Object::Array(vec![
                Object::Name(b"C".to_vec()),
                Object::Name(b"M".to_vec()),
                Object::Name(b"Y".to_vec()),
                Object::Name(b"K".to_vec()),
            ]),
        ])),
        Some(4)
    );
    assert_eq!(
        count(Object::Array(vec![
            Object::Name(b"Separation".to_vec()),
            Object::Name(b"Spot".to_vec()),
        ])),
        Some(1)
    );
    // An ICC profile stream's own /N is authoritative.
    let mut doc2 = Document::with_version("1.5");
    let icc = doc2.add_object(Stream::new(dictionary! { "N" => 4_i64 }, vec![0u8; 4]));
    let mut d = lopdf::Dictionary::new();
    d.set(
        "ColorSpace",
        Object::Array(vec![
            Object::Name(b"ICCBased".to_vec()),
            Object::Reference(icc),
        ]),
    );
    assert_eq!(colorspace_component_count(&doc2, &d), Some(4));
    // No /ColorSpace at all: no conclusion either way.
    assert_eq!(
        colorspace_component_count(&doc2, &lopdf::Dictionary::new()),
        None
    );
}

// -----------------------------------------------------------------------
// Decompression-bomb guards.
//
// Every decoder this crate reaches for allocates `w * h * channels` from
// numbers the FILE supplied. A few dozen crafted bytes can therefore ask
// for gigabytes, and an allocation failure in Rust is an abort — a process
// kill, not a panic, so the `catch_unwind` that contains every other kind
// of decoder misbehaviour cannot contain it. These pin the ceilings.
// -----------------------------------------------------------------------

/// A JPEG that is a few dozen bytes and declares a `w` x `h` frame: SOI,
/// an optional Adobe APP14 (which makes libjpeg read four components as
/// CMYK), SOF0, SOS, a scrap of entropy data, EOI. Structurally valid
/// enough for a decoder to believe the geometry; nowhere near enough data
/// to fill it.
fn bomb_jpeg(w: u16, h: u16, comps: u8, adobe: bool) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8];
    if adobe {
        v.extend_from_slice(&[0xFF, 0xEE, 0x00, 0x0E]);
        v.extend_from_slice(b"Adobe");
        // version(2) flags0(2) flags1(2) transform(1) = the 12-byte
        // payload the declared length above promises.
        v.extend_from_slice(&[0, 100, 0, 0, 0, 0, 0]);
    }
    let ncomp = comps as usize;
    v.extend_from_slice(&[0xFF, 0xC0]);
    v.extend_from_slice(&((8 + 3 * ncomp) as u16).to_be_bytes());
    v.push(8); // sample precision
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(&w.to_be_bytes());
    v.push(comps);
    for c in 0..comps {
        v.extend_from_slice(&[c + 1, 0x11, 0]);
    }
    v.extend_from_slice(&[0xFF, 0xDA]);
    v.extend_from_slice(&((6 + 2 * ncomp) as u16).to_be_bytes());
    v.push(comps);
    for c in 0..comps {
        v.extend_from_slice(&[c + 1, 0x00]);
    }
    v.extend_from_slice(&[0x00, 0x3F, 0x00]);
    v.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    v.extend_from_slice(&[0xFF, 0xD9]);
    v
}

#[test]
fn jpeg_frame_info_reads_the_declared_geometry() {
    let f = jpeg_frame_info(&bomb_jpeg(60000, 40000, 3, false)).expect("frame parses");
    assert_eq!((f.width, f.height, f.components), (60000, 40000, 3));
    // The component-count wrapper still answers what it always did.
    assert_eq!(jpeg_component_count(&bomb_jpeg(8, 8, 4, true)), Some(4));
    assert_eq!(jpeg_component_count(b"not a jpeg"), None);
}

#[test]
fn the_raster_budget_mirrors_the_flate_ceiling() {
    // Exactly at the ceiling is fine; one byte over is not.
    assert!(raster_within_budget(MAX_FLATE_PIXEL_BYTES, 1, 1));
    assert!(!raster_within_budget(MAX_FLATE_PIXEL_BYTES + 1, 1, 1));
    // An ordinary page image is nowhere near it.
    assert!(raster_within_budget(2000, 2000, 3));
    // 60000 x 60000 RGB is 10 GB.
    assert!(!raster_within_budget(60000, 60000, 3));
    // Overflow declines rather than wrapping into a small number.
    assert!(!raster_within_budget(u64::MAX, u64::MAX, 4));
    // A frame header claiming zero components is priced as four, not free.
    assert!(!jpeg_decode_within_budget(u16::MAX, u16::MAX, 0));
    assert!(jpeg_decode_within_budget(1000, 1000, 3));
}

/// The window the full-decode fallback opens: `decode_jpeg_scaled`
/// declines CMYK cleanly (it will not hand-roll the colour conversion), so
/// the bytes go on to the general-purpose decoder, which would otherwise
/// allocate straight from the frame header. This is the path a `/SMask`
/// stream takes, and the one a crafted PDF would aim at.
///
/// Honest about what this pins: the `image` version in use carries its own
/// (larger, ~512 MiB) default allocation limit, so today it would refuse
/// the first case on its own. Ours is the ceiling that does not move when
/// a dependency's default does — the second case sits between the two, and
/// only our budget rules it out.
#[test]
fn decode_jpeg_declines_a_bomb_before_the_fallback_allocates() {
    for (w, h) in [(60000, 60000), (10000, 9000)] {
        let bomb = bomb_jpeg(w, h, 4, true);
        assert!(
            decode_jpeg_scaled(&bomb, 100, 100).is_none(),
            "{w}x{h}: the CMYK scaled path declines, opening the fallback"
        );
        assert!(
            !jpeg_decode_within_budget(w, h, 4),
            "{w}x{h}: must be priced out of the fallback"
        );
        assert!(
            decode_jpeg(&bomb, 100, 100).is_none(),
            "{w}x{h}: the fallback must decline, not try to hold the frame"
        );
    }
    // The control: the same shape at a size a real page produces is NOT
    // priced out — the guard rules out bombs, not CMYK.
    assert!(jpeg_decode_within_budget(2000, 1500, 4));
}

/// End to end: a page whose image is a decompression bomb comes back as
/// the input bytes. What is really being pinned is that the process is
/// still alive to return them.
#[test]
fn a_decompression_bomb_jpeg_returns_the_input_bytes() {
    for (label, comps, cs) in [("rgb", 3u8, "DeviceRGB"), ("cmyk", 4, "DeviceCMYK")] {
        let mut doc = Document::with_version("1.5");
        let img_id = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 60000_i64,
                "Height" => 60000_i64,
                "ColorSpace" => cs,
                "BitsPerComponent" => 8_i64,
                "Filter" => "DCTDecode",
            },
            bomb_jpeg(60000, 60000, comps, comps == 4),
        ));
        let pdf = wrap_image_pdf(&mut doc, img_id, 72);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(out, pdf, "{label} bomb must leave the file untouched");
    }
}

#[test]
fn budget_batches_never_drop_and_never_exceed_unless_alone() {
    let costs = vec![900usize, 50, 400, 2_000, 600, 1, 300, 1_000];
    let batches = budget_batches(costs.clone(), 1_000, |c| *c);
    let mut seen: Vec<usize> = batches.iter().flatten().copied().collect();
    seen.sort_unstable();
    let mut want = costs;
    want.sort_unstable();
    assert_eq!(seen, want, "every item lands in exactly one batch");
    for b in &batches {
        let sum: usize = b.iter().sum();
        assert!(
            sum <= 1_000 || b.len() == 1,
            "over budget only when alone: {b:?}"
        );
    }
    assert!(
        batches.iter().any(|b| b == &vec![2_000]),
        "the oversized item runs alone"
    );
}

/// Eight 4 MiB JPEGs: unbudgeted they all ran at once (2 GB peak); the
/// estimate puts each near 288 MiB, so the 1 GiB budget runs them in
/// batches of three.
#[test]
fn jpeg_budget_batches_large_photos() {
    let sizes = vec![4usize << 20; 8];
    let batches = budget_batches(sizes, JPEG_REWRITE_BUDGET, |n| n * 72);
    assert_eq!(
        batches.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![3, 3, 2]
    );
}

/// `--collapse-gray-images` over a zero-width RGB image with an empty
/// Flate stream: every length check passes (zero bytes expected, zero
/// decoded), and the PNG Up filter was then asked for zero-byte rows —
/// `chunks_exact(0)` panics, and the fail-safe handed back the WHOLE
/// document unoptimized. The image must be skipped and the rest of the
/// document still optimized.
#[test]
fn a_zero_width_image_does_not_abort_gray_collapse() {
    use std::io::Write;
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    z.write_all(b"").unwrap();
    let empty = z.finish().unwrap();
    let mut doc = Document::with_version("1.5");
    let img = doc.add_object(
        Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 0,
                "Height" => 1,
                "ColorSpace" => "DeviceRGB",
                "BitsPerComponent" => 8,
                "Filter" => "FlateDecode",
            },
            empty,
        )
        .with_compression(false),
    );
    // Plenty of uncompressed, highly compressible page content: the rest
    // of the pipeline has an easy win if it gets to run at all.
    let mut ops = b"q 1 0 0 1 0 0 cm /Im0 Do Q\n".to_vec();
    ops.extend(std::iter::repeat_n(b'%', 4000));
    ops.push(b'\n');
    let content = doc.add_object(Stream::new(dictionary! {}, ops).with_compression(false));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => img } },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    let mut pdf = Vec::new();
    doc.save_to(&mut pdf).unwrap();

    let control = optimize_with_options(&pdf, OptimizeOptions::default());
    assert!(
        control.len() < pdf.len(),
        "fixture must be optimizable at all"
    );
    let out = optimize_with_options(
        &pdf,
        OptimizeOptions::default().with_collapse_gray_images(true),
    );
    assert!(
        out.len() < pdf.len(),
        "the zero-width image must not abort the whole run"
    );
}

/// A chain of 11 forms (under `MAX_FORM_DEPTH`) whose resources name the
/// next form 8 times (`/X1`..`/X8`, one object); the leaf draws an
/// over-resolution image. Forms are re-walked per `Do`, so the naive
/// placement walk is 8^11 (8.6 billion) stream walks from a few hundred
/// bytes. It must give up promptly — and with no trustworthy placements
/// the image is left alone (never downsampled off a partial map).
#[test]
fn exponential_form_fan_out_in_the_placement_walk_gives_up_promptly() {
    let mut img = image::RgbImage::new(400, 400);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
    }
    let mut jpeg: Vec<u8> = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 92)
        .encode_image(&img)
        .unwrap();
    let mut doc = Document::with_version("1.5");
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 400,
            "Height" => 400,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
            "Filter" => "DCTDecode",
        },
        jpeg,
    ));
    let bbox = || vec![0.into(), 0.into(), 100.into(), 100.into()];
    let mut next = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => bbox(),
            "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => img_id } },
        },
        b"q 100 0 0 100 0 0 cm /Im0 Do Q".to_vec(),
    ));
    for _ in 0..11 {
        next = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => bbox(),
                "Resources" => dictionary! {
                    "XObject" => dictionary! {
                        "X1" => next, "X2" => next, "X3" => next, "X4" => next,
                        "X5" => next, "X6" => next, "X7" => next, "X8" => next,
                    },
                },
            },
            b"/X1 Do /X2 Do /X3 Do /X4 Do /X5 Do /X6 Do /X7 Do /X8 Do".to_vec(),
        ));
    }
    let content_id = doc.add_object(Stream::new(dictionary! {}, b"/X Do".to_vec()));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! { "XObject" => dictionary! { "X" => next } },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    let mut pdf = Vec::new();
    doc.save_to(&mut pdf).unwrap();

    let started = std::time::Instant::now();
    let out = optimize_with_options(&pdf, OptimizeOptions::default());
    // Generous on purpose: CI runs debug builds on shared runners (this took
    // ~20 s there). Without the fix the work is ~43,000x larger — days —
    // so the bound still separates fixed from broken by orders of magnitude.
    assert!(
        started.elapsed().as_secs() < 120,
        "the placement walk must be budgeted"
    );
    let post = Document::load_mem(&out).unwrap();
    let widths: Vec<i64> = post
        .objects
        .values()
        .filter_map(|o| o.as_stream().ok())
        .filter(|s| matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image"))
        .map(|s| s.dict.get(b"Width").unwrap().as_i64().unwrap())
        .collect();
    assert_eq!(
        widths,
        vec![400],
        "with no trustworthy placements the image must be left alone"
    );
}

/// A page whose content is split across two streams: the real drawing
/// (an over-resolution image placement) and a small Flate stream that
/// inflates past the 128 MiB budget. The placement walk must not inflate
/// the page without a bound — it skips the page instead, so the image it
/// draws is never sized off that page and is left alone (the safe
/// direction), and the run still returns a valid document.
#[test]
fn a_page_content_bomb_is_bounded_and_its_images_are_left_alone() {
    use std::io::Write;
    let mut doc = Document::load_mem(&build_pdf(400, 100)).unwrap();
    let page_id = *doc.get_pages().get(&1).unwrap();
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    let chunk = vec![b' '; 1 << 20];
    for _ in 0..(MAX_REDEFLATE_BYTES / chunk.len() + 1) {
        z.write_all(&chunk).unwrap();
    }
    let bomb = z.finish().unwrap();
    assert!(bomb.len() < 1 << 20, "the bomb must be small on disk");
    let bomb_id = doc.add_object(
        Stream::new(dictionary! { "Filter" => "FlateDecode" }, bomb).with_compression(false),
    );
    let page = doc.get_object_mut(page_id).unwrap().as_dict_mut().unwrap();
    let first = page.get(b"Contents").unwrap().clone();
    page.set("Contents", vec![first, Object::Reference(bomb_id)]);
    let mut pdf = Vec::new();
    doc.save_to(&mut pdf).unwrap();

    // Control: without the bomb this exact image IS downsampled, so an
    // untouched image below is the bound at work, not an inert fixture.
    let control = build_pdf(400, 100);
    let control_out = optimize_with_options(&control, OptimizeOptions::default());
    assert!(control_out.len() < control.len(), "control must downsample");

    let out = optimize_with_options(&pdf, OptimizeOptions::default());
    let image_dims = |bytes: &[u8]| -> Vec<(i64, i64)> {
        let d = Document::load_mem(bytes).unwrap();
        d.objects
                .values()
                .filter_map(|o| match o {
                    Object::Stream(s)
                        if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") =>
                    {
                        Some((
                            s.dict.get(b"Width").unwrap().as_i64().unwrap(),
                            s.dict.get(b"Height").unwrap().as_i64().unwrap(),
                        ))
                    }
                    _ => None,
                })
                .collect()
    };
    assert_eq!(
        image_dims(&out),
        vec![(400, 400)],
        "the bombed page's image must keep its size"
    );
}

/// A bare JPEG2000 codestream (SOC/SIZ/COD/QCD/SOT/SOD/EOC) declaring
/// `w` x `h` in `comps` 8-bit components. Header-valid, content-free.
fn bomb_jpx(w: u32, h: u32, comps: u16) -> Vec<u8> {
    let mut v = vec![0xFF, 0x4F]; // SOC
    v.extend_from_slice(&[0xFF, 0x51]); // SIZ
    v.extend_from_slice(&(38u16 + 3 * comps).to_be_bytes());
    v.extend_from_slice(&0u16.to_be_bytes()); // Rsiz
    v.extend_from_slice(&w.to_be_bytes()); // Xsiz
    v.extend_from_slice(&h.to_be_bytes()); // Ysiz
    v.extend_from_slice(&0u32.to_be_bytes()); // XOsiz
    v.extend_from_slice(&0u32.to_be_bytes()); // YOsiz
    v.extend_from_slice(&w.to_be_bytes()); // XTsiz (one tile)
    v.extend_from_slice(&h.to_be_bytes()); // YTsiz
    v.extend_from_slice(&0u32.to_be_bytes()); // XTOsiz
    v.extend_from_slice(&0u32.to_be_bytes()); // YTOsiz
    v.extend_from_slice(&comps.to_be_bytes()); // Csiz
    for _ in 0..comps {
        v.extend_from_slice(&[7, 1, 1]); // 8-bit unsigned, no subsampling
    }
    // COD: no precincts, LRCP, 1 layer, 5 decomposition levels, 5/3.
    v.extend_from_slice(&[
        0xFF, 0x52, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x01, 0x00, 0x05, 0x04, 0x04, 0x00, 0x01,
    ]);
    // QCD: 2 guard bits, no quantization, 3 * 5 + 1 subbands.
    v.extend_from_slice(&[0xFF, 0x5C, 0x00, 0x13, 0x40]);
    v.extend_from_slice(&[0x40u8; 16]);
    // SOT / SOD / EOC.
    v.extend_from_slice(&[
        0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0E, 0x00, 0x01,
    ]);
    v.extend_from_slice(&[0xFF, 0x93, 0x00, 0x00]);
    v.extend_from_slice(&[0xFF, 0xD9]);
    v
}

/// The JPX→JPEG conversion is opt-in, but consent to a lossy re-encode is
/// not consent to allocate 10 GB from a header. The codestream below is
/// header-valid — `JpxImage::new` accepts it and reports its geometry —
/// so nothing before the size check would have turned it away.
#[test]
fn an_oversized_jpx_declines_under_allow_lossy() {
    let mut doc = Document::with_version("1.6");
    let payload = bomb_jpx(60000, 60000, 3);
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 60000_i64,
            "Height" => 60000_i64,
            "BitsPerComponent" => 8_i64,
            "Filter" => "JPXDecode",
        },
        payload.clone(),
    ));
    let pdf = wrap_image_pdf(&mut doc, img_id, 72);

    let options = OptimizeOptions {
        allow_lossy_reencode: true,
        ..OptimizeOptions::default()
    };
    let doc = Document::load_mem(&pdf).unwrap();
    assert!(
        plan_jpx_conversions(&doc, options).is_empty(),
        "a 10 GB raster must be priced out before decode()"
    );

    // And end to end: the payload survives the run byte for byte.
    let out = optimize_with_options(&pdf, options);
    let survived = Document::load_mem(&out).unwrap().objects.values().any(|o| {
        matches!(o, Object::Stream(s)
                if matches!(s.dict.get(b"Filter"), Ok(Object::Name(n)) if n == b"JPXDecode")
                    && s.content == payload)
    });
    assert!(survived, "the JPX stream must come through untouched");
}

/// The `/SMask` invariant `plan_replacement` relies on: a mask that fails
/// eligibility takes the WHOLE pair out of consideration, so the code
/// downstream never sees `smask_present` without an id. Pinned here
/// because the two live sixty lines apart.
#[test]
fn an_ineligible_smask_takes_the_whole_pair_out() {
    type Mutate<'a> = &'a dyn Fn(&mut lopdf::Dictionary);
    let mutations: [(&str, Mutate); 4] = [
        // A stencil mask, not a soft mask.
        ("ImageMask", &|d| d.set("ImageMask", Object::Boolean(true))),
        // Not 8-bit gray samples.
        ("BitsPerComponent 1", &|d| {
            d.set("BitsPerComponent", Object::Integer(1))
        }),
        ("ColorSpace DeviceRGB", &|d| {
            d.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()))
        }),
        // A /Decode array remaps the mask's samples.
        ("Decode array", &|d| {
            d.set("Decode", vec![Object::Integer(1), Object::Integer(0)])
        }),
    ];
    for (label, mutate) in mutations {
        let pdf = build_pdf_smask_ext(600, 72, 92, |_| {}, mutate);
        let doc = Document::load_mem(&pdf).unwrap();
        for (&id, obj) in doc.objects.iter() {
            let Object::Stream(s) = obj else { continue };
            if s.dict.get(b"SMask").is_err() {
                continue;
            }
            assert!(
                plan_replacement(&doc, id, (72.0, 72.0), OptimizeOptions::default()).is_none(),
                "{label}: an ineligible mask must decline the pair"
            );
        }
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(out, pdf, "{label}: the file must be untouched");
    }
}

/// Rogue placement geometry declines instead of collapsing to a 1px
/// target (NaN) or saturating to a 4-billion-pixel one (+inf).
#[test]
fn non_finite_placement_geometry_declines() {
    let pdf = build_pdf(600, 72);
    let doc = Document::load_mem(&pdf).unwrap();
    let id = doc
        .objects
        .iter()
        .find(|(_, o)| {
            matches!(o, Object::Stream(s)
                    if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image"))
        })
        .map(|(&id, _)| id)
        .expect("the fixture has one image");

    // The control: an ordinary placement of this fixture is planned.
    assert!(
        plan_replacement(&doc, id, (72.0, 72.0), OptimizeOptions::default()).is_some(),
        "control: a sane placement is still planned"
    );
    for (label, rendered) in [
        ("NaN", (f32::NAN, 72.0)),
        ("+inf", (f32::INFINITY, 72.0)),
        ("-inf", (f32::NEG_INFINITY, 72.0)),
        ("NaN height", (72.0, f32::NAN)),
    ] {
        assert!(
            plan_replacement(&doc, id, rendered, OptimizeOptions::default()).is_none(),
            "{label} placement must decline"
        );
    }
    // A non-finite target DPI is the same story from the other side.
    for dpi in [f32::NAN, f32::INFINITY] {
        let options = OptimizeOptions {
            target_dpi: dpi,
            ..OptimizeOptions::default()
        };
        assert!(plan_replacement(&doc, id, (72.0, 72.0), options).is_none());
    }
}

// ---- D-M4: /Indexed bases in the D-M3 coupled downsample -------------

/// Palette of `n` distinct, deliberately non-collinear RGB colors, so a
/// resampled edge between two entries is (almost) never another entry.
fn indexed_test_palette(n: usize) -> Vec<u8> {
    (0..n)
        .flat_map(|i| {
            let i = i as u32;
            [
                (i * 67 + 13) as u8,
                (i * 151 + 101) as u8,
                (i * 29 + 211) as u8,
            ]
        })
        .collect()
}

/// A `px`-square index raster of `cell`-pixel blocks, each block one
/// pseudo-random entry in `0..entries`.
fn indexed_block_indices(px: u32, cell: u32, entries: u32) -> Vec<u8> {
    let noise = flate_pixels(px.div_ceil(cell), px.div_ceil(cell), 1);
    let cells = px.div_ceil(cell);
    (0..px)
        .flat_map(|y| {
            let noise = &noise;
            (0..px).map(move |x| {
                (u32::from(noise[((y / cell) * cells + x / cell) as usize]) % entries) as u8
            })
        })
        .collect()
}

/// A one-page PDF with a `px`-square 8-bit `/Indexed` FlateDecode base
/// (`[/Indexed base hival <lookup>]`, lookup as a direct string) and a
/// noise DeviceGray `/SMask` (the D-M3 mask shape), drawn into
/// `draw_pts`. `base_mutate`/`mask_mutate` run on the final dicts.
fn build_pdf_smask_indexed(
    px: u32,
    draw_pts: i64,
    base_cs: Object,
    palette: &[u8],
    indices: &[u8],
    base_mutate: impl FnOnce(&mut lopdf::Dictionary),
    mask_mutate: impl FnOnce(&mut lopdf::Dictionary),
) -> Vec<u8> {
    let channels = match &base_cs {
        Object::Name(n) if n == b"DeviceGray" => 1,
        Object::Name(n) if n == b"DeviceCMYK" => 4,
        Object::Array(a) if matches!(&a[0], Object::Name(n) if n == b"Separation") => 1,
        _ => 3,
    };
    let hival = (palette.len() / channels) as i64 - 1;
    let cs = Object::Array(vec![
        Object::Name(b"Indexed".to_vec()),
        base_cs,
        Object::Integer(hival),
        Object::String(palette.to_vec(), lopdf::StringFormat::Hexadecimal),
    ]);
    let mask = flate_pixels(px, px, 1);
    build_pdf_smask_flate_ext(
        px,
        draw_pts,
        indices,
        &mask,
        |d| {
            d.set("ColorSpace", cs);
            base_mutate(d);
        },
        mask_mutate,
    )
}

/// [`build_pdf_smask_indexed`] over a caller-chosen mask: a 400-px
/// DeviceRGB-palette base drawn into 100 pt (target 181 px).
fn build_pdf_indexed_rgb_pair(palette: &[u8], indices: &[u8], mask: &[u8]) -> Vec<u8> {
    build_pdf_indexed_rgb_pair_at(100, palette, indices, mask)
}

/// The same, drawn into `draw_pts`.
fn build_pdf_indexed_rgb_pair_at(
    draw_pts: i64,
    palette: &[u8],
    indices: &[u8],
    mask: &[u8],
) -> Vec<u8> {
    let cs = Object::Array(vec![
        Object::Name(b"Indexed".to_vec()),
        Object::Name(b"DeviceRGB".to_vec()),
        Object::Integer((palette.len() / 3) as i64 - 1),
        Object::String(palette.to_vec(), lopdf::StringFormat::Hexadecimal),
    ]);
    let set_cs = |d: &mut lopdf::Dictionary| d.set("ColorSpace", cs);
    build_pdf_smask_flate_ext(400, draw_pts, indices, mask, set_cs, |_| {})
}

/// A smooth horizontal 0→255 ramp: no sharp transition anywhere.
fn ramp_mask(px: u32) -> Vec<u8> {
    (0..px * px)
        .map(|i| ((i % px) * 255 / (px - 1)) as u8)
        .collect()
}

/// Anti-aliased "lettering": 8-px-wide rings ("o"s, radius 18) on a 50-px
/// grid over a transparent field — mostly 0/255 with a thin fringe, every
/// row different, like a rasterized heading.
fn glyph_mask(px: u32) -> Vec<u8> {
    (0..px * px)
        .map(|i| {
            let (x, y) = (i % px, i / px);
            // Per-tile radius and offset, so no two tiles repeat.
            let tile = (x / 50) * 7 + (y / 50) * 13;
            let (r, off) = (f64::from(12 + tile % 9), f64::from(tile % 7));
            let (x, y) = (f64::from(x % 50), f64::from(y % 50));
            let ring = ((x - 22.0 - off).hypot(y - 25.0 + off) - r).abs();
            ((4.0 - ring) * 128.0 + 128.0).clamp(0.0, 255.0) as u8
        })
        .collect()
}

/// The masked base and its mask, as raw streams, from a PDF.
fn indexed_pair_streams(pdf: &[u8]) -> (lopdf::Stream, lopdf::Stream) {
    let doc = Document::load_mem(pdf).unwrap();
    let base = doc
        .objects
        .values()
        .find_map(|o| match o {
            Object::Stream(s) if s.dict.get(b"SMask").is_ok() => Some(s.clone()),
            _ => None,
        })
        .expect("no smask-carrying image found");
    let mask_id = base.dict.get(b"SMask").unwrap().as_reference().unwrap();
    let mask = doc
        .get_object(mask_id)
        .unwrap()
        .as_stream()
        .unwrap()
        .clone();
    (base, mask)
}

#[test]
fn indexed_smask_text_drawn_as_an_image_stays_at_full_resolution() {
    // The nist-ssdf headings and nist-sp800-63b section numbers: one flat
    // ink color whose letters live in a hard-edged /SMask. Downsampling
    // softens them next to real text, so the pair must ship untouched.
    //
    // Controls first, at the same geometry, so this also fails on code
    // that declines every /Indexed pair: a multi-color figure and a
    // one-color base under a SMOOTH mask (a soft shadow) still downsample.
    let glyphs = glyph_mask(400);
    let figure = build_pdf_indexed_rgb_pair(
        &indexed_test_palette(16),
        &indexed_block_indices(400, 8, 16),
        &flate_pixels(400, 400, 1),
    );
    let shadow = build_pdf_indexed_rgb_pair(&[0, 0, 0], &vec![0u8; 400 * 400], &ramp_mask(400));
    for (label, pdf) in [("figure", &figure), ("soft shadow", &shadow)] {
        assert_eq!(
            dict_wh(&indexed_pair_streams(&optimize(pdf)).0.dict),
            (181, 181),
            "control {label} must still downsample"
        );
    }

    // Black text (a one-entry palette, nist-ssdf objs 26/28/30, every
    // nist-sp800-63b pair) and white text on a palette that also holds
    // near-white and an unpainted black (nist-ssdf objs 100/105/113).
    let white_indices: Vec<u8> = glyphs
        .iter()
        .enumerate()
        .map(|(i, &a)| match (a, i % 7) {
            (0, _) => 2,
            (_, 0) => 1,
            _ => 0,
        })
        .collect();
    let cases = [
        ("black text", vec![0, 0, 0], vec![0u8; 400 * 400]),
        (
            "white text",
            vec![255, 255, 255, 254, 254, 254, 0, 0, 0],
            white_indices,
        ),
    ];
    for (label, palette, indices) in cases {
        // 400 px into 30 pt = 960 ppi, the heading's over-resolution.
        let pdf = build_pdf_indexed_rgb_pair_at(30, &palette, &indices, &glyphs);
        let (base0, mask0) = indexed_pair_streams(&pdf);
        let (base1, mask1) = indexed_pair_streams(&optimize(&pdf));
        assert_eq!(dict_wh(&base1.dict), (400, 400), "{label}: base geometry");
        assert_eq!(dict_wh(&mask1.dict), (400, 400), "{label}: mask geometry");
        assert_eq!(base1.content, base0.content, "{label}: base bytes");
        assert_eq!(mask1.content, mask0.content, "{label}: mask bytes");
        assert_eq!(
            base1.dict.get(b"ColorSpace").ok(),
            base0.dict.get(b"ColorSpace").ok(),
            "{label}: color space"
        );
    }
}

/// The masked base's dict and decoded (inflated + defiltered) samples,
/// plus the mask's dict and decoded samples, from an output PDF.
fn indexed_pair_after(pdf: &[u8]) -> (lopdf::Dictionary, Vec<u8>, lopdf::Dictionary, Vec<u8>) {
    fn samples(s: &lopdf::Stream) -> Vec<u8> {
        let inflated = inflate_capped(&s.content, 1 << 26).expect("flate payload");
        match s.dict.get(b"DecodeParms") {
            Ok(Object::Dictionary(p)) => {
                let colors = p.get(b"Colors").unwrap().as_i64().unwrap() as usize;
                let cols = p.get(b"Columns").unwrap().as_i64().unwrap() as usize;
                png_defilter(&inflated, colors, cols * colors).expect("defilter")
            }
            _ => inflated,
        }
    }
    let doc = Document::load_mem(pdf).unwrap();
    for obj in doc.objects.values() {
        if let Object::Stream(s) = obj {
            if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
                if let Ok(Object::Reference(mask_id)) = s.dict.get(b"SMask") {
                    let mask = doc.get_object(*mask_id).unwrap().as_stream().unwrap();
                    return (s.dict.clone(), samples(s), mask.dict.clone(), samples(mask));
                }
            }
        }
    }
    panic!("no smask-carrying image found");
}

fn dict_wh(d: &lopdf::Dictionary) -> (i64, i64) {
    (
        d.get(b"Width").unwrap().as_i64().unwrap(),
        d.get(b"Height").unwrap().as_i64().unwrap(),
    )
}

/// The expected base-space pixels: expand through the palette, Lanczos3
/// to `target` — exactly what the viewer would see, resampled.
fn expand_and_resample(indices: &[u8], palette: &[u8], px: u32, target: u32) -> Vec<u8> {
    let raw: Vec<u8> = indices
        .iter()
        .flat_map(|&i| palette[usize::from(i) * 3..usize::from(i) * 3 + 3].to_vec())
        .collect();
    DynamicImage::ImageRgb8(image::RgbImage::from_raw(px, px, raw).unwrap())
        .resize_exact(target, target, image::imageops::FilterType::Lanczos3)
        .into_rgb8()
        .into_raw()
}

#[test]
fn indexed_smask_pair_downsamples_with_palette_expanded_colors() {
    // 400 px into 100 pt ≈ 288 DPI: over-resolution, target 181 px. A
    // 16-color block image: resampled edges blend entries into colors the
    // palette does not hold, so the base ships EXPANDED (DeviceRGB).
    let palette = indexed_test_palette(16);
    let indices = indexed_block_indices(400, 8, 16);
    let pdf = build_pdf_smask_indexed(
        400,
        100,
        Object::Name(b"DeviceRGB".to_vec()),
        &palette,
        &indices,
        |_| {},
        |_| {},
    );
    let out = optimize(&pdf);
    assert!(out.len() < pdf.len(), "the pair must shrink");
    let (base, base_px, mask, mask_px) = indexed_pair_after(&out);
    assert_eq!(
        dict_wh(&base),
        (181, 181),
        "base lands at the 130-DPI target"
    );
    assert_eq!(
        dict_wh(&mask),
        (181, 181),
        "mask is resampled with the base"
    );
    assert_eq!(
        mask_px.len(),
        181 * 181,
        "mask payload matches its geometry"
    );
    assert!(
        matches!(base.get(b"ColorSpace"), Ok(Object::Name(n)) if n == b"DeviceRGB"),
        "an expanded base is tagged with the palette's base space"
    );
    assert_eq!(base.get(b"BitsPerComponent").unwrap().as_i64().unwrap(), 8);
    // Colors preserved: the decoded pixels are EXACTLY the palette-expanded,
    // resampled original (Flate is lossless — the tolerance is zero).
    assert_eq!(
        base_px,
        expand_and_resample(&indices, &palette, 400, 181),
        "decoded base must equal the expanded + resampled original"
    );
}

#[test]
fn indexed_smask_single_color_base_reindexes_into_its_palette() {
    // A one-entry palette (hival 0) under a SMOOTH mask — a feathered
    // one-color shadow, not text (`mask_carries_flat_ink` lets it
    // through). Every resampled pixel is that entry, so the base stays
    // /Indexed with the SAME color space and an all-zero index raster.
    let palette = vec![0x20, 0x40, 0x80];
    let indices = vec![0u8; 400 * 400];
    let pdf = build_pdf_indexed_rgb_pair(&palette, &indices, &ramp_mask(400));
    let before = Document::load_mem(&pdf).unwrap();
    let cs_before = before
        .objects
        .values()
        .find_map(|o| match o {
            Object::Stream(s) if s.dict.get(b"SMask").is_ok() => {
                Some(s.dict.get(b"ColorSpace").unwrap().clone())
            }
            _ => None,
        })
        .unwrap();
    let out = optimize(&pdf);
    assert!(out.len() < pdf.len());
    let (base, base_px, mask, _) = indexed_pair_after(&out);
    assert_eq!(dict_wh(&base), (181, 181));
    assert_eq!(
        dict_wh(&mask),
        (181, 181),
        "mask is resampled with the base"
    );
    assert_eq!(
        base.get(b"ColorSpace").unwrap(),
        &cs_before,
        "an exactly re-indexed base keeps its /Indexed color space"
    );
    assert_eq!(base_px, vec![0u8; 181 * 181], "every index is entry 0");
}

#[test]
fn indexed_smask_icc_base_expands_to_the_icc_space() {
    // ICCBased N=3 base (every corpus pair has one), lookup supplied as a
    // FlateDecode STREAM rather than a string. The expanded base must be
    // tagged with the very same ICC color space object.
    let palette = indexed_test_palette(16);
    let indices = indexed_block_indices(400, 8, 16);
    let mut doc = Document::with_version("1.5");
    let icc_id = doc.add_object(Stream::new(dictionary! { "N" => 3_i64 }, vec![0u8; 128]));
    let lookup_id = doc.add_object(Stream::new(
        dictionary! { "Filter" => "FlateDecode" },
        deflate_level9(&palette).unwrap(),
    ));
    let icc_cs = Object::Array(vec![
        Object::Name(b"ICCBased".to_vec()),
        Object::Reference(icc_id),
    ]);
    let mask_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Image",
            "Width" => 400_i64, "Height" => 400_i64,
            "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
        },
        deflate_level9(&flate_pixels(400, 400, 1)).unwrap(),
    ));
    let img_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Image",
            "Width" => 400_i64, "Height" => 400_i64,
            "ColorSpace" => vec![
                Object::Name(b"Indexed".to_vec()),
                icc_cs.clone(),
                Object::Integer(15),
                Object::Reference(lookup_id),
            ],
            "BitsPerComponent" => 8_i64,
            "Filter" => "FlateDecode",
            "SMask" => mask_id,
        },
        deflate_level9(&indices).unwrap(),
    ));
    let pdf = wrap_image_pdf(&mut doc, img_id, 100);
    let out = optimize(&pdf);
    let (base, base_px, mask, _) = indexed_pair_after(&out);
    assert_eq!(dict_wh(&base), (181, 181));
    assert_eq!(dict_wh(&mask), (181, 181));
    let out_doc = Document::load_mem(&out).unwrap();
    let Ok(Object::Array(items)) = base.get(b"ColorSpace") else {
        panic!(
            "expected the ICCBased array, got {:?}",
            base.get(b"ColorSpace")
        );
    };
    assert!(matches!(&items[0], Object::Name(n) if n == b"ICCBased"));
    let profile = out_doc
        .get_object(items[1].as_reference().unwrap())
        .unwrap();
    assert_eq!(
        profile
            .as_stream()
            .unwrap()
            .dict
            .get(b"N")
            .unwrap()
            .as_i64()
            .unwrap(),
        3
    );
    assert_eq!(base_px, expand_and_resample(&indices, &palette, 400, 181));
}

#[test]
fn indexed_smask_pair_declines_unsupported_shapes() {
    // Each case is ONE mutation of a fixture that does downsample (the
    // control, asserted first so this test also fails on code that
    // declines every /Indexed pair). Under each mutation the base AND
    // mask must come back with their original geometry and bytes.
    let palette = indexed_test_palette(16);
    let indices = indexed_block_indices(400, 8, 16);
    let rgb = || Object::Name(b"DeviceRGB".to_vec());
    let control = build_pdf_smask_indexed(400, 100, rgb(), &palette, &indices, |_| {}, |_| {});
    assert_eq!(
        dict_wh(&indexed_pair_after(&optimize(&control)).0),
        (181, 181),
        "control must downsample"
    );

    let sep = Object::Array(vec![
        Object::Name(b"Separation".to_vec()),
        Object::Name(b"Spot".to_vec()),
        Object::Name(b"DeviceCMYK".to_vec()),
        Object::Dictionary(dictionary! {
            "FunctionType" => 2_i64, "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![0.into(), 0.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 1.into(), 0.into(), 0.into()], "N" => 1_i64,
        }),
    ]);
    let lab = Object::Array(vec![
        Object::Name(b"Lab".to_vec()),
        Object::Dictionary(dictionary! {
            "WhitePoint" => vec![Object::Real(0.95), 1.into(), Object::Real(1.09)],
        }),
    ]);
    let gray_palette: Vec<u8> = (0..16u8).map(|i| i * 16).collect();
    let cmyk_palette: Vec<u8> = (0..64u8).map(|i| i * 4).collect();
    type Mut = Box<dyn FnOnce(&mut lopdf::Dictionary)>;
    let nop = || -> Mut { Box::new(|_| {}) };
    // (label, base space, palette, indices, base dict hook, mask dict hook)
    type DeclineCase = (&'static str, Object, Vec<u8>, Vec<u8>, Mut, Mut);
    let cases: Vec<DeclineCase> = vec![
        (
            "Separation base",
            sep,
            gray_palette.clone(),
            indices.clone(),
            nop(),
            nop(),
        ),
        (
            "Lab base",
            lab,
            palette.clone(),
            indices.clone(),
            nop(),
            nop(),
        ),
        (
            "DeviceCMYK base",
            Object::Name(b"DeviceCMYK".to_vec()),
            cmyk_palette,
            indices.clone(),
            nop(),
            nop(),
        ),
        (
            "/Decode on the Indexed base",
            rgb(),
            palette.clone(),
            indices.clone(),
            Box::new(|d| d.set("Decode", vec![15.into(), 0.into()])),
            nop(),
        ),
        (
            "/Matte on the mask",
            rgb(),
            palette.clone(),
            indices.clone(),
            nop(),
            Box::new(|d| d.set("Matte", vec![0.into(), 0.into(), 0.into()])),
        ),
        (
            "index above hival",
            rgb(),
            palette.clone(),
            indices
                .iter()
                .map(|&i| if i == 3 { 200 } else { i })
                .collect(),
            nop(),
            nop(),
        ),
        (
            "lookup shorter than (hival+1)*channels",
            rgb(),
            palette.clone(),
            indices.clone(),
            Box::new(|d| {
                if let Ok(Object::Array(cs)) = d.get_mut(b"ColorSpace") {
                    cs[2] = Object::Integer(16);
                }
            }),
            nop(),
        ),
    ];
    for (label, base_cs, pal, idx, base_mut, mask_mut) in cases {
        let pdf = build_pdf_smask_indexed(400, 100, base_cs, &pal, &idx, base_mut, mask_mut);
        let (b0, bpx0, m0, mpx0) = indexed_pair_after(&pdf);
        let (b1, bpx1, m1, mpx1) = indexed_pair_after(&optimize(&pdf));
        assert_eq!(
            dict_wh(&b1),
            dict_wh(&b0),
            "{label}: base geometry unchanged"
        );
        assert_eq!(
            dict_wh(&m1),
            dict_wh(&m0),
            "{label}: mask geometry unchanged"
        );
        assert_eq!(bpx1, bpx0, "{label}: base samples unchanged");
        assert_eq!(mpx1, mpx0, "{label}: mask samples unchanged");
        assert_eq!(
            b1.get(b"ColorSpace").ok(),
            b0.get(b"ColorSpace").ok(),
            "{label}: color space unchanged"
        );
    }
}

#[test]
fn indexed_smask_pair_is_idempotent() {
    // Pass 2 sees an at-target pair (expanded or re-indexed) and must
    // leave it byte-identical, with defaults and with lossy consent.
    let palette = indexed_test_palette(16);
    let indices = indexed_block_indices(400, 8, 16);
    let single = build_pdf_indexed_rgb_pair(&[1, 2, 3], &vec![0u8; 400 * 400], &ramp_mask(400));
    let expanded = build_pdf_smask_indexed(
        400,
        100,
        Object::Name(b"DeviceRGB".to_vec()),
        &palette,
        &indices,
        |_| {},
        |_| {},
    );
    // Photographic once expanded: the lossy lane ships the JPEG competitor
    // (see `indexed_smask_lossy_jpeg_competitor_retags_the_color_space`).
    let photo = build_pdf_smask_indexed(
        400,
        100,
        Object::Name(b"DeviceRGB".to_vec()),
        &flate_pixels(256, 1, 3),
        &flate_pixels(400, 400, 1),
        |_| {},
        |_| {},
    );
    let lossy = OptimizeOptions::default().with_allow_lossy_reencode(true);
    for (label, pdf) in [
        ("single-color", &single),
        ("expanded", &expanded),
        ("photographic", &photo),
    ] {
        for options in [OptimizeOptions::default(), lossy] {
            let once = optimize_with_options(pdf, options);
            let twice = optimize_with_options(&once, options);
            assert!(once.len() < pdf.len(), "{label}: pass 1 must shrink");
            assert_eq!(once, twice, "{label}: pass 2 must be byte-identical");
        }
    }
}

#[test]
fn indexed_smask_lossy_jpeg_competitor_retags_the_color_space() {
    // A 256-entry random palette under smooth-noise indices: photographic
    // once expanded, so with --allow-lossy the JPEG competitor wins. A
    // DCT payload under an /Indexed color space would be a corrupt
    // image; the base must be retagged with the palette's base space.
    let palette = flate_pixels(256, 1, 3);
    let indices = flate_pixels(400, 400, 1);
    let pdf = build_pdf_smask_indexed(
        400,
        100,
        Object::Name(b"DeviceRGB".to_vec()),
        &palette,
        &indices,
        |_| {},
        |_| {},
    );
    let options = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let out = optimize_with_options(&pdf, options);
    let doc = Document::load_mem(&out).unwrap();
    let base = doc
        .objects
        .values()
        .find_map(|o| match o {
            Object::Stream(s) if s.dict.get(b"SMask").is_ok() => Some(s),
            _ => None,
        })
        .unwrap();
    assert!(
        matches!(base.dict.get(b"Filter"), Ok(Object::Name(n)) if n == b"DCTDecode"),
        "the JPEG competitor should win on photographic content"
    );
    assert!(
        matches!(base.dict.get(b"ColorSpace"), Ok(Object::Name(n)) if n == b"DeviceRGB"),
        "a JPEG base must carry the base space, never /Indexed"
    );
    assert_eq!(dict_wh(&base.dict), (181, 181));
    let (decoded, is_gray) = decode_jpeg(&base.content, 181, 181).unwrap();
    assert!(!is_gray);
    assert_eq!((decoded.width(), decoded.height()), (181, 181));
}

#[test]
fn reindex_raster_requires_every_pixel_in_the_palette() {
    let palette = [10, 20, 30, 40, 50, 60, 10, 20, 30];
    assert_eq!(
        reindex_raster(&[40, 50, 60, 10, 20, 30], &palette, 3),
        Some(vec![1, 0]),
        "duplicate entries map to the first occurrence"
    );
    assert_eq!(reindex_raster(&[40, 50, 61], &palette, 3), None);
    assert_eq!(reindex_raster(&[7, 9], &[9, 7], 1), Some(vec![1, 0]));
}

// ---- Row-filter selection (png_filter / best_flate_raster / refilter) ----

/// Smooth, non-repeating 8-bit raster: plain deflate finds few matches,
/// while every PNG predictor turns it into small residuals. Used where a
/// fixture needs the row-filter pass to have a real win.
fn smooth_field(px_w: u32, px_h: u32, channels: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(px_w as usize * px_h as usize * channels);
    for y in 0..px_h as usize {
        for x in 0..px_w as usize {
            for c in 0..channels {
                out.push(((x * x / 97 + y * y / 131 + x * y / 211 + c * 17) % 256) as u8);
            }
        }
    }
    out
}

#[test]
fn png_filter_round_trips_every_tag_and_channel_count() {
    for channels in [1usize, 3, 4] {
        for (w, h) in [(1u32, 1u32), (7, 5), (33, 17)] {
            let mut raw = flate_pixels(w, h, channels);
            // Mix in smooth data so the predictors see both regimes.
            for (r, s) in raw.iter_mut().zip(smooth_field(w, h, channels)) {
                *r = r.wrapping_add(s) / 2;
            }
            let bpr = w as usize * channels;
            for tag in PNG_FILTERS {
                let filtered = png_filter(&raw, bpr, channels, tag);
                assert_eq!(
                    filtered.len(),
                    raw.len() + h as usize,
                    "tag {tag} c{channels}"
                );
                assert_eq!(
                    filtered,
                    png_filter_rows(&raw, w, channels, tag),
                    "production encoder must match the independent oracle (tag {tag}, c{channels})"
                );
                assert_eq!(
                    png_defilter(&filtered, channels, bpr).as_deref(),
                    Some(raw.as_slice()),
                    "tag {tag}, {channels} channels, {w}x{h}: defilter must invert"
                );
            }
        }
    }
    // Degenerate shapes yield nothing rather than panicking.
    assert!(png_filter(&[1, 2, 3], 0, 1, 2).is_empty());
    assert!(png_filter(&[1, 2, 3], 3, 1, 5).is_empty());
}

#[test]
fn png_filter_up_matches_the_old_lopdf_up_encoder() {
    // The xref-stream predictor and the planners' Up candidate used
    // lopdf's `encode_row(Up)`; switching to `png_filter` must leave
    // their bytes identical.
    use lopdf::filters::png;
    for channels in [1usize, 3, 4] {
        let (w, h) = (29u32, 11u32);
        let raw = flate_pixels(w, h, channels);
        let bpr = w as usize * channels;
        let mut old = Vec::new();
        let mut previous = vec![0u8; bpr];
        for row in raw.chunks_exact(bpr) {
            let mut current = row.to_vec();
            png::encode_row(png::FilterType::Up, channels, &previous, &mut current);
            old.push(2);
            old.extend_from_slice(&current);
            previous.copy_from_slice(row);
        }
        assert_eq!(png_filter(&raw, bpr, channels, PNG_UP), old);
    }
}

#[test]
fn best_flate_raster_picks_the_cheapest_candidate() {
    let fixtures: Vec<(Vec<u8>, u32, u32, usize)> = vec![
        (smooth_field(120, 90, 3), 120, 90, 3),
        (smooth_field(64, 64, 1), 64, 64, 1),
        (smooth_field(50, 40, 4), 50, 40, 4),
        (flate_pixels(80, 80, 3), 80, 80, 3), // noise: plain should win
        (vec![200u8; 300 * 3 * 20], 300, 20, 3), // flat: plain should win
    ];
    let mut predicted_wins = 0;
    for (raw, w, _h, c) in fixtures {
        let bpr = w as usize * c;
        let (payload, tag) = best_flate_raster(&raw, bpr, c, REFILTER_TAGS).unwrap();
        // Brute force every candidate's cost, same rule.
        let mut costs = vec![(deflate_level9(&raw).unwrap().len(), None)];
        for &t in REFILTER_TAGS {
            let z = deflate_level9(&png_filter(&raw, bpr, c, t)).unwrap();
            costs.push((z.len() + PARMS_OVERHEAD, Some(t)));
        }
        let min = costs.iter().map(|c| c.0).min().unwrap();
        let first_min = costs.iter().find(|c| c.0 == min).unwrap().1;
        let chosen_cost = payload.len() + if tag.is_some() { PARMS_OVERHEAD } else { 0 };
        assert_eq!(chosen_cost, min, "must pick the cheapest of {costs:?}");
        assert_eq!(tag, first_min, "ties go to plain, then the lowest tag");
        predicted_wins += usize::from(tag.is_some());
        // The planners' rule is plain-vs-Up only.
        let (_, planner_tag) = best_flate_raster(&raw, bpr, c, PLANNER_TAGS).unwrap();
        assert!(matches!(planner_tag, None | Some(2)));
    }
    assert!(
        predicted_wins >= 3,
        "smooth fixtures must exercise the predictors"
    );
}

/// Rows of a horizontal ramp, each shifted by a pseudo-random offset:
/// Sub turns every row into a constant, Up sees noise.
fn sub_friendly(px_w: u32, px_h: u32, channels: usize) -> Vec<u8> {
    let offsets = flate_pixels(px_h, 1, 1);
    let mut out = Vec::with_capacity(px_w as usize * px_h as usize * channels);
    for &offset in &offsets {
        for x in 0..px_w as usize {
            for c in 0..channels {
                out.push((x * 3 + c * 5 + usize::from(offset)) as u8);
            }
        }
    }
    out
}

#[test]
fn planner_encoder_keeps_the_plain_vs_up_choice() {
    // The downsample planners' output feeds the never-larger guards that
    // decide whether an image is downsampled at all, so their encoder
    // must stay exactly the old plain-vs-Up rule (a better one would
    // flip decisions — a pixel change). Byte-for-byte against that rule.
    let mut other_filter_would_win = false;
    for (raw, w, c) in [
        (smooth_field(120, 90, 3), 120u32, 3usize),
        (smooth_field(64, 64, 1), 64, 1),
        (flate_pixels(80, 80, 3), 80, 3),
        (sub_friendly(90, 70, 3), 90, 3),
    ] {
        let bpr = w as usize * c;
        let plain = deflate_level9(&raw).unwrap();
        let up = deflate_level9(&png_filter(&raw, bpr, c, PNG_UP)).unwrap();
        let expected = if up.len() + PARMS_OVERHEAD < plain.len() {
            (up, true)
        } else {
            (plain, false)
        };
        let (out, parms) = encode_flate_raster(&raw, w, c).unwrap();
        assert_eq!((out, parms.is_some()), expected);
        let (_, best) = best_flate_raster(&raw, bpr, c, REFILTER_TAGS).unwrap();
        other_filter_would_win |= !matches!(best, None | Some(PNG_UP));
    }
    assert!(
        other_filter_would_win,
        "premise: a non-Up filter wins somewhere"
    );
}

/// One page drawing each image at its own pixel size (72 DPI, far below
/// the downsample target), so nothing but the lossless passes qualifies.
fn wrap_images_pdf(doc: &mut Document, images: &[(ObjectId, i64)]) -> Vec<u8> {
    let mut ops = vec![];
    let mut xobjs = lopdf::Dictionary::new();
    for (i, &(id, size)) in images.iter().enumerate() {
        let name = format!("Im{i}");
        xobjs.set(name.as_bytes().to_vec(), id);
        ops.push(Operation::new("q", vec![]));
        ops.push(Operation::new(
            "cm",
            vec![
                size.into(),
                0.into(),
                0.into(),
                size.into(),
                (i as i64 * size).into(),
                0.into(),
            ],
        ));
        ops.push(Operation::new("Do", vec![Object::Name(name.into_bytes())]));
        ops.push(Operation::new("Q", vec![]));
    }
    let content_id = doc.add_object(Stream::new(
        dictionary! {},
        Content { operations: ops }.encode().unwrap(),
    ));
    let pages_id = doc.new_object_id();
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages_id, "Contents" => content_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => dictionary! { "XObject" => xobjs },
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog_id);
    let mut out: Vec<u8> = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

/// A Flate image stream of `raw` (plain rows, or rows under PNG `tag`
/// with matching `/DecodeParms`), with `extra` keys merged into its dict.
fn flate_image_stream(
    raw: &[u8],
    px: u32,
    channels: usize,
    tag: Option<u8>,
    extra: lopdf::Dictionary,
) -> Stream {
    let colorspace = match channels {
        1 => "DeviceGray",
        3 => "DeviceRGB",
        _ => "DeviceCMYK",
    };
    let mut dict = dictionary! {
        "Type" => "XObject", "Subtype" => "Image",
        "Width" => px as i64, "Height" => px as i64,
        "ColorSpace" => colorspace, "BitsPerComponent" => 8_i64,
        "Filter" => "FlateDecode",
    };
    let payload = match tag {
        Some(t) => {
            dict.set("DecodeParms", png_decode_parms(channels, px));
            deflate_level9(&png_filter(raw, px as usize * channels, channels, t)).unwrap()
        }
        None => deflate_level9(raw).unwrap(),
    };
    for (k, v) in extra.iter() {
        dict.set(k.clone(), v.clone());
    }
    Stream::new(dict, payload)
}

/// Options that make every run a real rewrite (stripping the structure
/// tree counts as work), so the row-filter pass — which, like the final
/// re-deflate, never makes an otherwise-untouched file a rewrite — runs.
fn rewrite_opts() -> OptimizeOptions {
    OptimizeOptions::default().with_strip_accessibility(true)
}

/// Every image stream of `pdf`: (dict, decoded samples via the crate's
/// own spec-correct decoder).
fn image_samples(pdf: &[u8]) -> Vec<(lopdf::Dictionary, Vec<u8>)> {
    let doc = Document::load_mem(pdf).unwrap();
    let mut out = vec![];
    for obj in doc.objects.values() {
        let Object::Stream(s) = obj else { continue };
        if !matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") {
            continue;
        }
        out.push((s.dict.clone(), stream_samples(s)));
    }
    out
}

#[test]
fn refilter_picks_a_better_png_filter_for_stored_flate_images() {
    // Stored plain, at its own size (nothing downsamples it): only the
    // row-filter pass can improve the image.
    for channels in [1usize, 3, 4] {
        let px = 160;
        let raw = smooth_field(px, px, channels);
        let mut doc = Document::with_version("1.5");
        let extra = dictionary! {
            "Decode" => (0..channels).flat_map(|_| [Object::Integer(1), Object::Integer(0)]).collect::<Vec<_>>(),
            "Interpolate" => true,
        };
        let id = doc.add_object(flate_image_stream(&raw, px, channels, None, extra));
        let pdf = wrap_images_pdf(&mut doc, &[(id, px as i64)]);

        let once = optimize_with_options(&pdf, rewrite_opts());
        assert!(
            once.len() < pdf.len(),
            "c{channels}: the re-filter must shrink"
        );
        let images = image_samples(&once);
        assert_eq!(images.len(), 1);
        let (dict, samples) = &images[0];
        assert_eq!(samples, &raw, "c{channels}: samples must be identical");
        let parms = dict.get(b"DecodeParms").unwrap().as_dict().unwrap();
        assert_eq!(parms.get(b"Predictor").unwrap().as_i64().unwrap(), 15);
        assert_eq!(
            parms.get(b"Colors").unwrap().as_i64().unwrap(),
            channels as i64
        );
        assert_eq!(parms.get(b"Columns").unwrap().as_i64().unwrap(), px as i64);
        assert_eq!(parms.get(b"BitsPerComponent").unwrap().as_i64().unwrap(), 8);
        // Every other key survives untouched.
        assert!(dict.get(b"Decode").is_ok() && dict.get(b"Interpolate").is_ok());

        // The payload is exactly the best uniform choice over the samples.
        let (best, tag) =
            best_flate_raster(&raw, px as usize * channels, channels, REFILTER_TAGS).unwrap();
        assert!(tag.is_some());
        let doc_out = Document::load_mem(&once).unwrap();
        let stored = doc_out
            .objects
            .values()
            .find_map(|o| match o {
                Object::Stream(s) if s.dict.get(b"Width").is_ok() => Some(s.content.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(stored, best);

        let twice = optimize_with_options(&once, rewrite_opts());
        assert_eq!(
            once, twice,
            "c{channels}: a second pass must be byte-identical"
        );
    }
}

#[test]
fn refilter_replaces_a_worse_stored_predictor_and_can_drop_parms() {
    let px = 160;
    // Smooth data stored under Avg where another filter wins.
    let raw = smooth_field(px, px, 3);
    let (_, best_tag) = best_flate_raster(&raw, px as usize * 3, 3, REFILTER_TAGS).unwrap();
    let worse = (1..=4u8).find(|&t| Some(t) != best_tag).unwrap();
    let mut doc = Document::with_version("1.5");
    let id = doc.add_object(flate_image_stream(&raw, px, 3, Some(worse), dictionary! {}));
    let pdf = wrap_images_pdf(&mut doc, &[(id, px as i64)]);
    let once = optimize_with_options(&pdf, rewrite_opts());
    let images = image_samples(&once);
    assert_eq!(images[0].1, raw);
    assert!(once.len() < pdf.len());
    assert_eq!(optimize_with_options(&once, rewrite_opts()), once);

    // Noise stored under Up: plain rows win, so /DecodeParms must go.
    let noise = flate_pixels(px, px, 3);
    let mut doc = Document::with_version("1.5");
    let id = doc.add_object(flate_image_stream(&noise, px, 3, Some(2), dictionary! {}));
    let pdf = wrap_images_pdf(&mut doc, &[(id, px as i64)]);
    let once = optimize_with_options(&pdf, rewrite_opts());
    let images = image_samples(&once);
    assert_eq!(images[0].1, noise);
    assert!(
        images[0].0.get(b"DecodeParms").is_err(),
        "plain rows carry no parms"
    );
    assert_eq!(optimize_with_options(&once, rewrite_opts()), once);
}

#[test]
fn refilter_alone_does_not_rewrite_an_otherwise_unchanged_file() {
    // Same placement contract as the final re-deflate
    // (`serialization_wins_do_not_rewrite_an_otherwise_unchanged_file`):
    // a file whose ONLY win would be a better row filter comes back
    // byte-identical under default options.
    let px = 160;
    let raw = smooth_field(px, px, 3);
    let mut doc = Document::with_version("1.5");
    let id = doc.add_object(flate_image_stream(&raw, px, 3, None, dictionary! {}));
    let pdf = wrap_images_pdf(&mut doc, &[(id, px as i64)]);
    let job_doc = Document::load_mem(&pdf).unwrap();
    assert!(
        !plan_refilters(&job_doc, DeflateBackend::Zlib, false, Deadline::NONE).is_empty(),
        "premise: the pass would have a win"
    );
    assert_eq!(optimize(&pdf), pdf);
}

#[test]
fn refilter_declines_out_of_scope_images() {
    let px = 120;
    let raw = smooth_field(px, px, 3);
    let tiff_parms = dictionary! {
        "Predictor" => 2_i64, "Colors" => 3_i64, "BitsPerComponent" => 8_i64,
        "Columns" => px as i64,
    };
    let cases: Vec<(&str, Stream)> = vec![
        (
            "TIFF Predictor 2",
            flate_image_stream(
                &raw,
                px,
                3,
                None,
                dictionary! { "DecodeParms" => tiff_parms },
            ),
        ),
        ("16-bit", {
            let mut s = flate_image_stream(&raw, px, 3, None, dictionary! {});
            s.dict.set("Width", (px / 2) as i64);
            s.dict.set("BitsPerComponent", 16_i64);
            s
        }),
        ("multi-filter chain", {
            let mut s = flate_image_stream(&raw, px, 3, None, dictionary! {});
            let hex: Vec<u8> = s
                .content
                .iter()
                .flat_map(|b| format!("{b:02x}").into_bytes())
                .collect();
            s.set_content(hex);
            s.dict.set(
                "Filter",
                vec![
                    Object::Name(b"ASCIIHexDecode".to_vec()),
                    Object::Name(b"FlateDecode".to_vec()),
                ],
            );
            s
        }),
        ("unknown color space", {
            let mut s = flate_image_stream(&raw, px, 3, None, dictionary! {});
            s.dict.set("ColorSpace", Object::Name(b"Pattern".to_vec()));
            s
        }),
        ("trailing excess data", {
            let mut doubled = raw.clone();
            doubled.extend_from_slice(&raw);
            let mut s = flate_image_stream(&raw, px, 3, None, dictionary! {});
            s.set_content(deflate_level9(&doubled).unwrap());
            s
        }),
        ("parms /Colors mismatch", {
            let mut s = flate_image_stream(&raw, px, 3, Some(1), dictionary! {});
            if let Ok(Object::Dictionary(p)) = s.dict.get_mut(b"DecodeParms") {
                p.set("Colors", 1_i64);
                p.set("Columns", (px * 3) as i64);
            }
            s
        }),
    ];
    for (label, stream) in cases {
        let mut doc = Document::with_version("1.5");
        let job_stream = stream.clone();
        let id = doc.add_object(stream);
        assert!(
            refilter_job(&doc, id, &job_stream, &HashSet::new())
                .and_then(|j| plan_refilter(&j, DeflateBackend::Zlib))
                .is_none(),
            "{label}: must be declined"
        );
        let pdf = wrap_images_pdf(&mut doc, &[(id, px as i64)]);
        // A legacy chain is transcoded to one FlateDecode by its own pass
        // (and the result is then fair game); every other shape must come
        // back byte-identical.
        if label != "multi-filter chain" {
            assert_eq!(
                optimize(&pdf),
                pdf,
                "{label}: file must come back unchanged"
            );
        }
    }
}

#[test]
fn refilter_handles_a_dictless_smask_and_merges_images_it_makes_identical() {
    // Two copies of the same samples, stored under different row
    // filters behind the SAME dict shape (so no dedup pass can merge
    // them up front: their payloads and decoded rows differ), each with
    // an /SMask that has no /ColorSpace of its own.
    let px = 140;
    let raw = smooth_field(px, px, 3);
    let mask = smooth_field(px, px, 1);
    let mut doc = Document::with_version("1.5");
    let mut mask_stream = flate_image_stream(&mask, px, 1, None, dictionary! {});
    mask_stream.dict.remove(b"ColorSpace");
    let mask_id = doc.add_object(mask_stream);
    let a = doc.add_object(flate_image_stream(
        &raw,
        px,
        3,
        Some(1),
        dictionary! { "SMask" => mask_id },
    ));
    let b = doc.add_object(flate_image_stream(
        &raw,
        px,
        3,
        Some(3),
        dictionary! { "SMask" => mask_id },
    ));
    let pdf = wrap_images_pdf(&mut doc, &[(a, px as i64), (b, px as i64)]);

    let once = optimize_with_options(&pdf, rewrite_opts());
    let images = image_samples(&once);
    assert_eq!(images.len(), 2, "one merged base + its mask");
    let (mask_dict, mask_samples) = images
        .iter()
        .find(|(d, _)| d.get(b"ColorSpace").is_err())
        .unwrap();
    assert_eq!(mask_samples, &mask);
    assert!(
        mask_dict.get(b"DecodeParms").is_ok(),
        "the mask is re-filtered too"
    );
    let (_, base_samples) = images
        .iter()
        .find(|(d, _)| d.get(b"SMask").is_ok())
        .unwrap();
    assert_eq!(base_samples, &raw);
    assert_eq!(
        optimize_with_options(&once, rewrite_opts()),
        once,
        "a second pass must be byte-identical"
    );
}

#[test]
fn refilter_under_zopfli_is_never_larger_than_redeflate_alone_and_idempotent() {
    let px = 96;
    let raw = smooth_field(px, px, 3);
    let mut doc = Document::with_version("1.5");
    let id = doc.add_object(flate_image_stream(&raw, px, 3, None, dictionary! {}));
    let pdf = wrap_images_pdf(&mut doc, &[(id, px as i64)]);

    let zopfli = rewrite_opts().with_deflate_backend(DeflateBackend::Zopfli);
    let once = optimize_with_options(&pdf, zopfli);
    assert_eq!(image_samples(&once)[0].1, raw);
    assert_eq!(
        optimize_with_options(&once, zopfli),
        once,
        "zopfli lane idempotent"
    );

    // Per stream: the refiltered payload beats what the re-deflate pass
    // alone would ship (a zopfli re-deflate of the stored plain rows).
    let stored = Document::load_mem(&pdf).unwrap();
    let Object::Stream(s) = stored.get_object(id).unwrap() else {
        panic!()
    };
    let redeflated =
        replan_deflate(&s.content, DeflateBackend::Zopfli).map_or(s.content.len(), |o| o.len());
    let out_doc = Document::load_mem(&once).unwrap();
    let out_len = out_doc
        .objects
        .values()
        .find_map(|o| match o {
            Object::Stream(s) if s.dict.get(b"Width").is_ok() => Some(s.content.len()),
            _ => None,
        })
        .unwrap();
    assert!(
        out_len + PARMS_OVERHEAD < redeflated,
        "{out_len} + parms vs {redeflated}"
    );
}

// -- proofs that catch a bug in one of our own encoders ---------------------

fn image_stream_of(samples: Vec<u8>, filter: &str, px: u32) -> Stream {
    Stream::new(
        dictionary! {
            "Width" => px as i64,
            "Height" => px as i64,
            "ColorSpace" => "DeviceGray",
            "BitsPerComponent" => 8,
            "Filter" => filter,
        },
        samples,
    )
}

#[test]
fn a_requantized_jpeg_that_does_not_decode_back_is_dropped() {
    let img = DynamicImage::ImageLuma8(
        image::GrayImage::from_raw(64, 64, photo_pixels(64, 64, 1)).unwrap(),
    );
    let stream = image_stream_of(encode_jpeg(img, true, 95).unwrap(), "DCTDecode", 64);
    let plan = || plan_dct_requant(&stream, OptimizeOptions::default(), 64, 64);
    assert!(plan().is_some(), "premise: the image is requantized");
    assert!(with_fault("dct", b"not a jpeg", plan).is_none());
}

#[test]
fn a_resampled_mask_that_does_not_inflate_back_is_dropped() {
    let mask = image_stream_of(
        deflate_level9(&photo_pixels(64, 64, 1)).unwrap(),
        "FlateDecode",
        64,
    );
    let doc = Document::with_version("1.5");
    let geometry = PairGeometry {
        px_w: 64,
        px_h: 64,
        target_w: 32,
        target_h: 32,
    };
    let plan = || plan_mask_resample(&doc, &mask, geometry);
    assert!(plan().is_some(), "premise: the mask is resampled");
    let wrong = deflate_level9(b"wrong").unwrap();
    assert!(with_fault("mask", &wrong, plan).is_none());
}

#[test]
fn a_redeflated_stream_that_does_not_inflate_back_is_dropped() {
    use std::io::Write;
    let plain = b"0 0 10 10 re f\n".repeat(100);
    let mut stored = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
    stored.write_all(&plain).unwrap();
    let stored = stored.finish().unwrap();
    let plan = || replan_deflate(&stored, DeflateBackend::Zlib);
    assert!(plan().is_some(), "premise: the stream is re-deflated");
    let wrong = deflate_level9(b"wrong").unwrap();
    assert!(with_fault("redeflate", &wrong, plan).is_none());
}

/// The wrong bytes carry the same numbers, so only comparing the operators
/// can tell.
#[test]
fn minified_content_that_reads_back_differently_is_dropped() {
    let content = b"0.000 0.000 10.000 10.000 re   f";
    let plan = || replan_content(content, content.len(), 1000, false, DeflateBackend::Zlib);
    assert!(plan().is_some(), "premise: the content is minified");
    assert!(with_fault("minify", b"0 0 10 10 re\nS", plan).is_none());
}

// -- never larger, and worth doing ------------------------------------------

/// Already compact text has nothing to gain, whatever its stored size.
#[test]
fn content_that_minifying_does_not_shorten_is_left_alone() {
    let content = b"0 0 10 10 re\nf";
    assert!(replan_content(content, content.len(), 1000, false, DeflateBackend::Zlib).is_none());
}

/// Resampling this banner destroys its repetition, so the smaller image
/// takes more bytes than the original.
#[test]
fn a_downsample_that_grows_the_image_is_not_planned() {
    let raw = periodic_banner_pixels(400);
    let doc = Document::load_mem(&build_pdf_flate_raw(&raw, 400, 140, 3)).unwrap();
    let (&id, stream) = doc
        .objects
        .iter()
        .find_map(|(id, o)| {
            let s = o.as_stream().ok()?;
            s.dict.has(b"Width").then_some((id, s))
        })
        .unwrap();
    let (resampled, _) = plan_flate(&doc, stream, 400, 400, 253, 253, None).unwrap();
    assert!(resampled.len() >= stream.content.len(), "premise");
    assert!(plan_replacement(&doc, id, (140.0, 140.0), OptimizeOptions::default()).is_none());
}

/// The same JPEG candidate against two stored sizes: it is taken when it saves
/// more than a twentieth and declined when it saves less.
#[test]
fn a_photo_is_not_converted_to_jpeg_to_save_under_five_percent() {
    let raw = checkerboard_pixels(128, 2, 3);
    let pdf = build_pdf_flate_raw(&raw, 128, 128, 3);
    let doc = Document::load_mem(&pdf).unwrap();
    let mut stream = doc
        .objects
        .values()
        .find_map(|o| o.as_stream().ok().filter(|s| s.dict.has(b"Width")))
        .unwrap()
        .clone();
    let options = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let jpeg = plan_flate_to_jpeg(&doc, &stream, options, 128, 128, 128, 128)
        .expect("premise: a candidate")
        .len();
    assert!(stream.content.len() < jpeg, "premise: room to pad");
    for (stored, converted) in [(jpeg * 110 / 100, true), (jpeg * 103 / 100, false)] {
        // Bytes after the end of the zlib stream are not read.
        stream.content.resize(stored, 0);
        let plan = plan_flate_lossy_requant_replacement(&doc, &stream, options, (1, 0), 128, 128);
        assert_eq!(plan.is_some(), converted, "{jpeg} of {stored}");
    }
}

#[test]
fn a_jpeg2000_image_is_not_converted_to_save_under_five_percent() {
    // A plain gradient, which JPEG 2000 stores smaller than JPEG does.
    let pixels: Vec<u8> = (0..128 * 128_u32)
        .map(|i| (i % 128 + i / 128) as u8)
        .collect();
    let encode_options = dicom_toolkit_jpeg2000::EncodeOptions::default();
    let mut jpx =
        dicom_toolkit_jpeg2000::encode(&pixels, 128, 128, 1, 8, false, &encode_options).unwrap();
    // This encoder overstates the coding style segment by a byte, which the
    // price check does not accept.
    let cod = find_sub(&jpx, &[0xFF, 0x52, 0x00, 0x0D], 0).unwrap();
    jpx[cod + 3] = 0x0C;
    let img = DynamicImage::ImageLuma8(image::GrayImage::from_raw(128, 128, pixels).unwrap());
    let options = OptimizeOptions::default().with_allow_lossy_reencode(true);
    let jpeg = encode_jpeg(img, true, options.jpeg_quality).unwrap().len();
    assert!(jpx.len() < jpeg, "premise: room to pad");
    for (stored, converted) in [(jpeg * 110 / 100, true), (jpeg * 103 / 100, false)] {
        // Bytes after the end of the codestream are not read.
        let mut payload = jpx.clone();
        payload.resize(stored, 0);
        let mut doc = Document::with_version("1.6");
        doc.add_object(Stream::new(
            dictionary! { "Subtype" => "Image", "Filter" => "JPXDecode" },
            payload,
        ));
        let planned = !plan_jpx_conversions(&doc, options).is_empty();
        assert_eq!(planned, converted, "{jpeg} of {stored}");
        // Not when the image holds its own transparency.
        for obj in doc.objects.values_mut() {
            obj.as_stream_mut().unwrap().dict.set("SMaskInData", 1);
        }
        assert!(plan_jpx_conversions(&doc, options).is_empty());
    }
}

/// A comment full of scan markers prices an ordinary JPEG as one with too
/// many scans. libjpeg would decode it, so the price check has to say no.
#[test]
fn a_jpeg_with_too_many_scan_markers_is_not_decoded() {
    let img = DynamicImage::ImageLuma8(image::GrayImage::from_raw(16, 16, vec![128; 256]).unwrap());
    let jpeg = encode_jpeg(img, true, 80).unwrap();
    assert!(decode_jpeg(&jpeg, 16, 16).is_some());
    let markers = [0xFF, 0xDA].repeat(200);
    let length = (markers.len() as u16 + 2).to_be_bytes();
    let crafted = [&jpeg[..2], &[0xFF, 0xFE], &length, &markers, &jpeg[2..]].concat();
    assert!(decode_jpeg(&crafted, 16, 16).is_none());
}

#[test]
fn presets_order_by_size_and_quality() {
    // A photo and a chart stored at 288 DPI on the page.
    let photo = build_pdf_flate_raw(&photo_pixels(800, 800, 3), 800, 200, 3);
    let chart = build_pdf_flate_raw(&chart_pixels(400, 400), 400, 100, 3);
    let run = |pdf: &[u8], preset| {
        let options = OptimizeOptions::preset(preset);
        let out = optimize_with_options(pdf, options);
        assert_eq!(optimize_with_options(&out, options), out, "{preset:?}");
        out
    };
    let email = run(&photo, crate::Preset::Email);
    let default = optimize(&photo);
    let full = run(&photo, crate::Preset::FullQuality);
    assert!(email.len() < default.len() && default.len() < full.len());
    assert_eq!(image_dims(&email).0, 306, "110 DPI over 200 points");
    assert_eq!(image_dims(&full).0, 800);
    assert_eq!(image_dims(&run(&photo, crate::Preset::Print)).0, 800);
    // The chart keeps its lettering even in the smallest preset.
    assert_eq!(image_dims(&run(&chart, crate::Preset::Email)).0, 271);
}

/// The chart test looks at the colors of a palette image. They must not be
/// stored in place of its indices.
#[test]
fn a_chart_with_a_palette_and_no_mask_is_left_alone() {
    let gray: Vec<u8> = (0..=255u8).flat_map(|v| [v; 3]).collect();
    // One byte per pixel: read as gray it is a chart, and so is what the
    // palette makes of it.
    let indices: Vec<u8> = chart_pixels(400, 400).chunks(3).map(|px| px[0]).collect();
    let mut doc = Document::with_version("1.5");
    let mut image = Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Image", "Width" => 400, "Height" => 400,
            "BitsPerComponent" => 8,
            "ColorSpace" => vec![
                "Indexed".into(), "DeviceRGB".into(), 255.into(),
                Object::String(gray, lopdf::StringFormat::Hexadecimal),
            ],
        },
        indices.clone(),
    );
    image.compress().unwrap();
    let dict = image.dict.clone();
    let id = doc.add_object(image);
    let Object::Stream(stream) = &doc.objects[&id] else {
        unreachable!()
    };
    let class = classify_filter(&doc, dict.get(b"Filter").unwrap());
    let (figure, decoded) = image_is_figure_like(&doc, stream, &class, 400, 400);
    assert!(figure, "premise: a chart");
    assert!(decoded.is_none());
    let pdf = wrap_image_pdf(&mut doc, id, 100);
    assert_eq!(image_dims(&optimize(&pdf)), (400, 400));
}

/// A scan of print: words of dark strokes in lines on slightly noisy paper.
/// `scale` is the scan resolution in units of 150 DPI.
fn text_page_pixels(px_w: u32, px_h: u32, scale: u32) -> Vec<u8> {
    let mut state = 0x9E37_79B9_u32;
    let mut out = Vec::with_capacity((px_w * px_h) as usize);
    for y in 0..px_h {
        for x in 0..px_w {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let (cx, cy) = (x / scale, y / scale);
            let line = cy % 20 < 11;
            let word = cx % 37 < 31;
            // Uprights, and crossbars that differ from letter to letter.
            let letter = (cx / 6 + cy / 20 * 7) % 5;
            let stroke = cx % 6 < 2 || (cx % 6 < 4 && cy % 20 == letter * 2);
            let ink = line && word && stroke;
            let tone = if ink { 50 } else { 225 };
            out.push((tone + (state >> 29)) as u8);
        }
    }
    out
}

/// A gray JPEG drawn `w_pts` wide on the page.
fn gray_jpeg_pdf(pixels: &[u8], px_w: u32, px_h: u32, w_pts: i64, quality: u8) -> Vec<u8> {
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
        .encode(pixels, px_w, px_h, image::ExtendedColorType::L8)
        .unwrap();
    let mut doc = Document::with_version("1.5");
    let id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Image",
            "Width" => px_w as i64, "Height" => px_h as i64,
            "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8,
            "Filter" => "DCTDecode",
        },
        jpeg,
    ));
    wrap_image_pdf(&mut doc, id, w_pts)
}

#[test]
fn scanned_text_pages_keep_their_small_print() {
    // 1500 px on 360 points: a page scanned at 300 DPI.
    let page = text_page_pixels(1500, 1500, 2);
    let pdf = gray_jpeg_pdf(&page, 1500, 1500, 360, 85);
    let default = OptimizeOptions::default();
    let email = OptimizeOptions::preset(crate::Preset::Email);
    for options in [default, email] {
        let out = optimize_with_options(&pdf, options);
        assert_eq!(image_dims(&out), (750, 750), "150 DPI");
        assert_eq!(optimize_with_options(&out, options), out, "and stay there");
    }
    let off = |options: OptimizeOptions| image_dims(&optimize_with_options(&pdf, options));
    assert_eq!(off(default.with_text_dpi(0.0)), (650, 650));
    assert_eq!(off(email.with_text_dpi(0.0)), (550, 550));
    // Not a target below the ordinary one.
    assert_eq!(off(default.with_target_dpi(200.0)), (1000, 1000));

    // Quality 70 in place of the default 78, but a higher one asked for holds.
    let size = |quality| optimize_with_options(&pdf, default.with_jpeg_quality(quality)).len();
    assert_eq!(size(78), size(70));
    assert!(size(60) < size(70) && size(70) < size(90));
}

#[test]
fn only_whole_pages_of_text_get_the_text_target() {
    let default = OptimizeOptions::default();
    // The same print, 4 inches wide: a clipping or a screenshot.
    let page = text_page_pixels(1200, 1200, 2);
    let pdf = gray_jpeg_pdf(&page, 1200, 1200, 288, 85);
    assert_eq!(image_dims(&optimize(&pdf)), (520, 520));
    // A photograph the size of a page, also when it was scanned at exactly the
    // text target.
    for px in [1500, 750] {
        let photo = gray_jpeg_pdf(&photo_pixels(px, px, 1), px, px, 360, 85);
        let without = optimize_with_options(&photo, default.with_text_dpi(0.0));
        assert_eq!(optimize(&photo), without);
        assert_eq!(image_dims(&without), (650, 650));
    }
}
