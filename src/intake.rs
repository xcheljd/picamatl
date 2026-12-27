//! Doubts about a document lopdf HAS loaded: cases where the load succeeded
//! but may not hold what a viewer shows. Each one returns the input.

use lopdf::xref::{XrefEntry, XrefRecovery};
use lopdf::{Document, LoadOptions, Object, ObjectStream};

use crate::limits::MAX_LOAD_STREAM_BYTES;

/// From here on an `f32` is off by up to 1/128 of a unit or more.
const COARSE_REAL: f32 = 131_072.0;

/// True when a rewrite of `doc`, loaded from `input`, could show something
/// other than `input` does.
pub(crate) fn doubtful(doc: &Document, input: &[u8]) -> bool {
    // The cross-reference data was unusable and lopdf rebuilt it by scanning.
    // The scan cannot tell which copy of an object is current: it revives
    // freed objects and prefers an old plain copy to a newer one inside an
    // object stream, which undoes incremental updates.
    if doc.xref_recovery == Some(XrefRecovery::Reconstructed) {
        return true;
    }
    let encrypted = doc.was_encrypted();
    doc.objects.values().any(|obj| {
        // An object that is only a reference: readers disagree on whether to
        // follow it.
        matches!(obj, Object::Reference(_)) || has_unsafe_real(obj, encrypted)
    }) || stale_copy_loaded(doc, input)
}

/// A real number lopdf cannot write back: one past the `f32` range (it would
/// print `inf`), or, in an encrypted file, one so large that the `f32` moves
/// it visibly. `reals` restores those from the input's text, but it cannot
/// read encrypted object streams.
fn has_unsafe_real(obj: &Object, encrypted: bool) -> bool {
    match obj {
        Object::Real(r) => !r.is_finite() || (encrypted && r.abs() >= COARSE_REAL),
        Object::Array(items) => items.iter().any(|o| has_unsafe_real(o, encrypted)),
        Object::Dictionary(d) => d.iter().any(|(_, o)| has_unsafe_real(o, encrypted)),
        Object::Stream(s) => s.dict.iter().any(|(_, o)| has_unsafe_real(o, encrypted)),
        _ => false,
    }
}

/// True when an object an update rewrote as a plain object did not parse and
/// lopdf filled the gap with the old copy from an object stream.
fn stale_copy_loaded(doc: &Document, input: &[u8]) -> bool {
    let plain = |number: u32| {
        matches!(
            doc.reference_table.get(number),
            Some(XrefEntry::Normal { .. })
        )
    };
    let suspect = doc.objects.values().any(|obj| {
        let Object::Stream(stream) = obj else {
            return false;
        };
        if !matches!(stream.dict.get(b"Type"), Ok(Object::Name(n)) if n == b"ObjStm") {
            return false;
        }
        if member_numbers(doc, stream).is_some_and(|ids| !ids.into_iter().any(plain)) {
            return false;
        }
        let Ok(members) = ObjectStream::new_with_limit(stream, Some(MAX_LOAD_STREAM_BYTES)) else {
            return false;
        };
        members.objects.iter().any(|(id, old)| {
            plain(id.0) && doc.objects.get(id).is_some_and(|now| same_object(now, old))
        })
    });
    if !suspect {
        return false;
    }
    // The update may simply have repeated the object. A strict load fails on
    // an object that does not parse, except in an encrypted file.
    let mut strict = LoadOptions::with_max_decompressed_size(MAX_LOAD_STREAM_BYTES);
    strict.strict = true;
    doc.was_encrypted() || Document::load_mem_with_options(input, strict).is_err()
}

/// The object numbers an object stream's header lists.
fn member_numbers(doc: &Document, stream: &lopdf::Stream) -> Option<Vec<u32>> {
    let first = usize::try_from(stream.dict.get(b"First").ok()?.as_i64().ok()?).ok()?;
    let payload = crate::content_stream_plain(doc, stream)?;
    let header = std::str::from_utf8(payload.get(..first)?).ok()?;
    header
        .split_ascii_whitespace()
        .step_by(2)
        .map(|n| n.parse().ok())
        .collect()
}

fn same_object(a: &Object, b: &Object) -> bool {
    crate::serialize_object(a).is_some_and(|a| Some(a) == crate::serialize_object(b))
}
