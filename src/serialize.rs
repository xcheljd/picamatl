//! Document serialization: the two save paths and their post-passes.
//!
//! `save_document` is the single exit every optimized document takes. The
//! classic path is lopdf's own writer; the packed path adds PDF 1.5 object
//! streams and a binary xref stream. Both finish with byte-level post-passes
//! (xref-stream deflate, `ObjStm` zopfli re-compression, real-literal splicing)
//! that each re-parse their own output before returning it.

use lopdf::xref::XrefType;
use lopdf::{Document, Object};

use crate::deflate::{
    deflate_backend, deflate_zopfli, inflate_capped, png_defilter, png_filter, PNG_UP,
};
use crate::{DeflateBackend, OptimizeOptions, MAX_REDEFLATE_BYTES};

/// Serialize the document, optionally using PDF 1.5 object-stream packing when
/// `options.pack_object_streams` is true. The packed path produces smaller
/// output for object-heavy documents but is more complex; the classic path is
/// the always-available fallback and matches what lopdf ships.
///
/// `pdfa1` (the run's `fonts::pdfa1_kept` decision: the output keeps a
/// PDF/A-1 claim) forces the classic path AND a classic cross-reference
/// table, whatever `pack_object_streams` says and whatever xref form the
/// input used: ISO 19005-1 6.1.4 forbids cross-reference streams, and
/// object streams cannot exist without one. lopdf's plain save otherwise
/// keeps the input's xref form, so a PDF/A-1-labelled input that arrived
/// with an xref stream would keep it. The post-passes below are no-ops on
/// such output (no `ObjStm` to re-zopfli, no xref stream to deflate).
pub(crate) fn save_document(
    doc: &mut Document,
    options: OptimizeOptions,
    pdfa1: bool,
    handler_floor: Option<(u32, u32)>,
) -> Result<Vec<u8>, lopdf::Error> {
    let packed = options.pack_object_streams && !pdfa1;
    if pdfa1 {
        doc.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
    }
    let xref_stream = packed
        || matches!(
            doc.reference_table.cross_reference_type,
            XrefType::CrossReferenceStream
        );
    raise_header_to_feature_floor(doc, xref_stream, handler_floor);
    let out = if packed {
        pack_and_save(doc)?
    } else {
        if matches!(
            doc.reference_table.cross_reference_type,
            XrefType::CrossReferenceTable
        ) {
            strip_xref_stream_keys_from_classic_trailer(doc);
        }
        let mut out: Vec<u8> = Vec::new();
        doc.save_to(&mut out)?;
        out
    };
    // The zopfli backend can re-deflate the ObjStm the writer just emitted
    // (lopdf deflates it internally at zlib level 9, out of reach of the
    // final re-deflate pass). Must run BEFORE the xref compression below:
    // the patch reads and rewrites the still-uncompressed xref rows.
    let out = if options.deflate_backend == DeflateBackend::Zopfli {
        rezopfli_objstm(out)
    } else {
        out
    };
    // Both save paths emit an uncompressed cross-reference stream; deflate it
    // (PNG-Up-predicted when that is smaller). Strictly LAST: `rezopfli_objstm`
    // above rewrites raw xref rows in place and declines any xref stream that
    // already carries a `/Filter`, so it may never see the compressed or
    // predicted form.
    Ok(compress_xref_stream(out, options.deflate_backend))
}

/// Raise `doc.version` (the `%PDF-x.y` header lopdf writes) to the lowest
/// version that covers every feature the document about to be written uses.
/// The one place picamatl sets the header; it never lowers it and never
/// touches the catalog `/Version`.
///
/// Derived from what is in the output, not from which pass ran: it reads
/// the objects the writer is about to emit, plus the cross-reference form
/// the chosen save path writes (`xref_stream`: the packed path always, the
/// classic path when the kept form is a stream). Minimum versions, from the
/// "(PDF 1.x)" annotations of ISO 32000-1:2008:
///
/// - `/FlateDecode` 1.2, `/JBIG2Decode` 1.4, `/JPXDecode` 1.5, `/Crypt` 1.5
///   (Table 6; the other standard filters carry no annotation, so 1.0).
/// - `/FontFile2` 1.1 and `/FontFile3` 1.2 (Table 122); a `/FontFile3`
///   program's `/Subtype` `/Type1C` 1.2, `/CIDFontType0C` 1.3, `/OpenType`
///   1.6 (Tables 126 and 127).
/// - Object streams (7.5.7) and cross-reference streams (7.5.8) 1.5.
///
/// The set is the encoding-level features picamatl writes (Flate, JBIG2,
/// Type1C, object and xref streams) plus their siblings of the same kind.
/// Document-level features an input can carry under too old a header
/// (a catalog `/Metadata` stream, 1.4, under `%PDF-1.3`) are not counted:
/// picamatl never adds one.
///
/// lopdf raises the header to 1.5 on its own when it writes a stream xref,
/// but by plain string comparison; doing it here first keeps every rule in
/// one place. (That string comparison still runs after this, so a
/// non-standard two-digit minor such as `1.10` comes out as `1.5` on an
/// xref-stream save, as it did before.) A version string that is not
/// `<digits>.<digits>` is left as it is: there is no number to compare, so
/// nothing can be shown too low.
/// A PDF/A-1 document (classic table, no object streams) can reach at most
/// 1.4 here unless the input already carried a PDF 1.5+ feature PDF/A-1
/// forbids.
fn raise_header_to_feature_floor(
    doc: &mut Document,
    xref_stream: bool,
    handler_floor: Option<(u32, u32)>,
) {
    let Some(declared) = parse_version(&doc.version) else {
        return;
    };
    let floor = feature_floor(doc, xref_stream).max(handler_floor.unwrap_or((1, 0)));
    if floor > declared {
        doc.version = format!("{}.{}", floor.0, floor.1);
    }
}

/// `"<major>.<minor>"` as numbers; `None` for anything else.
fn parse_version(v: &str) -> Option<(u32, u32)> {
    let (major, minor) = v.split_once('.')?;
    let num = |s: &str| {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            None
        } else {
            s.parse::<u32>().ok()
        }
    };
    Some((num(major)?, num(minor)?))
}

/// The highest minimum version among the features `doc` uses (see
/// [`raise_header_to_feature_floor`]); `(1, 0)` when it uses none.
///
/// One pass over the top-level objects, skipping the three kinds the writer
/// regenerates or drops (`/ObjStm`, `/XRef`, `/Linearized`, lopdf's
/// `is_regenerated_on_save`), so a feature only the input's own layout had
/// is not counted. Font descriptors are indirect objects (Tables 111, 112
/// and 117 require an indirect `/FontDescriptor`), so their keys are read at
/// the top level; a filter given as an indirect reference is followed once.
fn feature_floor(doc: &Document, xref_stream: bool) -> (u32, u32) {
    let mut floor = (1, 0);
    if xref_stream {
        floor = (1, 5);
    }
    let filter_version = |name: &[u8]| match name {
        b"FlateDecode" | b"Fl" => (1, 2),
        b"JBIG2Decode" => (1, 4),
        b"JPXDecode" | b"Crypt" => (1, 5),
        _ => (1, 0),
    };
    fn resolve<'a>(doc: &'a Document, o: &'a Object) -> &'a Object {
        match o {
            Object::Reference(id) => doc.get_object(*id).unwrap_or(o),
            _ => o,
        }
    }
    for object in doc.objects.values() {
        let dict = match object {
            Object::Stream(stream) => &stream.dict,
            Object::Dictionary(dict) => dict,
            _ => continue,
        };
        if matches!(dict.get(b"Type"), Ok(Object::Name(n))
            if n == b"ObjStm" || n == b"XRef" || n == b"Linearized")
        {
            continue;
        }
        if dict.get(b"FontFile2").is_ok() {
            floor = floor.max((1, 1));
        }
        if dict.get(b"FontFile3").is_ok() {
            floor = floor.max((1, 2));
        }
        let Object::Stream(stream) = object else {
            continue;
        };
        if let Ok(filter) = stream.dict.get(b"Filter") {
            match resolve(doc, filter) {
                Object::Name(name) => floor = floor.max(filter_version(name)),
                Object::Array(names) => {
                    for name in names {
                        if let Object::Name(name) = resolve(doc, name) {
                            floor = floor.max(filter_version(name));
                        }
                    }
                }
                _ => {}
            }
        }
        if let Ok(Object::Name(subtype)) = stream.dict.get(b"Subtype") {
            floor = floor.max(match subtype.as_slice() {
                b"Type1C" => (1, 2),
                b"CIDFontType0C" => (1, 3),
                b"OpenType" => (1, 6),
                _ => (1, 0),
            });
        }
    }
    floor
}

/// Drop the keys only a cross-reference STREAM dictionary has (`/Type /XRef`,
/// `/W`, `/Index`) from a trailer that is about to be written as a classic
/// `trailer` dictionary.
///
/// `doc.trailer` is seeded from the input's last trailer or xref-stream
/// dictionary. lopdf's stream writer overwrites these three keys, but its
/// classic writer sets only `/Size` and copies the rest, so they would reach
/// the output describing a stream that does not exist. Two inputs hit this:
/// a PDF/A-1 file that arrived with an xref stream (the table is forced), and
/// a file that ends in a classic table whose trailer nonetheless carries a
/// stream key set — `corpus/adobe-spec.pdf` (Distiller 8.1.0) ships
/// `/Type/XRef/W[1 3 1]/Index[124332 848]` there, and with
/// `--no-pack-object-streams` main wrote all three into its output, the
/// `/Index` naming object numbers past the output's `/Size`.
///
/// `/Type` goes only when it says `/XRef`; nothing else is a stream key.
/// The keys every xref form can inherit (`/Prev`, `/XRefStm`, the stream
/// keys) are `strip_stale_xref_trailer_keys`'s job, which runs first.
fn strip_xref_stream_keys_from_classic_trailer(doc: &mut Document) {
    if matches!(doc.trailer.get(b"Type"), Ok(Object::Name(n)) if n == b"XRef") {
        doc.trailer.remove(b"Type");
    }
    doc.trailer.remove(b"W");
    doc.trailer.remove(b"Index");
}

/// Deflate the cross-reference stream of a just-serialized document.
///
/// lopdf writes it unfiltered (`XRefStreamFilter::None` in
/// `writer.rs::write_cross_reference_stream`) — its one `SaveOptions` knob
/// there, `ascii`, picks ASCIIHexDecode, never Flate — and
/// `doc.compress()` cannot reach the object because it does not
/// exist in `Document::objects`: the writer synthesizes it during save, after
/// every document-level pass has run. So picamatl's output shipped a raw
/// 7-bytes-per-entry xref stream (17,479 B on the 2,497-object NASA reference,
/// where Ghostscript spends 5,375 B).
///
/// Two candidates are built from the same raw rows: plain deflate, and deflate
/// over PNG Up-filtered rows declared as `/DecodeParms<</Columns <W sum>
/// /Predictor 12>>`. The predicted one ships only when strictly smaller; both
/// are decoded back to the exact raw rows first.
///
/// Patching the saved bytes is sound *because it is the last object in the
/// file*: `startxref` points at its start offset, and its own xref entry
/// records that same start offset, so rewriting only its dictionary and
/// payload moves no offset that anything records. Nothing before `xref_start`
/// is touched.
///
/// Fail-safe: every structural assumption is checked against the bytes actually
/// present (object header, `>>stream`, the declared `/Length`, the closing
/// `endstream`, and a full inflate-back of the new payload). Any mismatch —
/// including a classic cross-reference *table*, which has nothing to compress —
/// returns the input unchanged.
pub(crate) fn compress_xref_stream(out: Vec<u8>, backend: DeflateBackend) -> Vec<u8> {
    match try_compress_xref_stream(&out, backend) {
        Some(patched) => patched,
        None => out,
    }
}

fn try_compress_xref_stream(out: &[u8], backend: DeflateBackend) -> Option<Vec<u8>> {
    // `\nstartxref\n<offset>\n%%EOF` is the last thing the writer emits.
    let sx = out.windows(9).rposition(|w| w == b"startxref")?;
    let mut p = sx + 9;
    while out.get(p).is_some_and(|b| b.is_ascii_whitespace()) {
        p += 1;
    }
    let digits = p;
    while out.get(p).is_some_and(|b| b.is_ascii_digit()) {
        p += 1;
    }
    let xref_start: usize = std::str::from_utf8(out.get(digits..p)?)
        .ok()?
        .parse()
        .ok()?;
    if xref_start >= sx {
        return None;
    }

    // "<id> <gen> obj\n<<" — exactly what Writer::write_indirect_object emits
    // ahead of a stream object. Anything else (notably a `xref` table keyword)
    // means there is no xref stream here.
    let mut q = skip_ascii_digits(out, xref_start)?;
    if out.get(q) != Some(&b' ') {
        return None;
    }
    q = skip_ascii_digits(out, q + 1)?;
    if out.get(q..q + 5)? != b" obj\n" {
        return None;
    }
    let dict_start = q + 5;
    if out.get(dict_start..dict_start + 2)? != b"<<" {
        return None;
    }

    // Writer::write_stream emits the dictionary and then `stream\n` with no
    // separator, so the dictionary ends at the first `>>stream\n`.
    let dict_end = find_sub(out, b">>stream\n", dict_start)? + 2;
    let content_start = dict_end + b"stream\n".len();
    let dict = out.get(dict_start..dict_end)?;
    // A `/DecodeParms` already in the dictionary would be read as describing
    // the payload this patch is about to install — it does not (this patch
    // writes its own, or none), so decline rather than emit a dictionary that
    // lies about its own stream.
    if find_sub(dict, b"/Type/XRef", 0).is_none()
        || find_sub(dict, b"/Filter", 0).is_some()
        || find_sub(dict, b"/DecodeParms", 0).is_some()
    {
        return None;
    }

    // `/Length <n>`: names are written unescaped and integer values get exactly
    // one leading space, so the trailing space also rules out `/Length1`.
    let len_key = find_sub(dict, b"/Length ", 0)?;
    let val_start = len_key + b"/Length ".len();
    let val_end = skip_ascii_digits(dict, val_start)?;
    let content_len: usize = std::str::from_utf8(dict.get(val_start..val_end)?)
        .ok()?
        .parse()
        .ok()?;

    // Cross-check the declared length against the real framing before touching
    // anything: if `endstream` is not exactly there, this is not the object we
    // think it is.
    let content = out.get(content_start..content_start.checked_add(content_len)?)?;
    if !out
        .get(content_start + content_len..)?
        .starts_with(b"\nendstream")
    {
        return None;
    }

    let deflated = deflate_backend(content, backend)?;
    #[cfg(test)]
    let deflated = crate::tests::faulty("xref", deflated);
    if deflated.len() >= content.len() {
        return None; // never-larger, per the crate contract
    }
    if inflate_capped(&deflated, content.len())?.as_slice() != content {
        return None;
    }

    let patch_with = |payload: &[u8], decode_parms: &[u8]| {
        let mut patched = Vec::with_capacity(out.len());
        patched.extend_from_slice(&out[..dict_start + len_key]);
        patched.extend_from_slice(decode_parms);
        patched.extend_from_slice(b"/Filter/FlateDecode/Length ");
        patched.extend_from_slice(payload.len().to_string().as_bytes());
        patched.extend_from_slice(&out[dict_start + val_end..content_start]);
        patched.extend_from_slice(payload);
        patched.extend_from_slice(&out[content_start + content_len..]);
        patched
    };
    let plain = patch_with(&deflated, b"");

    // The PNG-Up-predicted candidate. Consecutive rows differ only in their
    // low offset bytes (type 1) or a +1 index (type 2), so Up turns the table
    // into long zero runs. It ships only when the WHOLE patched file is
    // strictly smaller than the plain one — its `/DecodeParms` entry costs
    // ~40 B of dictionary, which a short table's payload saving can miss.
    match predicted_xref_payload(dict, content, backend) {
        Some((payload, parms)) => {
            let predicted = patch_with(&payload, &parms);
            Some(if predicted.len() < plain.len() {
                predicted
            } else {
                plain
            })
        }
        None => Some(plain),
    }
}

/// Deflate the raw xref rows under PNG Up prediction (`/Predictor 12`, one
/// filter-tag byte per row) and return the payload together with the exact
/// `/DecodeParms` entry that describes it.
///
/// The row width comes from the dictionary's own `/W` and must tile the
/// payload exactly; the candidate is decoded back (inflate, then the crate's
/// spec-correct PNG defilter, not lopdf's) and must reproduce `content`
/// byte-for-byte. Any doubt returns `None` and the plain deflate ships.
fn predicted_xref_payload(
    dict: &[u8],
    content: &[u8],
    backend: DeflateBackend,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let widths = parse_int_array(dict, b"/W[")?;
    if widths.len() != 3 || widths.iter().any(|&w| w > 8) {
        return None;
    }
    let row: usize = widths.iter().sum();
    if row == 0 || content.is_empty() || !content.len().is_multiple_of(row) {
        return None;
    }
    let filtered = png_filter(content, row, 1, PNG_UP);
    if filtered.len() != content.len() + content.len() / row {
        return None;
    }
    let payload = deflate_backend(&filtered, backend)?;
    let inflated = inflate_capped(&payload, filtered.len())?;
    if png_defilter(&inflated, 1, row)?.as_slice() != content {
        return None;
    }
    let parms = format!("/DecodeParms<</Columns {row}/Predictor 12>>").into_bytes();
    Some((payload, parms))
}

/// Re-deflate every just-written `ObjStm` payload with zopfli.
///
/// lopdf's writer deflates the object stream itself (zlib level 9) during
/// `save_with_options`, after every document-level pass has run, so the final
/// re-deflate pass never sees it. On the NASA reference the payload is
/// dictionary-heavy text that zopfli encodes 22% smaller (41,322 → 32,148 B).
///
/// Patching the saved bytes is sound because everything the shrink
/// invalidates is rewritten in the same patch: the ObjStm's `/Length`, the
/// type-1 offsets in the (still uncompressed) cross-reference stream for
/// every object that starts after the ObjStm, and the `startxref` offset.
/// Type-2 entries are (stream id, index) pairs — no byte offsets — and the
/// payload inflates back byte-identically, so `/N`/`/First` still hold.
///
/// Fail-safe: every structural assumption is checked against the bytes
/// actually present, the new payload must be strictly smaller AND inflate
/// back byte-identically, no xref offset may point inside the patched
/// region, and the patched file must re-parse with lopdf (which walks every
/// rewritten offset). Any doubt returns the input unchanged.
fn rezopfli_objstm(out: Vec<u8>) -> Vec<u8> {
    // Files above `max_objects_per_stream` objects get several ObjStms, so patch
    // every one of them. Strictly last-to-first: a patch only ever shifts bytes
    // *after* the stream it rewrites, so the tag positions of the streams still
    // to come — all of which sit earlier — stay valid in the patched buffer.
    // Each patch is independently validated and re-parsed, so a stream that
    // declines simply stays zlib without affecting the others.
    let tag = b"/Type/ObjStm";
    let mut tags = Vec::new();
    let mut from = 0;
    while let Some(at) = find_sub(&out, tag, from) {
        tags.push(at);
        from = at + tag.len();
    }
    let mut cur = out;
    for &tag_at in tags.iter().rev() {
        if let Some(patched) = try_rezopfli_objstm(&cur, tag_at) {
            cur = patched;
        }
    }
    cur
}

/// Re-deflate the single `ObjStm` whose `/Type/ObjStm` token sits at `tag_at`.
fn try_rezopfli_objstm(out: &[u8], tag_at: usize) -> Option<Vec<u8>> {
    // "<id> <gen> obj\n<<" — the dict opens right after the object header,
    // and the /Type/ObjStm entry must sit inside THIS dict.
    let hdr = rfind_sub(out, b" obj\n<<", tag_at)?;
    let dict_start = hdr + b" obj\n".len();
    let obj_start = {
        // Walk back over "<id> <gen>": generation digits, one space, id digits.
        let mut i = hdr;
        while i > 0 && out[i - 1].is_ascii_digit() {
            i -= 1;
        }
        let gen_start = i;
        if gen_start == hdr || i == 0 || out[i - 1] != b' ' {
            return None;
        }
        i -= 1;
        let id_end = i;
        while i > 0 && out[i - 1].is_ascii_digit() {
            i -= 1;
        }
        if i == id_end {
            return None;
        }
        i
    };
    let dict_end = find_sub(out, b">>stream\n", dict_start)? + 2;
    if tag_at >= dict_end {
        return None;
    }
    let dict = out.get(dict_start..dict_end)?;
    // Plain Flate with no predictor: exactly what lopdf's writer emits.
    if find_sub(dict, b"/Filter/FlateDecode", 0).is_none()
        || find_sub(dict, b"/DecodeParms", 0).is_some()
    {
        return None;
    }
    let content_start = dict_end + b"stream\n".len();
    let len_key = find_sub(dict, b"/Length ", 0)?;
    let val_start = len_key + b"/Length ".len();
    let val_end = skip_ascii_digits(dict, val_start)?;
    let content_len: usize = std::str::from_utf8(dict.get(val_start..val_end)?)
        .ok()?
        .parse()
        .ok()?;
    let content = out.get(content_start..content_start.checked_add(content_len)?)?;
    let content_end = content_start + content_len;
    if !out.get(content_end..)?.starts_with(b"\nendstream") {
        return None;
    }

    // The rewrite itself, guarded like every other deflate in the crate.
    let plain = inflate_capped(content, MAX_REDEFLATE_BYTES)?;
    let new_content = deflate_zopfli(&plain)?;
    if new_content.len() >= content.len() {
        return None;
    }
    if inflate_capped(&new_content, plain.len())?.as_slice() != plain.as_slice() {
        return None;
    }
    let new_digits = new_content.len().to_string();
    // Both terms shrink or hold: the payload is strictly smaller and its
    // /Length value therefore never gains digits.
    let delta = (content.len() - new_content.len()) + (val_end - val_start - new_digits.len());

    // Locate the (still uncompressed) cross-reference stream via startxref.
    // It must live after the ObjStm — the patch shifts everything past the
    // patched region. lopdf's writer always emits it last.
    let sx = out.windows(9).rposition(|w| w == b"startxref")?;
    let mut p = sx + 9;
    while out.get(p).is_some_and(|b| b.is_ascii_whitespace()) {
        p += 1;
    }
    let sx_digits = p;
    let sx_end = skip_ascii_digits(out, sx_digits)?;
    let xref_start: usize = std::str::from_utf8(out.get(sx_digits..sx_end)?)
        .ok()?
        .parse()
        .ok()?;
    if xref_start <= content_end || xref_start >= sx {
        return None;
    }
    let mut q = skip_ascii_digits(out, xref_start)?;
    if out.get(q) != Some(&b' ') {
        return None;
    }
    q = skip_ascii_digits(out, q + 1)?;
    if out.get(q..q + 5)? != b" obj\n" {
        return None;
    }
    let xdict_start = q + 5;
    if out.get(xdict_start..xdict_start + 2)? != b"<<" {
        return None;
    }
    let xdict_end = find_sub(out, b">>stream\n", xdict_start)? + 2;
    let xdict = out.get(xdict_start..xdict_end)?;
    if find_sub(xdict, b"/Type/XRef", 0).is_none() || find_sub(xdict, b"/Filter", 0).is_some() {
        return None;
    }
    let xcontent_start = xdict_end + b"stream\n".len();
    let xlen_key = find_sub(xdict, b"/Length ", 0)?;
    let xval_start = xlen_key + b"/Length ".len();
    let xval_end = skip_ascii_digits(xdict, xval_start)?;
    let xcontent_len: usize = std::str::from_utf8(xdict.get(xval_start..xval_end)?)
        .ok()?
        .parse()
        .ok()?;
    let xcontent = out.get(xcontent_start..xcontent_start.checked_add(xcontent_len)?)?;
    let xcontent_end = xcontent_start + xcontent_len;
    if !out.get(xcontent_end..)?.starts_with(b"\nendstream") {
        return None;
    }

    // /W[1 n 2]-style row layout: a 1-byte type field is what lopdf writes,
    // and required here to tell offset rows (type 1) from the rest.
    let w = parse_int_array(xdict, b"/W[")?;
    let [w0, w1, w2] = w.as_slice() else {
        return None;
    };
    if *w0 != 1 || *w1 == 0 || *w1 > 8 {
        return None;
    }
    let row = w0 + w1 + w2;
    if row == 0 || xcontent.len() % row != 0 {
        return None;
    }

    // Rewrite the type-1 offsets. An offset at or before the ObjStm header is
    // untouched; one past the patched region shifts back by `delta`; one
    // INSIDE the ObjStm object means the file is not shaped the way this
    // patch assumes, so hand it back untouched.
    let mut new_xcontent = xcontent.to_vec();
    for chunk in new_xcontent.chunks_mut(row) {
        if chunk[0] != 1 {
            continue;
        }
        let mut off: u64 = 0;
        for &b in &chunk[*w0..w0 + w1] {
            off = (off << 8) | u64::from(b);
        }
        let off = usize::try_from(off).ok()?;
        if off <= obj_start {
            continue;
        }
        if off < content_end {
            return None;
        }
        let mut v = (off - delta) as u64;
        for b in chunk[*w0..w0 + w1].iter_mut().rev() {
            *b = (v & 0xff) as u8;
            v >>= 8;
        }
        if v != 0 {
            return None;
        }
    }

    let mut patched = Vec::with_capacity(out.len() - delta);
    patched.extend_from_slice(&out[..dict_start + val_start]);
    patched.extend_from_slice(new_digits.as_bytes());
    patched.extend_from_slice(&out[dict_start + val_end..content_start]);
    patched.extend_from_slice(&new_content);
    patched.extend_from_slice(&out[content_end..xcontent_start]);
    patched.extend_from_slice(&new_xcontent);
    patched.extend_from_slice(&out[xcontent_end..sx_digits]);
    patched.extend_from_slice((xref_start - delta).to_string().as_bytes());
    patched.extend_from_slice(&out[sx_end..]);

    // Final proof: lopdf must re-parse the patched file, which walks every
    // rewritten offset and re-reads every packed object out of the new
    // payload. Anything short of a full parse means no patch.
    Document::load_mem(&patched).ok()?;
    Some(patched)
}

/// Last index of `needle` in `haystack` strictly before `before`.
fn rfind_sub(haystack: &[u8], needle: &[u8], before: usize) -> Option<usize> {
    haystack
        .get(..before)?
        .windows(needle.len())
        .rposition(|w| w == needle)
}

/// Parse `key[int int ...]` out of a dictionary's bytes (lopdf's writer emits
/// integer arrays with single spaces and no line breaks).
fn parse_int_array(dict: &[u8], key: &[u8]) -> Option<Vec<usize>> {
    let at = find_sub(dict, key, 0)?;
    let close = find_sub(dict, b"]", at)?;
    std::str::from_utf8(dict.get(at + key.len()..close)?)
        .ok()?
        .split_ascii_whitespace()
        .map(|t| t.parse().ok())
        .collect()
}

/// Index just past the digit run starting at `from`, or `None` if there is no
/// digit there.
fn skip_ascii_digits(data: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while data.get(i).is_some_and(|b| b.is_ascii_digit()) {
        i += 1;
    }
    (i > from).then_some(i)
}

/// First index of `needle` in `haystack` at or after `from`.
pub(crate) fn find_sub(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// Serialize the document with PDF 1.5 object-stream packing: eligible
/// non-stream objects are packed into a single `ObjStm` stream and the
/// cross-reference table is emitted as a binary xref stream. Uses lopdf's own
/// `save_with_options` (not a hand-rolled writer and not qpdf); the output is
/// strictly `qpdf --check`-clean with no post-pass.
///
/// Reached only when `OptimizeOptions.pack_object_streams` is true. See the
/// `pack_object_streams` field docs on [`OptimizeOptions`] for the
/// cost/benefit trade-off.
fn pack_and_save(doc: &mut Document) -> Result<Vec<u8>, lopdf::Error> {
    // Pack non-stream objects into an ObjStm + cross-reference stream via
    // lopdf's own writer. `renumber_objects()` (done by the caller) clears the
    // hard "invalid object stream" errors a contiguous id space avoids.
    //
    // lopdf <= 0.41 omitted the xref stream's own self-entry (`Xref::size` was
    // stale when `create_xref_steam` ran), which needed a byte-patching
    // post-pass to satisfy `qpdf --check`. Fixed upstream in J-F-Liu/lopdf#501
    // and released in 0.42, so we now pack and save directly.
    let options = lopdf::SaveOptions::builder()
        .use_object_streams(true)
        .use_xref_streams(true)
        // Cap objects per stream at 65_535: lopdf writes each xref type-2 entry's
        // object-stream index as a u16 (`writer.rs`: `index_in_stream as u16`) under
        // /W[1 4 2]. A stream packing more than 65_535 objects wraps its higher
        // indices mod 2^16, silently pointing xref entries at the wrong objects
        // (51_264 wrong entries on the 756-page Adobe spec corpus). lopdf starts a
        // new ObjStm whenever this cap is reached, so every index stays
        // representable in the 2-byte /W field.
        .max_objects_per_stream(65_535)
        .compression_level(9)
        .build();
    let mut out: Vec<u8> = Vec::new();
    doc.save_with_options(&mut out, options)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{dictionary, Object};

    use crate::tests::{build_pdf, build_pdf_duplicate_images, xref_object_header};
    use crate::{optimize_with_options, DeflateBackend, OptimizeOptions};

    #[test]
    fn pack_object_streams_produces_loadable_output() {
        // With packing on, the output must still be a valid, loadable PDF whose
        // image survives. (Strict qpdf-cleanliness is validated separately via
        // the real-file/archive runs. As of lopdf 0.42 the packed xref is
        // complete, so qpdf --check reports no warnings.)
        let pdf = build_pdf(400, 100);
        let opts = OptimizeOptions::default().with_pack_object_streams(true);
        let out = optimize_with_options(&pdf, opts);

        let doc = Document::load_mem(&out).expect("packed output must load");
        let has_image = doc.objects.values().any(|o| {
            matches!(o, Object::Stream(s)
                if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image"))
        });
        assert!(has_image, "image must survive packing");
    }

    /// Task 1: lopdf writes the cross-reference stream with no `/Filter` (see
    /// `compress_xref_stream`). Both save paths must ship it deflated, and the
    /// patched file must still load.
    #[test]
    fn xref_stream_is_flate_compressed_in_both_save_paths() {
        // Enough objects that the xref payload is worth deflating at all.
        let pdf = build_pdf_duplicate_images(6, 400);
        for pack in [true, false] {
            let opts = OptimizeOptions::default().with_pack_object_streams(pack);
            let out = optimize_with_options(&pdf, opts);
            let header = xref_object_header(&out);
            let shown = String::from_utf8_lossy(&header).to_string();
            assert!(
                find_sub(&header, b"/Type/XRef", 0).is_some(),
                "pack={pack}: expected an xref stream, got {shown}"
            );
            assert!(
                find_sub(&header, b"/Filter/FlateDecode", 0).is_some(),
                "pack={pack}: xref stream must be deflated, got {shown}"
            );
            let doc = Document::load_mem(&out)
                .unwrap_or_else(|e| panic!("pack={pack}: patched output must load: {e}"));
            assert!(
                !doc.get_pages().is_empty(),
                "pack={pack}: pages must survive"
            );
        }
    }

    /// `build_pdf_duplicate_images(6, 400)` re-saved with a classic xref table
    /// and the given extra trailer entries, so the input's own trailer carries
    /// whatever the test needs to see dropped.
    fn classic_input_with_trailer(extra: &[(&str, Object)]) -> Vec<u8> {
        let mut doc = Document::load_mem(&build_pdf_duplicate_images(6, 400)).unwrap();
        doc.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
        for (key, value) in extra {
            doc.trailer.set(*key, value.clone());
        }
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        pdf
    }

    /// The bytes `startxref` points at.
    fn last_xref_section(out: &[u8]) -> &[u8] {
        let sx = out.windows(9).rposition(|w| w == b"startxref").unwrap();
        let digits: Vec<u8> = out[sx + 9..]
            .iter()
            .copied()
            .skip_while(u8::is_ascii_whitespace)
            .take_while(u8::is_ascii_digit)
            .collect();
        &out[std::str::from_utf8(&digits)
            .unwrap()
            .parse::<usize>()
            .unwrap()..]
    }

    /// `corpus/adobe-spec.pdf` ends in a classic `trailer` that carries an
    /// xref-stream key set. With packing off the output keeps a classic
    /// table, and lopdf's classic writer copies the trailer as it is, so
    /// `/Type/XRef`, `/W` and an `/Index` naming objects the output does not
    /// have reached the output. Only the PDF/A-1 path used to drop them.
    #[test]
    fn classic_output_trailer_carries_no_xref_stream_keys() {
        let pdf = classic_input_with_trailer(&[
            ("Type", Object::Name(b"XRef".to_vec())),
            ("W", vec![1.into(), 3.into(), 1.into()].into()),
            ("Index", vec![124_332.into(), 848.into()].into()),
        ]);
        assert!(
            last_xref_section(&pdf).starts_with(b"xref"),
            "premise: the input ends in a classic table"
        );
        assert!(
            find_sub(&pdf, b"/Index[124332 848]", 0).is_some(),
            "premise: the input trailer carries the stale /Index"
        );
        for pack in [false, true] {
            let opts = OptimizeOptions::default().with_pack_object_streams(pack);
            let out = optimize_with_options(&pdf, opts);
            assert!(out.len() < pdf.len(), "pack={pack}: must be a real rewrite");
            let doc = Document::load_mem(&out)
                .unwrap_or_else(|e| panic!("pack={pack}: output must load: {e}"));
            assert!(!doc.get_pages().is_empty(), "pack={pack}: pages survive");
            assert!(
                find_sub(&out, b"/Index[124332 848]", 0).is_none(),
                "pack={pack}: the input's /Index must not reach the output"
            );
            if pack {
                // The writer's own xref stream dictionary owns these keys.
                assert!(!last_xref_section(&out).starts_with(b"xref"));
                continue;
            }
            assert!(
                last_xref_section(&out).starts_with(b"xref"),
                "premise: packing off keeps the classic table"
            );
            for key in [b"Type".as_slice(), b"W", b"Index"] {
                assert!(
                    doc.trailer.get(key).is_err(),
                    "pack=false: stale /{} in the classic trailer",
                    String::from_utf8_lossy(key)
                );
            }
            // A classic trailer that is already clean is its own fixpoint.
            assert_eq!(optimize_with_options(&out, opts), out, "second pass");
        }
    }

    /// The generic stream keys (ISO 32000-1 Table 5: `/F`, `/FFilter`,
    /// `/FDecodeParms`, `/DL`) are never trailer keys. An input that ended in
    /// an xref stream carrying them seeds `doc.trailer` with them, and lopdf's
    /// stream writer copies them onto the xref stream it writes, where `/F`
    /// would declare the table's data to live in an external file. Every
    /// lane, both input xref forms.
    #[test]
    fn stream_only_keys_never_reach_the_output_trailer() {
        let extra: Vec<(&str, Object)> = vec![
            ("DL", 999_999.into()),
            ("F", Object::string_literal("external.dat")),
            ("FFilter", Object::Name(b"FlateDecode".to_vec())),
            ("FDecodeParms", Object::Dictionary(dictionary! {})),
        ];
        let mut inputs = vec![("classic", classic_input_with_trailer(&extra))];
        let mut doc = Document::load_mem(&build_pdf_duplicate_images(6, 400)).unwrap();
        doc.reference_table.cross_reference_type = XrefType::CrossReferenceStream;
        for (key, value) in &extra {
            doc.trailer.set(*key, value.clone());
        }
        let mut stream_input = Vec::new();
        doc.save_to(&mut stream_input).unwrap();
        inputs.push(("stream", stream_input));

        for (form, pdf) in &inputs {
            assert!(
                find_sub(pdf, b"/FFilter", 0).is_some(),
                "premise: the {form} input carries the keys"
            );
            for pack in [true, false] {
                let opts = OptimizeOptions::default().with_pack_object_streams(pack);
                let out = optimize_with_options(pdf, opts);
                let what = format!("{form} input, pack={pack}");
                assert!(out.len() < pdf.len(), "{what}: must be a real rewrite");
                let doc = Document::load_mem(&out)
                    .unwrap_or_else(|e| panic!("{what}: output must load: {e}"));
                for (key, _) in &extra {
                    assert!(
                        doc.trailer.get(key.as_bytes()).is_err(),
                        "{what}: /{key} leaked into the output trailer"
                    );
                }
            }
        }
    }

    /// A trailer `/Type` that is not `/XRef` is not a stream key; the classic
    /// strip leaves it (and every real trailer key) where it is.
    #[test]
    fn classic_trailer_strip_keeps_real_trailer_keys() {
        let mut doc = Document::load_mem(&classic_input_with_trailer(&[(
            "Type",
            Object::Name(b"Other".to_vec()),
        )]))
        .unwrap();
        let before: Vec<Vec<u8>> = doc.trailer.iter().map(|(k, _)| k.clone()).collect();
        assert!(before.iter().any(|k| k == b"Root"), "premise: /Root");
        strip_xref_stream_keys_from_classic_trailer(&mut doc);
        let after: Vec<Vec<u8>> = doc.trailer.iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(before, after);
    }

    /// The patch must decline anything that is not exactly the object shape it
    /// expects — including a file it has already compressed (no `/Filter`
    /// twice) and truncated garbage.
    #[test]
    fn xref_compression_declines_unrecognized_tails() {
        let pdf = build_pdf_duplicate_images(6, 400);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(
            compress_xref_stream(out.clone(), DeflateBackend::Zlib),
            out,
            "an already-deflated xref stream must be left alone"
        );
        for junk in [
            b"".to_vec(),
            b"%PDF-1.5\nstartxref\n999999\n%%EOF".to_vec(),
            b"%PDF-1.5\nstartxref\nnotanumber\n%%EOF".to_vec(),
            out[..out.len() / 2].to_vec(),
        ] {
            assert_eq!(
                compress_xref_stream(junk.clone(), DeflateBackend::Zlib),
                junk,
                "malformed input must pass through untouched"
            );
        }
    }

    /// Synthetic `/W[1 4 2]` xref rows in the shape lopdf writes: the free
    /// head entry, `type1` ascending byte offsets, then `type2` packed entries
    /// (one object stream, ascending index).
    fn synthetic_xref_rows(type1: usize, type2: usize) -> Vec<u8> {
        let mut rows = vec![0u8, 0, 0, 0, 0, 0xff, 0xff];
        let mut offset: u32 = 15;
        for i in 0..type1 {
            rows.push(1);
            rows.extend_from_slice(&offset.to_be_bytes());
            rows.extend_from_slice(&[0, 0]);
            offset += 40 + (i as u32 * 7919) % 900;
        }
        for i in 0..type2 {
            rows.push(2);
            rows.extend_from_slice(&7u32.to_be_bytes());
            rows.extend_from_slice(&(i as u16).to_be_bytes());
        }
        rows
    }

    /// The predicted payload must decode back to the exact raw rows — through
    /// this crate's own defilter AND through lopdf's reader (an independent
    /// implementation, and the one pass 2 actually loads with).
    #[test]
    fn xref_up_predictor_round_trips_rows() {
        let rows = synthetic_xref_rows(300, 500);
        let dict = format!("<</Type/XRef/W[1 4 2]/Length {}>>", rows.len()).into_bytes();
        for backend in [DeflateBackend::Zlib, DeflateBackend::Zopfli] {
            let (payload, parms) =
                predicted_xref_payload(&dict, &rows, backend).expect("rows tile /W exactly");
            assert_eq!(parms, b"/DecodeParms<</Columns 7/Predictor 12>>".to_vec());

            let filtered = inflate_capped(&payload, rows.len() * 2).unwrap();
            assert_eq!(
                filtered.len(),
                rows.len() + rows.len() / 7,
                "one tag per row"
            );
            assert!(
                filtered.chunks(8).all(|r| r[0] == 2),
                "every row is Up-filtered"
            );
            assert_eq!(png_defilter(&filtered, 1, 7).unwrap(), rows);

            let mut stream = lopdf::Stream::new(
                dictionary! {
                    "Type" => "XRef",
                    "Filter" => "FlateDecode",
                    "DecodeParms" => dictionary! { "Columns" => 7, "Predictor" => 12 },
                },
                payload.clone(),
            );
            stream.allows_compression = false;
            assert_eq!(stream.decompressed_content().unwrap(), rows, "lopdf decode");

            // The whole point: this table is smaller predicted than plain.
            let plain = deflate_backend(&rows, backend).unwrap();
            assert!(
                payload.len() < plain.len(),
                "{backend:?}: predicted {} vs plain {}",
                payload.len(),
                plain.len()
            );
        }

        // Shapes the predictor must refuse: a payload /W does not tile, a
        // /W that is not three fields, a field wider than 8 bytes, no /W.
        let z = DeflateBackend::Zlib;
        assert!(predicted_xref_payload(&dict, &rows[..rows.len() - 1], z).is_none());
        assert!(predicted_xref_payload(b"<</W[1 4 2 1]>>", &rows, z).is_none());
        assert!(predicted_xref_payload(b"<</W[1 9 2]>>", &rows, z).is_none());
        assert!(predicted_xref_payload(b"<</W[0 0 0]>>", &rows, z).is_none());
        assert!(predicted_xref_payload(b"<</Type/XRef>>", &rows, z).is_none());
        assert!(predicted_xref_payload(&dict, &[], z).is_none());
    }

    /// A document of `n` small dictionaries, saved through the packed writer
    /// with its raw (uncompressed) cross-reference stream still in place.
    fn raw_packed_save(n: usize) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages = doc.new_object_id();
        let refs: Vec<Object> = (0..n)
            .map(|i| doc.add_object(dictionary! { "N" => i as i64 }).into())
            .collect();
        // One stream object too, so the table carries type-1 offset rows next
        // to the type-2 packed rows.
        let content = doc.add_object(lopdf::Stream::new(
            dictionary! {},
            b"0 0 m 1 1 l S".to_vec(),
        ));
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content,
        });
        doc.objects.insert(
            pages,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            }),
        );
        let catalog = doc.add_object(dictionary! {
            "Type" => "Catalog", "Pages" => pages, "Extra" => refs,
        });
        doc.trailer.set("Root", catalog);
        let raw = pack_and_save(&mut doc).unwrap();
        let header = xref_object_header(&raw);
        assert!(
            find_sub(&header, b"/Filter", 0).is_none(),
            "premise: lopdf writes the xref stream raw"
        );
        raw
    }

    /// The xref stream's payload as written (between `stream\n` and
    /// `\nendstream`).
    fn xref_payload(pdf: &[u8]) -> Vec<u8> {
        let header = xref_object_header(pdf);
        let start = find_sub(pdf, &header, 0).unwrap() + header.len() + b">>stream\n".len();
        let end = find_sub(pdf, b"\nendstream", start).unwrap();
        pdf[start..end].to_vec()
    }

    /// The predictor is strictly-smaller-or-absent: the predicted encoding
    /// ships only when its patched FILE (payload + `/DecodeParms` entry) is
    /// strictly smaller than the plain-deflate file this patch shipped before
    /// it existed, so no output grows. `/DecodeParms` is declared exactly
    /// when the payload is predicted, and a table whose deflate does not
    /// shrink is left raw. Covers tables too short to deflate, too short for
    /// Up to pay, and long enough for it to.
    #[test]
    fn xref_compression_ships_the_strictly_smaller_candidate() {
        let (mut saw_predicted, mut saw_plain) = (false, false);
        for n in [0usize, 2, 10, 40, 2_000] {
            let raw = raw_packed_save(n);
            let rows = xref_payload(&raw);
            let dict = xref_object_header(&raw);
            // The file size each candidate patch produces, from first
            // principles: swap the payload, add the dictionary entries, and
            // re-print `/Length`.
            let digits = |n: usize| n.to_string().len();
            let size_with = |payload: usize, parms: usize| {
                raw.len() - rows.len()
                    + payload
                    + parms
                    + b"/Filter/FlateDecode".len()
                    + digits(payload)
                    - digits(rows.len())
            };
            for backend in [DeflateBackend::Zlib, DeflateBackend::Zopfli] {
                let out = compress_xref_stream(raw.clone(), backend);
                let plain = deflate_backend(&rows, backend).unwrap();
                let plain_size = size_with(plain.len(), 0);
                let (pred, parms) = predicted_xref_payload(&dict, &rows, backend).unwrap();
                let pred_size = size_with(pred.len(), parms.len());
                let tag = format!("n={n} {backend:?}");

                let (want_size, want_payload, want_parms) = if pred_size < plain_size {
                    (pred_size, pred, true)
                } else {
                    (plain_size, plain.clone(), false)
                };
                if plain.len() >= rows.len() {
                    assert_eq!(out, raw, "{tag}: deflate does not shrink, ship the input");
                    continue;
                }
                assert_eq!(out.len(), want_size, "{tag}: smallest candidate ships");
                assert!(out.len() <= plain_size, "{tag}: never larger than plain");
                if want_parms {
                    assert!(out.len() < plain_size, "{tag}: predictor strictly smaller");
                }
                assert_eq!(xref_payload(&out), want_payload, "{tag}");
                let header = xref_object_header(&out);
                assert_eq!(
                    find_sub(&header, b"/DecodeParms", 0).is_some(),
                    want_parms,
                    "{tag}: /DecodeParms iff predicted: {}",
                    String::from_utf8_lossy(&header)
                );
                saw_predicted |= want_parms;
                saw_plain |= !want_parms;

                let doc =
                    Document::load_mem(&out).unwrap_or_else(|e| panic!("{tag}: must load: {e}"));
                let before = Document::load_mem(&raw).unwrap();
                assert_eq!(doc.objects.len(), before.objects.len(), "{tag}");
                for (&id, object) in &before.objects {
                    if object.type_name().ok() == Some(b"XRef".as_slice()) {
                        continue; // the patched object itself
                    }
                    assert_eq!(
                        doc.get_object(id).ok(),
                        Some(object),
                        "{tag}: object {id:?}"
                    );
                }
            }
        }
        // (A table whose deflate does not shrink cannot come out of lopdf's
        // writer — even the empty document's six rows deflate — so the raw
        // branch is exercised by `xref_compression_declines_unrecognized_tails`.)
        assert!(
            saw_predicted && saw_plain,
            "premise: both encodings are exercised (predicted {saw_predicted}, plain {saw_plain})"
        );
    }

    /// The ObjStm zopfli patch: on a packed save it must produce output that
    /// is never larger, re-parses, and decodes to the same objects; on
    /// anything that is not exactly a packed lopdf tail it must decline.
    #[test]
    fn objstm_zopfli_patch_is_never_larger_and_reparses() {
        let pdf = build_pdf_duplicate_images(6, 400);
        let zlib_out = optimize_with_options(
            &pdf,
            OptimizeOptions::default().with_pack_object_streams(true),
        );
        let zop_out = optimize_with_options(
            &pdf,
            OptimizeOptions::default()
                .with_pack_object_streams(true)
                .with_deflate_backend(DeflateBackend::Zopfli),
        );
        assert!(
            zop_out.len() <= zlib_out.len(),
            "zopfli save must never lose to zlib: {} vs {}",
            zlib_out.len(),
            zop_out.len()
        );
        let doc = Document::load_mem(&zop_out).unwrap();
        assert_eq!(doc.get_pages().len(), 1, "the page must survive the patch");

        // Fail-safe: junk and non-packed tails pass through untouched.
        for junk in [
            b"".to_vec(),
            b"%PDF-1.5\nno objstm here\nstartxref\n9\n%%EOF".to_vec(),
            zlib_out[..zlib_out.len() / 2].to_vec(),
        ] {
            assert_eq!(
                rezopfli_objstm(junk.clone()),
                junk,
                "malformed input must pass through untouched"
            );
        }
    }

    #[test]
    fn an_xref_stream_that_does_not_inflate_back_is_left_uncompressed() {
        let mut doc = Document::load_mem(&build_pdf_duplicate_images(6, 40)).unwrap();
        doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceStream;
        let mut plain = Vec::new();
        doc.save_to(&mut plain).unwrap();
        let compress = || compress_xref_stream(plain.clone(), DeflateBackend::Zlib);
        assert!(compress().len() < plain.len(), "premise: it compresses");
        let wrong = crate::deflate::deflate_level9(b"wrong").unwrap();
        assert_eq!(crate::tests::with_fault("xref", &wrong, compress), plain);
    }
}

/// The PDF/A-1 save layout (`save_document`'s `pdfa1`): classic xref table,
/// no object streams, catalog XMP left unfiltered — and ONLY for a claim of
/// part 1 that the output keeps.
#[cfg(test)]
mod pdfa1_tests {
    use lopdf::xref::XrefType;
    use lopdf::{dictionary, Document, Object, Stream};

    use super::find_sub;
    use crate::{optimize, optimize_with_options, try_optimize, OptimizeOptions};

    /// An XMP packet claiming PDF/A part `part`, conformance B, with the
    /// trailing whitespace padding XMP writers leave for in-place edits (so
    /// `doc.compress()` would deflate it if allowed to).
    fn xmp_packet(part: &str) -> Vec<u8> {
        format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
             <x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\
             <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
             <rdf:Description rdf:about=\"\" xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\">\
             <pdfaid:part>{part}</pdfaid:part><pdfaid:conformance>B</pdfaid:conformance>\
             </rdf:Description></rdf:RDF></x:xmpmeta>\n{}\n<?xpacket end=\"w\"?>",
            " ".repeat(2_000)
        )
        .into_bytes()
    }

    /// Deterministic, poorly compressible bytes (an LCG), so an image payload
    /// costs real bytes and merging two copies of it is a real size win.
    fn noise(len: usize) -> Vec<u8> {
        let mut x: u32 = 0x1234_5678;
        (0..len)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect()
    }

    /// A one-page PDF 1.4 document whose catalog XMP (unfiltered) claims PDF/A
    /// part `part`. The only work the default pipeline takes on a PDF/A input
    /// here is real: two byte-identical image XObjects that `dedup_streams`
    /// merges. 300 small distinct dictionaries make object-stream packing a
    /// clear win, so the packed layout is what main would ship. `xref` picks
    /// the input's own cross-reference form. Returns (pdf, xmp).
    fn pdfa_fixture(part: &str, xref: XrefType) -> (Vec<u8>, Vec<u8>) {
        let mut doc = Document::with_version("1.4");
        doc.reference_table.cross_reference_type = xref;
        let image = || {
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            std::io::Write::write_all(&mut enc, &noise(64 * 64)).unwrap();
            Stream::new(
                dictionary! {
                    "Type" => "XObject", "Subtype" => "Image", "Width" => 64,
                    "Height" => 64, "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8, "Filter" => "FlateDecode",
                },
                enc.finish().unwrap(),
            )
        };
        let im1 = doc.add_object(image());
        let im2 = doc.add_object(image());
        let fillers: Vec<Object> = (0..300)
            .map(|i| doc.add_object(dictionary! { "Filler" => i }).into())
            .collect();
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Im1" => im1, "Im2" => im2 },
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
            }),
        );
        let xmp = xmp_packet(part);
        let meta = doc.add_object(Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            xmp.clone(),
        ));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog", "Pages" => pages_id, "Metadata" => meta,
            "Fillers" => fillers,
        });
        doc.trailer.set("Root", catalog_id);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        (pdf, xmp)
    }

    /// The bytes `startxref` points at.
    fn xref_section(out: &[u8]) -> &[u8] {
        let sx = out.windows(9).rposition(|w| w == b"startxref").unwrap();
        let digits: Vec<u8> = out[sx + 9..]
            .iter()
            .copied()
            .skip_while(u8::is_ascii_whitespace)
            .take_while(u8::is_ascii_digit)
            .collect();
        let at: usize = std::str::from_utf8(&digits).unwrap().parse().unwrap();
        &out[at..]
    }

    fn has(out: &[u8], needle: &[u8]) -> bool {
        find_sub(out, needle, 0).is_some()
    }

    fn assert_classic_layout(out: &[u8], what: &str) {
        assert!(
            xref_section(out).starts_with(b"xref"),
            "{what}: startxref must point at a classic xref table"
        );
        assert!(!has(out, b"/ObjStm"), "{what}: no object streams");
        assert!(!has(out, b"/XRef"), "{what}: no xref stream");
    }

    fn assert_packed_layout(out: &[u8], what: &str) {
        assert!(has(out, b"/ObjStm"), "{what}: object streams expected");
        assert!(
            !xref_section(out).starts_with(b"xref"),
            "{what}: an xref stream expected"
        );
    }

    /// The catalog /Metadata stream of `out`, if any.
    fn catalog_metadata(out: &[u8]) -> Option<Stream> {
        let doc = Document::load_mem(out).unwrap();
        let id = doc
            .catalog()
            .unwrap()
            .get(b"Metadata")
            .ok()?
            .as_reference()
            .unwrap();
        doc.get_object(id).unwrap().as_stream().ok().cloned()
    }

    #[test]
    fn pdfa1_output_has_a_classic_xref_and_no_object_streams() {
        // Both input xref forms: lopdf's plain save keeps the input's form,
        // so an xref-stream input proves the table is forced, not inherited.
        for xref in [
            XrefType::CrossReferenceTable,
            XrefType::CrossReferenceStream,
        ] {
            let (pdf, _) = pdfa_fixture("1", xref);
            let out = optimize(&pdf);
            let what = format!("PDF/A-1, input xref {xref:?}");
            assert!(out.len() < pdf.len(), "{what}: must be a real rewrite");
            assert_classic_layout(&out, &what);
            let doc = Document::load_mem(&out).unwrap();
            assert_eq!(doc.get_pages().len(), 1, "{what}");
            for key in [b"Type".as_slice(), b"W", b"Index"] {
                assert!(doc.trailer.get(key).is_err(), "{what}: stale trailer key");
            }
            if matches!(xref, XrefType::CrossReferenceTable) {
                assert!(out.starts_with(b"%PDF-1.4\n"), "{what}: header kept");
            }
            // The fixed layout is its own fixpoint.
            assert_eq!(optimize(&out), out, "{what}: second pass");
        }
    }

    #[test]
    fn pdfa1_catalog_metadata_stays_unfiltered_and_byte_identical() {
        let (pdf, xmp) = pdfa_fixture("1", XrefType::CrossReferenceTable);
        let out = optimize(&pdf);
        assert!(out.len() < pdf.len(), "must be a real rewrite");
        let meta = catalog_metadata(&out).expect("catalog XMP must survive");
        assert!(
            meta.dict.get(b"Filter").is_err(),
            "no /Filter on catalog XMP"
        );
        assert!(meta.dict.get(b"DecodeParms").is_err());
        assert_eq!(meta.content, xmp, "XMP bytes preserved");
        // Findable by a raw byte scan, which is what 6.7.2 is for.
        assert!(has(&out, &xmp));
    }

    #[test]
    fn pdfa2_output_keeps_the_packed_layout() {
        // Policy: only PDF/A-1 changes. A part-2 claim keeps today's output:
        // packed, and the catalog XMP deflated like any other stream.
        for part in ["2", "3"] {
            let (pdf, xmp) = pdfa_fixture(part, XrefType::CrossReferenceTable);
            let out = optimize(&pdf);
            let what = format!("PDF/A-{part}");
            assert!(out.len() < pdf.len(), "{what}: must be a real rewrite");
            assert_packed_layout(&out, &what);
            let meta = catalog_metadata(&out).expect("catalog XMP must survive");
            assert!(meta.dict.get(b"Filter").is_ok(), "{what}: XMP deflated");
            assert!(!has(&out, &xmp), "{what}");
        }
    }

    #[test]
    fn pdfa1_with_strip_metadata_keeps_the_packed_layout() {
        // `--strip-metadata` removes the claim, so the output is no longer
        // labelled PDF/A-1 and the ordinary (packed) layout applies, on both
        // passes.
        let (pdf, _) = pdfa_fixture("1", XrefType::CrossReferenceTable);
        let opts = OptimizeOptions::default().with_strip_metadata(true);
        let out = optimize_with_options(&pdf, opts);
        assert!(out.len() < pdf.len(), "must be a real rewrite");
        assert_packed_layout(&out, "PDF/A-1 + --strip-metadata");
        assert!(catalog_metadata(&out).is_none(), "XMP stripped");
        assert_eq!(optimize_with_options(&out, opts), out, "second pass");
    }

    /// A PDF/A-1 file written more compactly than lopdf writes (`N 0 obj<<…>>
    /// endobj` with no line breaks inside the frame: 2 B per object less than
    /// the writer's framing) whose only work is merging two small identical
    /// images. Packing 400 objects would still shrink it; the classic PDF/A-1
    /// rewrite cannot, because the framing it adds outweighs the merge.
    fn compact_pdfa_pdf(part: &str) -> Vec<u8> {
        let mut bodies: Vec<Vec<u8>> = Vec::new();
        // Push one object body; returns its (1-based) object number.
        let add = |bodies: &mut Vec<Vec<u8>>, obj: Object| {
            let mut body = Vec::new();
            lopdf::Writer::write_object(&mut body, &obj).unwrap();
            bodies.push(body);
            bodies.len() as u32
        };
        let image = || {
            Object::Stream(Stream::new(
                dictionary! {
                    "Type" => "XObject", "Subtype" => "Image", "Width" => 4,
                    "Height" => 4, "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                },
                (0u8..16).collect(),
            ))
        };
        let im1 = add(&mut bodies, image());
        let im2 = add(&mut bodies, image());
        let fillers: Vec<Object> = (0..400)
            .map(|i| Object::Reference((add(&mut bodies, dictionary! { "F" => i }.into()), 0)))
            .collect();
        let xmp = format!(
            "<x:xmpmeta><rdf:Description xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\">\
             <pdfaid:part>{part}</pdfaid:part></rdf:Description></x:xmpmeta>"
        );
        let meta = add(
            &mut bodies,
            Object::Stream(Stream::new(
                dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
                xmp.into_bytes(),
            )),
        );
        // Ids are assigned in push order: page, pages, catalog follow.
        let page = bodies.len() as u32 + 1;
        let pages = page + 1;
        add(
            &mut bodies,
            dictionary! {
                "Type" => "Page", "Parent" => (pages, 0),
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Resources" => dictionary! {
                    "XObject" => dictionary! { "Im1" => (im1, 0), "Im2" => (im2, 0) },
                },
            }
            .into(),
        );
        add(
            &mut bodies,
            dictionary! {
                "Type" => "Pages", "Kids" => vec![Object::Reference((page, 0))], "Count" => 1,
            }
            .into(),
        );
        let catalog = add(
            &mut bodies,
            dictionary! {
                "Type" => "Catalog", "Pages" => (pages, 0), "Metadata" => (meta, 0),
                "Fillers" => fillers,
            }
            .into(),
        );

        let mut pdf = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in bodies.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj", i + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"endobj\n");
        }
        let xref_at = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", bodies.len() + 1).as_bytes(),
        );
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<</Root {catalog} 0 R/Size {}>>\nstartxref\n{xref_at}\n%%EOF",
                bodies.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn pdfa1_rewrite_that_would_grow_falls_back_to_the_input() {
        let pdf = compact_pdfa_pdf("1");
        Document::load_mem(&pdf).expect("fixture must load");
        // The compliant rewrite exists but is not smaller than the input ...
        let (rewrite, _) = try_optimize(&pdf, OptimizeOptions::default()).unwrap();
        let rewrite = rewrite.expect("the image merge is real work");
        assert_classic_layout(&rewrite, "PDF/A-1 rewrite");
        assert!(
            rewrite.len() >= pdf.len(),
            "fixture must make the compliant rewrite grow: {} -> {}",
            pdf.len(),
            rewrite.len()
        );
        // ... so the never-larger guard hands back the exact input bytes.
        assert_eq!(optimize(&pdf), pdf, "must fall back to the input");

        // Control: the same file labelled PDF/A-2 takes the packed layout,
        // which does shrink it — so the fallback above is the PDF/A-1 layout
        // meeting the guard, not a file nothing could shrink.
        let pdf2 = compact_pdfa_pdf("2");
        let out2 = optimize(&pdf2);
        assert!(out2.len() < pdf2.len(), "{} -> {}", pdf2.len(), out2.len());
        assert_packed_layout(&out2, "PDF/A-2 control");
    }
}

/// The `%PDF-x.y` header covers every feature the output uses
/// (`raise_header_to_feature_floor`), never goes down, and a file that
/// cannot be made smaller still comes back byte for byte, header included.
#[cfg(test)]
mod header_version_tests {
    use lopdf::xref::XrefType;
    use lopdf::{dictionary, Document, Object, Stream};

    use super::{feature_floor, find_sub, parse_version, raise_header_to_feature_floor};
    use crate::deflate::deflate_level9;
    use crate::{optimize_with_options, try_optimize, OptimizeOptions};

    fn no_pack() -> OptimizeOptions {
        OptimizeOptions::default().with_pack_object_streams(false)
    }

    /// A one-page document saved with a classic xref table under header
    /// `version`, using no versioned feature: its content stream is
    /// unfiltered and highly compressible, so the rewrite deflates it
    /// (`/FlateDecode`, PDF 1.2). Two identical unfiltered images are the
    /// real work that makes picamatl rewrite the file at all (deflating
    /// alone is a serialization detail, not work).
    fn unfiltered_content_pdf(version: &str) -> Vec<u8> {
        let mut doc = Document::with_version(version);
        doc.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
        let content = doc.add_object(Stream::new(
            dictionary! {},
            b"0 0 m 100 100 l S\n".repeat(400),
        ));
        let image = || {
            Stream::new(
                dictionary! {
                    "Type" => "XObject", "Subtype" => "Image", "Width" => 4,
                    "Height" => 4, "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8,
                },
                (0u8..16).collect(),
            )
        };
        let im1 = doc.add_object(image());
        let im2 = doc.add_object(image());
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Resources" => dictionary! {
                "XObject" => dictionary! { "Im1" => im1, "Im2" => im2 },
            },
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        assert!(pdf.starts_with(format!("%PDF-{version}\n").as_bytes()));
        pdf
    }

    #[test]
    fn flate_under_a_pre_1_2_header_raises_it_to_1_2() {
        for version in ["1.0", "1.1"] {
            let pdf = unfiltered_content_pdf(version);
            let out = optimize_with_options(&pdf, no_pack());
            assert!(out.len() < pdf.len(), "{version}: must be a real rewrite");
            assert!(
                find_sub(&out, b"/FlateDecode", 0).is_some(),
                "{version}: the content stream is deflated"
            );
            assert!(
                out.starts_with(b"%PDF-1.2\n"),
                "{version}: /FlateDecode is PDF 1.2, header was {:?}",
                String::from_utf8_lossy(&out[..8])
            );
            // Catalog /Version untouched (none in, none out).
            let doc = Document::load_mem(&out).unwrap();
            assert!(doc.catalog().unwrap().get(b"Version").is_err());
            assert_eq!(optimize_with_options(&out, no_pack()), out, "second pass");
            // Packing writes object and xref streams: 1.5.
            let packed = optimize_with_options(&pdf, OptimizeOptions::default());
            assert!(packed.starts_with(b"%PDF-1.5\n"), "{version}: packed");
        }
    }

    #[test]
    fn a_header_that_already_covers_the_output_is_kept() {
        for version in ["1.2", "1.3", "1.4", "1.7", "2.0"] {
            let pdf = unfiltered_content_pdf(version);
            let out = optimize_with_options(&pdf, no_pack());
            assert!(out.len() < pdf.len(), "{version}: must be a real rewrite");
            assert!(
                out.starts_with(format!("%PDF-{version}\n").as_bytes()),
                "{version}: never lowered, never raised past what is used"
            );
        }
        // 1.7 and 2.0 already cover the packed layout's 1.5.
        for version in ["1.7", "2.0"] {
            let pdf = unfiltered_content_pdf(version);
            let out = optimize_with_options(&pdf, OptimizeOptions::default());
            assert!(out.starts_with(format!("%PDF-{version}\n").as_bytes()));
        }
    }

    /// A compact classic-table document under header `version`, written with
    /// less framing than lopdf writes (`N 0 obj<<...>>endobj`), whose only
    /// work is merging two identical small Flate images (so the input itself
    /// already carries `/FlateDecode`). 400 filler objects make the classic
    /// rewrite's extra framing outweigh the merge.
    fn compact_flate_pdf(version: &str) -> Vec<u8> {
        let mut bodies: Vec<Vec<u8>> = Vec::new();
        let add = |bodies: &mut Vec<Vec<u8>>, obj: Object| {
            let mut body = Vec::new();
            lopdf::Writer::write_object(&mut body, &obj).unwrap();
            bodies.push(body);
            bodies.len() as u32
        };
        let image = || {
            Object::Stream(Stream::new(
                dictionary! {
                    "Type" => "XObject", "Subtype" => "Image", "Width" => 4,
                    "Height" => 4, "ColorSpace" => "DeviceGray",
                    "BitsPerComponent" => 8, "Filter" => "FlateDecode",
                },
                deflate_level9(&(0u8..16).collect::<Vec<u8>>()).unwrap(),
            ))
        };
        let im1 = add(&mut bodies, image());
        let im2 = add(&mut bodies, image());
        let fillers: Vec<Object> = (0..400)
            .map(|i| Object::Reference((add(&mut bodies, dictionary! { "F" => i }.into()), 0)))
            .collect();
        let page = bodies.len() as u32 + 1;
        let pages = page + 1;
        add(
            &mut bodies,
            dictionary! {
                "Type" => "Page", "Parent" => (pages, 0),
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Resources" => dictionary! {
                    "XObject" => dictionary! { "Im1" => (im1, 0), "Im2" => (im2, 0) },
                },
            }
            .into(),
        );
        add(
            &mut bodies,
            dictionary! {
                "Type" => "Pages", "Kids" => vec![Object::Reference((page, 0))], "Count" => 1,
            }
            .into(),
        );
        let catalog = add(
            &mut bodies,
            dictionary! { "Type" => "Catalog", "Pages" => (pages, 0), "Fillers" => fillers }.into(),
        );
        let mut pdf = format!("%PDF-{version}\n").into_bytes();
        pdf.extend_from_slice(b"%\xe2\xe3\xcf\xd3\n");
        let mut offsets = Vec::new();
        for (i, body) in bodies.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj", i + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"endobj\n");
        }
        let xref_at = pdf.len();
        pdf.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", bodies.len() + 1).as_bytes(),
        );
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<</Root {catalog} 0 R/Size {}>>\nstartxref\n{xref_at}\n%%EOF",
                bodies.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn a_file_that_cannot_shrink_keeps_its_old_header() {
        let pdf = compact_flate_pdf("1.1");
        Document::load_mem(&pdf).expect("fixture must load");
        let (rewrite, _) = try_optimize(&pdf, no_pack()).unwrap();
        let rewrite = rewrite.expect("the image merge is real work");
        // The rewrite declares what it uses ...
        assert!(rewrite.starts_with(b"%PDF-1.2\n"), "rewrite header raised");
        assert!(
            rewrite.len() >= pdf.len(),
            "fixture must make the rewrite grow: {} -> {}",
            pdf.len(),
            rewrite.len()
        );
        // ... but it is not kept, so the input comes back untouched.
        assert_eq!(optimize_with_options(&pdf, no_pack()), pdf);
    }

    fn stream(dict: lopdf::Dictionary) -> Object {
        Object::Stream(Stream::new(dict, vec![0]))
    }

    #[test]
    fn feature_floor_counts_every_versioned_feature() {
        let cases: Vec<(&str, Vec<Object>, (u32, u32))> = vec![
            ("nothing", vec![dictionary! { "A" => 1 }.into()], (1, 0)),
            (
                "unversioned filters",
                vec![
                    stream(dictionary! { "Filter" => "DCTDecode" }),
                    stream(dictionary! { "Filter" => "CCITTFaxDecode" }),
                    stream(dictionary! { "Filter" => "LZWDecode" }),
                    stream(dictionary! { "Filter" => vec![
                        Object::Name(b"ASCII85Decode".to_vec()),
                        Object::Name(b"RunLengthDecode".to_vec()),
                        Object::Name(b"ASCIIHexDecode".to_vec()),
                    ] }),
                ],
                (1, 0),
            ),
            (
                "FontFile2",
                vec![dictionary! { "FontFile2" => (9, 0) }.into()],
                (1, 1),
            ),
            (
                "FontFile3",
                vec![dictionary! { "FontFile3" => (9, 0) }.into()],
                (1, 2),
            ),
            (
                "Flate",
                vec![stream(dictionary! { "Filter" => "FlateDecode" })],
                (1, 2),
            ),
            (
                "Flate in a filter array",
                vec![stream(dictionary! { "Filter" => vec![
                    Object::Name(b"ASCII85Decode".to_vec()),
                    Object::Name(b"FlateDecode".to_vec()),
                ] })],
                (1, 2),
            ),
            (
                "Type1C",
                vec![stream(dictionary! { "Subtype" => "Type1C" })],
                (1, 2),
            ),
            (
                "CIDFontType0C",
                vec![stream(dictionary! { "Subtype" => "CIDFontType0C" })],
                (1, 3),
            ),
            (
                "JBIG2",
                vec![stream(dictionary! { "Filter" => "JBIG2Decode" })],
                (1, 4),
            ),
            (
                "JPX",
                vec![stream(dictionary! { "Filter" => "JPXDecode" })],
                (1, 5),
            ),
            (
                "Crypt",
                vec![stream(dictionary! { "Filter" => vec![
                    Object::Name(b"Crypt".to_vec()),
                ] })],
                (1, 5),
            ),
            (
                "OpenType",
                vec![stream(dictionary! { "Subtype" => "OpenType" })],
                (1, 6),
            ),
            (
                "the highest wins",
                vec![
                    stream(dictionary! { "Filter" => "FlateDecode" }),
                    stream(dictionary! { "Filter" => "JBIG2Decode" }),
                    stream(dictionary! { "Subtype" => "Type1C" }),
                ],
                (1, 4),
            ),
            // The writer regenerates or drops these; their filters say
            // nothing about the output.
            (
                "regenerated objects",
                vec![
                    stream(dictionary! { "Type" => "ObjStm", "Filter" => "FlateDecode" }),
                    stream(dictionary! { "Type" => "XRef", "Filter" => "FlateDecode" }),
                    dictionary! { "Type" => "Linearized", "FontFile3" => 1 }.into(),
                ],
                (1, 0),
            ),
            (
                "an image subtype is not a font format",
                vec![stream(dictionary! { "Subtype" => "Image" })],
                (1, 0),
            ),
        ];
        for (what, objects, want) in cases {
            let mut doc = Document::with_version("1.0");
            for o in objects {
                doc.add_object(o);
            }
            assert_eq!(feature_floor(&doc, false), want, "{what}");
            assert_eq!(
                feature_floor(&doc, true),
                want.max((1, 5)),
                "{what} + xref stream"
            );
        }
        // A filter given by reference is followed.
        let mut doc = Document::with_version("1.0");
        let name = doc.add_object(Object::Name(b"JBIG2Decode".to_vec()));
        doc.add_object(stream(dictionary! { "Filter" => name }));
        assert_eq!(feature_floor(&doc, false), (1, 4), "indirect filter");
    }

    #[test]
    fn the_header_is_only_ever_raised() {
        let with_flate = |version: &str| {
            let mut doc = Document::with_version(version);
            doc.add_object(stream(dictionary! { "Filter" => "FlateDecode" }));
            doc
        };
        for (from, xref_stream, to) in [
            ("1.0", false, "1.2"),
            ("1.1", false, "1.2"),
            ("1.2", false, "1.2"),
            ("1.1", true, "1.5"),
            ("1.6", true, "1.6"),
            ("2.0", true, "2.0"),
            // Numeric, not string, comparison: 1.10 is above 1.5.
            ("1.10", true, "1.10"),
            // No number to compare: left exactly as it is.
            ("", false, ""),
            ("1", false, "1"),
            ("1.", false, "1."),
            ("1.2.3", false, "1.2.3"),
        ] {
            let mut doc = with_flate(from);
            raise_header_to_feature_floor(&mut doc, xref_stream, None);
            assert_eq!(doc.version, to, "{from:?} xref_stream={xref_stream}");
        }
        assert_eq!(parse_version("1.4"), Some((1, 4)));
        assert_eq!(parse_version("2.0"), Some((2, 0)));
        assert_eq!(parse_version("1.x"), None);
        assert_eq!(parse_version("+1.4"), None);
    }
}
