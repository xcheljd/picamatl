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

use std::time::{Duration, Instant};

use lopdf::content::{Content, ContentOperations, Operation};
use lopdf::{Document, LoadOptions, Object, ObjectId};

use crate::UnchangedReason;

/// Most tokens one content stream may hold and still be parsed.
pub(crate) const MAX_CONTENT_TOKENS: usize = 4_000_000;

/// Most tokens the document's object streams may hold together, by file size.
/// Checked before lopdf parses them into objects at load time. Real files
/// hold up to 0.4 tokens per byte of file; a small file that holds millions
/// is a bomb.
pub(crate) fn objstm_token_limit(file_len: usize) -> usize {
    file_len.clamp(4_000_000, 16_000_000)
}

/// Most content bytes one document-wide walk may inflate and parse.
pub(crate) const MAX_WALK_BYTES: usize = 1 << 30;

/// Most times pages may name a content stream that was named before. Real
/// files share a few short streams per page.
pub(crate) const MAX_REPEATED_CONTENTS: usize = 200_000;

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

/// When to give up on a document, for [`crate::OptimizeOptions::time_limit`].
///
/// Passes skip the work that is left once it has passed, so whoever ran them
/// must [`check`](Deadline::check) before using what they produced.
#[derive(Clone, Copy)]
pub(crate) struct Deadline(Option<Instant>);

impl Deadline {
    #[cfg(test)]
    pub(crate) const NONE: Deadline = Deadline(None);

    /// A limit too long to represent is none.
    pub(crate) fn after(limit: Option<Duration>) -> Self {
        Deadline(limit.and_then(|limit| Instant::now().checked_add(limit)))
    }

    pub(crate) fn passed(self) -> bool {
        self.0.is_some_and(|at| Instant::now() >= at)
    }

    pub(crate) fn check(self) -> Result<(), UnchangedReason> {
        if self.passed() {
            return Err(UnchangedReason::TimedOut);
        }
        Ok(())
    }
}

/// Largest decoded object or cross-reference stream lopdf may load.
pub(crate) const MAX_LOAD_STREAM_BYTES: usize = 32 << 20;

/// What the object streams seen so far hold.
#[derive(Clone, Copy, Default)]
struct Census {
    limit: usize,
    tokens: usize,
    bytes: usize,
}

impl Census {
    fn affordable(&self) -> bool {
        self.tokens <= self.limit && self.bytes <= MAX_WALK_BYTES
    }
}

thread_local! {
    // lopdf takes a plain function as its load filter and, built without its
    // `rayon` feature, calls it on the loading thread.
    static CENSUS: std::cell::Cell<Census> = const {
        std::cell::Cell::new(Census { limit: 0, tokens: 0, bytes: 0 })
    };
}

/// The largest stream the document may be loaded with, or `None` when its
/// object streams hold more tokens than [`objstm_token_limit`]: it must not
/// be parsed.
///
/// Loads the file with a filter that counts each object stream and drops
/// every object, so lopdf itself finds, decrypts and decodes the streams.
pub(crate) fn load_limit(input: &[u8]) -> Option<usize> {
    fn count(_: ObjectId, object: &mut Object) -> Option<(ObjectId, Object)> {
        let Object::Stream(stream) = object else {
            return None;
        };
        let mut census = CENSUS.get();
        if stream.dict.has_type(b"ObjStm") && census.affordable() {
            if let Ok(payload) = stream.get_plain_content_with_limit(MAX_LOAD_STREAM_BYTES) {
                census.tokens += token_count(&payload, census.limit);
                census.bytes = census.bytes.saturating_add(payload.len());
                CENSUS.set(census);
            }
        }
        None
    }
    // While it loads, lopdf may parse an object stream before the filter sees
    // it, to look up a `/Length`. Hence a lower limit for the census, which
    // the load must keep when the census could not read the file as it is.
    let cautious = input.len().clamp(4 << 20, MAX_LOAD_STREAM_BYTES);
    let mut limit = MAX_LOAD_STREAM_BYTES;
    // lopdf rebuilds the cross-reference data of a file whose page tree does
    // not load, and may then read other object streams.
    for force_reconstruct in [false, true] {
        CENSUS.set(Census {
            limit: objstm_token_limit(input.len()),
            ..Census::default()
        });
        let mut options = LoadOptions::with_filter(count);
        options.max_decompressed_size = Some(cautious);
        options.force_reconstruct = force_reconstruct;
        let as_asked = Document::load_mem_with_options(input, options)
            .is_ok_and(|doc| doc.xref_recovery.is_some() == force_reconstruct);
        if !CENSUS.get().affordable() {
            return None;
        }
        if !as_asked {
            limit = cautious;
        }
    }
    Some(limit)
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
