# Picamatl roadmap

Feature roadmap. Last revised: 2026-12-27.

## Guiding principles

- **Library-first**: picamatl is an embeddable engine with a CLI on top. The
  library API (`optimize_with_options`) is the primary contract.
- **Fail-safe by default**: no output is ever larger than the input, defaults
  stay visually faithful, and any doubt leaves the file as it was.
- **No Ghostscript, no network**: Rust with one bundled C library (mozjpeg),
  local-only, MIT/Apache-2.0.

## Shipped

- v0.4.0 — compression-hunt release: `--figure-dpi` (chart/text-aware DPI),
  `--flatten-forms`, `--strip-private-data`, `--strip-metadata`,
  `--strip-hinting` (TrueType + Type1C), `--collapse-gray-images`,
  `--recompress-bitonal-images`, `--convert-type1`, JPX→DCT, progressive
  JPEG Huffman, Type1C union merge, CMYK/YCCK end-to-end path, f32
  real-literal restoration, decode-ceiling hardening. See
  [CHANGELOG](../CHANGELOG.md).
- v0.4.1 — batch output options: directory input, `--output-dir`,
  `--suffix` (combinable), failure-tolerant batch runs. Renamed
  `amatl` → `picamatl`.
- v0.4.2 — digital-signature detection and a one-line stderr warning naming
  each signature a run would invalidate (`--on-signature warn|silence`);
  new public `optimize_with_report` returning `(Vec<u8>, OptimizeReport)`
  alongside `OptimizeReport` / `SignatureInfo` / `SignatureKind`. The library
  still performs no I/O — the binary owns the warning text.
- `--preset email`, `print` and `full-quality`; charts stay sharp by default.
- `--json`: one machine-readable line per file, with the reason a file was left
  alone (`UnchangedReason` in the library).
- `--time-limit`: give up on a file after a set time.
- v0.4.5 — encrypted PDFs stay encrypted, PDF/A-1 files stay valid, lossless
  JBIG2 for CCITT scans on by default, legacy-filter and palette-image support,
  and the first audit's fixes.
- v0.4.6 to v0.4.8 — three rounds of audit fixes: memory and time limits for
  crafted files, edited and damaged files, signatures, XFA forms and partly
  encrypted files. lopdf 0.48, which keeps numbers at double precision.
- v0.4.13 — small print in scans stays readable.
- v0.4.12 — presets, and charts that stay sharp by default.
- v0.4.11 — `--json`, `--time-limit`, and font and form fixes.
- v0.4.10 — a round of fixes: lost stream data, strip options, file safety,
  memory and time limits.
- v0.4.9 — more damaged files optimized, unfinished updates kept.
- [Embedding guide](EMBEDDING.md): using picamatl in a service.
- crates.io publication + cargo-dist release pipeline (5 platforms).
- cargo-fuzz harness (`fuzz/`): whole-pipeline and parser-level targets, run
  locally.

## Next

1. **macOS and Windows tests**: run the test suite there, not only the
   release builds.
2. **Corpus growth**: broader third-party document classes in the benchmark
   corpus.

## Considering

- Shell completions (bash/zsh/fish) via clap_complete.
- A Tauri desktop front-end (drag-and-drop, presets, preview) — separate
  product, would wrap the same library.

## Known limits

- One public test file (of 1,134) still loses 17 bytes on a second run.
  Another loses 5 with the lossless image options that the presets turn on.
- Two of those files render slightly differently in Ghostscript, at the edges
  of letters, after font subsetting; poppler draws them the same.
- Form flattening keeps the value a field shows, even if the form stores a
  different one.
- An encrypted file that already opens blank on Apple devices, and that
  picamatl cannot shrink, comes back as it was.
- With `--allow-lossy`, three public test files shrink further on a second run:
  JPEG 2000 images are converted but not downsampled, and a downsampled scan
  may be converted only then.
- Without `--time-limit`, nothing limits the total time for a file with very
  many large images.
