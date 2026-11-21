//! Encrypted inputs: the optimized output keeps the input's encryption, or
//! the input comes back unchanged.
//!
//! lopdf decrypts a document whose user password is empty while it loads it
//! (lopdf 0.47 `reader.rs`, `load_encrypted_document`): it keeps the
//! parameters in `Document::encryption_state`, removes `/Encrypt` from the
//! trailer and its dictionary from `objects`. Everything picamatl does then
//! works on plaintext, and a plain save would write an unencrypted file —
//! the permissions (no copying, no changes, ...) silently gone. Releases up
//! to and including 0.4.4 did exactly that.
//!
//! The policy, decided ONCE on the input by [`decide`]:
//!
//! * not encrypted: nothing changes ([`Decision::Plain`]);
//! * still encrypted after loading (a non-empty user password, so lopdf
//!   could not decrypt anything): the input is returned unchanged
//!   ([`Decision::Decline`]);
//! * decrypted, and the variant is one this module re-encrypts and proves
//!   ([`Decision::Reencrypt`]): the whole pipeline runs as for any other
//!   document, and [`reencrypt`] then writes the finished output encrypted
//!   with the input's own `/Encrypt` dictionary and file key;
//! * decrypted, but any other variant: the input is returned unchanged.
//!
//! # How the output is encrypted
//!
//! [`reencrypt`] works on the finished plaintext file (the bytes
//! `serialize::save_document` returns, after every post-pass), not on the
//! `Document`. lopdf's own encrypted save (`Document::encrypt` then save)
//! cannot write object streams — it falls back to one indirect object per
//! dictionary — and it re-serializes every object, undoing the real-literal
//! restoration of `src/reals.rs`. Working on the finished bytes keeps both:
//!
//! * each indirect object keeps its exact bytes, except its string tokens
//!   and, for a stream, its payload (and `/Length`), which are replaced by
//!   what lopdf's `encryption::encrypt_object` makes of the parsed object —
//!   lopdf's crypto, lopdf's exemptions (cross-reference streams, a
//!   signature's `/Contents`, `/EncryptMetadata false`), nothing hand-rolled;
//! * an object stream is encrypted as one stream, so the objects packed in
//!   it are not encrypted a second time (ISO 32000-1 7.5.7);
//! * the `/Encrypt` dictionary is the input's own dictionary, unencrypted,
//!   as an indirect object outside every object stream, and the
//!   cross-reference section is rebuilt with the new offsets plus
//!   `/Encrypt`. The trailer `/ID` is the output's own (it is the input's:
//!   picamatl keeps `/ID`), and is checked to match the first `/ID` string
//!   the file key was derived from.
//!
//! The result is then loaded back with lopdf, which decrypts it with the
//! empty password like any other input: the encryption parameters and the
//! file key must equal the input's, and every object must equal the
//! plaintext file's object. Anything short of that, or any step that meets
//! bytes not shaped the way lopdf's writer emits them, returns `None` and the
//! caller hands back the input unchanged.

use lopdf::encryption::encrypt_object;
use lopdf::xref::{XrefEntry, XrefType};
use lopdf::{Dictionary, Document, EncryptionState, Object, ObjectId, StringFormat, Writer};

use crate::serialize::{compress_xref_stream, find_sub};
use crate::DeflateBackend;

/// What to do with an input, decided once by [`decide`].
pub(crate) enum Decision {
    /// The input was not encrypted.
    Plain,
    /// Return the input unchanged.
    Decline,
    /// Optimize, then [`reencrypt`] the output with this plan.
    Reencrypt(Box<Plan>),
}

/// Everything [`reencrypt`] needs, taken from the input.
pub(crate) struct Plan {
    /// lopdf's decryption parameters for the input, file key included.
    state: EncryptionState,
    /// The input's `/Encrypt` dictionary, as it was in the file.
    dict: Dictionary,
    /// The first `/ID` string: R2-R4 derive the file key from it.
    id0: Vec<u8>,
    /// The lowest header version the security handler needs.
    pub(crate) min_version: (u32, u32),
}

/// Keys an `/Encrypt` dictionary of the standard security handler may carry
/// here. Anything else (`/EFF`, `/Recipients`, `/SubFilter`, a private key)
/// means a variant lopdf's model does not describe, and declines.
const ALLOWED_KEYS: &[&[u8]] = &[
    b"Filter",
    b"V",
    b"R",
    b"Length",
    b"O",
    b"U",
    b"P",
    b"EncryptMetadata",
    b"CF",
    b"StmF",
    b"StrF",
    b"OE",
    b"UE",
    b"Perms",
];

/// Decide, once and on the input, how an encrypted document is handled.
/// `input` is the raw file, needed to read the `/Encrypt` dictionary that
/// lopdf dropped while decrypting.
pub(crate) fn decide(doc: &Document, input: &[u8]) -> Decision {
    if doc.is_encrypted() {
        // lopdf could not decrypt (a user password is needed): it loaded no
        // objects, so there is nothing to optimize.
        return Decision::Decline;
    }
    let Some(state) = doc.encryption_state.as_ref() else {
        return Decision::Plain;
    };
    match plan(doc, input, state) {
        Some(plan) => Decision::Reencrypt(Box::new(plan)),
        None => Decision::Decline,
    }
}

fn plan(doc: &Document, input: &[u8], state: &EncryptionState) -> Option<Plan> {
    let dict = original_encrypt_dict(doc, input, state)?;
    let min_version = supported_variant(&dict, state)?;
    let id0 = match doc.trailer.get(b"ID") {
        Ok(Object::Array(ids)) => match ids.first() {
            Some(Object::String(id, _)) => id.clone(),
            _ => return None,
        },
        _ => return None,
    };
    // A stream with its own crypt filter (`/Filter /Crypt`) is not
    // something this module has checked against any reader.
    if doc
        .objects
        .values()
        .any(|o| matches!(o, Object::Stream(s) if has_crypt_filter(&s.dict)))
    {
        return None;
    }
    // `/EncryptMetadata false` exempts the DOCUMENT metadata stream only
    // (ISO 32000-1 Table 20): the catalog's. lopdf exempts every stream whose
    // `/Type` is `/Metadata`, so any other one (a page's XMP packet) was left
    // as ciphertext when the input was decrypted. Decline those documents.
    if !state.encrypt_metadata() && has_non_catalog_metadata(doc) {
        return None;
    }
    Some(Plan {
        state: state.clone(),
        dict,
        id0,
        min_version,
    })
}

fn has_crypt_filter(dict: &Dictionary) -> bool {
    match dict.get(b"Filter") {
        Ok(Object::Name(n)) => n == b"Crypt",
        Ok(Object::Array(a)) => a
            .iter()
            .any(|f| matches!(f, Object::Name(n) if n == b"Crypt")),
        _ => false,
    }
}

/// Whether any object other than the catalog's `/Metadata` stream is, or
/// holds, a dictionary typed `/Metadata`.
fn has_non_catalog_metadata(doc: &Document) -> bool {
    let catalog_meta = doc
        .catalog()
        .ok()
        .and_then(|c| c.get(b"Metadata").ok())
        .and_then(|m| m.as_reference().ok());
    fn typed_metadata(o: &Object, depth: usize) -> bool {
        if depth > 32 {
            return true;
        }
        match o {
            Object::Dictionary(d) => {
                d.has_type(b"Metadata") || d.iter().any(|(_, v)| typed_metadata(v, depth + 1))
            }
            Object::Stream(s) => {
                s.dict.has_type(b"Metadata")
                    || s.dict.iter().any(|(_, v)| typed_metadata(v, depth + 1))
            }
            Object::Array(a) => a.iter().any(|v| typed_metadata(v, depth + 1)),
            _ => false,
        }
    }
    doc.objects
        .iter()
        .any(|(id, o)| Some(*id) != catalog_meta && typed_metadata(o, 0))
}

/// The input's `/Encrypt` dictionary. lopdf removed it from `objects` while
/// decrypting, so it is re-read from the input's bytes at the offset the
/// input's own cross-reference table gives, parsed by lopdf (as the one
/// object of a minimal document), and checked: lopdf must derive the very
/// file key it decrypted the input with from it.
fn original_encrypt_dict(
    doc: &Document,
    input: &[u8],
    state: &EncryptionState,
) -> Option<Dictionary> {
    let id = state.encrypt_object_id()?;
    let offset = match doc.reference_table.get(id.0)? {
        XrefEntry::Normal { offset, generation } if *generation == id.1 => *offset as usize,
        _ => return None,
    };
    let span = input.get(offset..)?;
    let span = &span[..span.len().min(1 << 16)];
    let header = format!("{} {} obj", id.0, id.1);
    if !span.starts_with(header.as_bytes()) {
        return None;
    }
    let body_end = find_sub(span, b"endobj", header.len())?;
    let body = &span[header.len()..body_end];

    let mut mini: Vec<u8> = Vec::with_capacity(body.len() + 256);
    mini.extend_from_slice(b"%PDF-1.7\n");
    let o1 = mini.len();
    mini.extend_from_slice(b"1 0 obj\n<</Type/Catalog/Pages 2 0 R>>\nendobj\n");
    let o2 = mini.len();
    mini.extend_from_slice(b"2 0 obj\n<</Type/Pages/Kids[]/Count 0>>\nendobj\n");
    let o3 = mini.len();
    mini.extend_from_slice(b"3 0 obj\n");
    mini.extend_from_slice(body);
    mini.extend_from_slice(b"\nendobj\n");
    let xref_at = mini.len();
    mini.extend_from_slice(b"xref\n0 4\n0000000000 65535 f \n");
    for o in [o1, o2, o3] {
        mini.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    mini.extend_from_slice(
        format!("trailer\n<</Size 4/Root 1 0 R>>\nstartxref\n{xref_at}\n%%EOF").as_bytes(),
    );
    let parsed = Document::load_mem(&mini).ok()?;
    let dict = match parsed.objects.get(&(3, 0))? {
        Object::Dictionary(d) => d.clone(),
        _ => return None,
    };

    // Proof that this is the dictionary lopdf decrypted with: rebuild the
    // input's encryption context and let lopdf derive the key again.
    let mut probe = Document::new();
    probe.objects.insert(id, Object::Dictionary(dict.clone()));
    probe.trailer.set("Encrypt", Object::Reference(id));
    if let Ok(ids) = doc.trailer.get(b"ID") {
        probe.trailer.set("ID", ids.clone());
    }
    let again = EncryptionState::decode(&probe, "").ok()?;
    if !same_state(&again, state) {
        return None;
    }
    Some(dict)
}

/// The two states encrypt and decrypt identically and describe the same
/// `/Encrypt` dictionary.
fn same_state(a: &EncryptionState, b: &EncryptionState) -> bool {
    a.version() == b.version()
        && a.revision() == b.revision()
        && a.key_length() == b.key_length()
        && a.encrypt_metadata() == b.encrypt_metadata()
        && a.file_encryption_key() == b.file_encryption_key()
        && a.default_stream_filter() == b.default_stream_filter()
        && a.default_string_filter() == b.default_string_filter()
        && a.owner_value() == b.owner_value()
        && a.owner_encrypted() == b.owner_encrypted()
        && a.user_value() == b.user_value()
        && a.user_encrypted() == b.user_encrypted()
        && a.permissions() == b.permissions()
        && a.permission_encrypted() == b.permission_encrypted()
        && a.crypt_filters().len() == b.crypt_filters().len()
        && a.crypt_filters()
            .iter()
            .zip(b.crypt_filters())
            .all(|((an, af), (bn, bf))| an == bn && af.method() == bf.method())
}

/// The variants this module re-encrypts, each one measured against poppler,
/// PDFium, Ghostscript and qpdf (docs/hunts/encrypted-inputs-notes.md):
/// RC4 under V1/R2, V1/R3 and V2/R3 (40 to 128 bits), V4/R4 with one RC4 (`/V2`)
/// or AES-128 (`/AESV2`) crypt filter for both strings and streams, and
/// V5/R6 with one AES-256 (`/AESV3`) crypt filter. Returns the lowest header
/// version the handler needs; `None` declines.
fn supported_variant(dict: &Dictionary, state: &EncryptionState) -> Option<(u32, u32)> {
    if !matches!(dict.get(b"Filter"), Ok(Object::Name(n)) if n == b"Standard") {
        return None;
    }
    if dict
        .iter()
        .any(|(k, _)| !ALLOWED_KEYS.contains(&k.as_slice()))
    {
        return None;
    }
    let int = |key: &[u8]| match dict.get(key) {
        Ok(Object::Integer(i)) => Some(*i),
        _ => None,
    };
    let (v, r) = (int(b"V")?, int(b"R")?);
    if (v, r) != (state.version(), state.revision()) {
        return None;
    }
    match dict.get(b"EncryptMetadata") {
        Err(_) => {}
        Ok(Object::Boolean(_)) if v >= 4 => {}
        Ok(_) => return None,
    }
    match (v, r) {
        // V1 is the 40-bit RC4 algorithm. R2 is its original handler; R3
        // with V1 is what a 40-bit file gets when it denies any of the
        // revision-3 permissions (ISO 32000-1 Table 21, `R`):
        // `corpus/adobe-spec.pdf` is such a file (`/V 1/R 3/Length 40`).
        (1, 2 | 3) => {
            if dict.has(b"Length") && int(b"Length")? != 40 {
                return None;
            }
            Some(if r == 2 { (1, 1) } else { (1, 4) })
        }
        (2, 3) => {
            let bits = int(b"Length").unwrap_or(40);
            if !(40..=128).contains(&bits) || bits % 8 != 0 {
                return None;
            }
            Some((1, 4))
        }
        (4, 4) => {
            let cfm = single_crypt_filter(dict, state)?;
            match cfm.as_slice() {
                b"V2" => Some((1, 5)),
                b"AESV2" => Some((1, 6)),
                _ => None,
            }
        }
        (5, 6) => {
            if single_crypt_filter(dict, state)? != b"AESV3" {
                return None;
            }
            // ISO 32000-2 (PDF 2.0) defines R6; under 1.7 it is Adobe's
            // extension level 8, which lives in the catalog (kept as it
            // arrived). The header floor stays at 1.7, the version every
            // AES-256 writer tested here emits.
            Some((1, 7))
        }
        _ => None,
    }
}

/// The one crypt filter `/StmF` and `/StrF` both name, as its `/CFM`.
/// Identity filters, two different filters, an `/AuthEvent` other than
/// `/DocOpen` or any unknown crypt filter key decline.
fn single_crypt_filter(dict: &Dictionary, state: &EncryptionState) -> Option<Vec<u8>> {
    let name = |key: &[u8]| match dict.get(key) {
        Ok(Object::Name(n)) => Some(n.clone()),
        _ => None,
    };
    let (stm, str_) = (name(b"StmF")?, name(b"StrF")?);
    if stm != str_ || stm == b"Identity" {
        return None;
    }
    if state.default_stream_filter() != stm || state.default_string_filter() != stm {
        return None;
    }
    let cf = match dict.get(b"CF") {
        Ok(Object::Dictionary(cf)) => cf,
        _ => return None,
    };
    if cf.len() != 1 {
        return None;
    }
    let filter = match cf.get(&stm) {
        Ok(Object::Dictionary(f)) => f,
        _ => return None,
    };
    for (k, v) in filter.iter() {
        match (k.as_slice(), v) {
            (b"Type", Object::Name(n)) if n == b"CryptFilter" => {}
            (b"CFM", Object::Name(_)) | (b"Length", Object::Integer(_)) => {}
            (b"AuthEvent", Object::Name(n)) if n == b"DocOpen" => {}
            _ => return None,
        }
    }
    let cfm = match filter.get(b"CFM") {
        Ok(Object::Name(n)) => n.clone(),
        _ => return None,
    };
    if state.get_stream_filter().method() != cfm.as_slice()
        || state.get_string_filter().method() != cfm.as_slice()
    {
        return None;
    }
    Some(cfm)
}

/// Encrypt the finished plaintext file `plain` (written by
/// `serialize::save_document`) with the input's encryption. `None` when any
/// step or the decode-back proof fails; the caller then returns the input.
pub(crate) fn reencrypt(plain: &[u8], plan: &Plan, backend: DeflateBackend) -> Option<Vec<u8>> {
    let doc = Document::load_mem(plain).ok()?;
    if doc.was_encrypted() || doc.trailer.has(b"Encrypt") {
        return None;
    }
    // The file key of R2-R4 is derived from the first /ID string: the output
    // must carry the input's.
    match doc.trailer.get(b"ID") {
        Ok(Object::Array(ids)) => match ids.first() {
            Some(Object::String(id, _)) if *id == plan.id0 => {}
            _ => return None,
        },
        _ => return None,
    }

    let xref_at = startxref(plain)?;
    let stream_xref = matches!(
        doc.reference_table.cross_reference_type,
        XrefType::CrossReferenceStream
    );
    if stream_xref != !plain.get(xref_at..)?.starts_with(b"xref") {
        return None;
    }

    // Every indirect object written in the clear, in file order.
    let mut normal: Vec<(usize, u32, u16)> = Vec::new();
    let mut old_xref_id = None;
    for (&id, entry) in &doc.reference_table.entries {
        if let XrefEntry::Normal { offset, generation } = *entry {
            let offset = offset as usize;
            if offset == xref_at {
                if !stream_xref || old_xref_id.is_some() {
                    return None;
                }
                // The xref stream itself: rebuilt below, and its number goes
                // to the /Encrypt dictionary.
                old_xref_id = Some(id);
                continue;
            }
            if offset >= xref_at {
                return None;
            }
            normal.push((offset, id, generation));
        }
    }
    normal.sort_unstable();
    let first = normal.first().map_or(xref_at, |n| n.0);

    let mut out: Vec<u8> = Vec::with_capacity(plain.len() + plain.len() / 16 + 1024);
    out.extend_from_slice(plain.get(..first)?);
    let mut offsets: Vec<(u32, u16, usize)> = Vec::with_capacity(normal.len());
    for (i, &(offset, id, generation)) in normal.iter().enumerate() {
        let end = normal.get(i + 1).map_or(xref_at, |n| n.0);
        let span = plain.get(offset..end)?;
        let object = doc.objects.get(&(id, generation))?;
        offsets.push((id, generation, out.len()));
        encrypt_span(&mut out, span, (id, generation), object, &plan.state)?;
    }

    if stream_xref && old_xref_id.is_none() {
        return None;
    }
    let mut entries = doc.reference_table.entries.clone();
    if let Some(id) = old_xref_id {
        entries.remove(&id);
    }
    let max_id = entries.keys().copied().max().unwrap_or(0);
    // The /Encrypt dictionary: never encrypted, never in an object stream.
    let encrypt_id = match old_xref_id {
        Some(id) => id,
        None => max_id.checked_add(1)?,
    };
    let encrypt_at = out.len();
    out.extend_from_slice(format!("{encrypt_id} 0 obj\n").as_bytes());
    Writer::write_object(&mut out, &Object::Dictionary(plan.dict.clone())).ok()?;
    out.extend_from_slice(b"\nendobj\n");

    // The cross-reference section, with the new offsets.
    for (id, generation, at) in offsets {
        entries.insert(
            id,
            XrefEntry::Normal {
                offset: u32::try_from(at).ok()?,
                generation,
            },
        );
    }
    entries.insert(
        encrypt_id,
        XrefEntry::Normal {
            offset: u32::try_from(encrypt_at).ok()?,
            generation: 0,
        },
    );
    let mut trailer = doc.trailer.clone();
    for key in [
        b"Type".as_slice(),
        b"Size",
        b"W",
        b"Index",
        b"Length",
        b"Filter",
        b"DecodeParms",
        b"Prev",
        b"XRefStm",
    ] {
        trailer.remove(key);
    }
    trailer.set("Encrypt", Object::Reference((encrypt_id, 0)));
    let new_xref_at = out.len();
    if stream_xref {
        let xref_id = max_id.max(encrypt_id).checked_add(1)?;
        entries.insert(
            xref_id,
            XrefEntry::Normal {
                offset: u32::try_from(new_xref_at).ok()?,
                generation: 0,
            },
        );
        let (rows, index) = xref_stream_rows(&entries)?;
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"XRef".to_vec()));
        for (k, v) in trailer.iter() {
            dict.set(k.clone(), v.clone());
        }
        dict.set("Size", i64::from(xref_id) + 1);
        dict.set("W", Object::Array(vec![1.into(), 4.into(), 2.into()]));
        dict.set("Index", Object::Array(index));
        dict.set("Length", rows.len() as i64);
        out.extend_from_slice(format!("{xref_id} 0 obj\n").as_bytes());
        Writer::write_object(&mut out, &Object::Dictionary(dict)).ok()?;
        out.extend_from_slice(b"stream\n");
        out.extend_from_slice(&rows);
        out.extend_from_slice(b"\nendstream \nendobj\n");
    } else {
        write_classic_xref(&mut out, &entries)?;
        trailer.set("Size", i64::from(encrypt_id) + 1);
        out.extend_from_slice(b"trailer\n");
        Writer::write_object(&mut out, &Object::Dictionary(trailer)).ok()?;
    }
    out.extend_from_slice(format!("\nstartxref\n{new_xref_at}\n%%EOF").as_bytes());
    let out = if stream_xref {
        compress_xref_stream(out, backend)
    } else {
        out
    };

    proves_out(&out, &doc, plan).then_some(out)
}

/// Write one indirect object, encrypted. `span` is its plaintext bytes as
/// lopdf's writer framed them (`N G obj\n...endobj\n`), `object` its parsed
/// form. Only string tokens and a stream payload (with its `/Length`)
/// change; every other byte, including restored real literals, is copied.
fn encrypt_span(
    out: &mut Vec<u8>,
    span: &[u8],
    id: ObjectId,
    object: &Object,
    state: &EncryptionState,
) -> Option<()> {
    let header = format!("{} {} obj\n", id.0, id.1);
    if !span.starts_with(header.as_bytes()) {
        return None;
    }
    let mut encrypted = object.clone();
    encrypt_object(state, id, &mut encrypted).ok()?;

    match (object, &encrypted) {
        (Object::Stream(plain), Object::Stream(enc)) => {
            let tail: &[u8] = b"\nendstream \nendobj\n";
            let content_end = span.len().checked_sub(tail.len())?;
            if &span[content_end..] != tail {
                return None;
            }
            let content_start = content_end.checked_sub(plain.content.len())?;
            if span.get(content_start..content_end)? != plain.content.as_slice() {
                return None;
            }
            let dict_end = content_start.checked_sub(b"stream\n".len())?;
            if span.get(dict_end..content_start)? != b"stream\n" {
                return None;
            }
            let dict = span.get(header.len()..dict_end)?;
            let mut dict = replace_strings(
                dict,
                &collect_strings(&Object::Dictionary(plain.dict.clone())),
                &collect_strings(&Object::Dictionary(enc.dict.clone())),
            )?;
            if enc.content.len() != plain.content.len() {
                dict = replace_length(&dict, plain.content.len(), enc.content.len())?;
            }
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(&dict);
            out.extend_from_slice(b"stream\n");
            out.extend_from_slice(&enc.content);
            out.extend_from_slice(tail);
        }
        (Object::Stream(_), _) | (_, Object::Stream(_)) => return None,
        _ => {
            let body = span.get(header.len()..)?;
            let body =
                replace_strings(body, &collect_strings(object), &collect_strings(&encrypted))?;
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(&body);
        }
    }
    Some(())
}

/// Every string in `object`, in the order lopdf's writer emits them (the
/// stream payload is not a string; a stream contributes its dictionary).
fn collect_strings(object: &Object) -> Vec<(Vec<u8>, StringFormat)> {
    fn walk(o: &Object, acc: &mut Vec<(Vec<u8>, StringFormat)>) {
        match o {
            Object::String(s, f) => acc.push((s.clone(), *f)),
            Object::Array(a) => a.iter().for_each(|v| walk(v, acc)),
            Object::Dictionary(d) => d.iter().for_each(|(_, v)| walk(v, acc)),
            Object::Stream(s) => s.dict.iter().for_each(|(_, v)| walk(v, acc)),
            _ => {}
        }
    }
    let mut acc = Vec::new();
    walk(object, &mut acc);
    acc
}

fn write_string(s: &[u8], f: StringFormat) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(s.len() + 2);
    Writer::write_object(&mut buf, &Object::String(s.to_vec(), f)).ok()?;
    Some(buf)
}

/// Byte spans of the string tokens in lopdf-written object syntax: literal
/// `(...)` (balanced parentheses, backslash escapes) and hexadecimal `<...>`.
/// Names escape every delimiter (`#28`), the writer emits no comments, and
/// nothing else in its output opens a string.
fn string_tokens(body: &[u8]) -> Option<Vec<(usize, usize)>> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < body.len() {
        match body[i] {
            b'(' => {
                let start = i;
                let mut depth = 0usize;
                loop {
                    match *body.get(i)? {
                        b'\\' => i += 1,
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                spans.push((start, i + 1));
                i += 1;
            }
            b'<' if body.get(i + 1) == Some(&b'<') => i += 2,
            b'<' => {
                let start = i;
                i += find_sub(body, b">", i)? - i;
                spans.push((start, i + 1));
                i += 1;
            }
            _ => i += 1,
        }
    }
    Some(spans)
}

/// Replace the string tokens of `body`, which must spell exactly the
/// strings `plain` (in order), by the same strings encrypted (`enc`).
fn replace_strings(
    body: &[u8],
    plain: &[(Vec<u8>, StringFormat)],
    enc: &[(Vec<u8>, StringFormat)],
) -> Option<Vec<u8>> {
    let spans = string_tokens(body)?;
    if spans.len() != plain.len() || plain.len() != enc.len() {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() + 32 * spans.len());
    let mut cursor = 0;
    for (&(start, end), ((ps, pf), (es, ef))) in spans.iter().zip(plain.iter().zip(enc)) {
        if pf != ef || write_string(ps, *pf)? != body[start..end] {
            return None;
        }
        out.extend_from_slice(&body[cursor..start]);
        out.extend_from_slice(&write_string(es, *ef)?);
        cursor = end;
    }
    out.extend_from_slice(&body[cursor..]);
    Some(out)
}

/// Rewrite the top-level `/Length <old>` of a stream dictionary to `new`.
/// The key must occur exactly once at depth 1, as a direct integer.
fn replace_length(dict: &[u8], old: usize, new: usize) -> Option<Vec<u8>> {
    // String spans are sorted and disjoint: step over each as it comes, so
    // the scan stays linear however many strings the dictionary holds.
    let strings = string_tokens(dict)?;
    let mut next_string = strings.iter().peekable();
    let key = b"/Length ";
    let mut found = None;
    let mut depth = 0i32;
    let mut i = 0;
    while i < dict.len() {
        if let Some(&&(start, end)) = next_string.peek() {
            if i == start {
                i = end;
                next_string.next();
                continue;
            }
        }
        if dict[i..].starts_with(b"<<") {
            depth += 1;
            i += 2;
            continue;
        }
        if dict[i..].starts_with(b">>") {
            depth -= 1;
            i += 2;
            continue;
        }
        if depth == 1 && dict[i..].starts_with(key) {
            if found.is_some() {
                return None;
            }
            found = Some(i + key.len());
        }
        i += 1;
    }
    let at = found?;
    let digits = old.to_string();
    if !dict[at..].starts_with(digits.as_bytes()) {
        return None;
    }
    let after = at + digits.len();
    if dict
        .get(after)
        .is_some_and(|b| b.is_ascii_digit() || *b == b' ')
    {
        // `/Length 12 0 R` or a longer number: not the direct value.
        return None;
    }
    let mut out = Vec::with_capacity(dict.len() + 4);
    out.extend_from_slice(&dict[..at]);
    out.extend_from_slice(new.to_string().as_bytes());
    out.extend_from_slice(&dict[after..]);
    Some(out)
}

fn startxref(file: &[u8]) -> Option<usize> {
    let sx = file.windows(9).rposition(|w| w == b"startxref")?;
    let mut p = sx + 9;
    while file.get(p).is_some_and(u8::is_ascii_whitespace) {
        p += 1;
    }
    let start = p;
    while file.get(p).is_some_and(u8::is_ascii_digit) {
        p += 1;
    }
    std::str::from_utf8(file.get(start..p)?).ok()?.parse().ok()
}

/// Group present ids into the contiguous runs a cross-reference section is
/// made of, object 0 excluded (as lopdf's writer does).
fn sections(entries: &std::collections::BTreeMap<u32, XrefEntry>) -> Vec<(u32, Vec<&XrefEntry>)> {
    let mut out: Vec<(u32, Vec<&XrefEntry>)> = Vec::new();
    for (&id, entry) in entries.range(1..) {
        match out.last_mut() {
            Some((start, run)) if *start as usize + run.len() == id as usize => run.push(entry),
            _ => out.push((id, vec![entry])),
        }
    }
    out
}

/// Uncompressed `/W [1 4 2]` rows and the `/Index` array, as lopdf writes
/// them; `serialize::compress_xref_stream` deflates them afterwards.
fn xref_stream_rows(
    entries: &std::collections::BTreeMap<u32, XrefEntry>,
) -> Option<(Vec<u8>, Vec<Object>)> {
    let mut rows = Vec::new();
    let mut index = Vec::new();
    for (start, run) in sections(entries) {
        index.push(Object::Integer(i64::from(start)));
        index.push(Object::Integer(run.len() as i64));
        for (id, entry) in (start..).zip(run) {
            match *entry {
                XrefEntry::Free => {
                    rows.push(0);
                    rows.extend(id.to_be_bytes());
                    rows.extend([0, 0]);
                }
                XrefEntry::UnusableFree => {
                    rows.push(0);
                    rows.extend(id.to_be_bytes());
                    rows.extend(65535_u16.to_be_bytes());
                }
                XrefEntry::Normal { offset, generation } => {
                    rows.push(1);
                    rows.extend(offset.to_be_bytes());
                    rows.extend(generation.to_be_bytes());
                }
                XrefEntry::Compressed { container, index } => {
                    rows.push(2);
                    rows.extend(container.to_be_bytes());
                    rows.extend(index.to_be_bytes());
                }
            }
        }
    }
    Some((rows, index))
}

/// A classic `xref` table in lopdf's layout (object 0 joins the first run
/// when that starts at 1).
fn write_classic_xref(
    out: &mut Vec<u8>,
    entries: &std::collections::BTreeMap<u32, XrefEntry>,
) -> Option<()> {
    let zero = XrefEntry::UnusableFree;
    let mut runs = sections(entries);
    if runs.first().is_some_and(|(start, _)| *start == 1) {
        runs[0].0 = 0;
        runs[0].1.insert(0, &zero);
    } else {
        runs.insert(0, (0, vec![&zero]));
    }
    out.extend_from_slice(b"xref\n");
    for (start, run) in runs {
        out.extend_from_slice(format!("{} {}\n", start, run.len()).as_bytes());
        for entry in run {
            if matches!(entry, XrefEntry::Compressed { .. }) {
                return None; // a table cannot address packed objects
            }
            entry.write_xref_entry(out).ok()?;
        }
    }
    Some(())
}

/// The decode-back proof: lopdf decrypts `out` with the empty password, with
/// the input's parameters and file key, to exactly the plaintext file's
/// objects and trailer.
fn proves_out(out: &[u8], plain: &Document, plan: &Plan) -> bool {
    let Ok(back) = Document::load_mem(out) else {
        return false;
    };
    if back.is_encrypted() {
        return false;
    }
    let Some(state) = back.encryption_state.as_ref() else {
        return false;
    };
    // lopdf trusts the object number it finds at an offset, so a stale xref
    // row would go unnoticed by the object comparison below: every in-use
    // row must land on its own `<id> <gen> obj` header.
    for (&id, entry) in &back.reference_table.entries {
        if let XrefEntry::Normal { offset, generation } = *entry {
            let header = format!("{id} {generation} obj");
            if !out
                .get(offset as usize..)
                .is_some_and(|rest| rest.starts_with(header.as_bytes()))
            {
                return false;
            }
        }
    }
    if !same_state(state, &plan.state) {
        return false;
    }
    let is_container = |o: &Object| matches!(o, Object::Stream(s) if s.dict.has_type(b"ObjStm") || s.dict.has_type(b"XRef"));
    let content = |d: &Document| {
        d.objects
            .iter()
            .filter(|(_, o)| !is_container(o))
            .map(|(id, _)| *id)
            .collect::<Vec<_>>()
    };
    if content(plain) != content(&back) {
        return false;
    }
    if !plain
        .objects
        .iter()
        .filter(|(_, o)| !is_container(o))
        .all(|(id, o)| {
            back.objects
                .get(id)
                .is_some_and(|b| crate::reals::equivalent(o, b))
        })
    {
        return false;
    }
    let strip = |t: &Dictionary| {
        let mut t = t.clone();
        for key in [
            b"Type".as_slice(),
            b"Size",
            b"W",
            b"Index",
            b"Length",
            b"Filter",
            b"DecodeParms",
            b"Encrypt",
        ] {
            t.remove(key);
        }
        t
    };
    strip(&plain.trailer) == strip(&back.trailer)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{optimize_with_options, OptimizeOptions};
    use lopdf::encryption::crypt_filters::{Aes128CryptFilter, Aes256CryptFilter, Rc4CryptFilter};
    use lopdf::{dictionary, EncryptionVersion, Permissions};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    /// The encryption variants the tests build with lopdf itself.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum Variant {
        /// RC4, 40-bit key, V1/R2.
        R2,
        /// RC4, 40-bit key, V2/R3.
        R3Rc4_40,
        /// RC4, 40-bit key, V1/R3: `corpus/adobe-spec.pdf`'s variant.
        V1R3,
        /// RC4, 128-bit key, V2/R3.
        R3Rc4_128,
        /// One RC4 crypt filter, V4/R4.
        R4Rc4,
        /// One AES-128 crypt filter, V4/R4.
        R4Aes,
        /// V4/R4 AES-128 with `/EncryptMetadata false`.
        R4AesClearMetadata,
        /// AES-256, V5/R6.
        R6,
        /// The deprecated AES-256 R5: lopdf decrypts it, picamatl declines.
        R5,
    }

    pub(crate) const ALL_SUPPORTED: [Variant; 8] = [
        Variant::R2,
        Variant::V1R3,
        Variant::R3Rc4_40,
        Variant::R3Rc4_128,
        Variant::R4Rc4,
        Variant::R4Aes,
        Variant::R4AesClearMetadata,
        Variant::R6,
    ];

    /// No copying, no changes, no annotations, low-resolution printing only.
    pub(crate) fn restricted() -> Permissions {
        Permissions::PRINTABLE | Permissions::COPYABLE_FOR_ACCESSIBILITY
    }

    /// `pdf`, encrypted by lopdf with `variant`, owner password "owner".
    pub(crate) fn encrypt_pdf(pdf: &[u8], variant: Variant, user: &str) -> Vec<u8> {
        let mut doc = Document::load_mem(pdf).unwrap();
        let id = Object::String(b"picamatl-enc-fixture".to_vec(), StringFormat::Hexadecimal);
        doc.trailer.set("ID", Object::Array(vec![id.clone(), id]));
        let permissions = restricted();
        let one = |f: Arc<dyn lopdf::encryption::crypt_filters::CryptFilter>| {
            BTreeMap::from([(b"StdCF".to_vec(), f)])
        };
        let key = [7u8; 32];
        #[allow(deprecated)]
        let version = match variant {
            Variant::R2 => EncryptionVersion::V1 {
                document: &doc,
                owner_password: "owner",
                user_password: user,
                permissions,
            },
            Variant::R3Rc4_40 | Variant::V1R3 | Variant::R3Rc4_128 => EncryptionVersion::V2 {
                document: &doc,
                owner_password: "owner",
                user_password: user,
                key_length: if matches!(variant, Variant::R3Rc4_128) {
                    128
                } else {
                    40
                },
                permissions,
            },
            Variant::R4Rc4 | Variant::R4Aes | Variant::R4AesClearMetadata => {
                EncryptionVersion::V4 {
                    document: &doc,
                    encrypt_metadata: !matches!(variant, Variant::R4AesClearMetadata),
                    crypt_filters: if matches!(variant, Variant::R4Rc4) {
                        one(Arc::new(Rc4CryptFilter))
                    } else {
                        one(Arc::new(Aes128CryptFilter))
                    },
                    stream_filter: b"StdCF".to_vec(),
                    string_filter: b"StdCF".to_vec(),
                    owner_password: "owner",
                    user_password: user,
                    permissions,
                }
            }
            Variant::R6 => EncryptionVersion::V5 {
                encrypt_metadata: true,
                crypt_filters: one(Arc::new(Aes256CryptFilter)),
                file_encryption_key: &key,
                stream_filter: b"StdCF".to_vec(),
                string_filter: b"StdCF".to_vec(),
                owner_password: "owner",
                user_password: user,
                permissions,
            },
            Variant::R5 => EncryptionVersion::R5 {
                encrypt_metadata: true,
                crypt_filters: one(Arc::new(Aes256CryptFilter)),
                file_encryption_key: &key,
                stream_filter: b"StdCF".to_vec(),
                string_filter: b"StdCF".to_vec(),
                owner_password: "owner",
                user_password: user,
                permissions,
            },
        };
        let state = EncryptionState::try_from(version).unwrap();
        doc.encrypt(&state).unwrap();
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        if matches!(variant, Variant::V1R3) {
            // lopdf writes V2 for every R3 file. With a 40-bit key V1 and V2
            // derive the same key and the same /U (Algorithms 2 and 5 do not
            // read /V), so flipping the digit gives a valid V1/R3 file.
            let at = find_sub(&out, b"/Filter/Standard/V 2/R 3/", 0).unwrap();
            out[at + b"/Filter/Standard/V ".len()] = b'1';
        }
        out
    }

    /// Version, revision, key length, `/EncryptMetadata`, permission bits
    /// and file key.
    pub(crate) type Params = (i64, i64, Option<usize>, bool, u64, Vec<u8>);

    /// The parameters a reader derives from a file's `/Encrypt` dictionary,
    /// key included, as lopdf decoded them.
    pub(crate) fn params(pdf: &[u8]) -> Option<Params> {
        let doc = Document::load_mem(pdf).unwrap();
        let s = doc.encryption_state.as_ref()?;
        Some((
            s.version(),
            s.revision(),
            s.key_length(),
            s.encrypt_metadata(),
            s.permissions().bits(),
            s.file_encryption_key().to_vec(),
        ))
    }

    /// A document worth rewriting (a 600 px JPEG drawn at 100 pt), with
    /// strings in a non-stream object and in a stream dictionary.
    pub(crate) fn rewritable_pdf() -> Vec<u8> {
        let mut doc = Document::load_mem(&crate::tests::build_pdf(600, 100)).unwrap();
        let info = doc.add_object(dictionary! {
            "Title" => Object::string_literal("Encrypted (fixture) \\ with \r CR"),
            "Keywords" => Object::String((0u8..=255).collect(), StringFormat::Hexadecimal),
        });
        doc.trailer.set("Info", info);
        let page = *doc.get_pages().values().next().unwrap();
        let content = doc.get_page_contents(page)[0];
        if let Ok(Object::Stream(s)) = doc.get_object_mut(content) {
            s.dict.set(
                "PieceInfoNote",
                Object::string_literal("a string in a stream dict"),
            );
        }
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    #[test]
    fn empty_user_password_input_stays_encrypted_with_its_permissions() {
        let plain = rewritable_pdf();
        for variant in ALL_SUPPORTED {
            let input = encrypt_pdf(&plain, variant, "");
            let out = optimize_with_options(&input, OptimizeOptions::default());
            assert!(
                out.len() < input.len(),
                "{variant:?}: must still be optimized"
            );
            assert!(
                find_sub(&out, b"/Type/ObjStm", 0).is_some(),
                "{variant:?}: the encrypted output keeps object streams"
            );
            assert!(
                find_sub(&out, b"/Encrypt", 0).is_some(),
                "{variant:?}: the output lost its /Encrypt"
            );
            assert_eq!(
                params(&out),
                params(&input),
                "{variant:?}: parameters must not move"
            );
            // The header covers the security handler (ISO 32000-1 Table 20
            // and 7.6.5: AES-128 is PDF 1.6; R6 is ISO 32000-2 or 1.7 with
            // Adobe's extension).
            let floor = match variant {
                Variant::R2 => (1, 1),
                Variant::V1R3 | Variant::R3Rc4_40 | Variant::R3Rc4_128 => (1, 4),
                Variant::R4Rc4 => (1, 5),
                Variant::R4Aes | Variant::R4AesClearMetadata => (1, 6),
                Variant::R6 | Variant::R5 => (1, 7),
            };
            let header = std::str::from_utf8(&out[5..8]).unwrap();
            let (major, minor) = header.split_once('.').unwrap();
            let version: (u32, u32) = (major.parse().unwrap(), minor.parse().unwrap());
            assert!(
                version >= floor,
                "{variant:?}: header {header} below {floor:?}"
            );
            let permissions = Permissions::from_bits_retain(params(&out).unwrap().4);
            assert!(
                !permissions.contains(Permissions::COPYABLE)
                    && !permissions.contains(Permissions::MODIFIABLE),
                "{variant:?}: the restrictions must survive"
            );
            // The strings decrypt back to the input's.
            let doc = Document::load_mem(&out).unwrap();
            let info = doc
                .trailer
                .get(b"Info")
                .and_then(|i| doc.get_dictionary(i.as_reference()?))
                .unwrap();
            assert_eq!(
                info.get(b"Title").unwrap().as_str().unwrap(),
                b"Encrypted (fixture) \\ with \r CR",
                "{variant:?}"
            );
            assert_eq!(
                info.get(b"Keywords").unwrap().as_str().unwrap(),
                (0u8..=255).collect::<Vec<u8>>().as_slice(),
                "{variant:?}"
            );
        }
    }

    /// Files encrypted by qpdf (scripts/make-encrypted-fixtures.py), an
    /// independent producer: the three supported ones come back smaller
    /// with the same parameters, a user password and a page-level XMP
    /// packet under `/EncryptMetadata false` come back unchanged.
    #[test]
    fn qpdf_encrypted_fixtures() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/encrypted/");
        for (name, reencrypted) in [
            ("r3-rc4-128-restricted.pdf", true),
            ("r4-aes-objstm.pdf", true),
            ("r6-aes256-nometa-catonly-objstm.pdf", true),
            ("r4-aes-userpw.pdf", false),
            ("r4-aes-nometa-pagemeta.pdf", false),
        ] {
            let input = std::fs::read(format!("{dir}{name}")).unwrap();
            let out = optimize_with_options(&input, OptimizeOptions::default());
            if reencrypted {
                assert!(out.len() < input.len(), "{name}");
                assert_eq!(params(&out), params(&input), "{name}");
                let twice = optimize_with_options(&out, OptimizeOptions::default());
                assert_eq!(twice, out, "{name}: pass 2");
            } else {
                assert_eq!(out, input, "{name}");
            }
        }
    }

    #[test]
    fn second_pass_over_an_encrypted_output_is_identical() {
        let plain = rewritable_pdf();
        for variant in ALL_SUPPORTED {
            let input = encrypt_pdf(&plain, variant, "");
            let once = optimize_with_options(&input, OptimizeOptions::default());
            assert!(
                params(&once).is_some(),
                "{variant:?}: pass 1 must stay encrypted"
            );
            let twice = optimize_with_options(&once, OptimizeOptions::default());
            assert_eq!(twice, once, "{variant:?}");
        }
    }

    #[test]
    fn user_password_input_is_returned_unchanged() {
        // Pins the existing behaviour (main returns these unchanged too):
        // lopdf cannot decrypt without the password, so nothing may change.
        let plain = rewritable_pdf();
        for variant in [Variant::R3Rc4_40, Variant::R4Aes, Variant::R6] {
            let input = encrypt_pdf(&plain, variant, "secret");
            let out = optimize_with_options(&input, OptimizeOptions::default());
            assert_eq!(out, input, "{variant:?}");
        }
    }

    #[test]
    fn unsupported_variants_are_returned_unchanged() {
        let plain = rewritable_pdf();
        // R5, the deprecated AES-256 revision: lopdf decrypts it, picamatl
        // has not proved its re-encryption against any reader.
        let r5 = encrypt_pdf(&plain, Variant::R5, "");
        assert_eq!(optimize_with_options(&r5, OptimizeOptions::default()), r5);

        // `/EncryptMetadata false` with a page-level XMP packet: lopdf leaves
        // that packet undecrypted (it exempts every /Type /Metadata stream,
        // the spec only the catalog's), so the document is declined.
        let mut doc = Document::load_mem(&plain).unwrap();
        let meta = doc.add_object(lopdf::Stream::new(
            dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
            b"<x:xmpmeta xmlns:x='adobe:ns:meta/'/>".to_vec(),
        ));
        let page = *doc.get_pages().values().next().unwrap();
        doc.get_dictionary_mut(page).unwrap().set("Metadata", meta);
        let mut with_page_xmp = Vec::new();
        doc.save_to(&mut with_page_xmp).unwrap();
        let input = encrypt_pdf(&with_page_xmp, Variant::R4AesClearMetadata, "");
        assert_eq!(
            optimize_with_options(&input, OptimizeOptions::default()),
            input
        );
    }

    #[test]
    fn opt_in_passes_keep_the_encryption() {
        let plain = rewritable_pdf();
        let input = encrypt_pdf(&plain, Variant::R4Aes, "");
        for options in [
            OptimizeOptions::default().with_strip_metadata(true),
            OptimizeOptions::default().with_strip_private_data(true),
            OptimizeOptions::default().with_flatten_forms(true),
            OptimizeOptions::default().with_pack_object_streams(false),
            OptimizeOptions::default().with_deflate_backend(DeflateBackend::Zopfli),
        ] {
            let out = optimize_with_options(&input, options);
            assert!(out.len() < input.len());
            assert_eq!(params(&out), params(&input), "{options:?}");
        }
    }

    #[test]
    fn string_tokens_follow_lopdf_syntax() {
        let body = b"<</A(x\\)y(z)w)/B<0aFF>/C<</D()>>/E[(\\\\)<>]>>";
        let spans = string_tokens(body).unwrap();
        let tokens: Vec<&[u8]> = spans.iter().map(|&(s, e)| &body[s..e]).collect();
        assert_eq!(
            tokens,
            vec![
                b"(x\\)y(z)w)".as_slice(),
                b"<0aFF>",
                b"()",
                b"(\\\\)",
                b"<>"
            ]
        );
        assert!(string_tokens(b"<</A(unterminated>>").is_none());
    }

    #[test]
    fn replace_length_touches_only_the_top_level_direct_value() {
        assert_eq!(
            replace_length(b"<</Length 12/Filter/FlateDecode>>", 12, 48).unwrap(),
            b"<</Length 48/Filter/FlateDecode>>"
        );
        // A nested /Length and a /Length1 are not the stream's length.
        assert_eq!(
            replace_length(b"<</D<</Length 12>>/Length1 9/Length 12>>", 12, 7).unwrap(),
            b"<</D<</Length 12>>/Length1 9/Length 7>>"
        );
        // An indirect length, a wrong old value or a duplicate key decline.
        assert!(replace_length(b"<</Length 12 0 R>>", 12, 7).is_none());
        assert!(replace_length(b"<</Length 13>>", 12, 7).is_none());
        assert!(replace_length(b"<</Length 12/Length 12>>", 12, 7).is_none());
        // A "/Length 12" inside a string is not a key.
        assert_eq!(
            replace_length(b"<</T(/Length 12)/Length 12>>", 12, 7).unwrap(),
            b"<</T(/Length 12)/Length 7>>"
        );
    }
}
