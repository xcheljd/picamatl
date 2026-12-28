//! Encrypted inputs: the optimized output keeps the input's encryption, or
//! the input comes back unchanged.
//!
//! lopdf decrypts a document whose user password is empty while it loads it
//! (lopdf 0.48 `reader.rs`, `load_encrypted_document`): it keeps the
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
//! dictionary. Working on the finished bytes keeps them:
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
//!   the file key was derived from;
//! * the document catalog is lifted out of its object stream and written as
//!   a top-level object, its strings encrypted under its own object key
//!   ([`lift_catalog`]). Everything else stays packed.
//!
//! # The catalog stays out of object streams
//!
//! Measured on an iPhone and an iPad (Apple PDFKit, 2026-12-25): an encrypted
//! file whose catalog sits in an object stream opens as BLANK pages, under
//! RC4 and AES alike. One-page variants with byte-identical streams isolated
//! it to that one object: with the catalog at top level, the information
//! dictionary, the page tree and the page may all stay packed. No reader in
//! the local checks notices (poppler, PDFium, Ghostscript, pdf.js and qpdf
//! render both layouts), so a clean local run is no evidence here; the rule
//! is enforced by [`proves_out`] instead. The PDF Association's errata to ISO
//! 32000-2:2020 state it too: 7.5.7 adds "the document catalog [...] in an
//! encrypted document" to the objects that shall not be stored in an object
//! stream. ISO 32000-1:2008 7.5.7 does not (it bars the catalog in linearized
//! files only). Its other entries hold here already: streams and objects of
//! a non-zero generation are never packed, the `/Encrypt` dictionary is
//! written at top level, and an object stream's `/Length` is direct.
//!
//! lopdf's writer packs every catalog and has no setting for it, so the
//! catalog is moved here, on the finished bytes. That keeps the change inside
//! the encrypted path (the unencrypted one cannot move by a byte) and
//! leaves the proof as it was: the lifted object must decrypt to the plaintext file's catalog.
//!
//! The result is then loaded back with lopdf, which decrypts it with the
//! empty password like any other input: the encryption parameters and the
//! file key must equal the input's, and every object must equal the
//! plaintext file's object. Anything short of that, or any step that meets
//! bytes not shaped the way lopdf's writer emits them, returns `None` and the
//! caller hands back the input unchanged.

use lopdf::encryption::encrypt_object;
use lopdf::xref::{XrefEntry, XrefType};
use lopdf::{
    Dictionary, Document, EncryptionState, Object, ObjectId, Stream, StringFormat, Writer,
};

use crate::deflate::{deflate_level9, deflate_zopfli, inflate_capped};
use crate::serialize::{compress_xref_stream, find_sub};
use crate::{DeflateBackend, MAX_REDEFLATE_BYTES};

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

    let lifted = lift_catalog(&doc, backend)?;
    let out = write_encrypted(plain, &doc, plan, lifted.as_ref(), backend)?;
    proves_out(&out, &doc, plan).then_some(out)
}

/// The catalog taken out of its object stream: what [`write_encrypted`]
/// writes in place of that stream. Plaintext, framed as lopdf's writer does.
struct Lifted {
    catalog: ObjectId,
    /// The catalog as an indirect object of its own.
    catalog_span: Vec<u8>,
    /// The object stream it was in, and its index there.
    container: u32,
    index: u16,
    /// That object stream without the catalog; `None` when the catalog was
    /// its only member and the stream goes away.
    rest: Option<(Vec<u8>, Object)>,
}

/// Take the catalog of the plaintext file `doc` out of its object stream (see
/// the module docs for why). `Some(None)` when it already is a top-level
/// object, `None` when the object stream is not shaped the way this crate
/// writes one.
///
/// The members' bytes are moved, never re-serialized.
fn lift_catalog(doc: &Document, backend: DeflateBackend) -> Option<Option<Lifted>> {
    let catalog = doc.trailer.get(b"Root").ok()?.as_reference().ok()?;
    let (container, index) = match *doc.reference_table.get(catalog.0)? {
        XrefEntry::Compressed { container, index } => (container, index),
        XrefEntry::Normal { .. } => return Some(None),
        _ => return None,
    };
    let Object::Stream(stream) = doc.objects.get(&(container, 0))? else {
        return None;
    };
    let (table, bodies) = read_object_stream(stream)?;

    let mut catalog_span = None;
    let mut new_header = String::with_capacity(16 * table.len());
    let mut new_bodies: Vec<u8> = Vec::with_capacity(bodies.len());
    let mut members = 0i64;
    for (i, &(id, start)) in table.iter().enumerate() {
        // Contiguous, ascending slices: a separator travels with its body.
        let end = table.get(i + 1).map_or(bodies.len(), |next| next.1);
        let body = bodies.get(start..end)?;
        if i == usize::from(index) {
            if id != catalog.0 {
                return None;
            }
            let mut span = format!("{} 0 obj\n", catalog.0).into_bytes();
            span.extend_from_slice(body.trim_ascii_end());
            span.extend_from_slice(b"\nendobj\n");
            catalog_span = Some(span);
        } else {
            new_header.push_str(&format!("{id} {} ", new_bodies.len()));
            new_bodies.extend_from_slice(body);
            members += 1;
        }
    }

    let rest = if members == 0 {
        None
    } else {
        // The table ends in a newline; a space is as valid. With a space, qpdf 12.3.2 warns "input stream is
        // complete but output may still be valid" on corpus/adobe-spec.pdf's
        // first object stream, whose Flate data is intact: its 64 KiB input
        // and output buffers happen to run out in the same inflate call.
        new_header.pop();
        new_header.push('\n');
        let mut dict = Dictionary::new();
        dict.set("Type", Object::Name(b"ObjStm".to_vec()));
        dict.set("N", members);
        dict.set("First", new_header.len() as i64);
        dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let mut payload = new_header.into_bytes();
        payload.append(&mut new_bodies);
        let mut deflated = deflate_level9(&payload)?;
        if backend == DeflateBackend::Zopfli {
            deflated = deflate_zopfli(&payload)
                .filter(|z| z.len() < deflated.len())
                .unwrap_or(deflated);
        }
        // `Stream::new` sets `/Length`.
        let stream = Stream::new(dict, deflated);
        let mut span = format!("{container} 0 obj\n").into_bytes();
        Writer::write_object(&mut span, &Object::Dictionary(stream.dict.clone())).ok()?;
        span.extend_from_slice(b"stream\n");
        span.extend_from_slice(&stream.content);
        span.extend_from_slice(STREAM_TAIL);
        Some((span, Object::Stream(stream)))
    };
    Some(Some(Lifted {
        catalog,
        catalog_span: catalog_span?,
        container,
        index,
        rest,
    }))
}

/// An object stream's members: object number, offset.
type OffsetTable = Vec<(u32, usize)>;

/// The offset table of an object stream shaped the way this crate writes one
/// (Flate, no predictor, no `/Extends`, first member at offset 0), and the
/// bytes from `/First` on, which the offsets count from.
fn read_object_stream(stream: &Stream) -> Option<(OffsetTable, Vec<u8>)> {
    let int = |key: &[u8]| usize::try_from(stream.dict.get(key).ok()?.as_i64().ok()?).ok();
    if !matches!(stream.dict.get(b"Filter"), Ok(Object::Name(n)) if n == b"FlateDecode")
        || stream.dict.has(b"DecodeParms")
        || stream.dict.has(b"Extends")
    {
        return None;
    }
    let mut payload = inflate_capped(&stream.content, MAX_REDEFLATE_BYTES)?;
    let first = int(b"First")?;
    let mut numbers = std::str::from_utf8(payload.get(..first)?)
        .ok()?
        .split_ascii_whitespace();
    let mut table = Vec::new();
    while let Some(id) = numbers.next() {
        table.push((id.parse().ok()?, numbers.next()?.parse().ok()?));
    }
    if table.len() != int(b"N")? || table.first()?.1 != 0 {
        return None;
    }
    payload.drain(..first);
    Some((table, payload))
}

/// The encrypted file: `plain` object by object, with `lifted` (when given)
/// in place of the object stream that held the catalog. Not proven yet.
fn write_encrypted(
    plain: &[u8],
    doc: &Document,
    plan: &Plan,
    lifted: Option<&Lifted>,
    backend: DeflateBackend,
) -> Option<Vec<u8>> {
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
    let mut offsets: Vec<(u32, u16, usize)> = Vec::with_capacity(normal.len() + 1);
    if let Some(l) = lifted {
        // First in the file, the layout the device test passed with.
        offsets.push((l.catalog.0, l.catalog.1, out.len()));
        let object = doc.objects.get(&l.catalog)?;
        encrypt_span(&mut out, &l.catalog_span, l.catalog, object, &plan.state)?;
    }
    for (i, &(offset, id, generation)) in normal.iter().enumerate() {
        let end = normal.get(i + 1).map_or(xref_at, |n| n.0);
        let (span, object) = match lifted {
            Some(l) if l.container == id => match &l.rest {
                Some((span, object)) => (span.as_slice(), object),
                None => continue,
            },
            _ => (plain.get(offset..end)?, doc.objects.get(&(id, generation))?),
        };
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
    if let Some(l) = lifted {
        // The members after the catalog move up by one. (The catalog's own
        // row is replaced below, with the other new offsets.)
        for entry in entries.values_mut() {
            if let XrefEntry::Compressed { container, index } = entry {
                if *container == l.container && *index > l.index {
                    *index -= 1;
                }
            }
        }
        if l.rest.is_none() {
            entries.remove(&l.container);
        }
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
    Some(if stream_xref {
        compress_xref_stream(out, backend)
    } else {
        out
    })
}

/// What lopdf's writer puts after a stream's payload.
const STREAM_TAIL: &[u8] = b"\nendstream \nendobj\n";

/// Write one indirect object, encrypted. `span` is its plaintext bytes as
/// lopdf's writer framed them (`N G obj\n...endobj\n`), `object` its parsed
/// form. Only string tokens and a stream payload (with its `/Length`)
/// change; every other byte is copied.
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
            let tail = STREAM_TAIL;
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

/// Whether the trailer's `/Root` names an object with an offset of its own (a
/// type 1 cross-reference entry), not one packed in an object stream.
fn catalog_is_top_level(doc: &Document) -> bool {
    let root = doc.trailer.get(b"Root").and_then(Object::as_reference);
    root.is_ok_and(|id| {
        matches!(doc.reference_table.get(id.0),
            Some(XrefEntry::Normal { generation, .. }) if *generation == id.1)
    })
}

/// Whether every type 2 cross-reference row names the object its object stream
/// holds at that index. lopdf finds packed objects by the stream's own offset
/// table and never looks at the row's index; other readers do.
fn packed_rows_hold(doc: &Document) -> bool {
    let mut tables = std::collections::BTreeMap::new();
    doc.reference_table.entries.iter().all(|(&id, entry)| {
        let XrefEntry::Compressed { container, index } = *entry else {
            return true;
        };
        let table = tables.entry(container).or_insert_with(|| {
            let stream = doc.objects.get(&(container, 0))?.as_stream().ok()?;
            Some(read_object_stream(stream)?.0)
        });
        table
            .as_ref()
            .and_then(|t| t.get(usize::from(index)))
            .is_some_and(|member| member.0 == id)
    })
}

/// The decode-back proof: lopdf decrypts `out` with the empty password, with
/// the input's parameters and file key, to exactly the plaintext file's
/// objects and trailer. An output whose catalog is inside an object stream
/// fails: it decrypts correctly and still opens blank in Apple's viewer (see
/// the module docs).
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
    if !same_state(state, &plan.state) || !catalog_is_top_level(&back) || !packed_rows_hold(&back) {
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
        .all(|(id, o)| back.objects.get(id).is_some_and(|b| equivalent(o, b)))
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

/// The same object, stream payload included.
fn equivalent(left: &Object, right: &Object) -> bool {
    match (left, right) {
        (Object::Stream(l), Object::Stream(r)) => l.dict == r.dict && l.content == r.content,
        (Object::Array(l), Object::Array(r)) => {
            l.len() == r.len() && l.iter().zip(r).all(|(a, b)| equivalent(a, b))
        }
        (Object::Dictionary(l), Object::Dictionary(r)) => {
            l.len() == r.len()
                && l.iter()
                    .zip(r.iter())
                    .all(|((lk, lv), (rk, rv))| lk == rk && equivalent(lv, rv))
        }
        _ => left == right,
    }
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

    /// [`rewritable_pdf`] with a catalog that carries a string (`/Lang`) and
    /// a number to patch into a real an `f32` cannot hold.
    fn catalog_with_string_and_real() -> Vec<u8> {
        let mut doc = Document::load_mem(&rewritable_pdf()).unwrap();
        let page = *doc.get_pages().values().next().unwrap();
        let catalog = doc.catalog_mut().unwrap();
        catalog.set("Lang", Object::string_literal("en-US (catalog)"));
        catalog.set(
            "OpenAction",
            Object::Array(vec![
                page.into(),
                "XYZ".into(),
                0.into(),
                841_919_981.into(),
                0.into(),
            ]),
        );
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    /// `(container, index)` of the packed objects, and the `/Root` id.
    fn packed_rows(pdf: &[u8]) -> (BTreeMap<u32, (u32, u16)>, ObjectId) {
        let doc = Document::load_mem(pdf).unwrap();
        let rows = doc
            .reference_table
            .entries
            .iter()
            .filter_map(|(&id, e)| match *e {
                XrefEntry::Compressed { container, index } => Some((id, (container, index))),
                _ => None,
            })
            .collect();
        let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        (rows, root)
    }

    /// Apple's PDF viewer shows blank pages for an encrypted file whose
    /// catalog is inside an object stream (measured 2026-12-25). Every
    /// variant and both deflate backends must write it at top level, and
    /// keep packing the rest.
    #[test]
    fn encrypted_output_keeps_the_catalog_out_of_object_streams() {
        let plain = catalog_with_string_and_real();
        for variant in ALL_SUPPORTED {
            let mut input = encrypt_pdf(&plain, variant, "");
            // Numbers are not encrypted: patch the literal in at equal length.
            let at = find_sub(&input, b"841919981", 0).expect("premise: placeholder");
            input[at..at + 9].copy_from_slice(b"841.91998");
            for backend in [DeflateBackend::Zlib, DeflateBackend::Zopfli] {
                let what = format!("{variant:?} {backend:?}");
                let options = OptimizeOptions::default().with_deflate_backend(backend);
                let out = optimize_with_options(&input, options);
                assert!(out.len() < input.len(), "{what}: must be a real rewrite");
                assert_eq!(params(&out), params(&input), "{what}");

                let (packed, root) = packed_rows(&out);
                assert!(
                    !packed.contains_key(&root.0),
                    "{what}: the catalog {root:?} is inside an object stream"
                );
                let doc = Document::load_mem(&out).unwrap();
                let XrefEntry::Normal { offset, .. } = doc.reference_table.get(root.0).unwrap()
                else {
                    panic!("{what}: /Root is not a type 1 entry");
                };
                let head = format!("{} 0 obj\n<<", root.0);
                assert!(out[*offset as usize..].starts_with(head.as_bytes()));
                assert!(packed.len() >= 3, "{what}: the rest stays packed");

                // Its string is encrypted (under its own key: it decrypts),
                // its restored literal is not rounded.
                let catalog = doc.catalog().unwrap();
                assert_eq!(
                    catalog.get(b"Lang").unwrap().as_str().unwrap(),
                    b"en-US (catalog)",
                    "{what}"
                );
                assert!(find_sub(&out, b"en-US", 0).is_none(), "{what}: plaintext");
                assert!(find_sub(&out, b"841.91998", 0).is_some(), "{what}: literal");

                assert_eq!(optimize_with_options(&out, options), out, "{what}: pass 2");
            }
        }
    }

    /// `pdf` saved in the clear with at most `per_stream` objects in each
    /// object stream.
    fn packed_plain(pdf: &[u8], per_stream: usize) -> Vec<u8> {
        let mut doc = Document::load_mem(pdf).unwrap();
        let options = lopdf::SaveOptions::builder()
            .use_object_streams(true)
            .use_xref_streams(true)
            .max_objects_per_stream(per_stream)
            .compression_level(9)
            .build();
        let mut out = Vec::new();
        doc.save_with_options(&mut out, options).unwrap();
        out
    }

    fn plan_of(input: &[u8]) -> Plan {
        match decide(&Document::load_mem(input).unwrap(), input) {
            Decision::Reencrypt(plan) => *plan,
            _ => panic!("premise: a supported encrypted input"),
        }
    }

    /// The layout Apple's viewer shows blank: the catalog left in its object
    /// stream, everything else as `reencrypt` writes it.
    fn encrypted_with_packed_catalog(variant: Variant) -> (Vec<u8>, Vec<u8>, Plan) {
        let input = encrypt_pdf(&catalog_with_string_and_real(), variant, "");
        let plan = plan_of(&input);
        // Decrypted by the load, so this is the plaintext file.
        let plain = packed_plain(&input, 65_535);
        let doc = Document::load_mem(&plain).unwrap();
        let out = write_encrypted(&plain, &doc, &plan, None, DeflateBackend::Zlib).unwrap();
        let (packed, root) = packed_rows(&out);
        assert!(packed.contains_key(&root.0), "premise: catalog packed");
        (out, plain, plan)
    }

    #[test]
    fn the_proof_rejects_a_packed_catalog() {
        for variant in ALL_SUPPORTED {
            let (bad, plain, plan) = encrypted_with_packed_catalog(variant);
            let doc = Document::load_mem(&plain).unwrap();
            assert!(!proves_out(&bad, &doc, &plan), "{variant:?}");
            // Control: the same file with only the catalog moved passes.
            let good = reencrypt(&plain, &plan, DeflateBackend::Zlib).unwrap();
            assert!(proves_out(&good, &doc, &plan), "{variant:?}: control");
        }
    }

    /// An input that arrives with its catalog in an object stream comes out
    /// with it at top level.
    #[test]
    fn a_packed_catalog_in_the_input_is_lifted_in_the_output() {
        for variant in ALL_SUPPORTED {
            let (input, _, _) = encrypted_with_packed_catalog(variant);
            for backend in [DeflateBackend::Zlib, DeflateBackend::Zopfli] {
                let options = OptimizeOptions::default().with_deflate_backend(backend);
                let out = optimize_with_options(&input, options);
                assert!(out.len() < input.len(), "{variant:?}: a real rewrite");
                assert_eq!(params(&out), params(&input), "{variant:?}");
                let (packed, root) = packed_rows(&out);
                assert!(!packed.contains_key(&root.0), "{variant:?} {backend:?}");
                assert!(!packed.is_empty(), "{variant:?}: the rest stays packed");
                assert_eq!(optimize_with_options(&out, options), out, "{variant:?}");
            }
        }
    }

    /// Several object streams: only the one holding the catalog changes, and
    /// it goes away when the catalog was its only member. Every object must
    /// still be found at its (container, index).
    #[test]
    fn lifting_the_catalog_with_several_object_streams() {
        let input = encrypt_pdf(&catalog_with_string_and_real(), Variant::R4Aes, "");
        let plan = plan_of(&input);
        for per_stream in [1, 2, 3, 65_535] {
            let plain = packed_plain(&input, per_stream);
            let (before, root) = packed_rows(&plain);
            let (container, index) = before[&root.0];
            for backend in [DeflateBackend::Zlib, DeflateBackend::Zopfli] {
                let out = reencrypt(&plain, &plan, backend)
                    .unwrap_or_else(|| panic!("{per_stream} per stream: declined"));
                let (after, _) = packed_rows(&out);
                let mut want = before.clone();
                want.remove(&root.0);
                for row in want.values_mut() {
                    if row.0 == container && row.1 > index {
                        row.1 -= 1;
                    }
                }
                assert_eq!(after, want, "{per_stream} per stream");
                let doc = Document::load_mem(&out).unwrap();
                assert_eq!(
                    doc.objects.contains_key(&(container, 0)),
                    want.values().any(|row| row.0 == container),
                    "{per_stream} per stream: no empty object stream"
                );
                // Strictly: the header of each stream names its members in
                // cross-reference order, at offsets that parse to them.
                for (&id, &(container, index)) in &after {
                    let Object::Stream(s) = &doc.objects[&(container, 0)] else {
                        panic!("container {container}")
                    };
                    let data = s.decompressed_content().unwrap();
                    let first = s.dict.get(b"First").unwrap().as_i64().unwrap() as usize;
                    let header: Vec<usize> = std::str::from_utf8(&data[..first])
                        .unwrap()
                        .split_ascii_whitespace()
                        .map(|t| t.parse().unwrap())
                        .collect();
                    assert_eq!(
                        header.len() as i64,
                        2 * s.dict.get(b"N").unwrap().as_i64().unwrap()
                    );
                    let at = 2 * usize::from(index);
                    assert_eq!(header[at], id as usize);
                    let mut want = Vec::new();
                    Writer::write_object(&mut want, &doc.objects[&(id, 0)]).unwrap();
                    assert!(data[first + header[at + 1]..].starts_with(&want), "{id}");
                }
            }
        }
    }

    /// A type 2 row with a wrong index loads fine in lopdf (it reads the
    /// stream's own table); the proof must see it.
    #[test]
    fn the_proof_rejects_a_wrong_object_stream_index() {
        let input = encrypt_pdf(&catalog_with_string_and_real(), Variant::R4Aes, "");
        let plan = plan_of(&input);
        let plain = packed_plain(&input, 65_535);
        let doc = Document::load_mem(&plain).unwrap();
        let lifted = lift_catalog(&doc, DeflateBackend::Zlib).unwrap().unwrap();
        // The catalog moved, but the rows after it not decremented.
        let stale = Lifted {
            index: u16::MAX,
            ..lifted
        };
        let bad = write_encrypted(&plain, &doc, &plan, Some(&stale), DeflateBackend::Zlib).unwrap();
        let back = Document::load_mem(&bad).unwrap();
        assert!(
            catalog_is_top_level(&back),
            "premise: only the index is off"
        );
        assert_eq!(back.get_pages().len(), 1, "premise: lopdf does not notice");
        assert!(!proves_out(&bad, &doc, &plan));
    }

    /// An object stream not shaped the way this crate writes one declines.
    #[test]
    fn lift_catalog_declines_a_malformed_object_stream() {
        let input = encrypt_pdf(&catalog_with_string_and_real(), Variant::R2, "");
        let plain = packed_plain(&input, 65_535);
        let (packed, root) = packed_rows(&plain);
        let container = packed[&root.0].0;
        let good = Document::load_mem(&plain).unwrap();
        assert!(matches!(
            lift_catalog(&good, DeflateBackend::Zlib),
            Some(Some(_))
        ));
        let break_with = |edit: &dyn Fn(&mut Stream)| {
            let mut doc = good.clone();
            let Some(Object::Stream(s)) = doc.objects.get_mut(&(container, 0)) else {
                panic!("container")
            };
            edit(s);
            lift_catalog(&doc, DeflateBackend::Zlib).is_none()
        };
        assert!(break_with(&|s| s.dict.set("N", 1)));
        assert!(break_with(&|s| s.dict.set("First", 1i64 << 40)));
        assert!(break_with(&|s| s.dict.set("First", -1)));
        assert!(break_with(&|s| s.dict.set("Extends", 1)));
        assert!(break_with(&|s| {
            s.dict.remove(b"Filter");
        }));
        assert!(break_with(&|s| s.content.truncate(10)));
        // Descending offsets, and an index that names another object.
        for header in ["1 9 2 5 ", "8 0 9 1 "] {
            assert!(break_with(&|s| {
                let mut data = header.as_bytes().to_vec();
                data.extend_from_slice(b"<<>> <<>> <<>> ");
                s.dict.set("N", 2);
                s.dict.set("First", header.len() as i64);
                s.set_content(deflate_level9(&data).unwrap());
            }));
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

    fn saved(doc: &mut Document) -> Vec<u8> {
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    /// Encrypt `pdf` under one AES-128 crypt filter called `name`, letting
    /// `edit` change the `/Encrypt` dictionary before the file is written.
    fn encrypt_with(pdf: &[u8], name: &str, edit: impl FnOnce(&mut Dictionary)) -> Vec<u8> {
        let mut doc = Document::load_mem(pdf).unwrap();
        let id = Object::string_literal("picamatl-enc-fixture");
        doc.trailer.set("ID", vec![id.clone(), id]);
        let filter: Arc<dyn lopdf::encryption::crypt_filters::CryptFilter> =
            Arc::new(Aes128CryptFilter);
        let state = EncryptionState::try_from(EncryptionVersion::V4 {
            document: &doc,
            encrypt_metadata: true,
            crypt_filters: BTreeMap::from([(name.as_bytes().to_vec(), filter)]),
            stream_filter: name.as_bytes().to_vec(),
            string_filter: name.as_bytes().to_vec(),
            owner_password: "owner",
            user_password: "",
            permissions: restricted(),
        })
        .unwrap();
        doc.encrypt(&state).unwrap();
        let encrypt = doc.trailer.get(b"Encrypt").unwrap().as_reference().unwrap();
        edit(doc.get_dictionary_mut(encrypt).unwrap());
        saved(&mut doc)
    }

    fn assert_returned_unchanged(input: &[u8]) {
        assert!(
            Document::load_mem(input).unwrap().was_encrypted(),
            "premise: it opens with the empty password"
        );
        let out = optimize_with_options(input, OptimizeOptions::default());
        assert!(out == input, "rewritten");
    }

    #[test]
    fn an_unknown_encryption_key_is_returned_unchanged() {
        let plain = rewritable_pdf();
        let control = encrypt_with(&plain, "StdCF", |_| {});
        let out = optimize_with_options(&control, OptimizeOptions::default());
        assert!(out.len() < control.len(), "premise: otherwise rewritten");
        let input = encrypt_with(&plain, "StdCF", |d| d.set("Novelty", 1));
        assert_returned_unchanged(&input);
    }

    /// `Identity` is the reserved name for no encryption; a file that defines
    /// a cipher under it can be read either way.
    #[test]
    fn a_crypt_filter_named_identity_is_returned_unchanged() {
        assert_returned_unchanged(&encrypt_with(&rewritable_pdf(), "Identity", |_| {}));
    }

    #[test]
    fn a_stream_with_its_own_crypt_filter_is_returned_unchanged() {
        let mut doc = Document::load_mem(&rewritable_pdf()).unwrap();
        let page = *doc.get_pages().values().next().unwrap();
        let extra = doc.add_object(lopdf::Stream::new(
            dictionary! { "Filter" => vec!["Crypt".into()] },
            b"left in the clear".to_vec(),
        ));
        doc.get_dictionary_mut(page).unwrap().set("Extra", extra);
        let input = encrypt_pdf(&saved(&mut doc), Variant::R4Aes, "");
        assert_returned_unchanged(&input);
    }

    /// Older handlers derive the file key from the first `/ID` string, so a
    /// file that lost it could no longer be opened.
    #[test]
    fn a_finished_file_with_another_id_is_not_encrypted() {
        let input = encrypt_pdf(&rewritable_pdf(), Variant::R6, "");
        let plan = plan_of(&input);
        let same = packed_plain(&input, 65_535);
        assert!(
            reencrypt(&same, &plan, DeflateBackend::Zlib).is_some(),
            "premise"
        );
        let mut doc = Document::load_mem(&same).unwrap();
        let other = Object::string_literal("another id");
        doc.trailer.set("ID", vec![other.clone(), other]);
        assert!(reencrypt(&saved(&mut doc), &plan, DeflateBackend::Zlib).is_none());
    }
}
