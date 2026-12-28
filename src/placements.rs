//! How large every image is drawn, across the whole document.
//!
//! Downsampling sizes an image to its LARGEST use, so a use this module fails
//! to see is the dangerous case: the image is then shrunk to fit a smaller
//! one and the unseen use comes out blurred. The rule is therefore absolute:
//! an image is reported only when every place that can draw it was walked.
//! Anything that could not be walked blocks the images it can reach.
//!
//! Walked: page content, and the Form XObjects it draws, at any depth.
//! Never walked, so they always block: annotation appearances, tiling
//! patterns, Type 3 glyphs and soft-mask groups (their scale depends on a
//! rectangle, a pattern matrix or a font size), and any form no walked
//! content draws.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use lopdf::{Dictionary, Document, Object, ObjectId};

use crate::limits::{StrictContent, MAX_WALK_BYTES};
use crate::{content_stream_plain, page_resources, resolve, MAX_REDEFLATE_BYTES};

/// A 2x3 affine transform `[a b c d e f]`, the PDF current transformation
/// matrix. Maps (x, y) -> (a*x + c*y + e, b*x + d*y + f).
#[derive(Clone, Copy)]
struct Mat {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl Mat {
    fn scale(s: f32) -> Mat {
        Mat {
            a: s,
            b: 0.0,
            c: 0.0,
            d: s,
            e: 0.0,
            f: 0.0,
        }
    }

    /// Six plain numbers. `None` for anything else: reading a bad element as
    /// zero would under-state the size and downsample too far.
    fn from_operands(doc: &Document, items: &[Object]) -> Option<Mat> {
        let [a, b, c, d, e, f] = items else {
            return None;
        };
        let num = |o: &Object| match resolve(doc, o) {
            Object::Integer(i) => Some(*i as f32),
            Object::Real(r) => Some(*r as f32),
            _ => None,
        };
        Some(Mat {
            a: num(a)?,
            b: num(b)?,
            c: num(c)?,
            d: num(d)?,
            e: num(e)?,
            f: num(f)?,
        })
    }

    /// Concatenate: `self` applied first, then `then` (PDF `cm` semantics with
    /// `then` being the pre-existing CTM).
    fn concat(self, then: Mat) -> Mat {
        Mat {
            a: self.a * then.a + self.b * then.c,
            b: self.a * then.b + self.b * then.d,
            c: self.c * then.a + self.d * then.c,
            d: self.c * then.b + self.d * then.d,
            e: self.e * then.a + self.f * then.c + then.e,
            f: self.e * then.b + self.f * then.d + then.f,
        }
    }

    /// Length in points of the transformed unit-square width edge (1,0).
    fn rendered_width(&self) -> f32 {
        (self.a * self.a + self.b * self.b).sqrt()
    }

    /// Length in points of the transformed unit-square height edge (0,1).
    fn rendered_height(&self) -> f32 {
        (self.c * self.c + self.d * self.d).sqrt()
    }
}

/// Depth bound for nested Form XObjects.
const MAX_FORM_DEPTH: usize = 12;
/// Most content streams, and most operators, the walk runs per document.
/// Forms are re-walked per `Do` (the size depends on the CTM at each draw),
/// so a chain of forms each drawing the next N times costs N^depth. Visits
/// bound many small streams, operators bound a few large ones. Past either
/// budget the document gets NO placements: every image is left alone.
const MAX_WALKS: usize = 200_000;
const MAX_WALK_OPS: usize = 50_000_000;
/// Most operators kept in memory for forms that may be drawn again.
const MAX_CACHED_OPS: usize = 4_000_000;

/// The only operators that matter here, decoded once per stream.
enum Op {
    Save,
    Restore,
    /// `None`: operands that are not six numbers.
    Concat(Option<Mat>),
    Draw(Vec<u8>),
}

type XObjects = HashMap<Vec<u8>, ObjectId>;

/// The XObject names a stream can draw: those of its own resources, then the
/// caller's for names it lacks. Several readers do that, and an extra
/// candidate can only make the recorded size larger.
struct Names {
    own: Rc<XObjects>,
    outer: Option<Rc<Names>>,
}

impl Names {
    fn get(&self, name: &[u8]) -> Option<ObjectId> {
        let mut names = self;
        loop {
            if let Some(&id) = names.own.get(name) {
                return Some(id);
            }
            names = names.outer.as_deref()?;
        }
    }
}

struct Walk<'a> {
    doc: &'a Document,
    sizes: HashMap<ObjectId, (f32, f32)>,
    /// Images some unmeasured use can draw.
    blocked: HashSet<ObjectId>,
    /// A pattern, Type 3 glyph, soft-mask group or appearance without
    /// `/Resources` draws XObjects: any page's names may be meant.
    unnamed_draws: bool,
    /// Answers of `may_draw`: fonts may share one large glyph.
    draws: RefCell<HashMap<ObjectId, bool>>,
    /// Forms walked at least once.
    walked: HashSet<ObjectId>,
    /// Forms whose images were already blocked.
    block_seen: HashSet<ObjectId>,
    parsed: HashMap<ObjectId, Option<Rc<Vec<Op>>>>,
    /// Name tables by the address of their `/XObject` dictionary: any number
    /// of pages and forms may share a long one.
    tables: HashMap<*const Dictionary, Rc<XObjects>>,
    /// Tables whose images were already blocked.
    blocked_tables: HashSet<*const XObjects>,
    cached_ops: usize,
    walks: usize,
    ops: usize,
    bytes: usize,
}

impl<'a> Walk<'a> {
    fn parse(&mut self, content: &[u8]) -> Option<Rc<Vec<Op>>> {
        self.bytes = self.bytes.saturating_add(content.len());
        if self.bytes > MAX_WALK_BYTES {
            return None;
        }
        // Strict: the lenient decoder drops what follows an unreadable
        // operator, and a larger draw could be in there.
        let content = StrictContent::new(content)?;
        let mut parsed = content.ops();
        let mut ops = Vec::new();
        for op in parsed.by_ref() {
            match op.operator.as_str() {
                "q" => ops.push(Op::Save),
                "Q" => ops.push(Op::Restore),
                "cm" => ops.push(Op::Concat(Mat::from_operands(self.doc, &op.operands))),
                "Do" => {
                    if let Some(Object::Name(name)) = op.operands.into_iter().next() {
                        ops.push(Op::Draw(name));
                    }
                }
                _ => {}
            }
        }
        parsed.complete().then(|| Rc::new(ops))
    }

    /// Block every image the names in `names` can reach.
    fn block_names(&mut self, names: &Names) {
        let mut next = Some(names);
        while let Some(names) = next {
            if self.blocked_tables.insert(Rc::as_ptr(&names.own)) {
                self.block_xobjects(names.own.values().copied().collect());
            }
            next = names.outer.as_deref();
        }
    }

    /// The names visible in `resources`, drawn from a stream that sees `outer`.
    fn names(&mut self, resources: Option<&'a Dictionary>, outer: &Rc<Names>) -> Rc<Names> {
        let doc = self.doc;
        let own = resources
            .and_then(|r| r.get(b"XObject").ok())
            .and_then(|x| resolve(doc, x).as_dict().ok());
        let Some(own) = own else {
            return Rc::clone(outer);
        };
        let table = self.tables.entry(own).or_insert_with(|| {
            let ids = own.iter().filter_map(|(name, value)| {
                let id = value.as_reference().ok()?;
                Some((name.clone(), id))
            });
            Rc::new(ids.collect())
        });
        Rc::new(Names {
            own: Rc::clone(table),
            outer: Some(Rc::clone(outer)),
        })
    }

    fn block_xobjects(&mut self, mut pending: Vec<ObjectId>) {
        while let Some(id) = pending.pop() {
            let Ok(Object::Stream(stream)) = self.doc.get_object(id) else {
                continue;
            };
            match stream.dict.get(b"Subtype").map(|s| resolve(self.doc, s)) {
                Ok(Object::Name(n)) if n == b"Image" => {
                    self.blocked.insert(id);
                }
                Ok(Object::Name(n)) if n == b"Form" && self.block_seen.insert(id) => {
                    pending.extend(self.resource_xobjects(&stream.dict));
                }
                _ => {}
            }
        }
    }

    /// XObjects named by the `/Resources` of a form, pattern or Type 3 font.
    fn resource_xobjects(&self, dict: &Dictionary) -> Vec<ObjectId> {
        let names = dict
            .get(b"Resources")
            .ok()
            .and_then(|r| resolve(self.doc, r).as_dict().ok())
            .and_then(|r| r.get(b"XObject").ok())
            .and_then(|x| resolve(self.doc, x).as_dict().ok());
        names.map_or_else(Vec::new, |names| {
            names
                .iter()
                .filter_map(|(_, v)| v.as_reference().ok())
                .collect()
        })
    }

    /// Run one stream's operators. Returns `false` once the budget is spent.
    fn run(
        &mut self,
        ops: &[Op],
        names: &Rc<Names>,
        initial: Mat,
        path: &mut Vec<ObjectId>,
    ) -> bool {
        self.walks += 1;
        self.ops = self.ops.saturating_add(ops.len());
        if self.walks > MAX_WALKS || self.ops > MAX_WALK_OPS || self.bytes > MAX_WALK_BYTES {
            return false;
        }
        let mut ctm = initial;
        let mut stack: Vec<Mat> = Vec::new();
        for op in ops {
            match op {
                Op::Save => stack.push(ctm),
                Op::Restore => {
                    if let Some(prev) = stack.pop() {
                        ctm = prev;
                    }
                }
                Op::Concat(Some(m)) => ctm = m.concat(ctm),
                // The scale from here on is unknown.
                Op::Concat(None) => {
                    self.block_names(names);
                    return true;
                }
                Op::Draw(name) => {
                    let Some(id) = names.get(name) else { continue };
                    if !self.draw(id, names, ctm, path) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn draw(
        &mut self,
        id: ObjectId,
        names: &Rc<Names>,
        ctm: Mat,
        path: &mut Vec<ObjectId>,
    ) -> bool {
        let doc = self.doc;
        let Ok(Object::Stream(stream)) = doc.get_object(id) else {
            return true;
        };
        match stream.dict.get(b"Subtype").map(|s| resolve(doc, s)) {
            Ok(Object::Name(n)) if n == b"Image" => {
                let entry = self.sizes.entry(id).or_insert((0.0, 0.0));
                entry.0 = entry.0.max(ctm.rendered_width());
                entry.1 = entry.1.max(ctm.rendered_height());
                return true;
            }
            Ok(Object::Name(n)) if n == b"Form" => {}
            _ => return true,
        }
        // A form that contains itself draws nothing more; readers stop there.
        if path.contains(&id) {
            return true;
        }
        let own = stream
            .dict
            .get(b"Resources")
            .ok()
            .and_then(|r| resolve(doc, r).as_dict().ok());
        let names = self.names(own, names);
        let matrix = match stream.dict.get(b"Matrix").map(|m| resolve(doc, m)) {
            Err(_) | Ok(Object::Null) => Some(ctm),
            Ok(Object::Array(items)) => Mat::from_operands(doc, items).map(|m| m.concat(ctm)),
            Ok(_) => None,
        };
        let ops = match self.parsed.get(&id) {
            Some(cached) => cached.clone(),
            None => {
                let parsed = content_stream_plain(doc, stream).and_then(|bytes| self.parse(&bytes));
                // Past the cache budget a form is parsed again at its next
                // draw; the byte budget bounds that.
                let len = parsed.as_ref().map_or(0, |ops| ops.len());
                if self.cached_ops + len <= MAX_CACHED_OPS {
                    self.cached_ops += len;
                    self.parsed.insert(id, parsed.clone());
                }
                parsed
            }
        };
        let (Some(matrix), Some(ops), true) = (matrix, ops, path.len() < MAX_FORM_DEPTH) else {
            self.block_names(&names);
            return true;
        };
        self.walked.insert(id);
        path.push(id);
        let within_budget = self.run(&ops, &names, matrix, path);
        path.pop();
        within_budget
    }

    /// Whether a content stream may hold a `Do`. Unreadable counts as yes.
    fn may_draw(&self, content: &Object) -> bool {
        let id = content.as_reference().ok();
        if let Some(known) = id.and_then(|id| self.draws.borrow().get(&id).copied()) {
            return known;
        }
        let draws = resolve(self.doc, content).as_stream().is_ok_and(|stream| {
            content_stream_plain(self.doc, stream).is_none_or(|b| b.windows(2).any(|w| w == b"Do"))
        });
        if let Some(id) = id {
            self.draws.borrow_mut().insert(id, draws);
        }
        draws
    }

    /// Whether any of `contents` draws names that `owner` does not define.
    fn draws_unnamed<'o>(
        &self,
        owner: &Dictionary,
        mut contents: impl Iterator<Item = &'o Object>,
    ) -> bool {
        let own = owner
            .get(b"Resources")
            .is_ok_and(|r| resolve(self.doc, r).as_dict().is_ok());
        !own && contents.any(|c| self.may_draw(c))
    }

    /// Block the images of every content stream the page walk cannot measure.
    fn block_unwalked(&mut self) {
        let mut roots: HashSet<ObjectId> = HashSet::new();
        let mut found: Vec<ObjectId> = Vec::new();
        for (&id, obj) in &self.doc.objects {
            if let Object::Stream(s) = obj {
                let form = matches!(s.dict.get(b"Subtype").map(|t| resolve(self.doc, t)),
                    Ok(Object::Name(n)) if n == b"Form");
                if form && !self.walked.contains(&id) {
                    roots.insert(id);
                }
            }
            // Everything `unwalked_roots` adds is drawn without a caller.
            self.unwalked_roots(obj, &mut found);
            for id in found.drain(..) {
                roots.insert(id);
                let Ok(Object::Stream(s)) = self.doc.get_object(id) else {
                    continue;
                };
                // By reference, so that `may_draw` reads it once.
                let content = Object::Reference(id);
                self.unnamed_draws |= !self.unnamed_draws
                    && !matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image")
                    && self.draws_unnamed(&s.dict, std::iter::once(&content));
            }
            let font = obj.as_dict().ok().filter(|d| {
                matches!(d.get(b"Subtype").map(|s| resolve(self.doc, s)),
                    Ok(Object::Name(n)) if n == b"Type3")
            });
            if let Some(font) = font {
                let procs = font
                    .get(b"CharProcs")
                    .ok()
                    .and_then(|p| resolve(self.doc, p).as_dict().ok());
                self.unnamed_draws |= procs
                    .is_some_and(|p| self.draws_unnamed(font, p.iter().map(|(_, glyph)| glyph)));
            }
            let pattern = obj.as_stream().ok().filter(|s| s.dict.has(b"PatternType"));
            if let Some(pattern) = pattern {
                self.unnamed_draws |= self.draws_unnamed(&pattern.dict, std::iter::once(obj));
            }
        }
        self.block_xobjects(roots.into_iter().collect());
    }

    /// XObjects drawn from somewhere other than page content: appearance
    /// streams, soft-mask groups, tiling patterns and Type 3 fonts. Follows
    /// direct values only; indirect ones are visited as objects.
    fn unwalked_roots(&self, obj: &Object, roots: &mut Vec<ObjectId>) {
        let dict = match obj {
            Object::Array(items) => {
                for item in items {
                    self.unwalked_roots(item, roots);
                }
                return;
            }
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => return,
        };
        let is = |key: &[u8], name: &[u8]| {
            matches!(dict.get(key).map(|v| resolve(self.doc, v)),
                Ok(Object::Name(n)) if n == name)
        };
        if let Ok(ap) = dict.get(b"AP") {
            // /AP << /N form | << /State form >> /R ... /D ... >>
            if let Ok(ap) = resolve(self.doc, ap).as_dict() {
                for (_, entry) in ap.iter() {
                    if let Object::Reference(id) = entry {
                        roots.push(*id);
                    }
                    if let Ok(states) = resolve(self.doc, entry).as_dict() {
                        roots.extend(states.iter().filter_map(|(_, v)| v.as_reference().ok()));
                    }
                }
            }
        }
        // Button icons, which a viewer may turn into an appearance.
        if let Ok(mk) = dict.get(b"MK").map(|mk| resolve(self.doc, mk)) {
            for key in crate::fonts::ICON_KEYS {
                if let Ok(id) = mk
                    .as_dict()
                    .and_then(|mk| mk.get(key))
                    .and_then(Object::as_reference)
                {
                    roots.push(id);
                }
            }
        }
        if is(b"S", b"Alpha") || is(b"S", b"Luminosity") {
            if let Ok(Object::Reference(id)) = dict.get(b"G") {
                roots.push(*id);
            }
        }
        // An image that is also another image's mask has a use the
        // walk does not measure.
        for key in [&b"SMask"[..], b"Mask"] {
            if let Ok(Object::Reference(id)) = dict.get(key) {
                roots.push(*id);
            }
        }
        let tiling = matches!(
            dict.get(b"PatternType").map(|v| resolve(self.doc, v)),
            Ok(Object::Integer(1))
        );
        if tiling || is(b"Subtype", b"Type3") {
            roots.extend(self.resource_xobjects(dict));
        }
        for (_, value) in dict.iter() {
            self.unwalked_roots(value, roots);
        }
    }
}

/// `/UserUnit`: the size of the page's unit in 1/72 inch (ISO 32000-1 Table
/// 30, not inheritable). A value below 1 is ignored, because readers that do
/// not support the key draw the page larger.
fn user_unit(doc: &Document, page_id: ObjectId) -> f32 {
    let unit = doc
        .get_object(page_id)
        .and_then(Object::as_dict)
        .and_then(|page| page.get(b"UserUnit"))
        .map(|u| resolve(doc, u));
    match unit {
        Ok(Object::Integer(i)) => (*i as f32).max(1.0),
        Ok(Object::Real(r)) if r.is_finite() => (*r as f32).max(1.0),
        _ => 1.0,
    }
}

/// Largest rendered size, in points, of every image whose uses were ALL
/// measured. An image missing from the map must be left untouched.
///
/// A form's `/BBox` clip is deliberately ignored: clipping only makes the
/// visible area smaller than what is recorded.
pub(crate) fn collect_placements(doc: &Document) -> HashMap<ObjectId, (f32, f32)> {
    let mut walk = Walk {
        doc,
        sizes: HashMap::new(),
        blocked: HashSet::new(),
        unnamed_draws: false,
        draws: RefCell::new(HashMap::new()),
        walked: HashSet::new(),
        block_seen: HashSet::new(),
        parsed: HashMap::new(),
        tables: HashMap::new(),
        blocked_tables: HashSet::new(),
        cached_ops: 0,
        walks: 0,
        ops: 0,
        bytes: 0,
    };
    // Hidden pages may draw an image larger than any page does.
    if crate::has_page_templates(doc) {
        return HashMap::new();
    }
    let none = Rc::new(Names {
        own: Rc::default(),
        outer: None,
    });
    for (_, page_id) in doc.get_pages() {
        let names = walk.names(page_resources(doc, page_id), &none);
        if names.own.is_empty() {
            continue;
        }
        // Bounded inflate: an out-of-memory abort is the one failure
        // `catch_unwind` cannot turn into a pass-through.
        let ops = doc
            .get_page_content_with_limit(page_id, MAX_REDEFLATE_BYTES)
            .ok()
            .and_then(|bytes| walk.parse(&bytes));
        let within_budget = match ops {
            Some(ops) => {
                let initial = Mat::scale(user_unit(doc, page_id));
                walk.run(&ops, &names, initial, &mut Vec::new())
            }
            None => {
                walk.block_names(&names);
                // Finding out may have inflated up to the cap.
                walk.bytes = walk.bytes.saturating_add(MAX_REDEFLATE_BYTES);
                walk.bytes <= MAX_WALK_BYTES
            }
        };
        if !within_budget {
            return HashMap::new();
        }
    }
    walk.block_unwalked();
    if walk.unnamed_draws {
        return HashMap::new();
    }
    let Walk {
        mut sizes, blocked, ..
    } = walk;
    sizes.retain(|id, _| !blocked.contains(id));
    sizes
}
