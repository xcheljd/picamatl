//! Valid PDFs that an optimizer can easily get wrong, and small files that
//! can exhaust one. Every fixture in `fixtures/hard/` came out visibly wrong,
//! or did not come out at all, before the fix its test names.
//!
//! Each case checks the output's structure, which needs no tools, and then
//! that poppler draws the same pixels.

mod common;

use std::process::Command;
use std::time::{Duration, Instant};

use lopdf::{dictionary, Dictionary, Document, Object, Stream};
use picamatl::{optimize_with_options, OptimizeOptions};

fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/fixtures/hard/{name}.pdf", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn render(tool: &str, pdf: &[u8], label: &str) -> Vec<Vec<u8>> {
    let dir = std::env::temp_dir().join(format!("picamatl-hard-{}-{label}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("in.pdf");
    std::fs::write(&input, pdf).unwrap();
    let status = Command::new(tool)
        .args(["-r", "100"])
        .arg(&input)
        .arg(dir.join("p"))
        .status()
        .unwrap();
    assert!(status.success(), "{label}: pdftoppm failed");
    let mut pages: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "ppm"))
        .collect();
    pages.sort();
    assert!(!pages.is_empty(), "{label}: no pages rendered");
    let out = pages.iter().map(|p| std::fs::read(p).unwrap()).collect();
    let _ = std::fs::remove_dir_all(&dir);
    out
}

/// Optimize, require an idempotent second pass, and hand back the output.
fn optimized(name: &str, options: OptimizeOptions) -> Vec<u8> {
    let input = fixture(name);
    let out = optimize_with_options(&input, options);
    assert!(out.len() <= input.len(), "{name}: grew");
    assert_eq!(
        optimize_with_options(&out, options),
        out,
        "{name}: second pass changed the output"
    );
    out
}

/// [`optimized`], plus the same pixels as the input.
fn same_pixels(name: &str, options: OptimizeOptions) -> Vec<u8> {
    let input = fixture(name);
    let out = optimized(name, options);
    if let Some(tool) = common::tool("pdftoppm", "-v") {
        let before = render(&tool, &input, &format!("{name}-a"));
        let after = render(&tool, &out, &format!("{name}-b"));
        assert!(before == after, "{name}: renders differently");
    }
    out
}

fn dicts(doc: &Document) -> impl Iterator<Item = &Dictionary> {
    doc.objects.values().filter_map(|o| match o {
        Object::Dictionary(d) => Some(d),
        Object::Stream(s) => Some(&s.dict),
        _ => None,
    })
}

fn image_widths(pdf: &[u8]) -> Vec<i64> {
    let doc = Document::load_mem(pdf).unwrap();
    let mut widths: Vec<i64> = dicts(&doc)
        .filter(|d| matches!(d.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image"))
        .map(|d| d.get(b"Width").unwrap().as_i64().unwrap())
        .collect();
    widths.sort_unstable();
    widths
}

// -- images drawn larger somewhere the page walk does not measure ----------

#[test]
fn image_also_drawn_by_a_tiling_pattern_keeps_its_pixels() {
    let out = same_pixels("pattern", OptimizeOptions::default());
    assert_eq!(image_widths(&out), image_widths(&fixture("pattern")));
}

#[test]
fn image_also_drawn_by_an_annotation_keeps_its_pixels() {
    let out = same_pixels("annotap", OptimizeOptions::default());
    assert_eq!(image_widths(&out), image_widths(&fixture("annotap")));
}

#[test]
fn image_in_a_form_that_cannot_be_read_keeps_its_pixels() {
    let out = same_pixels("predform", OptimizeOptions::default());
    assert_eq!(image_widths(&out), image_widths(&fixture("predform")));
}

#[test]
fn user_unit_scales_the_drawn_size() {
    let out = same_pixels("userunit", OptimizeOptions::default());
    assert_eq!(image_widths(&out), image_widths(&fixture("userunit")));
}

/// The control for the four above: the same image with only its small use is
/// still downsampled, so they do not pass because nothing is.
#[test]
fn image_drawn_only_small_is_still_downsampled() {
    let mut doc = Document::load_mem(&fixture("pattern")).unwrap();
    for obj in doc.objects.values_mut() {
        if let Object::Stream(s) = obj {
            if s.dict.has(b"PatternType") {
                s.dict.remove(b"Resources");
            }
        }
    }
    let mut input = Vec::new();
    doc.save_to(&mut input).unwrap();
    let out = optimize_with_options(&input, OptimizeOptions::default());
    assert!(image_widths(&out) < image_widths(&input));
}

// -- objects that only look identical --------------------------------------

#[test]
fn palettes_differing_only_in_non_utf8_bytes_stay_apart() {
    same_pixels("palette2", OptimizeOptions::default());
}

#[test]
fn layers_with_the_same_name_stay_apart() {
    let out = same_pixels("ocg", OptimizeOptions::default());
    let doc = Document::load_mem(&out).unwrap();
    let layers = dicts(&doc)
        .filter(|d| matches!(d.get(b"Type"), Ok(Object::Name(n)) if n == b"OCG"))
        .count();
    assert_eq!(layers, 2);
}

#[test]
fn identical_structure_elements_stay_apart() {
    // Its oversized image is downsampled, so only structure is compared.
    let out = optimized("struct", OptimizeOptions::default());
    let doc = Document::load_mem(&out).unwrap();
    for dict in dicts(&doc) {
        let Ok(Object::Array(kids)) = dict.get(b"K") else {
            continue;
        };
        let mut ids: Vec<_> = kids.iter().filter_map(|k| k.as_reference().ok()).collect();
        let listed = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), listed, "one element listed twice: {kids:?}");
    }
}

// -- references ------------------------------------------------------------

/// `/Annots [6 0 R]` where 6 is free means null. It must not end up naming
/// whatever object is renumbered to 6.
#[test]
fn reference_to_a_free_object_does_not_come_back_to_life() {
    // Its oversized image is downsampled, so only structure is compared.
    let out = optimized("freeref", OptimizeOptions::default());
    assert_ne!(out, fixture("freeref"), "the fixture must be rewritten");
    let doc = Document::load_mem(&out).unwrap();
    let page = doc.get_dictionary(doc.get_pages()[&1]).unwrap();
    let Ok(Object::Array(annots)) = page.get(b"Annots") else {
        panic!("no /Annots");
    };
    assert_eq!(annots, &vec![Object::Null]);
}

/// The link annotation here is malformed enough that lopdf skips it, while
/// other readers recover it. A rewrite would lose it for good.
#[test]
fn file_with_an_object_that_does_not_load_is_returned_unchanged() {
    let input = fixture("badobj");
    assert_eq!(
        optimize_with_options(&input, OptimizeOptions::default()),
        input
    );
}

/// `/Fm1` has no `/Resources`, so its `/Fm0` is the page's, which the page
/// itself only paints invisibly.
#[test]
fn xobject_name_a_child_form_inherits_is_kept() {
    let out = same_pixels("inherit", OptimizeOptions::default());
    assert_ne!(out, fixture("inherit"), "the fixture must be rewritten");
}

// -- JPEG colour -----------------------------------------------------------

/// An RGB JPEG that says so only in `/DecodeParms << /ColorTransform 0 >>`.
#[test]
fn color_transform_override_keeps_its_colours() {
    let out = same_pixels("ct0", OptimizeOptions::default());
    assert_eq!(image_widths(&out), image_widths(&fixture("ct0")));
}

// -- form flattening -------------------------------------------------------

fn widgets(pdf: &[u8]) -> usize {
    let doc = Document::load_mem(pdf).unwrap();
    dicts(&doc)
        .filter(|d| matches!(d.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Widget"))
        .count()
}

/// Page content always prints and always turns with the page; these two
/// widgets do not. Resampling is off so that only flattening can matter.
#[test]
fn widgets_page_content_cannot_express_are_not_flattened() {
    let options = OptimizeOptions::default()
        .with_target_dpi(0.0)
        .with_flatten_forms(true);
    for name in ["noprint", "norotate"] {
        let out = same_pixels(name, options);
        assert_eq!(widgets(&out), widgets(&fixture(name)), "{name}");
    }
}

// -- small files that ask for too much -------------------------------------

/// Run the real binary on `pdf` with 4 GiB of address space, require the
/// input back, and return the peak resident memory in MiB. In-process, an
/// out-of-memory abort would take the test runner down with it.
#[cfg(target_os = "linux")]
fn returned_unchanged_within_limits(name: &str, pdf: &[u8]) -> u64 {
    let dir = std::env::temp_dir().join(format!("picamatl-limit-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (input, output) = (dir.join("in.pdf"), dir.join("out.pdf"));
    std::fs::write(&input, pdf).unwrap();
    let started = Instant::now();
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("ulimit -v 4194304 && exec \"$0\" -o \"$2\" \"$1\"")
        .arg(env!("CARGO_BIN_EXE_picamatl"))
        .arg(&input)
        .arg(&output)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let proc_status = format!("/proc/{}/status", child.id());
    let mut peak_kib = 0;
    let status = loop {
        let text = std::fs::read_to_string(&proc_status).unwrap_or_default();
        if let Some(hwm) = text.lines().find_map(|l| l.strip_prefix("VmHWM:")) {
            peak_kib = hwm.trim().trim_end_matches(" kB").parse().unwrap();
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        // Generous: CI runs debug builds on shared runners. Without the
        // budgets these ran for minutes, or for ever, in release.
        if started.elapsed() > Duration::from_secs(120) {
            child.kill().unwrap();
            panic!("{name}: still running after 120 s");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(status.success(), "{name}: {status:?}");
    assert!(std::fs::read(&output).unwrap() == pdf, "{name}: rewritten");
    let _ = std::fs::remove_dir_all(&dir);
    peak_kib / 1024
}

#[cfg(target_os = "linux")]
fn one_page(doc: &mut Document, mut page: Dictionary) -> Vec<u8> {
    let pages = doc.new_object_id();
    page.set("Type", "Page");
    page.set("Parent", pages);
    page.set("MediaBox", vec![0.into(), 0.into(), 612.into(), 792.into()]);
    let page = doc.add_object(page);
    doc.objects.insert(
        pages,
        dictionary! { "Type" => "Pages", "Count" => 1, "Kids" => vec![page.into()] }.into(),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", catalog);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

#[cfg(target_os = "linux")]
fn deflated(content: Vec<u8>) -> Stream {
    let mut stream = Stream::new(Dictionary::new(), content);
    stream.compress().unwrap();
    stream
}

/// One stream, named a hundred times by one page.
#[cfg(target_os = "linux")]
#[test]
fn repeated_page_content_is_bounded_in_total() {
    let mut doc = Document::with_version("1.5");
    let content = doc.add_object(deflated(b" ".repeat(100 << 20)));
    let page = dictionary! { "Contents" => vec![Object::Reference(content); 100] };
    let pdf = one_page(&mut doc, page);
    returned_unchanged_within_limits("contents", &pdf);
}

/// A page of 40 MB of operands: small as bytes, enormous as parsed objects.
#[cfg(target_os = "linux")]
#[test]
fn content_with_too_many_tokens_is_not_parsed() {
    let mut doc = Document::with_version("1.5");
    let content = doc.add_object(deflated(b"1 w ".repeat(10 << 20)));
    let pdf = one_page(&mut doc, dictionary! { "Contents" => content });
    returned_unchanged_within_limits("tokens", &pdf);
}

/// Content inside the token budget is read one operation at a time. Parsed
/// whole, this 7 MB of content (36 KB in the file) takes over 2 GB.
#[cfg(target_os = "linux")]
#[test]
fn large_content_is_not_held_as_parsed_operations() {
    let mut doc = Document::with_version("1.5");
    let content = doc.add_object(deflated(b"1 w ".repeat(1_900_000)));
    let pdf = one_page(&mut doc, dictionary! { "Contents" => content });
    let peak = returned_unchanged_within_limits("streamed", &pdf);
    assert!(peak < 600, "peak {peak} MiB");
}

/// The same inside an object stream, which lopdf parses while loading.
#[cfg(target_os = "linux")]
#[test]
fn object_stream_with_too_many_tokens_is_not_loaded() {
    // Far past any limit, then past the limit for a file this small.
    for (name, tokens) in [("objstm", 100 << 20), ("objstm-small", 15_000_000)] {
        let mut payload = b"900 0 [".to_vec();
        payload.extend(b"1 ".repeat(tokens));
        payload.push(b']');
        let mut objstm = deflated(payload);
        // lopdf does not write objects of type ObjStm; renamed below.
        objstm.dict.set("Type", "ObjStx");
        objstm.dict.set("N", 1);
        objstm.dict.set("First", 6);
        let mut doc = Document::with_version("1.5");
        doc.add_object(objstm);
        let content = doc.add_object(Stream::new(Dictionary::new(), b"q Q".to_vec()));
        let mut pdf = one_page(&mut doc, dictionary! { "Contents" => content });
        let at = pdf.windows(6).position(|w| w == b"ObjStx").unwrap();
        pdf[at + 5] = b'm';
        let peak = returned_unchanged_within_limits(name, &pdf);
        assert!(peak < 600, "{name}: peak {peak} MiB");
    }
}

/// Forms drawing forms over one large stream: few visits, endless bytes.
#[cfg(target_os = "linux")]
#[test]
fn nested_forms_over_a_large_stream_finish() {
    let peak = returned_unchanged_within_limits("forms", &fixture("b_forms"));
    assert!(peak < 600, "peak {peak} MiB");
}

/// 787 and 796 bytes declaring 30000 x 30000 progressive JPEGs.
#[cfg(target_os = "linux")]
#[test]
fn progressive_jpeg_is_priced_by_its_coefficients() {
    for name in ["e_prog30k", "i_prog30k3"] {
        let peak = returned_unchanged_within_limits(name, &fixture(name));
        assert!(peak < 500, "{name}: {peak} MiB for under 1 KB of input");
    }
}
