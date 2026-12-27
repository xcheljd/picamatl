//! Budgets for untrusted input that a cap on decoded BYTES does not cover.
//!
//! `catch_unwind` turns a panic into a pass-through, but not an out-of-memory
//! abort and not a run that never ends. Two shapes slip past a byte cap:
//!
//! - Parsed objects are far larger than their text. A lopdf `Object` is 120
//!   bytes and a one-operand operation allocates room for four of them, so
//!   `1 w ` (four bytes) costs over 500. Anything parsed is therefore priced
//!   in tokens BEFORE the parser runs.
//! - A JPEG's cost is not its output raster: a progressive frame needs its
//!   full-size coefficients in memory whatever the decode scale, and every
//!   scan walks the frame again.
//!
//! Exceeding a budget always means "leave this alone", never an error.

use lopdf::content::{Content, ContentOperations, Operation};

use crate::deflate::inflate_capped;
use crate::serialize::find_sub;

/// Most tokens one content stream may hold and still be parsed.
pub(crate) const MAX_CONTENT_TOKENS: usize = 4_000_000;

/// Most tokens the document's object streams may hold together, by file size.
/// Checked before lopdf parses them into objects at load time. Real files
/// hold up to 0.4 tokens per byte of file; a small file that holds millions
/// is a bomb.
pub(crate) fn objstm_token_limit(file_len: usize) -> usize {
    file_len.clamp(4_000_000, 16_000_000)
}

/// Largest decoded object or cross-reference stream lopdf may load. The token
/// budget above cannot see an encrypted object stream; this bounds it.
pub(crate) const MAX_LOAD_STREAM_BYTES: usize = 32 * 1024 * 1024;

/// Most content bytes one document-wide walk may inflate and parse.
pub(crate) const MAX_WALK_BYTES: usize = 1 << 30;

/// Largest coefficient storage a progressive JPEG may need.
const MAX_JPEG_COEFFICIENT_BYTES: u64 = 1 << 29;

/// Most scans a JPEG may have. Real progressive files use about ten.
const MAX_JPEG_SCANS: usize = 100;

/// Upper bound on the PDF tokens in `bytes`, stopping once past `limit`.
/// Counts token starts: a regular character after a separator, and every
/// delimiter or sign that can begin a token without one.
pub(crate) fn token_count(bytes: &[u8], limit: usize) -> usize {
    let mut count = 0usize;
    let mut in_token = false;
    for &b in bytes {
        match b {
            0 | b'\t' | b'\n' | 0x0C | b'\r' | b' ' | b']' | b'>' | b')' | b'}' => in_token = false,
            b'[' | b'<' | b'(' | b'{' | b'/' | b'+' | b'-' | b'.' => {
                count += 1;
                in_token = true;
            }
            _ if !in_token => {
                count += 1;
                in_token = true;
            }
            _ => {}
        }
        if count > limit {
            break;
        }
    }
    count
}

/// False when the object streams hold more tokens than
/// [`objstm_token_limit`]: the document must not be parsed.
pub(crate) fn object_streams_affordable(input: &[u8]) -> bool {
    let limit = objstm_token_limit(input.len());
    let mut tokens = 0usize;
    visit_objstm_payloads(input, |payload| {
        tokens = tokens.saturating_add(token_count(payload, limit));
        tokens <= limit
    });
    tokens <= limit
}

/// Call `visit` with the inflated payload of every `FlateDecode` object
/// stream in the raw input, one at a time (so only one is ever in memory),
/// until it returns `false`.
fn visit_objstm_payloads(input: &[u8], mut visit: impl FnMut(&[u8]) -> bool) {
    let mut from = 0;
    while let Some(tag_at) = find_sub(input, b"/ObjStm", from) {
        from = tag_at + 1;
        // An object header sits a few dozen bytes before its `/ObjStm` entry;
        // bounding the backward search keeps this linear over the whole file
        // rather than quadratic in the number of object streams.
        let window = tag_at.saturating_sub(4096);
        let payload = (|| {
            let dict_start = input
                .get(window..tag_at)
                .and_then(|head| head.windows(3).rposition(|w| w == b"obj"))
                .map(|at| window + at)?;
            let stream_at = find_sub(input, b"stream", tag_at)?;
            let dict = input.get(dict_start..stream_at)?;
            if find_sub(dict, b"FlateDecode", 0).is_none()
                || find_sub(dict, b"/DecodeParms", 0).is_some()
            {
                return None;
            }
            let mut at = stream_at + b"stream".len();
            if input.get(at) == Some(&b'\r') {
                at += 1;
            }
            if input.get(at) == Some(&b'\n') {
                at += 1;
            }
            inflate_capped(input.get(at..)?, MAX_LOAD_STREAM_BYTES)
        })();
        if payload.is_some_and(|payload| !visit(&payload)) {
            return;
        }
    }
}

/// Operator appended to a stream to prove the parser reached its end.
const END: &[u8] = b"picamatlEnd";

/// A content stream ready to be read one operation at a time, within the
/// token budget. Parsed operations are over a hundred times larger than
/// their text, so no caller holds a whole stream of them.
pub(crate) struct StrictContent(Vec<u8>);

impl StrictContent {
    pub(crate) fn new(bytes: &[u8]) -> Option<Self> {
        if token_count(bytes, MAX_CONTENT_TOKENS) > MAX_CONTENT_TOKENS
            || bytes.windows(END.len()).any(|w| w == END)
        {
            return None;
        }
        let mut data = Vec::with_capacity(bytes.len() + 1 + END.len());
        data.extend_from_slice(bytes);
        data.push(b'\n');
        data.extend_from_slice(END);
        Some(Self(data))
    }

    pub(crate) fn ops(&self) -> StrictOps<'_> {
        StrictOps {
            inner: Content::decode_iter(&self.0),
            complete: false,
        }
    }

    /// Whether `Content::decode_strict` would accept the stream.
    #[cfg(test)]
    fn is_valid(&self) -> bool {
        let mut ops = self.ops();
        ops.by_ref().for_each(drop);
        ops.complete()
    }
}

/// The operations of a [`StrictContent`]. lopdf's iterator ends silently at
/// bytes it cannot parse, so a caller must check `complete` after the last
/// operation, before trusting what it saw.
pub(crate) struct StrictOps<'a> {
    inner: ContentOperations<'a>,
    complete: bool,
}

impl StrictOps<'_> {
    /// True once every byte of the stream has been parsed.
    pub(crate) fn complete(&self) -> bool {
        self.complete
    }
}

impl Iterator for StrictOps<'_> {
    type Item = Operation;

    fn next(&mut self) -> Option<Operation> {
        if self.complete {
            return None;
        }
        let op = self.inner.next()?.ok()?;
        if op.operator.as_bytes() == END {
            // Operands here are operands the stream left without an operator.
            self.complete = op.operands.is_empty();
            return None;
        }
        Some(op)
    }
}

/// What decoding a JPEG takes, from its header alone.
pub(crate) struct JpegCost {
    /// Pixels in the frame.
    pub(crate) pixels: u64,
    /// Bytes of coefficients held for the whole frame, whatever the output
    /// scale. Zero when the decoder can go row by row.
    pub(crate) buffered: u64,
}

/// `None` for a header this cannot read, or too many scans.
pub(crate) fn jpeg_cost(data: &[u8]) -> Option<JpegCost> {
    let mut starts = data
        .windows(2)
        .enumerate()
        .filter(|(_, w)| *w == b"\xFF\xDA")
        .map(|(at, _)| at)
        .take(MAX_JPEG_SCANS + 1);
    let first = starts.next();
    let scans = usize::from(first.is_some()) + starts.count();
    if scans > MAX_JPEG_SCANS {
        return None;
    }
    let frame = crate::cmyk::jpeg_frame_info(data)?;
    let pixels = u64::from(frame.width) * u64::from(frame.height);
    // Only one sequential scan holding every component is decoded row by
    // row. Marker, two length bytes, then the scan's component count.
    let in_scan = first.and_then(|at| data.get(at + 4)).copied();
    let by_row = !frame.progressive && scans <= 1 && in_scan.is_none_or(|n| n == frame.components);
    let buffered = if by_row {
        0
    } else {
        pixels * u64::from(frame.components.max(1)) * 2
    };
    Some(JpegCost { pixels, buffered })
}

/// False for a JPEG whose decode would cost far more than its output raster,
/// and for one whose header cannot be read: libjpeg is more forgiving, and
/// would decode what was never priced.
pub(crate) fn jpeg_affordable(data: &[u8]) -> bool {
    jpeg_cost(data).is_some_and(|c| c.buffered <= MAX_JPEG_COEFFICIENT_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_count_is_an_upper_bound_on_operands_and_operators() {
        for src in [
            &b"q 1 0 0 1 0 0 cm /Im0 Do Q"[..],
            b"[(a)-5(b).5]TJ",
            b"1-2-3.4.5 re",
            b"/A/B/C gs",
            b"<</K[1 2]/N/M>>BDC",
        ] {
            let ops = Content::decode(src).unwrap().operations;
            let real: usize = ops.iter().map(|o| 1 + o.operands.len()).sum();
            assert!(token_count(src, usize::MAX) >= real, "{src:?}");
        }
        assert_eq!(token_count(b"1 1 1 1 1 1", 3), 4, "stops past the limit");
    }

    #[test]
    fn oversized_content_is_not_parsed() {
        let bomb = b"1 ".repeat(MAX_CONTENT_TOKENS + 1);
        assert!(StrictContent::new(&bomb).is_none());
        assert!(StrictContent::new(b"q Q").is_some());
    }

    #[test]
    fn strict_ops_agree_with_decode_strict() {
        for src in [
            &b""[..],
            b"  \n",
            b"q 1 0 0 1 72 720 cm BT /F1 12 Tf [(A) -120 (B)] TJ ET Q",
            b"q Q % trailing comment\n",
            b"% only a comment\n",
            b"/P <</MCID 0>> BDC EMC",
            b"BI /W 1 /H 1 /BPC 8 /CS /G ID X EI Q",
            b"BI /W 1 /H 1 /BPC 8 /CS /G ID X EI",
            b"BI /W 1 /H 1 /BPC 8 /CS /G ID X",
            b"BI /W 9 /H 9 /BPC 8 /CS /G ID X EI",
            b"BI /W 2 /H 2 /CS /ICCBased /BPC 8 ID abcd EI q",
            b"BT (text) Tj ET ) trailing garbage",
            b"q (unterminated",
            b"q [1 2",
            b"q <</K 1",
            b"q <41",
            b"q 1 2",
            b"q } Q",
            b"q /Name",
        ] {
            let strict = Content::decode_strict(src);
            let content = StrictContent::new(src).unwrap();
            assert_eq!(
                content.is_valid(),
                strict.is_ok(),
                "{:?}",
                String::from_utf8_lossy(src)
            );
            if let Ok(strict) = strict {
                let ops: Vec<Operation> = content.ops().collect();
                assert_eq!(format!("{ops:?}"), format!("{:?}", strict.operations));
            }
        }
    }

    /// `decode_strict` rejects a comment that runs to the end of the stream.
    /// It is valid PDF, and the line break before the marker ends it here.
    #[test]
    fn a_comment_may_end_the_stream() {
        assert!(StrictContent::new(b"q Q % comment").unwrap().is_valid());
    }

    #[test]
    fn content_holding_the_end_marker_is_declined() {
        assert!(StrictContent::new(b"q picamatlEnd ) garbage").is_none());
    }

    /// SOI, one SOF with the given geometry, then `scans` SOS markers.
    fn jpeg(sof: u8, w: u16, h: u16, comps: u8, scans: usize) -> Vec<u8> {
        let mut d = vec![0xFF, 0xD8, 0xFF, sof, 0, 8 + 3 * comps, 8];
        d.extend(h.to_be_bytes());
        d.extend(w.to_be_bytes());
        d.push(comps);
        for c in 0..comps {
            d.extend([c + 1, 0x11, 0]);
        }
        for _ in 0..scans {
            d.extend([0xFF, 0xDA, 0, 6 + 2 * comps, comps]);
        }
        d
    }

    #[test]
    fn jpeg_budget_prices_coefficients_and_scans() {
        assert!(jpeg_affordable(&jpeg(0xC2, 6000, 4000, 3, 10)));
        assert!(!jpeg_affordable(&jpeg(0xC2, 30000, 30000, 1, 1)));
        assert!(!jpeg_affordable(&jpeg(0xC2, 16000, 16000, 1, 20_000)));
        assert!(!jpeg_affordable(&jpeg(0xC0, 30000, 30000, 3, 3)));
        // One sequential scan streams; the raster budget covers it.
        assert!(jpeg_affordable(&jpeg(0xC0, 30000, 30000, 1, 1)));
        // Unless that scan holds only one of the components.
        let mut partial = jpeg(0xC0, 30000, 30000, 3, 1);
        *partial.last_mut().unwrap() = 1;
        assert!(!jpeg_affordable(&partial));
        // A header the strict walk cannot follow is not priced at all.
        let mut junk = jpeg(0xC2, 100, 100, 3, 1);
        assert!(jpeg_affordable(&junk));
        junk.insert(2, 0);
        assert!(!jpeg_affordable(&junk));
    }
}
