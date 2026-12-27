//! Form XObject overhead (Compression #12): passes that are lossless and
//! pixel-identical BY CONSTRUCTION, not merely "rounds the same in one
//! renderer". Measured and render-checked in
//! `docs/hunts/form-overhead-notes.md`.
//!
//! - [`drop_invisible_group_paints`]: delete the `Do` of a transparency-group
//!   Form XObject painted at nonstroking alpha constant exactly 0 (and, once
//!   nothing names it any more, the form itself). A group XObject is
//!   composited as ONE object with the `ca`, blend mode and soft mask in
//!   effect at the `Do` (ISO 32000-1 11.6.6, `ca` covering XObjects per
//!   11.6.4.4); its source opacity is the product of shape, soft mask and
//!   constant alpha (11.3.7), so it is 0 whatever the group holds, and the
//!   basic compositing formula (11.3.3) then returns the backdrop's colour
//!   and alpha unchanged. The paint is the identity on the page. The
//!   contexts where that does NOT hold decline the whole document: a
//!   knockout group (an element's SHAPE replaces earlier elements even at
//!   opacity 0, 11.4.6) and an uncoloured Type 3 glyph (`d1`, 9.6.5, which
//!   uses shape as a stencil and ignores colour state).
//! - [`slim_form_dicts`]: drop `/Matrix [1 0 0 1 0 0]` and `/FormType 1`
//!   from form dicts — both optional with exactly that default (8.10.2,
//!   Table 95). Form stream dicts are written uncompressed (a stream cannot
//!   live in an object stream), so every key costs its full text.
//! - [`share_form_resources`]: replace byte-identical DIRECT `/Resources`
//!   dicts of forms with one shared indirect dict (an indirect reference is
//!   the object it names, 7.3.10).
//!
//! All three decline signed and PDF/A-claiming documents (an encrypted
//! input arrives decrypted and is re-encrypted on save, src/encrypt.rs), and
//! every number they compare against 0 or 1 is guarded against lopdf's
//! `f32` model (see [`Gate::decide`]).

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use lopdf::{Dictionary, Document, Object, ObjectId};

use crate::deflate::deflate_level9;
use crate::limits::StrictContent;
use crate::resolve;

/// Recursion bound for the knockout-group scan of nested direct objects.
const MAX_SCAN_DEPTH: usize = 32;
/// Global bound on values the knockout scan visits. Past it the document is
/// treated as if it had a knockout group (declined): the safe direction.
const MAX_SCAN_NODES: usize = 4_000_000;

/// Operators a form may contain and still be removed when painted at alpha
/// 0: path construction, painting and clipping, colour and graphics-state
/// operators. No text (text extraction must not change), no marked content
/// (structure), no XObject, inline image or shading.
const INVISIBLE_FORM_OPS: &[&str] = &[
    "m", "l", "c", "v", "y", "h", "re", "f", "F", "f*", "S", "s", "B", "B*", "b", "b*", "n", "W",
    "W*", "q", "Q", "cm", "g", "G", "rg", "RG", "k", "K", "cs", "CS", "sc", "SC", "scn", "SCN",
    "gs", "w", "J", "j", "M", "d", "ri", "i",
];

/// Form-dict keys a removable form may carry. Anything else — `/Metadata`,
/// `/PieceInfo`, `/StructParent(s)`, `/OC`, `/Ref`, `/OPI`, ... — keeps it.
const INVISIBLE_FORM_KEYS: &[&[u8]] = &[
    b"Type",
    b"Subtype",
    b"FormType",
    b"BBox",
    b"Matrix",
    b"Resources",
    b"Group",
    b"Length",
    b"Filter",
    b"DecodeParms",
    b"LastModified",
    b"Name",
];

/// Which of this module's passes may run on the document. Decided ONCE, on
/// the input, before any pass changes what these properties read.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Gate {
    /// [`drop_invisible_group_paints`] may run.
    pub(crate) drop_invisible: bool,
    /// [`slim_form_dicts`] may run (it compares numbers against 0 and 1).
    pub(crate) slim: bool,
    /// [`share_form_resources`] may run.
    pub(crate) share: bool,
}

impl Gate {
    /// `input` is the raw file: lopdf holds reals as `f32`, so a literal such
    /// as `1.00000001` (or a real too small for an `f32`) LOADS as exactly 1
    /// (or 0) while a viewer parsing doubles sees something else. Any such
    /// literal — or any object stream the scan cannot read — turns off every
    /// decision that compares a number against 0 or 1.
    pub(crate) fn decide(doc: &Document, input: &[u8], pdfa: bool) -> Gate {
        let base = !pdfa && crate::signatures::detect_signatures(doc).is_empty();
        if !base {
            return Gate::default();
        }
        let collapses = crate::reals::literals_may_collapse_to(input, &[0.0, 1.0]);
        let (exact_zero, exact_one) = (!collapses[0], !collapses[1]);
        Gate {
            drop_invisible: exact_zero && !has_knockout_group(doc) && !type3_invokes_xobject(doc),
            slim: exact_zero && exact_one,
            share: true,
        }
    }
}

/// A dictionary is a transparency-group attributes dict (`/S /Transparency`).
fn is_transparency_group(doc: &Document, dict: &Dictionary) -> bool {
    matches!(dict.get(b"S").map(|s| resolve(doc, s)), Ok(Object::Name(n)) if n == b"Transparency")
}

/// Any transparency group anywhere in the document that is (or may be) a
/// knockout group: `/K` present and not the boolean `false`.
fn has_knockout_group(doc: &Document) -> bool {
    fn walk(doc: &Document, obj: &Object, depth: usize, budget: &mut usize) -> bool {
        if *budget == 0 || depth > MAX_SCAN_DEPTH {
            return true;
        }
        *budget -= 1;
        let dict = match obj {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            Object::Array(items) => {
                return items.iter().any(|o| walk(doc, o, depth + 1, budget));
            }
            _ => return false,
        };
        if is_transparency_group(doc, dict) {
            match dict.get(b"K").map(|k| resolve(doc, k)) {
                Err(_) | Ok(Object::Boolean(false)) => {}
                Ok(_) => return true,
            }
        }
        dict.iter().any(|(_, v)| walk(doc, v, depth + 1, budget))
    }
    let mut budget = MAX_SCAN_NODES;
    doc.objects
        .values()
        .any(|obj| walk(doc, obj, 0, &mut budget))
}

/// Any Type 3 glyph procedure that may invoke an XObject (a `Do` anywhere in
/// its bytes, or bytes that cannot be read). Conservative by design.
fn type3_invokes_xobject(doc: &Document) -> bool {
    let mut seen: HashSet<ObjectId> = HashSet::new();
    for obj in doc.objects.values() {
        let Ok(font) = obj.as_dict() else { continue };
        if !matches!(font.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Type3") {
            continue;
        }
        let Ok(procs) = font
            .get(b"CharProcs")
            .map(|p| resolve(doc, p))
            .and_then(Object::as_dict)
        else {
            continue;
        };
        for (_, proc_ref) in procs.iter() {
            // Fonts may share a glyph; reading it once is enough.
            if proc_ref.as_reference().is_ok_and(|id| !seen.insert(id)) {
                continue;
            }
            let Ok(stream) = resolve(doc, proc_ref).as_stream() else {
                return true;
            };
            match crate::content_stream_plain(doc, stream) {
                Some(bytes) if !bytes.windows(2).any(|w| w == b"Do") => {}
                _ => return true,
            }
        }
    }
    false
}

/// Every operator of a content stream as `(operands_start..operator_end,
/// operator)`, in order. `None` for anything this lexer cannot follow with
/// certainty (inline images, unbalanced delimiters, stray operands at the
/// end): callers then leave the stream alone. The caller cross-checks the
/// operator sequence against lopdf's strict parse before trusting a span.
pub(crate) fn op_spans(bytes: &[u8]) -> Option<Vec<(Range<usize>, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut pending: Option<usize> = None;
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\0' | b'\t' | b'\n' | b'\x0C' | b'\r' | b' ' => i += 1,
            b'%' => {
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'(' => {
                pending.get_or_insert(i);
                let mut level = 1usize;
                i += 1;
                while level > 0 {
                    match bytes.get(i)? {
                        b'\\' => i += 1,
                        b'(' => level += 1,
                        b')' => level -= 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
            b'<' if bytes.get(i + 1) == Some(&b'<') => {
                pending.get_or_insert(i);
                depth += 1;
                i += 2;
            }
            b'>' if bytes.get(i + 1) == Some(&b'>') => {
                depth = depth.checked_sub(1)?;
                i += 2;
            }
            b'<' => {
                pending.get_or_insert(i);
                i += 1;
                while *bytes.get(i)? != b'>' {
                    i += 1;
                }
                i += 1;
            }
            b'[' => {
                pending.get_or_insert(i);
                depth += 1;
                i += 1;
            }
            b']' => {
                depth = depth.checked_sub(1)?;
                i += 1;
            }
            b'/' => {
                pending.get_or_insert(i);
                i += 1;
                while i < bytes.len() && crate::is_regular_content_char(bytes[i]) {
                    i += 1;
                }
            }
            b'>' | b')' | b'{' | b'}' => return None,
            _ => {
                let start = i;
                while i < bytes.len() && crate::is_regular_content_char(bytes[i]) {
                    i += 1;
                }
                let token = &bytes[start..i];
                let operand = depth > 0
                    || token
                        .iter()
                        .all(|b| matches!(b, b'0'..=b'9' | b'+' | b'-' | b'.'))
                    || matches!(token, b"true" | b"false" | b"null");
                if operand {
                    pending.get_or_insert(start);
                } else {
                    if matches!(token, b"BI" | b"ID" | b"EI") {
                        return None;
                    }
                    out.push((pending.take().unwrap_or(start)..i, token.to_vec()));
                }
            }
        }
    }
    (depth == 0 && pending.is_none()).then_some(out)
}

/// The paint-relevant graphics state at one point of a content stream.
/// `None` = not known from this stream alone.
#[derive(Clone, Copy)]
struct PaintState {
    /// Nonstroking alpha constant (`/ca`).
    ca: Option<f32>,
    /// Blend mode is Normal (or Compatible).
    normal_blend: Option<bool>,
    /// Soft mask is `/None`.
    no_soft_mask: Option<bool>,
}

impl PaintState {
    /// The page's initial state (Table 52), which is also what a transparency
    /// group XObject starts from (11.6.6).
    const INITIAL: PaintState = PaintState {
        ca: Some(1.0),
        normal_blend: Some(true),
        no_soft_mask: Some(true),
    };
    const UNKNOWN: PaintState = PaintState {
        ca: None,
        normal_blend: None,
        no_soft_mask: None,
    };

    fn apply_ext_gstate(&mut self, doc: &Document, gs: Option<&Dictionary>) {
        let Some(gs) = gs else {
            *self = PaintState::UNKNOWN;
            return;
        };
        if let Ok(ca) = gs.get(b"ca") {
            self.ca = match resolve(doc, ca) {
                Object::Integer(i) => Some(*i as f32),
                Object::Real(r) => Some(*r),
                _ => None,
            };
        }
        if let Ok(bm) = gs.get(b"BM") {
            self.normal_blend = Some(matches!(
                resolve(doc, bm),
                Object::Name(n) if n == b"Normal" || n == b"Compatible"
            ));
        }
        if let Ok(mask) = gs.get(b"SMask") {
            self.no_soft_mask = Some(matches!(resolve(doc, mask), Object::Name(n) if n == b"None"));
        }
    }

    fn invisible(&self) -> bool {
        self.ca == Some(0.0) && self.normal_blend == Some(true) && self.no_soft_mask == Some(true)
    }
}

/// Named entry of a resource sub-dictionary (`/ExtGState`, `/XObject`, ...).
fn resource<'a>(
    doc: &'a Document,
    resources: &'a Dictionary,
    category: &[u8],
    name: &[u8],
) -> Option<&'a Object> {
    let sub = resolve(doc, resources.get(category).ok()?).as_dict().ok()?;
    sub.get(name).ok()
}

/// A form that may be dropped when painted invisibly: a transparency group
/// whose dict carries only `INVISIBLE_FORM_KEYS` and whose content holds
/// only `INVISIBLE_FORM_OPS`.
fn invisible_paint_removable(doc: &Document, id: ObjectId) -> bool {
    let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else {
        return false;
    };
    let dict = &stream.dict;
    if !matches!(dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Form")
        || !dict
            .iter()
            .all(|(k, _)| INVISIBLE_FORM_KEYS.contains(&k.as_slice()))
    {
        return false;
    }
    let Ok(group) = dict
        .get(b"Group")
        .map(|g| resolve(doc, g))
        .and_then(Object::as_dict)
    else {
        return false;
    };
    if !is_transparency_group(doc, group) {
        return false;
    }
    let Some(bytes) = crate::content_stream_plain(doc, stream) else {
        return false;
    };
    let Some(content) = StrictContent::new(&bytes) else {
        return false;
    };
    let mut ops = content.ops();
    ops.by_ref()
        .all(|op| INVISIBLE_FORM_OPS.contains(&op.operator.as_str()))
        && ops.complete()
}

/// One content stream to rewrite.
struct HolderEdit {
    /// The content stream object.
    stream_id: ObjectId,
    /// The page or form whose `/Resources` name the removed forms.
    owner: ObjectId,
    content: Vec<u8>,
    /// XObject names no `Do` in the stream uses any more.
    unused_names: Vec<Vec<u8>>,
}

/// Plan the removals in one content stream. `start` is the paint state the
/// stream begins in; `memo` caches `invisible_paint_removable` per form.
fn plan_holder(
    doc: &Document,
    stream_id: ObjectId,
    owner: ObjectId,
    resources: &Dictionary,
    start: PaintState,
    memo: &mut HashMap<ObjectId, bool>,
) -> Option<HolderEdit> {
    resolve(doc, resources.get(b"ExtGState").ok()?)
        .as_dict()
        .ok()?;
    resolve(doc, resources.get(b"XObject").ok()?)
        .as_dict()
        .ok()?;
    let stream = doc.get_object(stream_id).ok()?.as_stream().ok()?;
    let bytes = crate::content_stream_plain(doc, stream)?;
    if !bytes.windows(2).any(|w| w == b"Do") {
        return None;
    }
    let original = StrictContent::new(&bytes)?;
    let mut ops = original.ops();
    let spans = op_spans(&bytes)?;

    let mut seen = 0usize;
    let mut stack = vec![start];
    let mut marked: Vec<bool> = Vec::new();
    let mut in_text = false;
    let mut removed: Vec<usize> = Vec::new();
    let mut removed_names: HashSet<Vec<u8>> = HashSet::new();
    let mut kept_names: HashSet<Vec<u8>> = HashSet::new();
    for (index, op) in ops.by_ref().enumerate() {
        if spans.get(index)?.1 != op.operator.as_bytes() {
            return None;
        }
        seen += 1;
        let state = stack.last_mut()?;
        match op.operator.as_str() {
            "q" => {
                let copy = *state;
                stack.push(copy);
            }
            "Q" => {
                // An unbalanced Q is malformed; what a viewer does with the
                // state after it is not ours to guess.
                if stack.len() < 2 {
                    return None;
                }
                stack.pop();
            }
            "gs" => {
                let gs = match op.operands.as_slice() {
                    [Object::Name(name)] => resource(doc, resources, b"ExtGState", name)
                        .and_then(|g| resolve(doc, g).as_dict().ok()),
                    _ => None,
                };
                state.apply_ext_gstate(doc, gs);
            }
            "BT" => in_text = true,
            "ET" => in_text = false,
            "BMC" => marked.push(false),
            "BDC" => {
                let mcid = match op.operands.get(1) {
                    Some(Object::Dictionary(props)) => props.has(b"MCID"),
                    Some(Object::Name(name)) => resource(doc, resources, b"Properties", name)
                        .and_then(|p| resolve(doc, p).as_dict().ok())
                        .is_none_or(|p| p.has(b"MCID")),
                    _ => true,
                };
                marked.push(mcid);
            }
            "EMC" => {
                marked.pop()?;
            }
            "d0" | "d1" => return None,
            "Do" => {
                let [Object::Name(name)] = op.operands.as_slice() else {
                    return None;
                };
                let target = resource(doc, resources, b"XObject", name);
                let removable = !in_text
                    && !marked.contains(&true)
                    && state.invisible()
                    && match target {
                        Some(Object::Reference(id)) => *memo
                            .entry(*id)
                            .or_insert_with(|| invisible_paint_removable(doc, *id)),
                        _ => false,
                    };
                if removable {
                    removed.push(index);
                    removed_names.insert(name.clone());
                } else {
                    kept_names.insert(name.clone());
                }
            }
            _ => {}
        }
    }
    if removed.is_empty() || !ops.complete() || seen != spans.len() {
        return None;
    }

    let mut content = Vec::with_capacity(bytes.len());
    let mut cursor = 0;
    for &index in &removed {
        let span = &spans[index].0;
        content.extend_from_slice(&bytes[cursor..span.start]);
        cursor = span.end;
    }
    content.extend_from_slice(&bytes[cursor..]);
    // The cut is verified, not trusted: the new bytes must parse to exactly
    // the original operations minus the removed `Do`s.
    let mut removed_at = removed.iter().copied().peekable();
    let expected = original
        .ops()
        .enumerate()
        .filter(|(index, _)| removed_at.next_if_eq(index).is_none())
        .map(|(_, op)| op);
    let reparsed = StrictContent::new(&content)?;
    let mut reparsed = reparsed.ops();
    if !crate::operations_equivalent(expected, reparsed.by_ref()) || !reparsed.complete() {
        return None;
    }
    let mut unused_names: Vec<Vec<u8>> = removed_names
        .into_iter()
        .filter(|n| !kept_names.contains(n))
        .collect();
    unused_names.sort();
    Some(HolderEdit {
        stream_id,
        owner,
        content,
        unused_names,
    })
}

/// Where an owner's `/XObject` dictionary can be edited without touching
/// anything else's resources.
enum XObjectHome {
    /// `/Resources` and `/XObject` both direct in the owner.
    Owner,
    /// Direct `/XObject` inside this (singly referenced) resources object.
    InResources(ObjectId),
    /// This (singly referenced) dictionary object is the `/XObject` dict.
    Own(ObjectId),
}

fn owner_dict(doc: &Document, owner: ObjectId) -> Option<&Dictionary> {
    match doc.get_object(owner).ok()? {
        Object::Dictionary(d) => Some(d),
        Object::Stream(s) => Some(&s.dict),
        _ => None,
    }
}

/// The owner's OWN resources (never inherited from the page tree), and only
/// when nothing else references them.
fn exclusive_xobject_home(
    doc: &Document,
    owner: ObjectId,
    refcounts: &HashMap<ObjectId, usize>,
) -> Option<XObjectHome> {
    let single = |id: &ObjectId| refcounts.get(id) == Some(&1);
    let (resources, res_id) = match owner_dict(doc, owner)?.get(b"Resources").ok()? {
        Object::Dictionary(d) => (d, None),
        Object::Reference(id) if single(id) => {
            (doc.get_object(*id).ok()?.as_dict().ok()?, Some(*id))
        }
        _ => return None,
    };
    match (resources.get(b"XObject").ok()?, res_id) {
        (Object::Dictionary(_), None) => Some(XObjectHome::Owner),
        (Object::Dictionary(_), Some(id)) => Some(XObjectHome::InResources(id)),
        (Object::Reference(id), _) if single(id) => {
            doc.get_object(*id).ok()?.as_dict().ok()?;
            Some(XObjectHome::Own(*id))
        }
        _ => None,
    }
}

fn xobject_dict_mut<'a>(
    doc: &'a mut Document,
    home: &XObjectHome,
    owner: ObjectId,
) -> Option<&'a mut Dictionary> {
    let holder = match home {
        XObjectHome::Owner => match doc.get_object_mut(owner).ok()? {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &mut s.dict,
            _ => return None,
        },
        XObjectHome::InResources(id) => doc.get_object_mut(*id).ok()?.as_dict_mut().ok()?,
        XObjectHome::Own(id) => return doc.get_object_mut(*id).ok()?.as_dict_mut().ok(),
    };
    let resources = match home {
        XObjectHome::Owner => holder.get_mut(b"Resources").ok()?.as_dict_mut().ok()?,
        _ => holder,
    };
    resources.get_mut(b"XObject").ok()?.as_dict_mut().ok()
}

/// Remove every `Do` that paints a transparency-group form at alpha 0 (see
/// the module docs for why that is the identity on every pixel), from page
/// content and from Form XObject content, and drop the removed names from
/// the owner's `/XObject` dictionary when it is the owner's alone — the
/// orphaned forms then go in `prune_objects()`. Returns whether anything
/// changed. Pages are edited only when their `/Contents` is ONE stream
/// referenced by that page alone (so the stream is read against exactly
/// one set of resources).
pub(crate) fn drop_invisible_group_paints(doc: &mut Document, gate: Gate) -> bool {
    if !gate.drop_invisible {
        return false;
    }
    let refcounts = crate::count_object_references(doc);
    let mut memo: HashMap<ObjectId, bool> = HashMap::new();
    let mut edits: Vec<HolderEdit> = Vec::new();
    for (_, page_id) in doc.get_pages() {
        let Some(Object::Reference(stream_id)) = owner_dict(doc, page_id)
            .and_then(|p| p.get(b"Contents").ok())
            .cloned()
        else {
            continue;
        };
        if refcounts.get(&stream_id) != Some(&1) {
            continue;
        }
        let Some(resources) = crate::page_resources(doc, page_id) else {
            continue;
        };
        if let Some(edit) = plan_holder(
            doc,
            stream_id,
            page_id,
            resources,
            PaintState::INITIAL,
            &mut memo,
        ) {
            edits.push(edit);
        }
    }
    let forms: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter_map(|(&id, obj)| {
            let Object::Stream(s) = obj else { return None };
            matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Form").then_some(id)
        })
        .collect();
    for id in forms {
        let Some(dict) = owner_dict(doc, id) else {
            continue;
        };
        let Some(resources) = dict
            .get(b"Resources")
            .ok()
            .and_then(|r| resolve(doc, r).as_dict().ok())
        else {
            continue;
        };
        // A transparency group starts from the initial alpha, blend mode
        // and soft mask (11.6.6); any other form inherits its caller's.
        let start = match dict.get(b"Group").map(|g| resolve(doc, g)) {
            Ok(Object::Dictionary(g)) if is_transparency_group(doc, g) => PaintState::INITIAL,
            _ => PaintState::UNKNOWN,
        };
        if let Some(edit) = plan_holder(doc, id, id, resources, start, &mut memo) {
            edits.push(edit);
        }
    }

    let changed = !edits.is_empty();
    // A form without /Resources looks names up in whatever draws it, so a
    // name its caller no longer uses may still be in use there.
    let names_inherited = !edits.is_empty()
        && doc.objects.values().any(|obj| {
            matches!(obj, Object::Stream(s)
                if matches!(s.dict.get(b"Subtype").map(|t| resolve(doc, t)),
                    Ok(Object::Name(n)) if n == b"Form")
                    && !matches!(s.dict.get(b"Resources").map(|r| resolve(doc, r)),
                        Ok(Object::Dictionary(_))))
        });
    for edit in edits {
        let home = if names_inherited {
            None
        } else {
            exclusive_xobject_home(doc, edit.owner, &refcounts)
        };
        let Ok(Object::Stream(stream)) = doc.get_object_mut(edit.stream_id) else {
            continue;
        };
        let filtered = !matches!(stream.dict.get(b"Filter"), Err(_) | Ok(Object::Null));
        match deflate_level9(&edit.content).filter(|_| filtered) {
            Some(deflated) => {
                stream
                    .dict
                    .set("Filter", Object::Name(b"FlateDecode".to_vec()));
                stream.set_content(deflated);
            }
            None => {
                stream.dict.remove(b"Filter");
                stream.set_content(edit.content);
            }
        }
        stream.dict.remove(b"DecodeParms");
        if let Some(home) = home {
            if let Some(xobjects) = xobject_dict_mut(doc, &home, edit.owner) {
                for name in &edit.unused_names {
                    xobjects.remove(name);
                }
            }
        }
    }
    changed
}

/// The value is exactly the integer `n` (lopdf `f32` reals included; the
/// gate guarantees no literal merely rounds to it).
fn is_exactly(obj: &Object, n: i64) -> bool {
    match obj {
        Object::Integer(i) => *i == n,
        Object::Real(r) => *r == n as f32,
        _ => false,
    }
}

/// Drop the two Form XObject keys whose value equals their spec default:
/// `/Matrix [1 0 0 1 0 0]` and `/FormType 1` (ISO 32000-1 Table 95).
/// A serialization-level saving: never counted as work on its own.
pub(crate) fn slim_form_dicts(doc: &mut Document, gate: Gate) {
    if !gate.slim {
        return;
    }
    let identity = [1, 0, 0, 1, 0, 0];
    for obj in doc.objects.values_mut() {
        let Object::Stream(stream) = obj else {
            continue;
        };
        let dict = &mut stream.dict;
        if !matches!(dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Form") {
            continue;
        }
        if matches!(dict.get(b"Matrix"), Ok(Object::Array(m))
            if m.len() == 6 && m.iter().zip(identity).all(|(v, n)| is_exactly(v, n)))
        {
            dict.remove(b"Matrix");
        }
        if dict.get(b"FormType").is_ok_and(|v| is_exactly(v, 1)) {
            dict.remove(b"FormType");
        }
    }
}

/// Written size of an object as lopdf serializes it.
fn written_len(obj: &Object) -> Option<usize> {
    let mut out = Vec::new();
    lopdf::Writer::write_object(&mut out, obj).ok()?;
    Some(out.len())
}

/// Replace byte-identical DIRECT `/Resources` dictionaries of Form XObjects
/// with one shared indirect dictionary per group, when the group's saving
/// (each copy's text minus a reference) beats the cost of one more object.
/// Runs after the dedup fixpoint so references inside the dicts are already
/// canonical — two dicts that only become identical once their referents
/// merge would otherwise be grouped on the NEXT run (not idempotent).
/// Returns whether anything changed. Never counted as work on its own.
pub(crate) fn share_form_resources(doc: &mut Document, gate: Gate) -> bool {
    if !gate.share {
        return false;
    }
    let mut groups: HashMap<Vec<u8>, Vec<ObjectId>> = HashMap::new();
    for (&id, obj) in doc.objects.iter() {
        let Object::Stream(stream) = obj else {
            continue;
        };
        if !matches!(stream.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Form") {
            continue;
        }
        let Ok(res @ Object::Dictionary(_)) = stream.dict.get(b"Resources") else {
            continue;
        };
        if let Some(key) = crate::serialize_object(res) {
            groups.entry(key).or_default().push(id);
        }
    }
    // A reference to a fresh object: "<id> 0 R". The shared object itself
    // costs its text plus an object-stream header entry and an xref row.
    let ref_len = (doc.max_id + 1).to_string().len() + 4;
    let mut plans: Vec<Vec<ObjectId>> = groups.into_values().filter(|ids| ids.len() >= 2).collect();
    plans.sort();
    let mut changed = false;
    for mut ids in plans {
        ids.sort_unstable();
        let Some(dict) = doc
            .get_object(ids[0])
            .ok()
            .and_then(|o| o.as_stream().ok())
            .and_then(|s| s.dict.get(b"Resources").ok())
            .cloned()
        else {
            continue;
        };
        let Some(len) = written_len(&dict) else {
            continue;
        };
        let saving = ids.len() * len.saturating_sub(ref_len);
        if saving <= len + 16 {
            continue;
        }
        let shared = doc.add_object(dict);
        for id in ids {
            if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
                s.dict.set("Resources", Object::Reference(shared));
            }
        }
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{optimize_with_options, OptimizeOptions};
    use lopdf::{dictionary, Stream};

    /// Builder for one-page fixtures: named ExtGStates and Form XObjects on
    /// the page, page content, and optional extra objects.
    struct Fixture {
        doc: Document,
        page_xobjects: Dictionary,
        page_gs: Dictionary,
        extra_page_resources: Dictionary,
    }

    const CELL: &[u8] = b"1 0 0 rg 0 0 10 10 re f";
    /// A second, different cell: identical forms would merge in dedup and
    /// make every form count below meaningless.
    const CELL_B: &[u8] = b"0 0 1 rg 0 0 10 10 re f";

    impl Fixture {
        fn new() -> Fixture {
            Fixture {
                doc: Document::with_version("1.5"),
                page_xobjects: Dictionary::new(),
                page_gs: Dictionary::new(),
                extra_page_resources: Dictionary::new(),
            }
        }

        fn gs(&mut self, name: &str, dict: Dictionary) {
            let id = self.doc.add_object(dict);
            self.page_gs.set(name, id);
        }

        /// A form with a `/S /Transparency` group (non-isolated, non-knockout
        /// unless `group` overrides it), identity `/Matrix` and `/FormType 1`.
        fn group_form(
            &mut self,
            name: &str,
            content: &[u8],
            group: Option<Dictionary>,
        ) -> ObjectId {
            let group = group.unwrap_or_else(|| {
                dictionary! { "Type" => "Group", "S" => "Transparency", "I" => false, "K" => false }
            });
            let dict = dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "FormType" => 1,
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
                "Group" => group,
                "Resources" => dictionary! {},
            };
            self.form(name, dict, content)
        }

        fn form(&mut self, name: &str, dict: Dictionary, content: &[u8]) -> ObjectId {
            let id = self.doc.add_object(Stream::new(dict, content.to_vec()));
            self.page_xobjects.set(name, id);
            id
        }

        fn save(mut self, content: &[u8]) -> Vec<u8> {
            let content_id = self
                .doc
                .add_object(Stream::new(dictionary! {}, content.to_vec()));
            let pages_id = self.doc.new_object_id();
            let mut resources = dictionary! {
                "XObject" => self.page_xobjects,
                "ExtGState" => self.page_gs,
            };
            for (k, v) in self.extra_page_resources.iter() {
                resources.set(k.clone(), v.clone());
            }
            let page_id = self.doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content_id,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
                "Resources" => resources,
            });
            self.doc.objects.insert(
                pages_id,
                Object::Dictionary(dictionary! {
                    "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1,
                }),
            );
            let catalog = self
                .doc
                .add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
            self.doc.trailer.set("Root", catalog);
            let mut pdf = Vec::new();
            self.doc.save_to(&mut pdf).unwrap();
            pdf
        }
    }

    fn alpha(ca: f32) -> Dictionary {
        dictionary! { "Type" => "ExtGState", "ca" => ca, "CA" => ca }
    }

    /// Count the REFERENCED Form XObjects in a PDF (fixture tweaks leave the
    /// replaced form behind as an orphan; `prune_objects` drops those).
    fn forms_in(pdf: &[u8]) -> usize {
        let doc = Document::load_mem(pdf).unwrap();
        let referenced = crate::count_object_references(&doc);
        doc.objects
            .iter()
            .filter(|(id, _)| referenced.contains_key(id))
            .filter_map(|(_, o)| o.as_stream().ok())
            .filter(|s| matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Form"))
            .count()
    }

    fn page_content(pdf: &[u8]) -> Vec<u8> {
        let doc = Document::load_mem(pdf).unwrap();
        let page = *doc.get_pages().values().next().unwrap();
        doc.get_page_content(page)
    }

    /// The standard two-cell fixture: `/Fm0` painted at alpha 0, `/Fm1` at
    /// alpha 0.5. `tweak` adjusts it before saving.
    fn two_cells(tweak: impl FnOnce(&mut Fixture) -> Vec<u8>) -> Vec<u8> {
        let mut f = Fixture::new();
        f.gs("G0", alpha(0.0));
        f.gs("G1", alpha(0.5));
        f.group_form("Fm0", CELL, None);
        f.group_form("Fm1", CELL_B, None);
        let content = tweak(&mut f);
        f.save(&content)
    }

    const TWO_CELLS: &[u8] = b"q /G0 gs /Fm0 Do Q q /G1 gs 1 0 0 1 20 0 cm /Fm1 Do Q";

    #[test]
    fn alpha_zero_group_paint_is_removed_with_its_form() {
        let pdf = two_cells(|_| TWO_CELLS.to_vec());
        assert_eq!(forms_in(&pdf), 2);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(forms_in(&out), 1, "the alpha-0 cell's form must be gone");
        let content = page_content(&out);
        assert!(!content.windows(3).any(|w| w == b"Fm0"), "{content:?}");
        assert!(content.windows(3).any(|w| w == b"Fm1"));
        let doc = Document::load_mem(&out).unwrap();
        let page = *doc.get_pages().values().next().unwrap();
        let res = crate::page_resources(&doc, page).unwrap();
        let xobjects = resolve(&doc, res.get(b"XObject").unwrap())
            .as_dict()
            .unwrap();
        assert!(!xobjects.has(b"Fm0") && xobjects.has(b"Fm1"));
        // Idempotent: a second pass finds nothing more to remove.
        let again = optimize_with_options(&out, OptimizeOptions::default());
        assert_eq!(again, out);
    }

    #[test]
    fn alpha_zero_group_paint_is_removed_from_an_encrypted_document() {
        // The document is decrypted in memory, so the pass runs as on any
        // other input, and the output keeps the input's encryption.
        let plain = two_cells(|_| TWO_CELLS.to_vec());
        let input =
            crate::encrypt::tests::encrypt_pdf(&plain, crate::encrypt::tests::Variant::R4Aes, "");
        let out = optimize_with_options(&input, OptimizeOptions::default());
        assert_eq!(forms_in(&out), 1, "the alpha-0 cell's form must be gone");
        assert_eq!(
            crate::encrypt::tests::params(&out),
            crate::encrypt::tests::params(&input),
            "the output must keep the input's encryption"
        );
        assert!(!page_content(&out).windows(3).any(|w| w == b"Fm0"));
        let again = optimize_with_options(&out, OptimizeOptions::default());
        assert_eq!(again, out);
    }

    #[test]
    fn alpha_zero_paint_inside_a_group_form_is_removed() {
        // The arxiv-attention shape: the cells are painted from inside a
        // figure that is itself a transparency group, which resets the alpha
        // to 1 at its start (11.6.6), so the figure's own gs decides.
        let mut f = Fixture::new();
        let g0 = f.doc.add_object(alpha(0.0));
        let g1 = f.doc.add_object(alpha(0.5));
        let mut cells = Fixture::new();
        std::mem::swap(&mut cells.doc, &mut f.doc);
        let c0 = cells.group_form("C0", CELL, None);
        let c1 = cells.group_form("C1", CELL_B, None);
        std::mem::swap(&mut cells.doc, &mut f.doc);
        let figure = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 50.into(), 50.into()],
            "Group" => dictionary! { "S" => "Transparency" },
            "Resources" => dictionary! {
                "ExtGState" => dictionary! { "G0" => g0, "G1" => g1 },
                "XObject" => dictionary! { "C0" => c0, "C1" => c1 },
            },
        };
        f.form("Fig", figure, b"/G0 gs /C0 Do /G1 gs /C1 Do");
        let pdf = f.save(b"/Fig Do");
        assert_eq!(forms_in(&pdf), 3);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(
            forms_in(&out),
            2,
            "C0 (alpha 0) must be gone, C1 and Fig stay"
        );
    }

    /// Each case must keep BOTH forms. These guards cannot fail on main
    /// (main never removes a paint); they pin the declines.
    #[test]
    fn alpha_zero_removal_declines_everything_it_cannot_prove() {
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "alpha just above zero",
                two_cells(|f| {
                    f.gs("G0", alpha(0.001));
                    TWO_CELLS.to_vec()
                }),
            ),
            (
                "a knockout group anywhere",
                two_cells(|f| {
                    let k = dictionary! { "S" => "Transparency", "K" => true };
                    f.group_form("Fm1", CELL_B, Some(k));
                    TWO_CELLS.to_vec()
                }),
            ),
            (
                "form with text",
                two_cells(|f| {
                    f.group_form("Fm0", b"BT /F1 9 Tf (x) Tj ET", None);
                    TWO_CELLS.to_vec()
                }),
            ),
            (
                "form with a nested XObject",
                two_cells(|f| {
                    f.group_form("Fm0", b"/X Do", None);
                    TWO_CELLS.to_vec()
                }),
            ),
            (
                "form without a transparency group",
                two_cells(|f| {
                    let dict = dictionary! {
                        "Subtype" => "Form",
                        "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                        "Resources" => dictionary! {},
                    };
                    f.form("Fm0", dict, CELL);
                    TWO_CELLS.to_vec()
                }),
            ),
            (
                "Do inside a marked-content sequence with an MCID",
                two_cells(|_| {
                    b"/Span <</MCID 0>> BDC q /G0 gs /Fm0 Do Q EMC /G1 gs /Fm1 Do".to_vec()
                }),
            ),
            (
                "non-Normal blend mode",
                two_cells(|f| {
                    f.gs("G0", dictionary! { "ca" => 0, "BM" => "Multiply" });
                    TWO_CELLS.to_vec()
                }),
            ),
            (
                "soft mask in effect",
                two_cells(|f| {
                    let mask =
                        dictionary! { "Type" => "Mask", "S" => "Luminosity", "G" => Object::Null };
                    f.gs("G0", dictionary! { "ca" => 0, "SMask" => mask });
                    TWO_CELLS.to_vec()
                }),
            ),
            (
                "form carrying /Metadata",
                two_cells(|f| {
                    let meta = f
                        .doc
                        .add_object(Stream::new(dictionary! {}, b"<x/>".to_vec()));
                    let mut dict = dictionary! {
                        "Subtype" => "Form",
                        "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                        "Group" => dictionary! { "S" => "Transparency" },
                        "Resources" => dictionary! {},
                    };
                    dict.set("Metadata", meta);
                    f.form("Fm0", dict, CELL);
                    TWO_CELLS.to_vec()
                }),
            ),
            (
                "Type 3 glyph that invokes an XObject",
                two_cells(|f| {
                    let proc_id = f.doc.add_object(Stream::new(
                        dictionary! {},
                        b"0 0 0 0 10 10 d1 /Fm0 Do".to_vec(),
                    ));
                    let font = f.doc.add_object(dictionary! {
                        "Type" => "Font",
                        "Subtype" => "Type3",
                        "FontBBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                        "FontMatrix" => vec![0.1.into(), 0.into(), 0.into(), 0.1.into(), 0.into(), 0.into()],
                        "CharProcs" => dictionary! { "a" => proc_id },
                        "Encoding" => dictionary! { "Differences" => vec![97.into(), Object::Name(b"a".to_vec())] },
                        "FirstChar" => 97, "LastChar" => 97, "Widths" => vec![10.into()],
                    });
                    f.extra_page_resources
                        .set("Font", dictionary! { "T3" => font });
                    TWO_CELLS.to_vec()
                }),
            ),
            (
                "usage-rights signature",
                two_cells(|f| {
                    let sig = f.doc.add_object(dictionary! {
                        "Type" => "Sig", "Filter" => "Adobe.PPKLite",
                        "ByteRange" => vec![0.into(), 0.into(), 0.into(), 0.into()],
                        "Contents" => Object::string_literal(vec![0u8; 8]),
                    });
                    // Attached to the catalog below via a marker resource.
                    f.extra_page_resources.set("UR3Marker", sig);
                    TWO_CELLS.to_vec()
                }),
            ),
        ];
        for (label, pdf) in cases {
            let pdf = if label == "usage-rights signature" {
                attach_ur3(&pdf)
            } else {
                pdf
            };
            let before = forms_in(&pdf);
            assert_eq!(before, 2, "{label}: fixture");
            let out = optimize_with_options(&pdf, OptimizeOptions::default());
            assert_eq!(forms_in(&out), 2, "{label}: both forms must stay");
        }
    }

    /// Move the `/UR3Marker` page resource onto the catalog as `/Perms /UR3`.
    fn attach_ur3(pdf: &[u8]) -> Vec<u8> {
        let mut doc = Document::load_mem(pdf).unwrap();
        let page = *doc.get_pages().values().next().unwrap();
        let sig = {
            let p = doc.get_object_mut(page).unwrap().as_dict_mut().unwrap();
            let res = p.get_mut(b"Resources").unwrap().as_dict_mut().unwrap();
            res.remove(b"UR3Marker").unwrap()
        };
        doc.catalog_mut()
            .unwrap()
            .set("Perms", dictionary! { "UR3" => sig });
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    #[test]
    fn alpha_zero_removal_declines_a_pdfa_claim() {
        let pdf = two_cells(|f| {
            let xmp = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\"><pdfaid:part>2</pdfaid:part><pdfaid:conformance>B</pdfaid:conformance></rdf:Description></rdf:RDF></x:xmpmeta>";
            let meta = f.doc.add_object(Stream::new(
                dictionary! { "Type" => "Metadata", "Subtype" => "XML" },
                xmp.to_vec(),
            ));
            f.extra_page_resources.set("MetaMarker", meta);
            TWO_CELLS.to_vec()
        });
        let mut doc = Document::load_mem(&pdf).unwrap();
        let page = *doc.get_pages().values().next().unwrap();
        let meta = {
            let p = doc.get_object_mut(page).unwrap().as_dict_mut().unwrap();
            let res = p.get_mut(b"Resources").unwrap().as_dict_mut().unwrap();
            res.remove(b"MetaMarker").unwrap()
        };
        doc.catalog_mut().unwrap().set("Metadata", meta);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(forms_in(&out), 2);
    }

    /// A ca literal that lopdf's f32 loads as exactly 0 but is not 0 to a
    /// viewer that parses doubles: the whole removal is declined.
    #[test]
    fn alpha_literal_that_only_rounds_to_zero_is_not_zero() {
        // Same length as the placeholder name, so no xref offset moves.
        let tiny = b"0.000000000000000000000000000000000000000000000001";
        let placeholder = b"/PLACEHOLDERxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
        assert_eq!(tiny.len(), placeholder.len());
        let mut pdf = two_cells(|f| {
            f.gs(
                "G0",
                dictionary! { "ca" => Object::Name(placeholder[1..].to_vec()) },
            );
            TWO_CELLS.to_vec()
        });
        let at = pdf
            .windows(placeholder.len())
            .position(|w| w == placeholder)
            .unwrap();
        pdf[at..at + tiny.len()].copy_from_slice(tiny);
        let doc = Document::load_mem(&pdf).unwrap();
        let loaded_zero = doc.objects.values().any(|o| {
            o.as_dict()
                .ok()
                .and_then(|d| d.get(b"ca").ok())
                .is_some_and(|v| matches!(v, Object::Real(r) if *r == 0.0))
        });
        assert!(loaded_zero, "fixture: lopdf must load the literal as 0.0");
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(forms_in(&out), 2);
    }

    #[test]
    fn page_content_shared_by_two_pages_is_not_edited() {
        let pdf = two_cells(|_| TWO_CELLS.to_vec());
        let mut doc = Document::load_mem(&pdf).unwrap();
        let page = *doc.get_pages().values().next().unwrap();
        let mut second = doc.get_object(page).unwrap().as_dict().unwrap().clone();
        // Same content stream, but here /G0 is a visible alpha.
        let visible = doc.add_object(alpha(1.0));
        let res = second.get_mut(b"Resources").unwrap().as_dict_mut().unwrap();
        res.get_mut(b"ExtGState")
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("G0", visible);
        let second_id = doc.add_object(second);
        let pages_id = doc
            .catalog()
            .unwrap()
            .get(b"Pages")
            .unwrap()
            .as_reference()
            .unwrap();
        let pages = doc.get_object_mut(pages_id).unwrap().as_dict_mut().unwrap();
        pages.set("Kids", vec![page.into(), second_id.into()]);
        pages.set("Count", 2);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        let out_doc = Document::load_mem(&out).unwrap();
        for (_, p) in out_doc.get_pages() {
            let content = out_doc.get_page_content(p);
            assert!(content.windows(3).any(|w| w == b"Fm0"));
        }
    }

    #[test]
    fn identity_matrix_and_formtype_1_are_dropped() {
        let pdf = two_cells(|f| {
            let mut skewed = dictionary! {
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "Matrix" => vec![2.into(), 0.into(), 0.into(), 2.into(), 0.into(), 0.into()],
                "FormType" => 1,
                "Resources" => dictionary! {},
            };
            skewed.set("Name", "Skewed");
            f.form("Fm2", skewed, CELL);
            b"q /G0 gs /Fm0 Do Q /G1 gs /Fm1 Do /Fm2 Do".to_vec()
        });
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        let doc = Document::load_mem(&out).unwrap();
        let mut seen = 0;
        for s in doc.objects.values().filter_map(|o| o.as_stream().ok()) {
            if !matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Form") {
                continue;
            }
            seen += 1;
            assert!(!s.dict.has(b"FormType"));
            if s.dict.has(b"Name") {
                assert!(s.dict.has(b"Matrix"), "a non-identity /Matrix stays");
            } else {
                assert!(!s.dict.has(b"Matrix"), "the identity /Matrix goes");
            }
        }
        assert_eq!(seen, 2);
        assert_eq!(optimize_with_options(&out, OptimizeOptions::default()), out);
    }

    #[test]
    fn matrix_literal_that_only_rounds_to_identity_stays() {
        let near = b"1.00000001";
        let placeholder = b"/PLACEHOLD";
        assert_eq!(near.len(), placeholder.len());
        let mut pdf = two_cells(|f| {
            let dict = dictionary! {
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "Matrix" => vec![Object::Name(placeholder[1..].to_vec()), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
                "Resources" => dictionary! {},
            };
            f.form("Fm2", dict, CELL);
            b"q /G0 gs /Fm0 Do Q /G1 gs /Fm1 Do /Fm2 Do".to_vec()
        });
        let at = pdf
            .windows(placeholder.len())
            .position(|w| w == placeholder)
            .unwrap();
        pdf[at..at + near.len()].copy_from_slice(near);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        let doc = Document::load_mem(&out).unwrap();
        let matrices = doc
            .objects
            .values()
            .filter_map(|o| o.as_stream().ok())
            .filter(|s| s.dict.has(b"Matrix"))
            .count();
        // Fm1's identity matrix stays too: with a 1.00000001 anywhere in the
        // file, no loaded 1.0 is trusted. (Fm0, painted at alpha 0, is still
        // removed — that decision only needs exact zeros.)
        assert_eq!(
            matrices, 2,
            "with a 1.00000001 in the file no identity is trusted"
        );
        assert_eq!(forms_in(&out), 2);
    }

    #[test]
    fn identical_direct_form_resources_are_shared() {
        let pdf = two_cells(|f| {
            let gs = f.doc.add_object(alpha(1.0));
            for name in ["Fa", "Fb", "Fc"] {
                let dict = dictionary! {
                    "Subtype" => "Form",
                    "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                    "Resources" => dictionary! {
                        "ExtGState" => dictionary! { "GSa" => gs },
                        "ProcSet" => vec![Object::Name(b"PDF".to_vec())],
                    },
                };
                let body = format!(
                    "/GSa gs 0 0 {} 5 re f",
                    name.len() + name.as_bytes()[1] as usize
                );
                f.form(name, dict, body.as_bytes());
            }
            b"q /G0 gs /Fm0 Do Q /G1 gs /Fm1 Do /Fa Do /Fb Do /Fc Do".to_vec()
        });
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        let doc = Document::load_mem(&out).unwrap();
        let refs: HashSet<ObjectId> = doc
            .objects
            .values()
            .filter_map(|o| o.as_stream().ok())
            .filter(|s| {
                s.dict
                    .get(b"Resources")
                    .is_ok_and(|r| resolve(&doc, r).as_dict().is_ok_and(|d| d.has(b"ProcSet")))
            })
            .map(|s| {
                s.dict
                    .get(b"Resources")
                    .unwrap()
                    .as_reference()
                    .expect("shared, indirect")
            })
            .collect();
        assert_eq!(refs.len(), 1, "the three forms share one resources object");
        assert_eq!(optimize_with_options(&out, OptimizeOptions::default()), out);
    }

    #[test]
    fn op_spans_cover_operands_and_follow_pdf_syntax() {
        let src: &[u8] =
            b"q (a\\)b(c)) Tj [1 (x) -2] TJ <</K [1 2] /N (q)>> BDC %c Do\n<0A> Tj /Fm0 Do EMC Q";
        let spans = op_spans(src).unwrap();
        let ops: Vec<&[u8]> = spans.iter().map(|(_, o)| o.as_slice()).collect();
        assert_eq!(
            ops,
            [&b"q"[..], b"Tj", b"TJ", b"BDC", b"Tj", b"Do", b"EMC", b"Q"]
        );
        let text = |i: usize| &src[spans[i].0.clone()];
        assert_eq!(text(1), b"(a\\)b(c)) Tj");
        assert_eq!(text(2), b"[1 (x) -2] TJ");
        assert_eq!(text(3), b"<</K [1 2] /N (q)>> BDC");
        assert_eq!(text(5), b"/Fm0 Do");
        for bad in [
            &b"BI /W 1 ID x EI"[..],
            b"(open",
            b"[1 2",
            b"1 2 >> Q",
            b"1 2",
        ] {
            assert!(
                op_spans(bad).is_none(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }
}
