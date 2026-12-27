//! Doubts about a document lopdf HAS loaded: cases where the load succeeded
//! but may not hold what a viewer shows. Each one returns the input.

use std::collections::HashSet;

use lopdf::encryption::decrypt_object;
use lopdf::xref::{XrefEntry, XrefRecovery};
use lopdf::{Document, LoadOptions, Object, ObjectStream};

use crate::limits::MAX_LOAD_STREAM_BYTES;
use crate::serialize::find_sub;

/// True when a rewrite of `doc`, loaded from `input`, could show something
/// other than `input` does.
pub(crate) fn doubtful(doc: &Document, input: &[u8]) -> bool {
    // The cross-reference data was unusable and lopdf rebuilt it by scanning.
    // The scan cannot tell which copy of an object is current: it revives
    // freed objects and prefers an old plain copy to a newer one inside an
    // object stream, which undoes incremental updates. A file that holds
    // every object once leaves nothing to tell apart.
    if doc.xref_recovery == Some(XrefRecovery::Reconstructed) && !holds_one_revision(doc, input) {
        return true;
    }
    doc.objects.values().any(|obj| {
        // An object that is only a reference: readers disagree on whether to
        // follow it.
        matches!(obj, Object::Reference(_)) || has_infinite_real(obj)
    }) || stale_copy_loaded(doc, input)
        || mixes_encryption(doc, input)
}

/// Whether parts of the file are encrypted and parts are not, as when a tool
/// appends a plain update to an encrypted file. Viewers show such parts as
/// blank, or disagree; a rewrite would make them all readable.
fn mixes_encryption(doc: &Document, input: &[u8]) -> bool {
    let Some(state) = doc.encryption_state.as_ref() else {
        // Only the newest trailer counts, so an earlier one may have had it.
        return names_encryption(input).next().is_some();
    };
    // RC4 turns any bytes into some others; only AES can fail.
    if state.version() < 4 {
        return false;
    }
    // lopdf keeps an object it cannot decrypt as it was. Load the file once
    // more as if it were plain, and see what does not decrypt.
    let mut plain = input.to_vec();
    for at in names_encryption(input) {
        plain[at + b"/Encryp".len()] = b'x';
    }
    let options = LoadOptions::with_max_decompressed_size(MAX_LOAD_STREAM_BYTES);
    let Ok(mut raw) = Document::load_mem_with_options(&plain, options) else {
        return true;
    };
    drop(plain);
    let own = state.encrypt_object_id();
    doc.reference_table.entries.iter().any(|(&number, entry)| {
        let XrefEntry::Normal { generation, .. } = entry else {
            return false;
        };
        let id = (number, *generation);
        Some(id) != own
            && raw
                .objects
                .get_mut(&id)
                .is_some_and(|obj| decrypt_object(state, id, obj).is_err())
    })
}

/// Where the key `/Encrypt` appears with a value that can be a dictionary.
fn names_encryption(input: &[u8]) -> impl Iterator<Item = usize> + '_ {
    const KEY: &[u8] = b"/Encrypt";
    let mut from = 0;
    std::iter::from_fn(move || loop {
        let at = find_sub(input, KEY, from)?;
        from = at + KEY.len();
        let value = input[from..].trim_ascii_start();
        if value.starts_with(b"<<") || value.first().is_some_and(u8::is_ascii_digit) {
            return Some(at);
        }
    })
}

/// Whether nothing in the raw file hints at a second version of any object:
/// one classic trailer, no object or cross-reference streams, no deleted
/// objects, and no object number defined twice. Reads stream data as if it
/// were syntax, so a coincidence there can only decline.
fn holds_one_revision(doc: &Document, input: &[u8]) -> bool {
    let count = |needle: &[u8]| {
        let (mut found, mut from) = (0, 0);
        while let Some(at) = find_sub(input, needle, from) {
            found += 1;
            from = at + needle.len();
        }
        found
    };
    let structural = |obj: &Object| matches!(obj, Object::Stream(s) if s.dict.has_type(b"ObjStm") || s.dict.has_type(b"XRef"));
    !doc.was_encrypted()
        && count(b"trailer") == 1
        && count(b"startxref") <= 1
        && count(b"/ObjStm") == 0
        && count(b"/XRef") == 0
        && !doc.objects.values().any(structural)
        // Object 0 heads the free list; any other entry is a deleted object.
        && input.windows(18).filter(|w| is_free_entry(w)).count() <= 1
        && defines_each_object_once(input)
}

/// A classic cross-reference row for a free object: `0000000000 65535 f`.
fn is_free_entry(row: &[u8]) -> bool {
    row[17] == b'f'
        && row[10] == b' '
        && row[16] == b' '
        && row[..10].iter().chain(&row[11..16]).all(u8::is_ascii_digit)
}

/// Whether no object number appears twice in a `12 0 obj` header.
fn defines_each_object_once(input: &[u8]) -> bool {
    // The digits that end `head`, and what is before them.
    fn number(head: &[u8]) -> Option<(u64, &[u8])> {
        let digits = head.iter().rev().take_while(|b| b.is_ascii_digit());
        let start = head.len() - digits.take(20).count();
        let text = std::str::from_utf8(&head[start..]).ok()?;
        Some((text.parse().ok()?, &head[..start]))
    }
    let mut seen = HashSet::new();
    let mut from = 0;
    while let Some(at) = find_sub(input, b"obj", from) {
        from = at + 3;
        let id = number(input[..at].trim_ascii_end())
            .filter(|(_, head)| head.last().is_some_and(u8::is_ascii_whitespace))
            .and_then(|(_, head)| number(head.trim_ascii_end()));
        if id.is_some_and(|(id, _)| !seen.insert(id)) {
            return false;
        }
    }
    true
}

/// A real past the `f64` range: it would be written as `inf`.
fn has_infinite_real(obj: &Object) -> bool {
    match obj {
        Object::Real(r) => !r.is_finite(),
        Object::Array(items) => items.iter().any(has_infinite_real),
        Object::Dictionary(d) => d.iter().any(|(_, o)| has_infinite_real(o)),
        Object::Stream(s) => s.dict.iter().any(|(_, o)| has_infinite_real(o)),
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

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;
    use lopdf::xref::XrefType;

    /// A classic file whose `startxref` points nowhere, with `extra` before
    /// the cross-reference table.
    fn broken(extra: &str) -> Vec<u8> {
        let mut doc = Document::with_version("1.4");
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages,
            "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
        });
        let kids = vec![page.into()];
        doc.objects.insert(
            pages,
            dictionary! { "Type" => "Pages", "Count" => 1, "Kids" => kids }.into(),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        doc.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        let table = find_sub(&pdf, b"\nxref", 0).unwrap() + 1;
        let end = find_sub(&pdf, b"startxref", 0).unwrap();
        pdf.truncate(end);
        pdf.splice(table..table, extra.bytes());
        pdf.extend(b"startxref\n999999\n%%EOF\n");
        pdf
    }

    fn declined(extra: &str) -> bool {
        let pdf = broken(extra);
        let doc = Document::load_mem(&pdf).unwrap();
        assert_eq!(doc.xref_recovery, Some(XrefRecovery::Reconstructed));
        doubtful(&doc, &pdf)
    }

    #[test]
    fn rebuilt_file_with_one_revision_is_trusted() {
        assert!(!declined(""));
        assert!(!declined("77 0 obj\n<</A 1>>\nendobj\n"));
    }

    #[test]
    fn rebuilt_file_with_a_hint_of_another_revision_is_not() {
        for extra in [
            "1 0 obj\n<</A 1>>\nendobj\n",
            "1  1\nobj\n<</A 1>>\nendobj\n",
            "77 0 obj\n<</A 1>>\nendobj\ntrailer\n<</Size 78>>\n",
            "77 0 obj\n<</Type/ObjStm>>\nendobj\n",
            "0000000009 00001 f \n0000000000 65535 f \n",
        ] {
            assert!(declined(extra), "{extra}");
        }
    }
}
