//! Opt-in interactive-form flattening (`OptimizeOptions::flatten_forms`).
//!
//! Turns an interactive AcroForm document into a static one: every widget
//! annotation that draws ink is painted into its page's content stream at the
//! position ISO 32000-1 12.5.5 says the viewer painted it, and then the whole
//! form layer — `/AcroForm`, the field tree, the XFA packet set, the widget
//! annotations — is removed. `prune_objects()` collects the remains.
//!
//! The contract this module exists to keep is **data preservation**: a field's
//! value survives either because its appearance stream (the thing that *shows*
//! the value) is now page content, or because the field has no value to lose.
//! When neither holds — a dynamic XFA form, a value with no appearance to
//! burn, a hidden field that carries data — the whole document is declined and
//! `try_optimize` proceeds exactly as if the flag were off. See
//! `docs/FORMS-PLAN.md` for the decline table (D1..D13) referenced by the
//! comments below.
//!
//! Everything here is planning against an immutable `&Document`; `apply` is a
//! separate, non-failing pass over the plan.

use std::collections::{HashMap, HashSet};

use lopdf::content::Content;
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream};

use crate::limits::{StrictContent, MAX_WALK_BYTES};
use crate::{resolve, MAX_REDEFLATE_BYTES};

/// Depth bound for the field-tree walk and the `/Parent` climb.
const MAX_DEPTH: usize = 32;
/// Resource-name prefix of the burned appearances (`AmXf0`, `AmXf1`, ...).
/// Unique across the document; a page whose `/XObject` dictionary already
/// uses the prefix is declined rather than overwritten.
const BURN_NAME_PREFIX: &[u8] = b"AmXf";

/// Geometric degeneracy threshold for `/BBox` and `/Rect` extents, in points.
/// Not a tolerance for "small": a box thinner than this maps through a
/// scale factor we refuse to compute (D12).
const MIN_EXTENT: f64 = 1e-6;

/// One appearance stream to paint into a page.
struct Burn {
    /// Resource name bound to `ap_id` in the page's `/XObject` dictionary.
    /// Globally unique across the document, so mutating a shared or inherited
    /// resource dictionary can never collide with an existing name.
    name: Vec<u8>,
    /// The appearance stream object, used unmodified.
    ap_id: ObjectId,
    /// Matrix **A** of ISO 32000-1 12.5.5 (`/BBox` bounds -> `/Rect`).
    matrix: [f64; 6],
}

struct PagePlan {
    page_id: ObjectId,
    burns: Vec<Burn>,
    /// Widget annotations to drop from this page's `/Annots`.
    drop_annots: HashSet<ObjectId>,
    /// The page has a `/Contents` entry, so the splice needs the `q` / `Q`
    /// pair that restores the initial CTM before the widget operators.
    has_contents: bool,
}

pub(crate) struct FlattenPlan {
    pages: Vec<PagePlan>,
    /// Every widget annotation removed anywhere, for the structure-tree
    /// `/OBJR` cleanup.
    removed_widgets: HashSet<ObjectId>,
    /// The catalog carries a `/Perms /UR3` usage-rights signature: the Reader
    /// grant for exactly the form filling being removed.
    drop_ur3: bool,
}

// -- planning ---------------------------------------------------------------

/// Plan the flattening, or return `None` to decline the document.
pub(crate) fn plan_flatten(doc: &Document, pdfa: bool) -> Option<FlattenPlan> {
    // D1 — same posture as every other structural pass (`pdfa` is the
    // per-run decision from `fonts::pdfa_declined`). An encrypted input
    // arrives decrypted and is re-encrypted on save (src/encrypt.rs).
    if pdfa {
        return None;
    }
    let catalog = doc.catalog().ok()?;

    // D3 — ISO 32000-1 12.7.8: the marker for a dynamic XFA form, whose pages
    // are a placeholder the reader replaces by laying out the XFA template.
    // There is nothing static to flatten and picamatl will never render XFA.
    if let Ok(needs) = catalog.get(b"NeedsRendering") {
        if matches!(resolve(doc, needs), Object::Boolean(true)) {
            return None;
        }
    }

    // D2 — no field tree, nothing to flatten. Widget annotations that are not
    // reachable from an `/AcroForm` are not guessed at either.
    let acroform = resolve(doc, catalog.get(b"AcroForm").ok()?)
        .as_dict()
        .ok()?;

    let mut scan = FieldScan::default();
    if let Ok(fields) = acroform.get(b"Fields") {
        let fields = resolve(doc, fields).as_array().ok()?;
        for field in fields {
            walk_field(doc, field, None, None, None, 0, &mut scan)?;
        }
    }

    // D5 — the reader was told to generate appearances from `/V`; the stored
    // ones may be stale or absent, and picamatl has no text layout engine.
    if let Ok(need) = acroform.get(b"NeedAppearances") {
        if matches!(resolve(doc, need), Object::Boolean(true)) && scan.any_value {
            return None;
        }
    }

    // D4 — every piece of data in the XFA XML must be mirrored by an AcroForm
    // field value, or it lives only in the XML and flattening would drop it.
    let xfa = acroform.get(b"XFA").ok();
    if let Some(xfa) = xfa {
        check_xfa_mirrored(doc, resolve(doc, xfa), &scan)?;
    }

    let mut appearances = Appearances::default();
    let mut pages = Vec::new();
    // Widgets whose painted appearance shows their field's value, and the
    // single-widget "fields" a page shows that `/Fields` never mentioned.
    let mut burned: HashSet<ObjectId> = HashSet::new();
    let mut orphan_valued: Vec<ObjectId> = Vec::new();
    let mut removed_widgets = HashSet::new();
    let mut next_name = 0usize;

    for (_, page_id) in doc.get_pages() {
        let page = doc.get_object(page_id).ok()?.as_dict().ok()?;
        let Ok(annots) = page.get(b"Annots") else {
            continue;
        };
        let annots = resolve(doc, annots).as_array().ok()?;

        let mut burns = Vec::new();
        let mut drop_annots = HashSet::new();
        for entry in annots {
            let object = resolve(doc, entry);
            let Ok(annot) = object.as_dict() else {
                continue;
            };
            if !matches!(annot.get(b"Subtype").map(|s| resolve(doc, s)), Ok(Object::Name(n)) if n == b"Widget")
            {
                // Links, markup, popups: not form machinery, not touched.
                continue;
            }
            // A widget we cannot name by object id is a widget we cannot
            // reliably drop from `/Annots` or clean out of the structure tree.
            let Object::Reference(annot_id) = entry else {
                return None;
            };
            let annot_id = *annot_id;

            // D7 — optional content makes visibility conditional; painting it
            // into the page would make it unconditional.
            if annot.has(b"OC") {
                return None;
            }

            // A widget the `/Fields` walk never reached is its own field. Its
            // value is its own `/V` or, since `/V` is inheritable (ISO
            // 32000-1 12.7.3.1), one held by a `/Parent` the walk also never
            // reached — a malformed tree, but the value is still data.
            if !scan.known_widgets.contains(&annot_id) {
                let value = own_or_inherited_value(doc, annot);
                // D6 — only a signature field's value is a dictionary.
                if matches!(value, Some(Object::Dictionary(_))) {
                    return None;
                }
                if !value_is_empty(value) {
                    orphan_valued.push(annot_id);
                }
            }

            let appearance = match appearance_stream(doc, annot) {
                ApSel::Decline => return None,
                ApSel::None => None,
                ApSel::Stream(id) => {
                    let facts = appearances.get(doc, id)?;
                    facts.draws_ink.then_some((id, facts))
                }
            };

            let flags = annot
                .get(b"F")
                .map(|f| resolve(doc, f))
                .and_then(|f| f.as_i64())
                .unwrap_or(0);
            let invisible = flags & 0b10 != 0 || flags & 0b10_0000 != 0; // Hidden | NoView

            if invisible {
                // D8 — a widget that is drawn on paper but not on screen (or
                // neither) cannot be expressed as unconditional page content.
                // Whether its field's value survives is settled below, by the
                // same rule as every other widget: some widget must burn it.
                if appearance.is_some() {
                    return None;
                }
            } else if let Some((ap_id, facts)) = appearance {
                // P1 — burn the appearance the viewer painted.
                // D15 — an appearance with no `/Resources` of its own was
                // resolving its names against `/AcroForm /DR`, which this pass
                // deletes. Painting it afterwards would draw nothing where the
                // value used to be.
                if !facts.self_contained {
                    return None;
                }
                // D16 — page content is always printed, always scaled with the
                // page and always turned with it. A widget that is none of
                // these (Table 165: Print unset, NoZoom, NoRotate on a turned
                // page) has no equivalent there.
                if flags & PRINT == 0
                    || flags & NO_ZOOM != 0
                    || (flags & NO_ROTATE != 0 && page_is_rotated(doc, page_id))
                {
                    return None;
                }
                let matrix = burn_matrix(doc, annot, ap_id)?;
                burns.push(Burn {
                    name: {
                        let mut name = BURN_NAME_PREFIX.to_vec();
                        name.extend_from_slice(next_name.to_string().as_bytes());
                        name
                    },
                    ap_id,
                    matrix,
                });
                next_name += 1;
                let value = scan
                    .widget_values
                    .get(&annot_id)
                    .or_else(|| own_or_inherited_value(doc, annot));
                if shows_value(doc, annot, facts, value) {
                    burned.insert(annot_id);
                }
            }
            // else: P2 — nothing drawn. Whether that is allowed is the
            // valued-field check below.

            drop_annots.insert(annot_id);
            removed_widgets.insert(annot_id);
        }

        if drop_annots.is_empty() {
            continue;
        }

        let has_contents = page.has(b"Contents");
        if !burns.is_empty() {
            // D13 — the splice needs a page whose content is parseable and
            // whose graphics-state stack returns to its base level, so the `q`
            // we prepend survives to be popped by the `Q` we append.
            if has_contents && !content_is_spliceable(doc, page_id, &mut appearances) {
                return None;
            }
            // D14 — and a resource dictionary the burn names can actually be
            // bound into. A `/Resources` or `/XObject` entry that does not
            // resolve to a dictionary would leave the `Do` operators pointing
            // at an undefined name, which viewers skip silently — the one
            // failure mode that would lose a value without saying so.
            if !resources_are_bindable(doc, page_id) {
                return None;
            }
        }
        pages.push(PagePlan {
            page_id,
            burns,
            drop_annots,
            has_contents,
        });
    }

    // D3 — an XFA form whose pages show no field at all is a dynamic one that
    // does not say so: only the XFA holds the form.
    if xfa.is_some() && removed_widgets.is_empty() {
        return None;
    }

    // D9 / D11 — the data-preservation gate. Every field that holds a value
    // must have at least one widget whose appearance is now page content: a
    // radio group needs only its selected button, but a filled text field with
    // no appearance, a hidden one, or one whose widget is on no page at all
    // has nothing left showing its value, and the document declines.
    for widgets in scan.valued_fields.values() {
        if !widgets.iter().any(|widget| burned.contains(widget)) {
            return None;
        }
    }
    if orphan_valued.iter().any(|widget| !burned.contains(widget)) {
        return None;
    }

    let drop_ur3 = catalog
        .get(b"Perms")
        .map(|p| resolve(doc, p))
        .ok()
        .and_then(|p| p.as_dict().ok())
        .is_some_and(|perms| perms.has(b"UR3"));

    Some(FlattenPlan {
        pages,
        removed_widgets,
        drop_ur3,
    })
}

/// What the field-tree walk learned. Everything here is about *values*: the
/// module's whole job is to prove no value is silently dropped.
///
/// A value belongs to a **field**, not to a widget. A radio group is the case
/// that forces this: every button in the group inherits the group's `/V`, but
/// only the one whose `/AS` names a present state paints anything. Requiring
/// each *widget* to account for the value would decline every radio group ever
/// made; requiring each *field* to have at least one widget that burns is the
/// correct reading of "the value is still visible".
#[derive(Default)]
struct FieldScan {
    /// Field node that owns a non-empty `/V` -> the widget annotations under
    /// it. At least one of them must burn, or the document declines (D9/D11).
    valued_fields: HashMap<ObjectId, Vec<ObjectId>>,
    /// Every widget the field tree reaches, so a widget a page shows but
    /// `/Fields` never mentions can be recognized and handled on its own.
    known_widgets: HashSet<ObjectId>,
    /// The value each of those widgets is there to show.
    widget_values: HashMap<ObjectId, Object>,
    /// Partial field name (any trailing `[n]` stripped) -> effective values.
    /// The XFA `datasets` mirror check reads this.
    values_by_name: HashMap<Vec<u8>, Vec<Option<Object>>>,
    /// Any field anywhere carries a non-empty value (feeds D5).
    any_value: bool,
    /// Indirect field nodes already walked. A well-formed field tree is a
    /// tree; a node reached twice (`/Kids [A A]`, or two parents sharing a
    /// kid) is malformed, and re-walking it per path is exponential — 32
    /// levels of `[A A]` are 2^32 visits from 33 tiny objects.
    visited: HashSet<ObjectId>,
}

/// Recursive `/Fields` walk with `/FT` and `/V` inheritance. Returns `None`
/// to decline the document.
fn walk_field(
    doc: &Document,
    node: &Object,
    inherited_ft: Option<&[u8]>,
    inherited_v: Option<&Object>,
    owner: Option<ObjectId>,
    depth: usize,
    scan: &mut FieldScan,
) -> Option<()> {
    if depth > MAX_DEPTH {
        return None;
    }
    let node_id = match node {
        Object::Reference(id) => Some(*id),
        _ => None,
    };
    // A field node reached a second time means the field tree is not a tree:
    // decline the document rather than guess which parent's /FT and /V apply.
    if let Some(id) = node_id {
        if !scan.visited.insert(id) {
            return None;
        }
    }
    let Ok(dict) = resolve(doc, node).as_dict() else {
        // A field entry that is not a dictionary tells us nothing about the
        // values under it.
        return None;
    };

    let own_ft = dict
        .get(b"FT")
        .map(|f| resolve(doc, f))
        .ok()
        .and_then(|f| f.as_name().ok())
        .map(<[u8]>::to_vec);
    let ft: Option<&[u8]> = own_ft.as_deref().or(inherited_ft);

    let own_v = dict.get(b"V").ok().map(|v| resolve(doc, v).clone());
    let value: Option<&Object> = own_v.as_ref().or(inherited_v);

    // D6 — a form field holding a real signature. Flattening would delete it.
    if ft == Some(b"Sig".as_slice()) && matches!(value, Some(Object::Dictionary(_))) {
        return None;
    }

    let has_value = !value_is_empty(value);
    if has_value {
        scan.any_value = true;
    }
    // Whichever node last declared a non-empty `/V` owns the value for this
    // subtree; a node that declares an empty one takes the value away again.
    let owner = match own_v {
        Some(_) if has_value => Some(node_id?),
        Some(_) => None,
        None => owner,
    };
    if let Some(owner) = owner {
        scan.valued_fields.entry(owner).or_default();
    }

    if let Ok(Object::String(name, _)) = dict.get(b"T").map(|t| resolve(doc, t)) {
        scan.values_by_name
            .entry(strip_index(&text_string(name)))
            .or_default()
            .push(value.cloned());
    }

    let is_widget = matches!(dict.get(b"Subtype").map(|s| resolve(doc, s)), Ok(Object::Name(n)) if n == b"Widget");
    if is_widget {
        // A merged field/widget node, or a widget kid. Attribute it to the
        // field whose value it may be showing.
        let id = node_id?;
        scan.known_widgets.insert(id);
        if let Some(owner) = owner {
            scan.valued_fields.entry(owner).or_default().push(id);
            if let Some(value) = value {
                scan.widget_values.insert(id, value.clone());
            }
        }
    }

    if let Ok(kids) = dict.get(b"Kids") {
        for kid in resolve(doc, kids).as_array().ok()? {
            walk_field(doc, kid, ft, value, owner, depth + 1, scan)?;
        }
    }
    Some(())
}

/// A value that cannot be lost because there is nothing there: absent, null,
/// an all-whitespace string, an empty array, or a button's `/Off` state.
fn value_is_empty(value: Option<&Object>) -> bool {
    match value {
        None | Some(Object::Null) => true,
        Some(Object::String(s, _)) => text_string(s).iter().all(u8::is_ascii_whitespace),
        Some(Object::Name(n)) => n == b"Off",
        Some(Object::Array(a)) => a.is_empty(),
        _ => false,
    }
}

/// `f1_05[0]` -> `f1_05`. XFA data nodes carry the partial name without the
/// occurrence index PDF field names append.
fn strip_index(name: &[u8]) -> Vec<u8> {
    if name.last() == Some(&b']') {
        if let Some(open) = name.iter().rposition(|&b| b == b'[') {
            if name[open + 1..name.len() - 1]
                .iter()
                .all(u8::is_ascii_digit)
            {
                return name[..open].to_vec();
            }
        }
    }
    name.to_vec()
}

/// A PDF *text string* (ISO 32000-1 7.9.2.2) as UTF-8 bytes, so it can be
/// compared against the UTF-8 an XFA packet holds. Acrobat writes field names
/// and values as UTF-16BE with a byte-order mark; PDFDocEncoded strings are
/// returned as-is, which is exact for the ASCII range and, above it, produces
/// bytes that simply will not match the XFA text — declining, not guessing.
fn text_string(bytes: &[u8]) -> Vec<u8> {
    if let Some(body) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes(*pair))
            .collect();
        return match char::decode_utf16(units).collect::<Result<String, _>>() {
            Ok(text) => text.into_bytes(),
            // Unpaired surrogate: hand back the raw bytes rather than invent a
            // replacement character that could accidentally compare equal.
            Err(_) => bytes.to_vec(),
        };
    }
    match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(body) => body.to_vec(),
        None => bytes.to_vec(),
    }
}

// -- XFA --------------------------------------------------------------------

/// D4: every non-empty leaf of the XFA `datasets` (and `form`) packets must be
/// mirrored by an AcroForm field value. When it is, flattening the AcroForm
/// flattens the XFA data with it; when it is not, the data lives only in the
/// XML and the document is declined.
fn check_xfa_mirrored(doc: &Document, xfa: &Object, scan: &FieldScan) -> Option<()> {
    // Only the array (packet-list) form is handled: the single-stream XDP form
    // cannot be split into packets without an XML parser we are not adding, and
    // scanning the whole XDP would read `/config` values as if they were data.
    let packets = xfa.as_array().ok()?;
    for pair in packets.chunks(2) {
        let [name, stream] = pair else { return None };
        let name = resolve(doc, name).as_str().ok()?;
        let bytes = xfa_packet(resolve(doc, stream).as_stream().ok()?)?;
        if name != b"datasets" && name != b"form" {
            // Data under another packet's name, or a form laid out at view
            // time (D3).
            if holds_xfa_data(&bytes) || find(&bytes, b"dynamicRender>required", 0).is_some() {
                return None;
            }
            continue;
        }
        let mut uses: HashMap<Vec<u8>, usize> = HashMap::new();
        for (leaf, text) in datasets_leaves(&bytes, name == b"datasets")? {
            if !mirrored(&leaf, &text, scan) {
                return None;
            }
            // Three rows of data need three fields to show them.
            *uses.entry(leaf).or_default() += 1;
        }
        for (leaf, used) in uses {
            if scan.values_by_name.get(&leaf).map_or(0, Vec::len) < used {
                return None;
            }
        }
    }
    Some(())
}

/// A decoded XFA packet. lopdf returns the stored bytes for a filter it does
/// not see, so one given by reference is a decline.
fn xfa_packet(stream: &Stream) -> Option<Vec<u8>> {
    let direct = |key: &[u8]| match stream.dict.get(key) {
        Ok(Object::Reference(_)) => false,
        Ok(Object::Array(items)) => !items.iter().any(|i| matches!(i, Object::Reference(_))),
        _ => true,
    };
    if !direct(b"Filter") || !direct(b"DecodeParms") {
        return None;
    }
    stream
        .decompressed_content_with_limit(MAX_REDEFLATE_BYTES)
        .ok()
}

/// Whether an XML packet has an element `datasets`, or `data` with a prefix
/// (as in `xfa:data`).
fn holds_xfa_data(xml: &[u8]) -> bool {
    let mut from = 0;
    while let Some(at) = find(xml, b"<", from) {
        from = at + 1;
        let tag = &xml[from..];
        let end = tag
            .iter()
            .position(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/' | b'<'))
            .unwrap_or(tag.len());
        let tag = &tag[..end];
        if tag.ends_with(b":datasets") || tag == b"datasets" || tag.ends_with(b":data") {
            return true;
        }
    }
    false
}

/// One XFA leaf value against the AcroForm field tree: at least one field with
/// that partial name, and *every* such field carrying an equivalent value.
fn mirrored(leaf: &[u8], text: &[u8], scan: &FieldScan) -> bool {
    let Some(values) = scan.values_by_name.get(leaf) else {
        return false;
    };
    !values.is_empty()
        && values.iter().all(|v| match v {
            Some(Object::String(s, _)) => text_string(s) == text,
            // XFA writes a checkbox's off-state as `0`; PDF writes it `/Off`.
            Some(Object::Name(n)) => n == text || (n == b"Off" && text == b"0"),
            _ => false,
        })
}

/// Element name + character data for every leaf element that has non-blank
/// text, from a well-formed XFA packet. `None` on anything the scanner cannot
/// account for — an unbalanced or truncated packet declines the document
/// rather than being read past.
///
/// Deliberately not a general XML parser: it resolves no namespaces (the
/// prefix is stripped), decodes no entities (an entity-bearing value simply
/// will not match a `/V` and declines), and needs neither, because all it has
/// to answer is "does this packet carry data the AcroForm does not mirror?".
///
/// Text beside a child element, text outside any element, and (with
/// `is_data`) an attribute of the data have no field to be mirrored by.
fn datasets_leaves(xml: &[u8], is_data: bool) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
    struct Frame {
        name: Vec<u8>,
        text: Vec<u8>,
        had_child: bool,
    }
    let mut stack: Vec<Frame> = Vec::new();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < xml.len() {
        if xml[i] != b'<' {
            let start = i;
            while i < xml.len() && xml[i] != b'<' {
                i += 1;
            }
            match stack.last_mut() {
                Some(top) => top.text.extend_from_slice(&xml[start..i]),
                None => {
                    let text = &xml[start..i];
                    let text = text.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(text);
                    if !trim(text).is_empty() {
                        return None;
                    }
                }
            }
            continue;
        }
        if xml[i..].starts_with(b"<!--") {
            i = find(xml, b"-->", i)? + 3;
        } else if xml[i..].starts_with(b"<![CDATA[") {
            let end = find(xml, b"]]>", i)?;
            if let Some(top) = stack.last_mut() {
                top.text.extend_from_slice(&xml[i + 9..end]);
            }
            i = end + 3;
        } else if xml[i..].starts_with(b"<?") || xml[i..].starts_with(b"<!") {
            i = find(xml, b">", i)? + 1;
        } else if xml[i..].starts_with(b"</") {
            let end = find(xml, b">", i)?;
            let frame = stack.pop()?;
            if !frame.text.iter().all(u8::is_ascii_whitespace) {
                if frame.had_child {
                    return None;
                }
                out.push((frame.name, trim(&frame.text).to_vec()));
            }
            if let Some(parent) = stack.last_mut() {
                parent.had_child = true;
            }
            i = end + 1;
        } else {
            let end = tag_end(xml, i)?;
            let self_closing = xml[end - 1] == b'/';
            let tag = &xml[i + 1..if self_closing { end - 1 } else { end }];
            let name = local_name(tag);
            let in_data = name == b"data" || stack.iter().any(|f| f.name == b"data");
            if is_data && in_data && has_data_attribute(tag) {
                return None;
            }
            if self_closing {
                if let Some(parent) = stack.last_mut() {
                    parent.had_child = true;
                }
            } else {
                stack.push(Frame {
                    name,
                    text: Vec::new(),
                    had_child: false,
                });
            }
            i = end + 1;
        }
    }
    stack.is_empty().then_some(out)
}

/// End index of a start tag's `>`, skipping `>` inside quoted attribute values.
fn tag_end(xml: &[u8], from: usize) -> Option<usize> {
    let mut quote = 0u8;
    for (offset, &b) in xml[from..].iter().enumerate() {
        match (quote, b) {
            (0, b'"' | b'\'') => quote = b,
            (q, c) if q != 0 && q == c => quote = 0,
            (0, b'>') => return Some(from + offset),
            _ => {}
        }
    }
    None
}

/// Whether a start tag has a non-empty attribute other than a namespace
/// declaration or `xfa:dataNode`, which says what kind of node it is.
fn has_data_attribute(tag: &[u8]) -> bool {
    let mut rest = tag;
    while let Some(eq) = rest.iter().position(|&b| b == b'=') {
        let name = trim(&rest[..eq]);
        let start = name.iter().rposition(u8::is_ascii_whitespace);
        let name = &name[start.map_or(0, |s| s + 1)..];
        let value = rest[eq + 1..].trim_ascii_start();
        let Some((&quote, value)) = value.split_first() else {
            return true;
        };
        let Some(end) = value.iter().position(|&b| b == quote) else {
            return true;
        };
        let known = name == b"xmlns" || name.starts_with(b"xmlns:") || name.ends_with(b":dataNode");
        if !known && !trim(&value[..end]).is_empty() {
            return true;
        }
        rest = &value[end + 1..];
    }
    false
}

/// `xfa:data foo="1"` -> `data`.
fn local_name(tag: &[u8]) -> Vec<u8> {
    let end = tag
        .iter()
        .position(|b| b.is_ascii_whitespace())
        .unwrap_or(tag.len());
    let name = &tag[..end];
    match name.iter().position(|&b| b == b':') {
        Some(colon) => name[colon + 1..].to_vec(),
        None => name.to_vec(),
    }
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

fn trim(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |p| p + 1);
    &bytes[start..end]
}

// -- appearances ------------------------------------------------------------

enum ApSel {
    /// No appearance is selected — the widget paints nothing.
    None,
    /// The selected normal-appearance form XObject.
    Stream(ObjectId),
    /// Ambiguous or malformed; decline the document.
    Decline,
}

/// Resolve `/AP /N`, honouring `/AS` when it is a state subdictionary.
fn appearance_stream(doc: &Document, annot: &Dictionary) -> ApSel {
    let Ok(ap) = annot.get(b"AP").map(|a| resolve(doc, a)) else {
        return ApSel::None;
    };
    let Ok(ap) = ap.as_dict() else {
        return ApSel::Decline;
    };
    let Ok(normal) = ap.get(b"N") else {
        return ApSel::None;
    };
    match normal {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Stream(_)) => ApSel::Stream(*id),
            // A reference to a state subdictionary: pick with `/AS`.
            Ok(Object::Dictionary(states)) => select_state(doc, annot, states),
            _ => ApSel::Decline,
        },
        Object::Dictionary(states) => select_state(doc, annot, states),
        // A directly-embedded stream has no object id to reference from the
        // page's resources; real producers never emit one.
        _ => ApSel::Decline,
    }
}

fn select_state(doc: &Document, annot: &Dictionary, states: &Dictionary) -> ApSel {
    // D10 — ISO 32000-1 12.5.5 requires `/AS` when `/N` is a subdictionary.
    // Guessing which state was showing is guessing at data.
    let Ok(Object::Name(state)) = annot.get(b"AS").map(|s| resolve(doc, s)) else {
        return ApSel::Decline;
    };
    match states.get(state) {
        // A state that is not in the dictionary paints nothing — the shape
        // every IRS XFA-foreground checkbox is in (`/AS /Off`, only `/1`
        // present).
        Err(_) => ApSel::None,
        Ok(Object::Reference(id)) => match doc.get_object(*id) {
            Ok(Object::Stream(_)) => ApSel::Stream(*id),
            _ => ApSel::Decline,
        },
        Ok(_) => ApSel::Decline,
    }
}

/// What flattening needs to know about one appearance stream.
#[derive(Clone, Copy)]
struct Appearance {
    /// Contains any operator at all. An appearance whose content stream is
    /// empty is what a producer leaves behind when a widget exists only to
    /// carry a name; painting it would be a no-op and dropping it changes
    /// nothing on the page.
    draws_ink: bool,
    /// Shows text, or draws something that may hold it.
    shows_text: bool,
    /// See [`names_no_resources`]; true when it has its own `/Resources`.
    self_contained: bool,
}

/// Appearances read so far. Widgets share them, so each is read once, and
/// together with the page content they stay within one byte budget.
#[derive(Default)]
struct Appearances {
    known: HashMap<ObjectId, Appearance>,
    bytes: usize,
}

impl Appearances {
    /// `None` when the stream cannot be read within the budget: decline.
    fn get(&mut self, doc: &Document, id: ObjectId) -> Option<Appearance> {
        if let Some(known) = self.known.get(&id) {
            return Some(*known);
        }
        let stream = doc.get_object(id).ok()?.as_stream().ok()?;
        let content = stream
            .decompressed_content_with_limit(MAX_REDEFLATE_BYTES)
            .ok()?;
        self.charge(content.len())?;
        let mut facts = Appearance {
            draws_ink: false,
            shows_text: false,
            self_contained: stream.dict.has(b"Resources"),
        };
        for op in Content::decode_iter(&content).map_while(Result::ok) {
            facts.draws_ink = true;
            if matches!(op.operator.as_str(), "Tj" | "TJ" | "'" | "\"" | "Do" | "BI") {
                facts.shows_text = true;
                break;
            }
        }
        facts.self_contained = facts.self_contained || names_no_resources(&content);
        self.known.insert(id, facts);
        Some(facts)
    }

    fn charge(&mut self, bytes: usize) -> Option<()> {
        self.bytes = self.bytes.saturating_add(bytes);
        (self.bytes <= MAX_WALK_BYTES).then_some(())
    }
}

/// Whether painting this appearance leaves `value` readable on the page: a
/// button must be painting the state the value names, and a text or choice
/// field must show text (or draw something that may hold it), not just its
/// background.
fn shows_value(
    doc: &Document,
    annot: &Dictionary,
    appearance: Appearance,
    value: Option<&Object>,
) -> bool {
    match value {
        Some(Object::Name(state)) => matches!(
            annot.get(b"AS").map(|s| resolve(doc, s)),
            Ok(Object::Name(shown)) if shown == state
        ),
        Some(Object::String(..) | Object::Array(_)) => appearance.shows_text,
        _ => true,
    }
}

/// Whether an appearance stream can be drawn once `/AcroForm /DR` is gone.
///
/// A form XObject that references resources is supposed to carry its own
/// `/Resources`, but widget appearances are the one place producers lean on
/// the AcroForm's default resource dictionary instead. An appearance with no
/// `/Resources` is only safe to move into the page if it names nothing — and
/// "names nothing" is decided by the operators it uses, not by guessing.
///
/// Only the appearance's own operators are examined; an appearance that *has*
/// `/Resources` is trusted, including for whatever its nested forms do, which
/// is the same trust the viewer extended before this pass ran.
fn names_no_resources(content: &[u8]) -> bool {
    Content::decode_iter(content).all(|op| {
        let Ok(op) = op else { return false };
        !match op.operator.as_str() {
            // Font, XObject, ext-gstate, shading, marked-content property
            // list: every one of these is a lookup into `/Resources`.
            "Tf" | "Do" | "gs" | "sh" | "BDC" | "DP" => true,
            // A colour space named by anything other than the device families
            // (and `/Pattern`, which needs a pattern resource) is a resource
            // lookup too.
            "cs" | "CS" => !matches!(
                op.operands.first().and_then(|o| o.as_name().ok()),
                Some(b"DeviceGray" | b"DeviceRGB" | b"DeviceCMYK")
            ),
            // `scn` with a trailing name operand selects a pattern.
            "scn" | "SCN" => matches!(op.operands.last(), Some(Object::Name(_))),
            _ => false,
        }
    })
}

/// Matrix **A** of ISO 32000-1 12.5.5: the four `/BBox` corners are mapped
/// through the form's `/Matrix`, the axis-aligned bounds of the result are
/// taken, and those bounds are scaled and translated onto the widget's
/// (normalized) `/Rect`. The `Do` operator concatenates `/Matrix` itself, so
/// emitting A as the `cm` gives the spec's `AA = Matrix x A`.
fn burn_matrix(doc: &Document, annot: &Dictionary, ap_id: ObjectId) -> Option<[f64; 6]> {
    let Ok(Object::Stream(stream)) = doc.get_object(ap_id) else {
        return None;
    };
    // An appearance must be a form XObject; an image would need its own
    // placement conventions we are not inventing.
    if !matches!(stream.dict.get(b"Subtype").map(|s| resolve(doc, s)), Ok(Object::Name(n)) if n == b"Form")
    {
        return None;
    }
    let bbox = numbers(doc, stream.dict.get(b"BBox").ok()?, 4)?;
    let matrix = match stream.dict.get(b"Matrix") {
        Ok(m) => numbers(doc, m, 6)?,
        Err(_) => vec![1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
    };
    let rect = numbers(doc, annot.get(b"Rect").ok()?, 4)?;

    let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
    let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for (x, y) in [
        (bbox[0], bbox[1]),
        (bbox[2], bbox[1]),
        (bbox[2], bbox[3]),
        (bbox[0], bbox[3]),
    ] {
        let tx = matrix[0] * x + matrix[2] * y + matrix[4];
        let ty = matrix[1] * x + matrix[3] * y + matrix[5];
        min_x = min_x.min(tx);
        min_y = min_y.min(ty);
        max_x = max_x.max(tx);
        max_y = max_y.max(ty);
    }
    let (bw, bh) = (max_x - min_x, max_y - min_y);
    let (rx0, rx1) = (rect[0].min(rect[2]), rect[0].max(rect[2]));
    let (ry0, ry1) = (rect[1].min(rect[3]), rect[1].max(rect[3]));
    let (rw, rh) = (rx1 - rx0, ry1 - ry0);

    // D12 — a degenerate box has no mapping onto the rectangle.
    if !(bw > MIN_EXTENT && bh > MIN_EXTENT && rw > MIN_EXTENT && rh > MIN_EXTENT) {
        return None;
    }
    let (sx, sy) = (rw / bw, rh / bh);
    if ![sx, sy].iter().all(|v| v.is_finite()) {
        return None;
    }
    Some([sx, 0.0, 0.0, sy, rx0 - min_x * sx, ry0 - min_y * sy])
}

/// Annotation flags (ISO 32000-1 Table 165).
const PRINT: i64 = 1 << 2;
const NO_ZOOM: i64 = 1 << 3;
const NO_ROTATE: i64 = 1 << 4;

/// Whether the page is shown turned: `/Rotate`, its own or inherited. An
/// unreadable value counts as turned.
fn page_is_rotated(doc: &Document, page_id: ObjectId) -> bool {
    let mut current = page_id;
    for _ in 0..32 {
        let Ok(dict) = doc.get_object(current).and_then(Object::as_dict) else {
            return true;
        };
        if let Ok(rotate) = dict.get(b"Rotate") {
            return !matches!(resolve(doc, rotate), Object::Integer(r) if r % 360 == 0);
        }
        match dict.get(b"Parent") {
            Ok(Object::Reference(parent)) => current = *parent,
            _ => return false,
        }
    }
    true
}

/// Exactly `count` numeric entries from an array object.
fn numbers(doc: &Document, object: &Object, count: usize) -> Option<Vec<f64>> {
    let array = resolve(doc, object).as_array().ok()?;
    if array.len() != count {
        return None;
    }
    array
        .iter()
        .map(|v| match resolve(doc, v) {
            Object::Integer(i) => Some(*i as f64),
            Object::Real(r) => Some(*r),
            _ => None,
        })
        .collect()
}

/// Whether `bind_xobjects` will find somewhere to put the burn names: the
/// `/Resources` chain must be absent (we create one) or resolve to a
/// dictionary, and any `/XObject` it already carries must resolve to one too.
fn resources_are_bindable(doc: &Document, page_id: ObjectId) -> bool {
    let mut current = page_id;
    for _ in 0..MAX_DEPTH {
        let Ok(dict) = doc.get_object(current).and_then(|o| o.as_dict()) else {
            return false;
        };
        match dict.get(b"Resources") {
            Ok(resources) => {
                // Mirrors `bind_xobjects` exactly, reference for reference: a
                // shape it would silently skip must be a shape this rejects.
                let resources = match resources {
                    Object::Dictionary(dict) => dict,
                    Object::Reference(id) => match doc.get_object(*id) {
                        Ok(Object::Dictionary(dict)) => dict,
                        _ => return false,
                    },
                    _ => return false,
                };
                // Burn names are `AmXf<n>`, bound with `set`: an existing
                // entry of that name would be overwritten, and whatever the
                // page drew through it would silently become the appearance.
                let free_of_burn_names = |xobjects: &Dictionary| {
                    !xobjects
                        .iter()
                        .any(|(k, _)| k.starts_with(BURN_NAME_PREFIX))
                };
                return match resources.get(b"XObject") {
                    Ok(Object::Dictionary(xobjects)) => free_of_burn_names(xobjects),
                    Ok(Object::Reference(id)) => match doc.get_object(*id) {
                        Ok(Object::Dictionary(xobjects)) => free_of_burn_names(xobjects),
                        _ => false,
                    },
                    Ok(_) => false,
                    Err(_) => true,
                };
            }
            Err(_) => match dict.get(b"Parent") {
                Ok(Object::Reference(parent)) => current = *parent,
                // No `/Resources` anywhere in the chain: one gets created.
                _ => return true,
            },
        }
    }
    false
}

/// The `/V` a widget shows: its own, else the nearest one up its `/Parent`
/// chain (bounded by [`MAX_DEPTH`]; a cycle just runs out the bound).
fn own_or_inherited_value<'a>(doc: &'a Document, widget: &'a Dictionary) -> Option<&'a Object> {
    let mut node = widget;
    for _ in 0..MAX_DEPTH {
        if let Ok(v) = node.get(b"V") {
            return Some(resolve(doc, v));
        }
        node = resolve(doc, node.get(b"Parent").ok()?).as_dict().ok()?;
    }
    None
}

// -- content splicing -------------------------------------------------------

/// D13: the page's content must parse, must not contain an inline image (a
/// naive `q`/`Q` scan would miscount the binary payload, and `Content::decode`
/// hands `BI` back as an operator whose operands we do not model), and must
/// leave the graphics-state stack exactly as it found it — otherwise the `q`
/// prepended before it is not the one the appended `Q` pops.
fn content_is_spliceable(doc: &Document, page_id: ObjectId, read: &mut Appearances) -> bool {
    let Ok(bytes) = doc.get_page_content_with_limit(page_id, MAX_REDEFLATE_BYTES) else {
        return false;
    };
    if read.charge(bytes.len()).is_none() {
        return false;
    }
    let Some(content) = StrictContent::new(&bytes) else {
        return false;
    };
    let mut ops = content.ops();
    let mut depth = 0i64;
    let mut in_text = false;
    for op in ops.by_ref() {
        match op.operator.as_str() {
            "BI" => return false,
            "q" => depth += 1,
            "Q" => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            // A `cm` inside a text object is not legal, so content that never
            // closes its last `BT` cannot be appended to either.
            "BT" => in_text = true,
            "ET" => in_text = false,
            _ => {}
        }
    }
    ops.complete() && depth == 0 && !in_text
}

/// `q <A> cm /Name Do Q` for each burn, prefixed by the `Q` that closes the
/// `q` prepended before the page's own content.
fn burn_operators(plan: &PagePlan) -> Vec<u8> {
    let mut out = Vec::new();
    if plan.has_contents {
        out.extend_from_slice(b"Q\n");
    }
    for burn in &plan.burns {
        out.extend_from_slice(b"q ");
        for value in burn.matrix {
            out.extend_from_slice(format_number(value).as_bytes());
            out.push(b' ');
        }
        out.extend_from_slice(b"cm /");
        out.extend_from_slice(&burn.name);
        out.extend_from_slice(b" Do Q\n");
    }
    out
}

/// Rust's `{}` for `f64` is the shortest representation that round-trips, and
/// it never prints an exponent (only `{:?}` and `{:e}` do), so it is already a
/// valid PDF number for every finite value. The test below pins that.
fn format_number(value: f64) -> String {
    format!("{value}")
}

// -- applying ---------------------------------------------------------------

/// Apply a plan. Infallible by construction: every decision was made during
/// planning, and a step that cannot find what it planned for simply does
/// nothing (the object graph only ever loses form machinery).
pub(crate) fn apply_flatten(doc: &mut Document, plan: FlattenPlan) {
    // One shared `q` stream for every spliced page; `dedup_streams` would
    // merge per-page copies anyway, so make one and reference it.
    let mut save_state_id: Option<ObjectId> = None;

    for page in &plan.pages {
        if !page.burns.is_empty() {
            let bindings: Vec<(Vec<u8>, ObjectId)> = page
                .burns
                .iter()
                .map(|b| (b.name.clone(), b.ap_id))
                .collect();
            bind_xobjects(doc, page.page_id, &bindings);

            let ops_id = doc.add_object(Stream::new(dictionary! {}, burn_operators(page)));
            let prefix = if page.has_contents {
                Some(*save_state_id.get_or_insert_with(|| {
                    doc.add_object(Stream::new(dictionary! {}, b"q\n".to_vec()))
                }))
            } else {
                None
            };
            splice_contents(doc, page.page_id, prefix, ops_id);
        }
        drop_widget_annots(doc, page.page_id, &page.drop_annots);
    }

    // The structure tree keeps object references to annotations; a removed
    // widget must not leave a dangling `/OBJR` behind.
    drop_objr_references(doc, &plan.removed_widgets);

    if let Ok(catalog) = doc.catalog_mut() {
        catalog.remove(b"AcroForm");
        catalog.remove(b"NeedsRendering");
        if plan.drop_ur3 {
            // The Reader usage-rights signature grants exactly the local form
            // filling and saving this pass removes (and any picamatl rewrite has
            // already invalidated it). `/DocMDP` is left alone.
            let perms_id = match catalog.get(b"Perms") {
                Ok(Object::Reference(id)) => Some(*id),
                _ => None,
            };
            match perms_id {
                Some(id) => {
                    if let Ok(Object::Dictionary(perms)) = doc.get_object_mut(id) {
                        perms.remove(b"UR3");
                        if perms.is_empty() {
                            if let Ok(catalog) = doc.catalog_mut() {
                                catalog.remove(b"Perms");
                            }
                        }
                    }
                }
                None => {
                    if let Ok(Object::Dictionary(perms)) = catalog.get_mut(b"Perms") {
                        perms.remove(b"UR3");
                        if perms.is_empty() {
                            catalog.remove(b"Perms");
                        }
                    }
                }
            }
        }
    }
}

/// Bind appearance streams into the page's `/XObject` resources. The resource
/// dictionary is mutated wherever it lives — on the page, inherited from a
/// `/Pages` node, or shared by reference between pages — which is safe only
/// because the names are unique across the whole document, so a page that
/// gains a name it never draws renders identically.
fn bind_xobjects(doc: &mut Document, page_id: ObjectId, bindings: &[(Vec<u8>, ObjectId)]) {
    enum Home {
        /// `/Resources` is an indirect object.
        Indirect(ObjectId),
        /// `/Resources` is inline in this object's dictionary.
        Inline(ObjectId),
    }

    // Phase 1, immutable: find the resource dictionary and its `/XObject`.
    let mut home = None;
    let mut current = page_id;
    for _ in 0..MAX_DEPTH {
        let Ok(dict) = doc.get_object(current).and_then(|o| o.as_dict()) else {
            break;
        };
        match dict.get(b"Resources") {
            Ok(Object::Reference(id)) => {
                home = Some(Home::Indirect(*id));
                break;
            }
            Ok(Object::Dictionary(_)) => {
                home = Some(Home::Inline(current));
                break;
            }
            _ => match dict.get(b"Parent") {
                Ok(Object::Reference(parent)) => current = *parent,
                _ => break,
            },
        }
    }
    let home = match home {
        Some(home) => home,
        None => {
            // No resources anywhere in the chain: give the page its own.
            let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) else {
                return;
            };
            page.set("Resources", Object::Dictionary(Dictionary::new()));
            Home::Inline(page_id)
        }
    };
    let resources_owner = match home {
        Home::Indirect(id) => id,
        Home::Inline(id) => id,
    };
    let inline_resources = matches!(home, Home::Inline(_));

    let xobject_ref = {
        let Some(resources) = resource_dict(doc, resources_owner, inline_resources) else {
            return;
        };
        match resources.get(b"XObject") {
            Ok(Object::Reference(id)) => Some(*id),
            _ => None,
        }
    };

    // Phase 2, mutable.
    if let Some(id) = xobject_ref {
        if let Ok(Object::Dictionary(xobjects)) = doc.get_object_mut(id) {
            for (name, ap_id) in bindings {
                xobjects.set(name.clone(), Object::Reference(*ap_id));
            }
        }
        return;
    }
    let Some(resources) = resource_dict_mut(doc, resources_owner, inline_resources) else {
        return;
    };
    if !matches!(resources.get(b"XObject"), Ok(Object::Dictionary(_))) {
        resources.set("XObject", Object::Dictionary(Dictionary::new()));
    }
    let Ok(Object::Dictionary(xobjects)) = resources.get_mut(b"XObject") else {
        return;
    };
    for (name, ap_id) in bindings {
        xobjects.set(name.clone(), Object::Reference(*ap_id));
    }
}

fn resource_dict(doc: &Document, owner: ObjectId, inline: bool) -> Option<&Dictionary> {
    let object = doc.get_object(owner).ok()?;
    if inline {
        object
            .as_dict()
            .ok()?
            .get(b"Resources")
            .ok()?
            .as_dict()
            .ok()
    } else {
        object.as_dict().ok()
    }
}

fn resource_dict_mut(doc: &mut Document, owner: ObjectId, inline: bool) -> Option<&mut Dictionary> {
    let object = doc.get_object_mut(owner).ok()?;
    if inline {
        object
            .as_dict_mut()
            .ok()?
            .get_mut(b"Resources")
            .ok()?
            .as_dict_mut()
            .ok()
    } else {
        object.as_dict_mut().ok()
    }
}

/// Rewrite `/Contents` as `[prefix?, ...original..., burn_ops]`.
fn splice_contents(
    doc: &mut Document,
    page_id: ObjectId,
    prefix: Option<ObjectId>,
    ops_id: ObjectId,
) {
    // `/Contents` is a stream, an array of streams, or an indirect reference
    // to either. The array-behind-a-reference case has to be unwrapped: an
    // array element that is itself a reference to an array is not a content
    // stream, and splicing one in would lose the page's own drawing.
    let existing: Vec<Object> = {
        let Ok(page) = doc.get_object(page_id).and_then(|o| o.as_dict()) else {
            return;
        };
        match page.get(b"Contents") {
            Ok(Object::Array(array)) => array.clone(),
            Ok(Object::Reference(id)) => match doc.get_object(*id) {
                Ok(Object::Array(array)) => array.clone(),
                _ => vec![Object::Reference(*id)],
            },
            Ok(other) => vec![other.clone()],
            Err(_) => Vec::new(),
        }
    };
    let mut parts: Vec<Object> = prefix.into_iter().map(Object::Reference).collect();
    parts.extend(existing);
    parts.push(Object::Reference(ops_id));
    let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) else {
        return;
    };
    page.set("Contents", Object::Array(parts));
}

/// Drop the planned widget annotations from a page, and the `/Annots` key
/// itself once nothing is left in it.
fn drop_widget_annots(doc: &mut Document, page_id: ObjectId, drop: &HashSet<ObjectId>) {
    // `/Annots` may be an indirect array shared with nothing else; handle both
    // shapes without cloning the page's other entries.
    let annots_ref = match doc.get_object(page_id).and_then(|o| o.as_dict()) {
        Ok(dict) => match dict.get(b"Annots") {
            Ok(Object::Reference(id)) => Some(*id),
            _ => None,
        },
        Err(_) => return,
    };
    let keep = |array: &mut Vec<Object>| {
        array.retain(|entry| !matches!(entry, Object::Reference(id) if drop.contains(id)));
        array.is_empty()
    };
    let emptied = match annots_ref {
        Some(id) => match doc.get_object_mut(id) {
            Ok(Object::Array(array)) => keep(array),
            _ => false,
        },
        None => match doc.get_object_mut(page_id) {
            Ok(Object::Dictionary(page)) => match page.get_mut(b"Annots") {
                Ok(Object::Array(array)) => keep(array),
                _ => false,
            },
            _ => false,
        },
    };
    if emptied {
        if let Ok(Object::Dictionary(page)) = doc.get_object_mut(page_id) {
            page.remove(b"Annots");
        }
    }
}

/// Remove every `/Type /OBJR` structure-tree entry whose `/Obj` pointed at a
/// widget this pass deleted, so the tagged tree keeps no reference to an
/// object that no longer exists.
fn drop_objr_references(doc: &mut Document, removed: &HashSet<ObjectId>) {
    if removed.is_empty() {
        return;
    }
    let dead: HashSet<ObjectId> = doc
        .objects
        .iter()
        .filter(|(_, object)| is_dead_objr(object, removed))
        .map(|(id, _)| *id)
        .collect();

    for object in doc.objects.values_mut() {
        prune_objr(object, removed, &dead);
    }
}

fn is_dead_objr(object: &Object, removed: &HashSet<ObjectId>) -> bool {
    let Object::Dictionary(dict) = object else {
        return false;
    };
    matches!(dict.get(b"Type"), Ok(Object::Name(t)) if t == b"OBJR")
        && matches!(dict.get(b"Obj"), Ok(Object::Reference(id)) if removed.contains(id))
}

fn prune_objr(object: &mut Object, removed: &HashSet<ObjectId>, dead: &HashSet<ObjectId>) {
    let is_dead = |entry: &Object| match entry {
        Object::Reference(id) => dead.contains(id),
        other => is_dead_objr(other, removed),
    };
    match object {
        Object::Array(array) => {
            array.retain(|entry| !is_dead(entry));
            for entry in array.iter_mut() {
                prune_objr(entry, removed, dead);
            }
        }
        Object::Dictionary(dict) => {
            for (_, value) in dict.iter_mut() {
                if is_dead(value) {
                    *value = Object::Null;
                } else {
                    prune_objr(value, removed, dead);
                }
            }
        }
        Object::Stream(stream) => {
            for (_, value) in stream.dict.iter_mut() {
                if is_dead(value) {
                    *value = Object::Null;
                } else {
                    prune_objr(value, removed, dead);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::format_number;

    /// `{}` for `f64` never switches to exponent notation, even at the ends of
    /// the range where `{:?}` would, so `format_number` needs no fallback.
    #[test]
    fn format_number_never_prints_an_exponent() {
        let extremes = [
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            f64::EPSILON,
            5e-324,
            -5e-324,
            1e16,
            1e21,
            1e-7,
            1e300,
            -1e-300,
            f64::from(f32::MAX),
            f64::from(f32::MIN_POSITIVE),
        ];
        for value in extremes {
            let text = format_number(value);
            assert!(!text.contains(['e', 'E']), "{value:?} printed as {text}");
            assert_eq!(
                text.parse::<f64>().unwrap(),
                value,
                "{text} does not round-trip"
            );
        }
        assert_eq!(format_number(1e21), "1000000000000000000000");
        assert_eq!(format_number(1e-7), "0.0000001");
        assert_eq!(format_number(0.5), "0.5");
        assert_eq!(format_number(-12.0), "-12");
    }
}
