//! Every committed PDF under every main option set: the output is never
//! larger, still loads, and a second run returns it unchanged.

use std::path::{Path, PathBuf};

use picamatl::{optimize_with_options, OptimizeOptions};

fn pdfs(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            pdfs(&path, out);
        } else if path.extension().is_some_and(|e| e == "pdf") {
            out.push(path);
        }
    }
}

#[test]
fn never_larger_and_idempotent_on_every_fixture() {
    let mut files = Vec::new();
    pdfs(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures"),
        &mut files,
    );
    files.sort();
    assert!(files.len() > 20, "fixtures are missing: {files:?}");

    let defaults = OptimizeOptions::default();
    let all = defaults
        .with_allow_lossy_reencode(true)
        .with_strip_accessibility(true)
        .with_strip_private_data(true)
        .with_convert_type1(true)
        .with_strip_hinting(true)
        .with_recompress_bitonal_images(true)
        .with_collapse_gray_images(true)
        .with_flatten_forms(true);
    let sets = [
        ("defaults", defaults),
        ("no packing", defaults.with_pack_object_streams(false)),
        ("no resampling", defaults.with_target_dpi(0.0)),
        ("flatten", defaults.with_flatten_forms(true)),
        ("all", all),
        ("all + strip metadata", all.with_strip_metadata(true)),
    ];
    let mut rewritten = 0;
    for file in &files {
        let input = std::fs::read(file).unwrap();
        for (label, options) in sets {
            let what = format!("{} / {label}", file.display());
            let once = optimize_with_options(&input, options);
            assert!(once.len() <= input.len(), "{what}: grew");
            if once == input {
                continue;
            }
            rewritten += 1;
            lopdf::Document::load_mem(&once).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert!(
                optimize_with_options(&once, options) == once,
                "{what}: a second run changed the output"
            );
        }
    }
    assert!(rewritten > files.len(), "only {rewritten} rewrites checked");
}
