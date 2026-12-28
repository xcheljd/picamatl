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
    // object stream, which undoes incremental updates.
    let rebuilt = doc.xref_recovery == Some(XrefRecovery::Reconstructed);
    if rebuilt && !holds_one_revision(doc, input) {
        return true;
    }
    if !rebuilt && ends_in_unfinished_update(doc, input) {
        return true;
    }
    doc.objects.values().any(|obj| {
        // An object that is only a reference: readers disagree on whether to
        // follow it.
        matches!(obj, Object::Reference(_)) || has_infinite_real(obj)
    }) || stale_copy_loaded(doc, input)
        || mixes_encryption(doc, input)
}

/// Whether the data of a stream was read. lopdf resolves a `/Length` it cannot
/// know while parsing afterwards, and leaves the stream empty, without an
/// error, when there is none; nor does it check that the data then ends where
/// `/Length` says. Viewers look for `endstream` and show the data.
pub(crate) fn stream_loaded(doc: &Document, stream: &lopdf::Stream, input: &[u8]) -> bool {
    let Some(start) = stream.start_position else {
        return true;
    };
    if doc.was_encrypted() {
        return false;
    }
    // lopdf counts from the header.
    let header = find_sub(input, b"%PDF-", 0).unwrap_or(0);
    header
        .checked_add(start)
        .and_then(|at| at.checked_add(stream.content.len()))
        .and_then(|end| input.get(end..))
        .is_some_and(|rest| rest.trim_ascii_start().starts_with(b"endstream"))
}

/// Whether objects or a cross-reference table follow the `startxref` the file
/// was read with: an update whose saving was cut short. The file opens as it
/// was before, but a reader that scans finds the update.
fn ends_in_unfinished_update(doc: &Document, input: &[u8]) -> bool {
    const KEY: &[u8] = b"startxref";
    // The update's own data may hold the word too, so the number after it
    // decides. Failing that, the last one.
    let names_start = |at: usize| {
        let digits = input[at + KEY.len()..].trim_ascii_start();
        let end = digits.iter().position(|b| !b.is_ascii_digit());
        ascii_number(&digits[..end.unwrap_or(digits.len())])
            .is_some_and(|n| n as usize == doc.xref_start)
    };
    let mut from = 0;
    let mut anchor = None;
    let mut last = None;
    while let Some(at) = find_sub(input, KEY, from) {
        from = at + KEY.len();
        last = Some(at);
        if names_start(at) {
            anchor = last;
        }
    }
    anchor.or(last).is_some_and(|at| {
        let tail = &input[at + KEY.len()..];
        find_sub(tail, b"xref", 0).is_some()
            || plain_objects(tail).is_none_or(|numbers| !numbers.is_empty())
    })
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

/// Whether a rebuilt file leaves nothing to choose between: every object is
/// defined once, as a plain object or in an object stream, all of them
/// loaded, no index calls one of them deleted, and every trailer names the
/// same catalog. An update cannot change such a file without failing one of
/// these. Reads stream data as if it were syntax, so a coincidence there can
/// only decline.
fn holds_one_revision(doc: &Document, input: &[u8]) -> bool {
    if doc.was_encrypted()
        || !names_one_object(input, b"/Root", true)
        || !names_one_object(input, b"/Info", false)
    {
        return false;
    }
    let Some(mut defined) = plain_objects(input) else {
        return false;
    };
    let loaded: HashSet<u32> = doc.objects.keys().map(|id| id.0).collect();
    if !defined.is_subset(&loaded) {
        return false;
    }
    let (rows, deleted) = classic_deletions(input).unwrap_or_default();
    // Object 0 heads the free list, hence one row more than was read.
    if input.windows(18).filter(|w| is_free_entry(w)).count() > rows + 1 {
        return false;
    }
    let mut indexes = Vec::new();
    for obj in doc.objects.values() {
        let Object::Stream(stream) = obj else {
            continue;
        };
        if stream.dict.has_type(b"ObjStm") {
            let Some(members) = member_numbers(doc, stream) else {
                return false;
            };
            if !members
                .into_iter()
                .all(|n| loaded.contains(&n) && defined.insert(n))
            {
                return false;
            }
        } else if stream.dict.has_type(b"XRef") {
            indexes.push(stream);
        }
    }
    // Each index may name every object, over and over.
    let mut budget = MAX_INDEX_BYTES;
    deleted.is_disjoint(&defined)
        && indexes
            .into_iter()
            .all(|index| deletes_none(index, &defined, &mut budget) == Some(true))
}

/// Whether every `key` in the raw file is followed by the same `12 0 R`.
fn names_one_object(input: &[u8], key: &[u8], required: bool) -> bool {
    let mut named = None;
    let mut from = 0;
    while let Some(at) = find_sub(input, key, from) {
        from = at + key.len();
        let mut words = input[from..]
            .split(u8::is_ascii_whitespace)
            .filter(|word| !word.is_empty());
        // A longer key, or not a trailer's: `/RootFoo`, `/Info(...)`.
        if input.get(from).is_some_and(|b| !b.is_ascii_whitespace()) {
            continue;
        }
        let number = words.next().and_then(ascii_number);
        let generation = words.next().and_then(ascii_number);
        let reference = words.next().is_some_and(|word| word.starts_with(b"R"));
        let (Some(number), Some(generation), true) = (number, generation, reference) else {
            return false;
        };
        if *named.get_or_insert((number, generation)) != (number, generation) {
            return false;
        }
    }
    named.is_some() || !required
}

fn ascii_number(digits: &[u8]) -> Option<u32> {
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// The object numbers of all `12 0 obj` headers, or `None` when one appears
/// twice.
fn plain_objects(input: &[u8]) -> Option<HashSet<u32>> {
    fn space(b: u8) -> bool {
        b == 0 || b.is_ascii_whitespace()
    }
    fn trim(head: &[u8]) -> &[u8] {
        &head[..head.iter().rposition(|&b| !space(b)).map_or(0, |i| i + 1)]
    }
    // The digits that end `head`, and what is before them.
    fn number(head: &[u8]) -> Option<(u32, &[u8])> {
        let digits = head.iter().rev().take_while(|b| b.is_ascii_digit());
        let start = head.len() - digits.take(20).count();
        Some((ascii_number(&head[start..])?, &head[..start]))
    }
    let mut seen = HashSet::new();
    let mut from = 0;
    while let Some(at) = find_sub(input, b"obj", from) {
        from = at + 3;
        let id = number(trim(&input[..at]))
            .filter(|(_, head)| head.last().is_some_and(|&b| space(b)))
            .and_then(|(_, head)| number(trim(head)));
        if id.is_some_and(|(id, _)| !seen.insert(id)) {
            return None;
        }
    }
    Some(seen)
}

/// A classic cross-reference row for a free object: `0000000000 65535 f`.
fn is_free_entry(row: &[u8]) -> bool {
    row[17] == b'f'
        && row[10] == b' '
        && row[16] == b' '
        && row[..10].iter().chain(&row[11..16]).all(u8::is_ascii_digit)
}

/// The objects the classic cross-reference tables in the raw file call
/// deleted, and how many such rows they hold. `None` when a table cannot be
/// read.
fn classic_deletions(input: &[u8]) -> Option<(usize, HashSet<u32>)> {
    let (mut rows, mut deleted) = (0, HashSet::new());
    let mut from = 0;
    while let Some(at) = find_sub(input, b"xref", from) {
        from = at + 4;
        if input[..at].ends_with(b"start") {
            continue;
        }
        let mut words = input[from..]
            .split(u8::is_ascii_whitespace)
            .filter(|word| !word.is_empty());
        loop {
            let first = words.next()?;
            if first.starts_with(b"trailer") {
                break;
            }
            let (first, count) = (ascii_number(first)?, ascii_number(words.next()?)?);
            for n in 0..count {
                words.next().filter(|w| w.len() == 10)?;
                words.next().filter(|w| w.len() == 5)?;
                match words.next()? {
                    b"n" => {}
                    b"f" => {
                        rows += 1;
                        deleted.insert(first.checked_add(n)?);
                    }
                    _ => return None,
                }
            }
        }
    }
    deleted.remove(&0);
    Some((rows, deleted))
}

/// Most bytes all cross-reference streams of a rebuilt file may decode to.
const MAX_INDEX_BYTES: usize = 64 << 20;

/// Whether a cross-reference stream calls none of the `defined` objects
/// deleted. `None` when it cannot be read, or not within `budget` bytes.
fn deletes_none(
    stream: &lopdf::Stream,
    defined: &HashSet<u32>,
    budget: &mut usize,
) -> Option<bool> {
    let ints = |key: &[u8]| -> Option<Vec<usize>> {
        let items = stream.dict.get(key).ok()?.as_array().ok()?;
        let ints = items.iter().map(|o| usize::try_from(o.as_i64().ok()?).ok());
        ints.collect()
    };
    let widths = ints(b"W")?;
    let &[kind, second, third] = widths.as_slice() else {
        return None;
    };
    if kind > 1 || second > 8 || third > 8 {
        return None;
    }
    let ranges = if stream.dict.has(b"Index") {
        ints(b"Index")?
    } else {
        let size = stream.dict.get(b"Size").ok()?.as_i64().ok()?;
        vec![0, usize::try_from(size).ok()?]
    };
    let payload = stream.decompressed_content_with_limit(*budget).ok()?;
    *budget -= payload.len();
    let mut rows = payload.chunks_exact((kind + second + third).max(1));
    for range in ranges.chunks(2) {
        let &[first, count] = range else {
            return None;
        };
        for n in 0..count {
            // Without a kind column every entry is in use.
            if rows.next()?.first() == Some(&0) && kind == 1 {
                let number = u32::try_from(first.checked_add(n)?).ok()?;
                if number != 0 && defined.contains(&number) {
                    return Some(false);
                }
            }
        }
    }
    Some(true)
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
    fn unfinished_update_is_left_alone() {
        let mut doc = Document::with_version("1.4");
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog" });
        doc.trailer.set("Root", catalog);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        for (tail, expected) in [
            ("", false),
            ("junk\n", false),
            ("xref\n1 1\n0000000000 00001 f \n", true),
            ("1 0 obj\n(b)\nendobj\n", true),
        ] {
            let pdf = [&pdf, tail.as_bytes()].concat();
            let doc = Document::load_mem(&pdf).unwrap();
            assert_eq!(doc.xref_recovery, None);
            assert_eq!(doubtful(&doc, &pdf), expected, "{tail}");
        }
    }

    #[test]
    fn rebuilt_file_with_one_revision_is_trusted() {
        assert!(!declined(""));
        assert!(!declined("77 0 obj\n<</A 1>>\nendobj\n"));
        assert!(!declined(
            "77 0 obj\n<</Type/ObjStm/N 1/First 5/Length 8>>stream\n78 0 (a)\nendstream\nendobj\n"
        ));
    }

    #[test]
    fn rebuilt_file_with_a_hint_of_another_revision_is_not() {
        for extra in [
            "1 0 obj\n<</A 1>>\nendobj\n",
            "1  1\nobj\n<</A 1>>\nendobj\n",
            // Another catalog, and another information dictionary.
            "77 0 obj\n<</A 1>>\nendobj\ntrailer\n<</Size 78/Root 77 0 R>>\n",
            "77 0 obj\n<</A 1>>\nendobj\ntrailer\n<</Info 77 0 R/Info 78 0 R>>\n",
            // A second copy of object 1, and one nothing can read.
            "77 0 obj\n<</Type/ObjStm/N 1/First 4/Length 7>>stream\n1 0 (a)\nendstream\nendobj\n",
            "77 0 obj\n<</Type/ObjStm/N 1/First 4/Filter/No/Length 7>>stream\n8 0 (a)\nendstream\nendobj\n",
            // Object 77 is there, but deleted.
            "77 0 obj\n<</A 1>>\nendobj\nxref\n77 1\n0000000000 00001 f \ntrailer\n<<>>\n",
            "77 0 obj\n<</A 1>>\nendobj\n78 0 obj\n<</Type/XRef/W[1 1 1]/Index[77 1]/Length 3>>stream\n\0\0\0\nendstream\nendobj\n",
            "1\0 0\0obj\n<</A 1>>\nendobj\n",
            "0000000009 00001 f \n0000000000 65535 f \n",
        ] {
            assert!(declined(extra), "{extra}");
        }
    }

    /// lopdf reads it as infinity, which cannot be written back.
    #[test]
    fn a_number_too_large_to_hold_is_doubted() {
        let huge = format!("77 0 obj\n<</A 1{}.0>>\nendobj\n", "0".repeat(400));
        assert!(declined(&huge));
    }
}
