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
use picamatl::{optimize_with_options, optimize_with_report, OptimizeOptions};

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
                s.dict.remove(b"Filter");
                s.set_content(Vec::new());
            }
        }
    }
    let mut input = Vec::new();
    doc.save_to(&mut input).unwrap();
    let out = optimize_with_options(&input, OptimizeOptions::default());
    assert!(image_widths(&out) < image_widths(&input));
}

/// A Type 3 glyph, soft-mask group or appearance without `/Resources` uses
/// the page's names, so the image may be drawn there at any size.
#[test]
fn image_drawn_by_content_without_resources_keeps_its_pixels() {
    for name in ["type3_nores", "smaskgroup_nores", "annot_nores"] {
        let out = same_pixels(name, OptimizeOptions::default());
        assert_eq!(image_widths(&out), image_widths(&fixture(name)), "{name}");
    }
}

/// One stream used as a soft mask and as an image of its own, before and
/// after two identical ones are merged.
#[test]
fn mask_that_is_also_drawn_keeps_its_pixels() {
    for name in ["smask_also_drawn", "dedup_mask_twin"] {
        let out = same_pixels(name, OptimizeOptions::default());
        assert!(
            image_widths(&out).ends_with(&image_widths(&fixture(name))[1..=1]),
            "{name}"
        );
    }
}

/// A 200 x 800 mask on a 400 x 400 image holds just as many samples.
#[test]
fn mask_of_another_shape_is_not_read_at_the_images_size() {
    same_pixels("mask_dims", OptimizeOptions::default());
}

/// JPEG samples that are palette indices cannot be blended or requantized.
#[test]
fn jpeg_of_palette_indices_is_left_alone() {
    for name in ["idx_dct_down", "idx_dct_requant"] {
        same_pixels(name, OptimizeOptions::default());
    }
}

/// `/Matte` is a colour in the image's own space.
#[test]
fn image_with_a_matte_is_not_collapsed_to_gray() {
    let options = OptimizeOptions::default()
        .with_target_dpi(0.0)
        .with_collapse_gray_images(true);
    same_pixels("collapse_matte", options);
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

/// Loads that may hold another revision than the one viewers show: rebuilt
/// cross-reference data, and an unreadable update of an object whose old copy
/// sits in an object stream. Also an object that is just a reference.
#[test]
fn doubtful_loads_are_returned_unchanged() {
    let unpacked = OptimizeOptions::default().with_pack_object_streams(false);
    for name in [
        "rebuild_ostm_update_badsx",
        "trunc_update_no_eof",
        "trig_bigint",
        "trig_paren101",
        "alias_ref",
    ] {
        let input = fixture(name);
        for options in [OptimizeOptions::default(), unpacked] {
            assert!(optimize_with_options(&input, options) == input, "{name}");
        }
    }
}

/// The control for the above: the same update, undamaged.
#[test]
fn incrementally_updated_file_is_still_optimized() {
    let name = "rebuild_ostm_update_intact";
    assert_ne!(same_pixels(name, OptimizeOptions::default()), fixture(name));
}

fn holds(pdf: &[u8], needle: &[u8]) -> bool {
    pdf.windows(needle.len()).any(|w| w == needle)
}

/// Real numbers keep the value a viewer parsing doubles reads, where an
/// `f32` would round them.
#[test]
fn exact_numbers_survive() {
    let options = OptimizeOptions::default().with_pack_object_streams(false);
    for (name, literal) in [
        ("mat_utm", &b"-4500000.25"[..]),
        // Past the range of an `f32`.
        ("inf_box_nopack", b"400000000000000000000000000000000000000"),
        ("restore_endstream", b"841.91998"),
        ("restore_name", b"841.91998"),
    ] {
        let out = same_pixels(name, options);
        assert_ne!(out, fixture(name), "{name}: must be rewritten");
        assert!(holds(&out, literal), "{name}");
    }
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

/// A value nothing on the page shows would be lost: an empty text
/// appearance, only a background, and buttons not painting the state `/V`
/// names. The two controls do show theirs.
#[test]
fn field_whose_value_is_not_shown_is_not_flattened() {
    let options = OptimizeOptions::default()
        .with_target_dpi(0.0)
        .with_flatten_forms(true);
    for name in [
        "flat_empty_tx",
        "flat_bg_only",
        "flat_cb_mismatch",
        "flat_radio_missing_on",
    ] {
        let out = same_pixels(name, options);
        assert_eq!(widgets(&out), widgets(&fixture(name)), "{name}");
    }
    for name in ["flat_control", "flat_radio_ok"] {
        assert_eq!(widgets(&same_pixels(name, options)), 0, "{name}");
    }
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

/// Run the real binary on `pdf` with 4 GiB of address space and return the
/// peak resident memory in MiB with the output. In-process, an out-of-memory
/// abort would take the test runner down with it.
#[cfg(target_os = "linux")]
fn run_within_limits(name: &str, pdf: &[u8], flags: &str) -> (u64, Vec<u8>) {
    let dir = std::env::temp_dir().join(format!("picamatl-limit-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (input, output) = (dir.join("in.pdf"), dir.join("out.pdf"));
    std::fs::write(&input, pdf).unwrap();
    let started = Instant::now();
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "ulimit -v 4194304 && exec \"$0\" {flags} -o \"$2\" \"$1\""
        ))
        .arg(env!("CARGO_BIN_EXE_picamatl"))
        .arg(&input)
        .arg(&output)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let proc_status = format!("/proc/{}/status", child.id());
    let mut peak_kib = 0;
    let mut running = false;
    let status = loop {
        let text = std::fs::read_to_string(&proc_status).unwrap_or_default();
        // While a program starts, the kernel may still report the memory of
        // the one that started it, which is this test at first. So the first
        // reading that names picamatl does not count, only those after it.
        if running {
            if let Some(hwm) = text.lines().find_map(|l| l.strip_prefix("VmHWM:")) {
                peak_kib = hwm.trim().trim_end_matches(" kB").parse().unwrap();
            }
        }
        running |= text.starts_with("Name:\tpicamatl\n");
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        // Generous: CI runs debug builds on shared runners. Without the
        // budgets these ran for minutes, or for ever, in release.
        if started.elapsed() > Duration::from_secs(120) {
            child.kill().unwrap();
            panic!("{name}: still running after 120 s");
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    assert!(status.success(), "{name}: {status:?}");
    let out = std::fs::read(&output).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (peak_kib / 1024, out)
}

/// [`run_within_limits`], requiring the input back.
#[cfg(target_os = "linux")]
fn returned_unchanged_within_limits(name: &str, pdf: &[u8]) -> u64 {
    let (peak, out) = run_within_limits(name, pdf, "");
    assert!(out == pdf, "{name}: rewritten");
    peak
}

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

/// JPEG 2000 files of 5 to 12 KB that ask the decoder for up to hundreds of
/// gigabytes through palettes, channel mappings, tiles, precincts and blocks.
#[cfg(target_os = "linux")]
#[test]
fn jpeg2000_is_priced_by_everything_it_allocates() {
    for name in [
        "x_palette_20comps",
        "x_cmap_clone",
        "x_tiles_1x1_16k",
        "x_precinct_1x1_16k",
        "x_cb4_16k",
    ] {
        let (peak, _) = run_within_limits(name, &fixture(name), "--allow-lossy");
        assert!(peak < 600, "{name}: peak {peak} MiB");
    }
}

/// JPEGs that hid their cost: a stray byte before the frame header, and one
/// scan holding one of three components.
#[cfg(target_os = "linux")]
#[test]
fn jpeg_that_hides_its_cost_is_not_decoded() {
    for name in ["j_junk_before_sof", "j_one_noninterleaved_scan"] {
        let (peak, _) = run_within_limits(name, &fixture(name), "");
        assert!(peak < 600, "{name}: peak {peak} MiB");
    }
}

/// Six progressive JPEGs far larger than their dictionaries say are not
/// decoded at the same time. At 15000 x 15000 each one alone needs 430 MiB.
#[cfg(target_os = "linux")]
#[test]
fn parallel_jpegs_are_budgeted_by_their_own_headers() {
    let mut pdf = fixture("j_parallel6");
    let (coded, smaller) = (23000u16.to_be_bytes(), 15000u16.to_be_bytes());
    let mut frames = 0;
    for at in 0..pdf.len() - 9 {
        if pdf[at..at + 2] == [0xFF, 0xC2] && pdf[at + 5..at + 7] == coded {
            pdf[at + 5..at + 7].copy_from_slice(&smaller);
            pdf[at + 7..at + 9].copy_from_slice(&smaller);
            frames += 1;
        }
    }
    assert_eq!(frames, 6);
    let (peak, _) = run_within_limits("parallel", &pdf, "");
    assert!((300..1600).contains(&peak), "peak {peak} MiB");
}

/// 533 bytes: 2000 cross-reference entries name one object stream, which was
/// parsed and kept once for each.
#[cfg(target_os = "linux")]
#[test]
fn object_stream_named_by_many_entries_is_read_once() {
    let (peak, _) = run_within_limits("offsets", &fixture("xref_one_offset"), "");
    assert!(peak < 600, "peak {peak} MiB");
}

/// One large block named many times over: 200 times by one page, or once by
/// each of 300 pages, form fields and Type 3 fonts. Read for every use, each
/// of these ran for minutes or aborted.
#[cfg(target_os = "linux")]
#[test]
fn shared_content_is_not_read_for_every_use() {
    const USES: usize = 300;
    let blank = |mib: usize| deflated(b" ".repeat(mib << 20));
    let form = |mut stream: Stream| {
        stream.dict.set("Subtype", "Form");
        stream
            .dict
            .set("BBox", vec![0.into(), 0.into(), 9.into(), 9.into()]);
        stream
    };
    let widget = |ap: lopdf::ObjectId| {
        dictionary! {
            "Subtype" => "Widget", "FT" => "Btn", "F" => 4,
            "Rect" => vec![0.into(), 0.into(), 9.into(), 9.into()],
            "AP" => dictionary! { "N" => ap },
        }
    };

    let mut doc = Document::with_version("1.5");
    let block = doc.add_object(blank(30));
    let ap = doc.add_object(form(Stream::new(
        Dictionary::new(),
        b"0 0 9 9 re f".to_vec(),
    )));
    let field = doc.add_object(widget(ap));
    let repeated = one_page(
        &mut doc,
        dictionary! {
            "Contents" => vec![Object::Reference(block); 200],
            "Annots" => vec![Object::Reference(field)],
        },
    );
    let repeated = with_fields(&repeated, &[field]);

    let mut doc = Document::with_version("1.5");
    let ap = doc.add_object(form(blank(150)));
    let fields: Vec<_> = (0..USES).map(|_| doc.add_object(widget(ap))).collect();
    let annots: Vec<Object> = fields.iter().map(|&id| id.into()).collect();
    let appearance = one_page(&mut doc, dictionary! { "Annots" => annots });
    let appearance = with_fields(&appearance, &fields);

    let mut doc = Document::with_version("1.5");
    let glyph = doc.add_object(blank(150));
    let mut fonts = Dictionary::new();
    for n in 0..USES {
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type3", "FirstChar" => n as i64,
            "CharProcs" => dictionary! { "a" => glyph },
        });
        fonts.set(format!("T{n}"), font);
    }
    let drawn = doc.add_object(form(Stream::new(
        Dictionary::new(),
        b"0 0 1 1 re f".to_vec(),
    )));
    let content = doc.add_object(Stream::new(Dictionary::new(), b"/X Do".to_vec()));
    let glyphs = one_page(
        &mut doc,
        dictionary! {
            "Contents" => content,
            "Resources" => dictionary! { "Font" => fonts, "XObject" => dictionary! { "X" => drawn } },
        },
    );

    let mut doc = Document::load_mem(&glyphs).unwrap();
    let pages = doc
        .catalog()
        .unwrap()
        .get(b"Pages")
        .unwrap()
        .as_reference()
        .unwrap();
    let content = doc.add_object(blank(150));
    let resources = doc.add_object(dictionary! { "XObject" => dictionary! { "X" => drawn } });
    let kids: Vec<Object> = (0..USES)
        .map(|n| {
            doc.add_object(dictionary! {
                "Type" => "Page", "Parent" => pages, "Contents" => content, "Resources" => resources,
                "MediaBox" => vec![0.into(), 0.into(), 100.into(), (100 + n as i64).into()],
            })
            .into()
        })
        .collect();
    let node = doc.get_object_mut(pages).unwrap().as_dict_mut().unwrap();
    node.set("Count", USES as i64);
    node.set("Kids", kids);
    let mut shared_pages = Vec::new();
    doc.save_to(&mut shared_pages).unwrap();

    for (name, pdf) in [
        ("repeated", &repeated),
        ("appearance", &appearance),
        ("glyphs", &glyphs),
        ("pages", &shared_pages),
    ] {
        for flags in ["", "--flatten-forms"] {
            let started = Instant::now();
            let (peak, _) = run_within_limits(&format!("{name}{flags}"), pdf, flags);
            assert!(peak < 600, "{name} {flags}: peak {peak} MiB");
            // About a second in release; every use alone costs over 0.1 s.
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "{name} {flags}: {:?}",
                started.elapsed()
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn with_fields(pdf: &[u8], fields: &[lopdf::ObjectId]) -> Vec<u8> {
    let mut doc = Document::load_mem(pdf).unwrap();
    let fields: Vec<Object> = fields.iter().map(|&id| id.into()).collect();
    let form = doc.add_object(dictionary! { "Fields" => fields });
    doc.catalog_mut().unwrap().set("AcroForm", form);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

/// Half an RGB JPEG: libjpeg paints the rest grey, other readers do not.
#[test]
fn truncated_jpeg_is_left_alone() {
    let pixels: Vec<u8> = (0..800u32 * 800 * 3)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 25) as u8)
        .collect();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
        .encode(&pixels, 800, 800, image::ExtendedColorType::Rgb8)
        .unwrap();
    for (keep, shrinks) in [(jpeg.len(), true), (jpeg.len() / 2, false)] {
        let mut doc = Document::with_version("1.5");
        let image = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image", "Width" => 800, "Height" => 800,
                "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => "DCTDecode",
            },
            jpeg[..keep].to_vec(),
        ));
        let content = doc.add_object(Stream::new(
            Dictionary::new(),
            b"100 0 0 100 0 0 cm /I Do".to_vec(),
        ));
        let pdf = one_page(
            &mut doc,
            dictionary! {
                "Contents" => content,
                "Resources" => dictionary! { "XObject" => dictionary! { "I" => image } },
            },
        );
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        let kept = holds(&out, &jpeg[..keep]);
        assert_eq!(kept, !shrinks, "{keep} of {} bytes", jpeg.len());
    }
}

/// Parts of the file are encrypted and parts are not: viewers show the plain
/// parts as blank or disagree, and a rewrite made them all readable.
#[test]
fn partly_encrypted_file_is_returned_unchanged() {
    for name in [
        "aes_e04_add_encrypt_only_trailer",
        "aes_e07_update_objects_in_clear",
        "aes_e08_new_page_in_clear",
        "rc4_e02_drop_encrypt_plain_update",
    ] {
        let pdf = fixture(name);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert!(out == pdf, "{name} was rewritten");
    }
}

fn flattened(name: &str) -> Document {
    let mut options = OptimizeOptions::default();
    options.flatten_forms = true;
    Document::load_mem(&optimize_with_options(&fixture(name), options)).unwrap()
}

/// XFA data no field shows: behind an indirect filter, beside a child
/// element, in an attribute, in another packet, in more rows than there are
/// fields, or a dynamic form that does not say it is one.
#[test]
fn flattening_keeps_a_form_with_data_only_in_the_xfa() {
    for name in [
        "filt_indirect",
        "mixed_br",
        "attr_only",
        "array_wholexdp",
        "repeat_rows",
        "dyn_no_nr",
    ] {
        let doc = flattened(name);
        assert!(doc.catalog().unwrap().has(b"AcroForm"), "{name}");
    }
}

/// `/Fields` does not list the signed widget, but viewers recognise it.
#[test]
fn signed_widget_outside_the_field_tree_is_seen() {
    let name = "s13_sig_widget_not_in_fields";
    let (_, report) = optimize_with_report(&fixture(name), OptimizeOptions::default());
    assert_eq!(report.signatures.len(), 1);
    let signed = |o: &Object| matches!(o, Object::Dictionary(d) if d.has(b"ByteRange"));
    assert!(flattened(name).objects.values().any(signed));
}

/// The index is damaged. With one version of every object the file is
/// optimized; when it was edited, only the undamaged index knew which copy
/// is current.
#[test]
fn damaged_index_is_repaired_only_without_edits() {
    let pdf = fixture("dmg_whole");
    let out = optimize_with_options(&pdf, OptimizeOptions::default());
    assert!(out.len() < pdf.len());
    let doc = Document::load_mem(&out).unwrap();
    assert!(doc.xref_recovery.is_none());
    let page = doc.get_pages()[&1];
    assert!(holds(&doc.get_page_content(page), b"(OLD) Tj"));

    for name in [
        "dmg_edited",
        "dmg_deleted",
        "dmg_new_root",
        "dmg_unfinished",
    ] {
        let pdf = fixture(name);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert!(out == pdf, "{name} was rewritten");
    }
}

/// A classic file from object bodies, numbered from 1. Object 1 is the
/// catalog. Written by hand: lopdf would repair what these tests need broken.
fn raw_pdf(bodies: &[&[u8]]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.5\n".to_vec();
    let mut rows = String::from("0000000000 65535 f \n");
    for (i, body) in bodies.iter().enumerate() {
        rows += &format!("{:010} 00000 n \n", pdf.len());
        pdf.extend(format!("{} 0 obj\n", i + 1).bytes());
        pdf.extend(*body);
        pdf.extend(b"\nendobj\n");
    }
    let start = pdf.len();
    let size = bodies.len() + 1;
    pdf.extend(format!("xref\n0 {size}\n{rows}trailer\n<</Size {size}/Root 1 0 R>>\n").bytes());
    pdf.extend(format!("startxref\n{start}\n%%EOF\n").bytes());
    pdf
}

const CATALOG: &[u8] = b"<</Type/Catalog/Pages 2 0 R>>";
const ONE_PAGE: &[u8] = b"<</Type/Pages/Kids[3 0 R]/Count 1>>";
const PAGE: &[u8] = b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]/Contents 4 0 R>>";

/// Content that leaves something to win.
fn sloppy_content(length: &str) -> Vec<u8> {
    let mut data = b"0.50000 0.000 0.000 rg 10.000 10.000 100.000 100.000 re f\n".to_vec();
    data.extend(b" ".repeat(2000));
    let length = length.replace("LEN", &data.len().to_string());
    let mut body = format!("<<{length}>>stream\n").into_bytes();
    body.extend(data);
    body.extend(b"\nendstream");
    body
}

/// Without a usable `/Length` lopdf leaves the stream empty, or cuts it, and
/// says nothing. Viewers find the end of the data themselves.
#[test]
fn stream_whose_length_is_unknown_is_not_emptied() {
    for (length, rewritten) in [
        ("/Length LEN", true),
        ("", false),
        ("/Length 9 0 R", false),
        ("/Length 2 0 R", false),
        ("/Length -1", false),
    ] {
        // A second page leaves work to do, so that the file is rewritten.
        let content = sloppy_content(length);
        let other = sloppy_content("/Length LEN");
        let pages = b"<</Type/Pages/Kids[3 0 R 5 0 R]/Count 2>>";
        let page = b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 50 50]/Contents 6 0 R>>";
        let pdf = raw_pdf(&[CATALOG, pages, PAGE, &content, page, &other]);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(out != pdf, rewritten, "{length}");
    }
}

/// lopdf numbers pages by their place in the tree, and a page with two places
/// took the number of another.
#[test]
fn page_listed_twice_does_not_replace_another() {
    let content = sloppy_content("/Length LEN");
    let page = PAGE;
    for (kids, rewritten) in [("3 0 R 5 0 R", true), ("3 0 R 5 0 R 3 0 R", false)] {
        let count = kids.matches('R').count();
        let pages = format!("<</Type/Pages/Kids[{kids}]/Count {count}>>");
        let other: &[u8] = b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 50 50]>>";
        let pdf = raw_pdf(&[CATALOG, pages.as_bytes(), page, &content, other]);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(out != pdf, rewritten, "{kids}");
    }
}

/// An update cut short in the middle, whose own data holds the word that
/// ends a finished one.
#[test]
fn unfinished_update_holding_startxref_is_left_alone() {
    let content = sloppy_content("/Length LEN");
    let whole = raw_pdf(&[CATALOG, ONE_PAGE, PAGE, &content]);
    assert!(optimize_with_options(&whole, OptimizeOptions::default()) != whole);
    for data in ["startxref", "startxref\n12\n"] {
        let mut pdf = whole.clone();
        let body = format!("4 0 obj\n<</Length {}>>stream\n{data}", data.len());
        pdf.extend(body.bytes());
        pdf.extend(b"\nendstream\nendobj\n");
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert!(out == pdf, "{data}");
    }
}

/// The strips are the only work, and the data also sits in nested
/// dictionaries. A font someone named `/Metadata` is no metadata.
#[test]
fn strips_run_alone_and_reach_nested_dictionaries() {
    let xmp = b"<</Type/Metadata/Subtype/XML/Length 1500>>stream\n";
    let xmp = [
        xmp.as_slice(),
        &b"SECRET ".repeat(215)[..1500],
        b"\nendstream",
    ]
    .concat();
    let page = b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]/Metadata 4 0 R\
        /Resources<</Font<</Metadata 5 0 R>>/Properties<</MC0<</Metadata 4 0 R>>>>>>\
        /PieceInfo<</App<</Private(SECRET)>>>>>>";
    let font = b"<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>";
    let pdf = raw_pdf(&[CATALOG, ONE_PAGE, page, &xmp, font]);
    let mut options = OptimizeOptions::default().with_pack_object_streams(false);
    assert!(optimize_with_options(&pdf, options) == pdf);
    options.strip_metadata = true;
    let out = optimize_with_options(&pdf, options);
    assert!(!holds(&out, b"SECRET SECRET") && holds(&out, b"/PieceInfo"));
    assert!(holds(&out, b"/Helvetica"));
    options.strip_private_data = true;
    let out = optimize_with_options(&pdf, options);
    assert!(!holds(&out, b"SECRET") && !holds(&out, b"/PieceInfo"));
    assert!(optimize_with_options(&out, options) == out);
}

/// Bookmarks and links may point into the structure tree, which kept all of
/// it, alternate texts included. The ordinary destination stays.
#[test]
fn stripping_accessibility_removes_links_into_the_structure_tree() {
    let catalog = b"<</Type/Catalog/Pages 2 0 R/StructTreeRoot 6 0 R/Outlines 4 0 R>>";
    let page = b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 200]/Annots[<</Type/Annot\
        /Subtype/Link/Rect[0 0 9 9]/A<</S/GoTo/D[3 0 R/Fit]/SD[7 0 R/Fit]>>>>]>>";
    let pdf = raw_pdf(&[
        catalog,
        ONE_PAGE,
        page,
        b"<</Type/Outlines/First 5 0 R/Last 5 0 R/Count 1>>",
        b"<</Title(One)/Parent 4 0 R/Dest[3 0 R/Fit]/SE 7 0 R>>",
        b"<</Type/StructTreeRoot/K 7 0 R>>",
        b"<</Type/StructElem/S/Figure/P 6 0 R/Alt(SECRET)>>",
    ]);
    let mut options = OptimizeOptions::default().with_pack_object_streams(false);
    options.strip_accessibility = true;
    let out = optimize_with_options(&pdf, options);
    assert!(!holds(&out, b"SECRET") && !holds(&out, b"StructElem"));
    assert!(holds(&out, b"/GoTo") && holds(&out, b"/Dest"));
}

/// One Type0 font per entry of `maps`, all over one font program, shown on
/// one page. A map stream of `None` is `/Identity`.
fn cid_fonts(
    doc: &mut Document,
    maps: &[Option<lopdf::ObjectId>],
) -> (Dictionary, lopdf::ObjectId) {
    let program = std::fs::read("fixtures/fonts/NotoSans-Regular.ttf").unwrap();
    let program = doc.add_object(Stream::new(Dictionary::new(), program));
    let mut fonts = Dictionary::new();
    let mut show = b"BT ".to_vec();
    for (i, map) in maps.iter().enumerate() {
        let descriptor = doc.add_object(dictionary! {
            "Type" => "FontDescriptor", "FontName" => "Noto", "Flags" => 4, "FontFile2" => program,
        });
        let mut descendant = dictionary! {
            "Type" => "Font", "Subtype" => "CIDFontType2", "BaseFont" => "Noto",
            "CIDSystemInfo" => dictionary! {
                "Registry" => Object::string_literal("Adobe"),
                "Ordering" => Object::string_literal("Identity"), "Supplement" => 0,
            },
            "FontDescriptor" => descriptor,
        };
        match map {
            Some(id) => descendant.set("CIDToGIDMap", *id),
            None => descendant.set("CIDToGIDMap", "Identity"),
        }
        let descendant = doc.add_object(descendant);
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "Noto",
            "Encoding" => "Identity-H", "DescendantFonts" => vec![descendant.into()],
        });
        fonts.set(format!("F{i}"), font);
        show.extend(format!("/F{i} 20 Tf 9 9 Td <0024> Tj ").bytes());
    }
    show.extend(b"ET");
    let content = doc.add_object(Stream::new(Dictionary::new(), show));
    (fonts, content)
}

/// Text typed into a field later, or on a page a script shows later, needs
/// letters no page shows now.
#[test]
fn fonts_of_field_resources_and_page_templates_stay_whole() {
    for case in ["plain", "field", "template"] {
        let mut doc = Document::with_version("1.5");
        let (fonts, content) = cid_fonts(&mut doc, &[None]);
        let field = dictionary! { "DR" => dictionary! { "Font" => fonts.clone() } };
        let pdf = one_page(
            &mut doc,
            dictionary! { "Contents" => content, "Resources" => dictionary! { "Font" => fonts } },
        );
        let mut doc = Document::load_mem(&pdf).unwrap();
        match case {
            "field" => {
                let field = doc.add_object(field);
                let form = dictionary! { "Fields" => vec![field.into()] };
                doc.catalog_mut().unwrap().set("AcroForm", form);
            }
            "template" => {
                let page = doc.get_pages()[&1];
                let names = vec![Object::string_literal("T"), page.into()];
                let tree = dictionary! { "Templates" => dictionary! { "Names" => names } };
                doc.catalog_mut().unwrap().set("Names", tree);
            }
            _ => {}
        }
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(out.len() < 20_000, case == "plain", "{case}: {}", out.len());
    }
}

/// Small files that asked for gigabytes or for minutes: one large stream
/// decoded again for every font, tables whose parts overlap, short glyphs
/// that all call one long subroutine.
#[cfg(target_os = "linux")]
#[test]
fn fonts_sharing_large_data_are_bounded() {
    let mut doc = Document::with_version("1.5");
    let map = doc.add_object(deflated(vec![0; 60 << 20]));
    let (fonts, content) = cid_fonts(&mut doc, &[Some(map); 200]);
    let page =
        dictionary! { "Contents" => content, "Resources" => dictionary! { "Font" => fonts } };
    let (peak, _) = run_within_limits("cid-map", &one_page(&mut doc, page), "");
    assert!(peak < 600, "map: peak {peak} MiB");

    let mut doc = Document::with_version("1.5");
    let mut program = deflated(vec![0; 60 << 20]);
    program.dict.set("Subtype", "Type1C");
    let program = doc.add_object(program);
    for _ in 0..200 {
        let descriptor = doc.add_object(dictionary! {
            "Type" => "FontDescriptor", "FontName" => "F", "FontFile3" => program,
        });
        doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "F", "FirstChar" => 0,
            "Encoding" => "WinAnsiEncoding", "Widths" => vec![0.into()],
            "FontDescriptor" => descriptor,
        });
    }
    let content = doc.add_object(Stream::new(Dictionary::new(), b"q Q".to_vec()));
    let pdf = one_page(&mut doc, dictionary! { "Contents" => content });
    let peak = returned_unchanged_within_limits("type1c", &pdf);
    assert!(peak < 600, "program: peak {peak} MiB");

    returned_unchanged_within_limits("cmap", &fixture("cmap_overlap"));
    let (peak, _) = run_within_limits("hints", &fixture("hint_trace"), "--strip-hinting");
    assert!(peak < 600, "hints: peak {peak} MiB");
}

/// The same for the structure of the file: chains of duplicates that merge
/// one link at a time, one long array named by many objects, and pages that
/// share a long list of empty streams.
#[cfg(target_os = "linux")]
#[test]
fn long_chains_and_shared_lists_finish() {
    let empty: &[u8] = b"<</Length 0>>stream\n\nendstream";
    let page: &[u8] = b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 9 9]/X 4 0 R/Y 5 0 R>>";
    const LINKS: usize = 20_000;
    let mut chain: Vec<Vec<u8>> = vec![CATALOG.to_vec(), ONE_PAGE.to_vec(), page.to_vec()];
    // Two interleaved chains that end alike.
    chain.extend((4..4 + 2 * LINKS).map(|n| format!("<</N {} 0 R>>", n + 2).into_bytes()));
    chain.extend([b"<</E 1>>".to_vec(), b"<</E 1>>".to_vec()]);

    let mut kids: Vec<Vec<u8>> = vec![CATALOG.to_vec(), ONE_PAGE.to_vec(), page.to_vec()];
    kids.push([b"[".as_slice(), &b"<</K 5 0 R>>".repeat(50_000), b"]"].concat());
    kids.push([b"[".as_slice(), &b"6 0 R ".repeat(200_000), b"]"].concat());
    kids.push(b"<</Z 1>>".to_vec());

    let mut lists: Vec<Vec<u8>> = vec![CATALOG.to_vec()];
    let refs: String = (5..2005).map(|n| format!("{n} 0 R ")).collect();
    lists.push(format!("<</Type/Pages/Kids[{refs}]/Count 2000>>").into_bytes());
    lists.push(empty.to_vec());
    lists.push([b"[".as_slice(), &b"3 0 R ".repeat(20_000), b"]"].concat());
    let page = b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 9 9]/Contents 4 0 R>>";
    lists.extend(vec![page.to_vec(); 2000]);

    for (name, bodies) in [("chain", chain), ("kids", kids), ("lists", lists)] {
        let bodies: Vec<&[u8]> = bodies.iter().map(Vec::as_slice).collect();
        run_within_limits(name, &raw_pdf(&bodies), "");
    }
}

/// Object streams that a search of the raw file does not recognise, and the
/// word alone, over and over.
#[cfg(target_os = "linux")]
#[test]
fn object_streams_are_counted_however_they_are_written() {
    let mut payload = b"900 0 [".to_vec();
    payload.extend(b"1 ".repeat(15 << 20));
    payload.push(b']');
    let data = deflated(payload).content;
    let hex: String = data.iter().map(|b| format!("{b:02x}")).collect();
    for (name, keys, data) in [
        (
            "parms",
            "/Type/ObjStm/Filter/FlateDecode/DecodeParms<</Predictor 1>>",
            &data[..],
        ),
        ("name", "/Type/Obj#53tm/Filter/FlateDecode", &data[..]),
        (
            "hex",
            "/Type/ObjStm/Filter[/ASCIIHexDecode/FlateDecode]",
            hex.as_bytes(),
        ),
    ] {
        let mut body = format!("<<{keys}/N 1/First 6/Length {}>>stream\n", data.len()).into_bytes();
        body.extend(data);
        body.extend(b"\nendstream");
        let peak =
            returned_unchanged_within_limits(name, &raw_pdf(&[CATALOG, ONE_PAGE, PAGE, &body]));
        assert!(peak < 600, "{name}: peak {peak} MiB");
    }
    let words = [
        b"%PDF-1.5\n".as_slice(),
        &b"1 0 obj/ObjStm ".repeat(400_000),
    ]
    .concat();
    returned_unchanged_within_limits("words", &words);
}

/// A damaged file whose indexes each call millions of objects deleted.
#[cfg(target_os = "linux")]
#[test]
fn deletions_in_many_indexes_are_bounded() {
    let rows = deflated(vec![0; 30 << 20]).content;
    let index = |first: usize| {
        let mut body = format!(
            "<</Type/XRef/W[1 0 0]/Index[{first} {}]/Size 9/Root 1 0 R/Filter/FlateDecode/Length {}>>stream\n",
            30 << 20,
            rows.len()
        )
        .into_bytes();
        body.extend(&rows);
        body.extend(b"\nendstream");
        body
    };
    let indexes: Vec<Vec<u8>> = (1..6).map(|n| index(n << 25)).collect();
    let content = sloppy_content("/Length LEN");
    let mut bodies: Vec<&[u8]> = vec![CATALOG, ONE_PAGE, PAGE, &content];
    bodies.extend(indexes.iter().map(Vec::as_slice));
    let mut pdf = raw_pdf(&bodies);
    let table = pdf.windows(5).rposition(|w| w == b"xref\n").unwrap();
    let table = pdf[..table]
        .windows(5)
        .rposition(|w| w == b"xref\n")
        .unwrap_or(table);
    pdf.truncate(table);
    pdf.extend(b"startxref\n7\n%%EOF\n");
    let (peak, _) = run_within_limits("indexes", &pdf, "");
    assert!(peak < 600, "peak {peak} MiB");
}

// -- what a content stream or a widget leaves unsaid -----------------------

/// A 600 px image drawn by `content`, which is followed by nothing else.
/// Returns the image widths after optimizing.
fn drawn_by(content: &str) -> Vec<i64> {
    let mut doc = Document::with_version("1.5");
    let samples = (0..600u32 * 600)
        .map(|i| (i % 600 / 3 + i / 600 / 3) as u8)
        .collect();
    let mut image = deflated(samples);
    image.dict.extend(&dictionary! {
        "Type" => "XObject", "Subtype" => "Image", "Width" => 600, "Height" => 600,
        "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8,
    });
    let image = doc.add_object(image);
    let content = doc.add_object(Stream::new(Dictionary::new(), content.into()));
    let pdf = one_page(
        &mut doc,
        dictionary! {
            "Contents" => content,
            "Resources" => dictionary! { "XObject" => dictionary! { "I" => image } },
        },
    );
    image_widths(&optimize_with_options(&pdf, OptimizeOptions::default()))
}

const SMALL_DRAW: &str = "q 72 0 0 72 0 0 cm /I Do Q";

/// The second draw is scaled by a matrix that cannot be read, so it may be
/// any size.
#[test]
fn image_drawn_under_an_unreadable_matrix_keeps_its_pixels() {
    assert_ne!(drawn_by(SMALL_DRAW), [600], "premise: otherwise resampled");
    let content = format!("{SMALL_DRAW} q (x) 0 0 600 0 0 cm /I Do Q");
    assert_eq!(drawn_by(&content), [600]);
}

/// A larger draw may hide behind the bytes that cannot be parsed.
#[test]
fn image_in_content_that_only_partly_parses_keeps_its_pixels() {
    let content = format!("{SMALL_DRAW} ) q 600 0 0 600 0 0 cm /I Do Q");
    assert_eq!(drawn_by(&content), [600]);
}

/// A checked box whose widget has the annotation flags `flags`.
fn checkbox(flags: i64) -> Vec<u8> {
    let mut doc = Document::with_version("1.7");
    let mut mark = Stream::new(Dictionary::new(), b"0 0 9 9 re f".to_vec());
    mark.dict.extend(&dictionary! {
        "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 9.into(), 9.into()],
        "Resources" => Dictionary::new(),
    });
    let mark = doc.add_object(mark);
    let field = doc.add_object(dictionary! {
        "Type" => "Annot", "Subtype" => "Widget", "FT" => "Btn", "F" => flags,
        "T" => Object::string_literal("agree"), "V" => "Yes", "AS" => "Yes",
        "Rect" => vec![10.into(), 10.into(), 19.into(), 19.into()],
        "AP" => dictionary! { "N" => dictionary! { "Yes" => mark } },
    });
    let pdf = one_page(&mut doc, dictionary! { "Annots" => vec![field.into()] });
    let mut doc = Document::load_mem(&pdf).unwrap();
    let form = doc.add_object(dictionary! { "Fields" => vec![field.into()] });
    doc.catalog_mut().unwrap().set("AcroForm", form);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

/// Page content always prints and always scales with the page. A widget that
/// does not print, or does not zoom, stays a widget.
#[test]
fn widget_that_does_not_print_or_zoom_is_not_flattened() {
    let options = OptimizeOptions::default().with_flatten_forms(true);
    const PRINT: i64 = 4;
    const NO_ZOOM: i64 = 8;
    for (flags, left) in [(PRINT, 0), (0, 1), (PRINT | NO_ZOOM, 1)] {
        let out = optimize_with_options(&checkbox(flags), options);
        assert_eq!(widgets(&out), left, "flags {flags}");
    }
}

/// Two fonts of one family whose glyphs for `A` differ. One spells the name
/// out although it is a standard one, so a merge took them for two names.
#[test]
fn fonts_that_disagree_about_a_glyph_are_not_merged() {
    let pdf = fixture("type1c_spelled_out_name");
    let out = optimize_with_options(&pdf, OptimizeOptions::default());
    let programs = |pdf: &[u8]| {
        let doc = Document::load_mem(pdf).unwrap();
        let fonts = doc.objects.values().filter_map(|o| o.as_dict().ok());
        let files = fonts.filter_map(|d| d.get(b"FontFile3").ok()?.as_reference().ok());
        files.collect::<std::collections::HashSet<_>>().len()
    };
    assert_eq!(programs(&pdf), 2);
    assert_eq!(programs(&out), 2);
}

/// A viewer may build a button's appearance from its icon forms. Here one
/// icon is also drawn small on the page, and the other nowhere else.
#[test]
fn image_and_font_of_a_button_icon_stay_usable() {
    let sizes = |icon_key: Option<&str>| {
        let mut doc = Document::with_version("1.5");
        let samples: Vec<u8> = (0..400 * 400u64).map(|i| (i * i / 977) as u8).collect();
        let mut image = Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image", "Width" => 400, "Height" => 400,
                "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8,
            },
            samples,
        );
        image.compress().unwrap();
        let image = doc.add_object(image);
        let (fonts, _) = cid_fonts(&mut doc, &[None]);
        let resources =
            dictionary! { "XObject" => dictionary! { "Im" => image }, "Font" => fonts.clone() };
        let text = dictionary! { "Font" => fonts.clone() };
        let mut form = |resources: &Dictionary, content: &[u8]| {
            let dict = dictionary! {
                "Type" => "XObject", "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 300.into(), 300.into()],
                "Resources" => resources.clone(),
            };
            doc.add_object(Stream::new(dict, content.to_vec()))
        };
        let picture = form(&resources, b"q 300 0 0 300 0 0 cm /Im Do Q");
        let label = form(&text, b"BT /F0 9 Tf <0025002600270028> Tj ET");
        let content = b"q .04 0 0 .04 0 0 cm /Ic Do Q BT /F0 9 Tf <0024> Tj ET".to_vec();
        let content = doc.add_object(Stream::new(Dictionary::new(), content));
        let names = dictionary! { "Ic" => picture };
        let mut page = dictionary! {
            "Contents" => content,
            "Resources" => dictionary! { "XObject" => names, "Font" => fonts },
        };
        if let Some(key) = icon_key {
            let button = |icon: lopdf::ObjectId| -> Object {
                let mut mk = Dictionary::new();
                mk.set(key, icon);
                let button = dictionary! {
                    "Type" => "Annot", "Subtype" => "Widget", "FT" => "Btn", "MK" => mk,
                    "Rect" => vec![0.into(), 0.into(), 300.into(), 300.into()],
                };
                button.into()
            };
            page.set("Annots", vec![button(picture), button(label)]);
        }
        let pdf = one_page(&mut doc, page);
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        let doc = Document::load_mem(&out).unwrap();
        let streams = || doc.objects.values().filter_map(|o| o.as_stream().ok());
        let width = streams().find_map(|s| s.dict.get(b"Width").ok()?.as_i64().ok());
        let font = streams().find(|s| s.dict.has(b"Length1")).unwrap();
        (width.unwrap(), font.decompressed_content().unwrap().len())
    };
    let (width, font) = sizes(None);
    assert!(width < 400, "the page alone needs few pixels");
    for key in ["I", "RI", "IX"] {
        let with_icon = sizes(Some(key));
        assert_eq!(with_icon.0, 400, "{key}");
        assert!(with_icon.1 > font, "{key}: the icon's letters are gone");
    }
}

/// `/DA` names the font for text typed later. With no `/DR`, viewers find it
/// in the field's present appearance.
#[test]
fn font_for_typing_named_only_by_an_appearance_stays_whole() {
    for (own, inherited, whole) in [
        (Some("/F0 12 Tf 0 g"), None, true),
        (None, Some("/F0 12 Tf 0 g"), true),
        (Some("/Other 12 Tf"), None, false),
    ] {
        let mut doc = Document::with_version("1.5");
        let (fonts, content) = cid_fonts(&mut doc, &[None]);
        let show = b"BT /F0 9 Tf <0024> Tj ET".to_vec();
        let appearance = doc.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 90.into(), 20.into()],
                "Resources" => dictionary! { "Font" => fonts.clone() },
            },
            show,
        ));
        let mut field = dictionary! {
            "Type" => "Annot", "Subtype" => "Widget", "FT" => "Tx",
            "T" => Object::string_literal("name"),
            "Rect" => vec![0.into(), 0.into(), 90.into(), 20.into()],
            "AP" => dictionary! { "N" => appearance },
        };
        if let Some(da) = own {
            field.set("DA", Object::string_literal(da));
        }
        let field = doc.add_object(field);
        let page = dictionary! {
            "Contents" => content, "Annots" => vec![field.into()],
            "Resources" => dictionary! { "Font" => fonts },
        };
        let mut doc = Document::load_mem(&one_page(&mut doc, page)).unwrap();
        let widget = doc.get_pages()[&1];
        let annots = doc
            .get_dictionary(widget)
            .unwrap()
            .get(b"Annots")
            .unwrap()
            .clone();
        let mut form = dictionary! { "Fields" => annots };
        if let Some(da) = inherited {
            form.set("DA", Object::string_literal(da));
        }
        doc.catalog_mut().unwrap().set("AcroForm", form);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert_eq!(
            out.len() > 100_000,
            whole,
            "{own:?} {inherited:?}: {}",
            out.len()
        );
    }
}

/// Thousands of pages share one resource dictionary with thousands of names,
/// and one page draws a form that adds a name of its own again and again.
#[cfg(target_os = "linux")]
#[test]
fn long_shared_resources_finish() {
    const COUNT: usize = 40_000;
    let image: &[u8] = b"<</Type/XObject/Subtype/Image/Width 1/Height 1/ColorSpace/DeviceGray\
        /BitsPerComponent 8/Length 1>>stream\nx\nendstream";
    let names: String = (0..COUNT).map(|n| format!("/X{n} 4 0 R")).collect();
    let resources = format!("<</XObject<<{names}/Fm 6 0 R>>>>").into_bytes();
    let form: &[u8] = b"<</Type/XObject/Subtype/Form/BBox[0 0 1 1]\
        /Resources<</XObject<</Y 4 0 R>>>>/Length 5>>stream\n0 0 m\nendstream";
    let draw = |content: &[u8]| {
        let head = format!("<</Length {}>>stream\n", content.len()).into_bytes();
        [&head, content, b"\nendstream"].concat()
    };
    let page: &[u8] =
        b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 9 9]/Resources 5 0 R/Contents 3 0 R>>";
    for (name, content, pages) in [
        ("pages", b"/X0 Do".to_vec(), COUNT),
        ("draws", b"/Fm Do\n".repeat(COUNT), 1),
    ] {
        let kids: String = (7..7 + pages).map(|n| format!("{n} 0 R ")).collect();
        let tree = format!("<</Type/Pages/Kids[{kids}]/Count {pages}>>").into_bytes();
        let content = draw(&content);
        let mut bodies: Vec<&[u8]> = vec![CATALOG, &tree, &content, image, &resources, form];
        bodies.extend(vec![page; pages]);
        let started = Instant::now();
        run_within_limits(name, &raw_pdf(&bodies), "");
        // Debug builds are some thirty times slower.
        let limit = if cfg!(debug_assertions) { 120 } else { 30 };
        assert!(started.elapsed() < Duration::from_secs(limit), "{name}");
    }
}

#[test]
fn the_reason_for_an_unchanged_file_is_named() {
    use picamatl::{optimize_with_report, UnchangedReason};
    let reason = |pdf: &[u8]| {
        let (out, report) = optimize_with_report(pdf, OptimizeOptions::default());
        assert_eq!(report.rewritten, report.unchanged.is_none());
        assert_eq!(report.rewritten, out != pdf);
        report.unchanged
    };
    let content = sloppy_content("/Length LEN");
    let good = raw_pdf(&[CATALOG, ONE_PAGE, PAGE, &content]);
    assert_eq!(reason(&good), None);
    let done = optimize_with_options(&good, OptimizeOptions::default());
    assert_eq!(reason(&done), Some(UnchangedReason::NothingToGain));
    assert_eq!(reason(b"plain text"), Some(UnchangedReason::Unreadable));
    let locked = std::fs::read("fixtures/encrypted/r4-aes-userpw.pdf").unwrap();
    assert_eq!(reason(&locked), Some(UnchangedReason::Encrypted));
    let lost = raw_pdf(&[CATALOG, ONE_PAGE, PAGE, &sloppy_content("")]);
    assert_eq!(reason(&lost), Some(UnchangedReason::Damaged));

    // One page naming a stream more often than any real file does.
    let page = format!(
        "<</Type/Page/Parent 2 0 R/Contents[{}]>>",
        "4 0 R ".repeat(200_002)
    );
    let costly = raw_pdf(&[CATALOG, ONE_PAGE, page.as_bytes(), &content]);
    assert_eq!(reason(&costly), Some(UnchangedReason::OverLimits));
}

/// The limit is read before each image, so many images cannot add up.
#[test]
fn a_time_limit_returns_the_input_soon() {
    use picamatl::{optimize_with_report, UnchangedReason};
    let mut doc = Document::with_version("1.5");
    let mut images = Dictionary::new();
    let mut content = Vec::new();
    for n in 0..24u32 {
        // Different samples each time, or they would be merged into one.
        let samples = (0..1500 * 1500u32).map(|i| (i.wrapping_mul(i ^ n) >> 11) as u8);
        let mut image = Stream::new(
            dictionary! {
                "Type" => "XObject", "Subtype" => "Image", "Width" => 1500, "Height" => 1500,
                "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8,
            },
            samples.collect(),
        );
        image.compress().unwrap();
        images.set(format!("I{n}"), doc.add_object(image));
        content.extend(format!("q 99 0 0 99 0 0 cm /I{n} Do Q\n").bytes());
    }
    let content = doc.add_object(Stream::new(Dictionary::new(), content));
    let resources = dictionary! { "XObject" => images };
    let pdf = one_page(
        &mut doc,
        dictionary! { "Contents" => content, "Resources" => resources },
    );

    let run = |limit| {
        let options = OptimizeOptions::default().with_time_limit(limit);
        let started = Instant::now();
        let (out, report) = optimize_with_report(&pdf, options);
        (out, report.unchanged, started.elapsed())
    };
    let (whole, reason, unlimited) = run(None);
    assert_eq!(reason, None);
    let (out, reason, limited) = run(Some(unlimited / 10));
    assert_eq!(reason, Some(UnchangedReason::TimedOut));
    assert!(out == pdf);
    assert!(limited < unlimited, "{limited:?} of {unlimited:?}");
    // Time to spare changes nothing, nor does a limit beyond what fits.
    assert!(run(Some(Duration::from_secs(3600))).0 == whole);
    assert!(run(Some(Duration::MAX)).0 == whole);
}

/// Hybrid files list some objects twice over: as free in the table for old
/// readers, and for the others in a stream named by `/XRefStm`. The newest
/// section decides, whichever of the two it uses.
#[test]
fn hybrid_files_keep_their_newest_objects() {
    for name in [
        "hybrid_hidden_update_of_plain",
        "hybrid_plain_update_of_hidden",
        "hybrid_update_deletes_hidden_annot",
    ] {
        let pdf = fixture(name);
        assert!(holds(&pdf, b"/XRefStm"), "{name}");
        let out = optimize_with_options(&pdf, OptimizeOptions::default());
        assert!(out.len() < pdf.len(), "{name}");
        assert!(!holds(&out, b"/XRefStm"), "{name}");
        let doc = Document::load_mem(&out).unwrap();
        let page = doc.get_pages()[&1];
        let content = doc.get_page_content(page);
        assert!(holds(&content, b"(GOOD) Tj"), "{name}");
        // The deleted annotation stays deleted.
        let page = doc.get_dictionary(page).unwrap();
        let annots = page.get(b"Annots").and_then(Object::as_array);
        for annot in annots.into_iter().flatten() {
            let gone = match annot {
                Object::Reference(id) => matches!(doc.get_object(*id), Err(_) | Ok(Object::Null)),
                other => matches!(other, Object::Null),
            };
            assert!(gone, "{name}: {annot:?}");
        }
    }
}

/// Attached files are data, whatever they look like: content that could be
/// tidied up, or a PDF that could be optimized.
#[test]
fn attached_files_and_portfolios_keep_every_byte() {
    let attached: [&[u8]; 4] = [
        &b"q   1.0000 0  0 1 0 0   cm\n".repeat(200),
        &fixture("hybrid_hidden_update_of_plain"),
        b"",
        // Twice the same: may share one stream, but both names stay.
        b"",
    ];
    let mut doc = Document::with_version("1.7");
    let mut names = Vec::new();
    for (n, data) in attached.iter().enumerate() {
        let size = i64::try_from(data.len()).unwrap();
        let file = doc.add_object(Stream::new(
            dictionary! { "Type" => "EmbeddedFile", "Params" => dictionary! { "Size" => size } },
            data.to_vec(),
        ));
        let name = Object::string_literal(format!("file {n}"));
        let spec = dictionary! {
            "Type" => "Filespec", "F" => name.clone(), "EF" => dictionary! { "F" => file },
            "CI" => dictionary! { "Order" => i64::try_from(n).unwrap() },
        };
        names.push(name);
        names.push(doc.add_object(spec).into());
    }
    let content = doc.add_object(Stream::new(Dictionary::new(), b"q Q ".repeat(500)));
    let mut doc =
        Document::load_mem(&one_page(&mut doc, dictionary! { "Contents" => content })).unwrap();
    let catalog = doc.catalog_mut().unwrap();
    let files = dictionary! { "EmbeddedFiles" => dictionary! { "Names" => names } };
    catalog.set("Names", files);
    let field = dictionary! { "Subtype" => "N", "N" => Object::string_literal("Order") };
    let schema = dictionary! { "Order" => field };
    catalog.set(
        "Collection",
        dictionary! { "View" => "D", "Schema" => schema },
    );
    let mut pdf = Vec::new();
    doc.save_to(&mut pdf).unwrap();

    let out = optimize_with_options(&pdf, OptimizeOptions::default());
    assert!(out.len() < pdf.len());
    let doc = Document::load_mem(&out).unwrap();
    let get = |dict: &Dictionary, key: &[u8]| -> Object {
        let value = dict.get(key).unwrap();
        doc.dereference(value).unwrap().1.clone()
    };
    let catalog = doc.catalog().unwrap();
    let collection = get(catalog, b"Collection");
    let schema = get(collection.as_dict().unwrap(), b"Schema");
    assert!(schema.as_dict().unwrap().has(b"Order"));
    let tree = get(get(catalog, b"Names").as_dict().unwrap(), b"EmbeddedFiles");
    let names = get(tree.as_dict().unwrap(), b"Names");
    let names = names.as_array().unwrap();
    assert_eq!(names.len(), 2 * attached.len());
    for (n, data) in attached.iter().enumerate() {
        assert_eq!(
            names[2 * n].as_str().unwrap(),
            format!("file {n}").as_bytes()
        );
        let spec = doc
            .dereference(&names[2 * n + 1])
            .unwrap()
            .1
            .as_dict()
            .unwrap();
        let file = get(get(spec, b"EF").as_dict().unwrap(), b"F");
        assert!(
            file.as_stream().unwrap().get_plain_content().unwrap() == *data,
            "file {n}"
        );
    }
}
