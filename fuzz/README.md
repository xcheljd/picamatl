# Fuzzing picamatl

cargo-fuzz targets for the parsers that read untrusted bytes. They run
locally; CI only checks that they compile.

## Setup

```sh
rustup toolchain install nightly
cargo install cargo-fuzz --locked
```

## Seed, then run

Seeds come from real PDFs (fonts, JPEGs, Flate, content and
LZW/ASCII85/ASCIIHex/RunLength streams are extracted from each one).
Corpora are git-ignored; build them locally:

```sh
cd fuzz
./seed.sh ../fixtures/sample.pdf ../fixtures/forms/*.pdf /path/to/more/*.pdf
cargo +nightly fuzz build -O
MINUTES=90 ./campaign.sh      # every target in parallel; default 90 minutes
```

Or one target at a time:

```sh
cargo +nightly fuzz run -O type1 corpus/type1 -- -max_total_time=600 \
    -rss_limit_mb=2048 -malloc_limit_mb=512 -timeout=10
```

`campaign.sh` runs the built binaries directly in fork mode, so a crash does
not end the run. Findings land in `artifacts/<target>/`; the
`oom/timeout/crash` counters on each target's last line in `logs/` are the
summary. Reproduce a finding with
`cargo +nightly fuzz run -O <target> artifacts/<target>/<file>`.

## Targets

| Target | Code under test | Contract checked |
|---|---|---|
| `optimize` | the whole pipeline, default options | never panics out; output never larger; a rewrite always loads |
| `optimize_all` | the whole pipeline, every opt-in pass on | same |
| `optimize_nopack` | the whole pipeline, defaults with `--no-pack-object-streams` (lopdf's classic writer on every input, not only PDF/A-1) | same, plus, read back from the rewrite: no trailer key of the input's xref section survives (`/Prev /XRefStm /F /FFilter /FDecodeParms /DL`; on a classic table also `/Type /XRef /W /Index /Filter /DecodeParms /Length`), and the `%PDF-` header covers the output's xref form and filters |
| `jpeghuff` | lossless JPEG Huffman re-table | no panic, hang or runaway allocation |
| `type1` | Type1 font parse + CFF conversion | same |
| `cff` | CFF hint stripping + two-fragment merge | same |
| `cff_font` | a whole CFF font through hint stripping and self-merge | same |
| `truetype` | sfnt table, cmap, subset-tag and hint-stripping parsers | same |
| `deflate` | capped inflate + PNG predictor decoding | same |
| `content` | content-stream number lexer and re-planner | same |
| `lzw` | the legacy-filter decoders (LZW, ASCII85, ASCIIHex, RunLength) | same, and decoded output never exceeds the cap |
| `jbig2` | the JBIG2 decode-back gate on arbitrary bytes; the generic-region encoder round trip on arbitrary bitmaps, templates, TPGD and AT pixels | no panic; decode output is exactly the declared size; every valid round trip reproduces its bitmap |
| `ccitt` | the in-house strict G4 decoder (`/EncodedByteAlign` and continuous) on arbitrary bytes; byte-aligned encode/decode round trips | no panic; output is exactly the declared size; a continuous stream it accepts decodes to the same pixels under the fax-based strict path; every round trip reproduces its bitmap |

The focused targets reach internals through the `fuzzing` cargo feature
(`picamatl::fuzz_api`). It is off by default, hidden from the docs, and not a
public API.

`-malloc_limit_mb=512` matters: a single huge allocation is the failure a
desktop never shows (untouched zero pages cost nothing until a memory limit is
in force), and an out-of-memory abort is the one failure picamatl's
`catch_unwind` fail-safe cannot turn into a pass-through.

## Notes

- `campaign.sh` sets `ASAN_OPTIONS=detect_odr_violation=0`: the vendored
  mozjpeg C code defines one static table twice, which AddressSanitizer
  reports at startup before any input runs. `cargo fuzz run` sets the same
  option itself.
- Whole-pipeline seeds are kept small: `seed.sh` copies inputs under 256 KB
  (`SEED_MAX`) whole and, when poppler's `pdfseparate` is installed, up to 20
  single pages of each input. libFuzzer runs every seed once before it
  mutates anything, so multi-megabyte seeds would spend the whole campaign
  on that first pass. `campaign.sh` also shrinks any corpus over 100 files to
  its coverage-adding inputs (`-merge=1`) before each run, because libFuzzer
  keeps adding new inputs to it. Pipeline targets run at ~5-10 inputs per
  second under the sanitizer; the focused targets at hundreds to tens of
  thousands. Give the pipeline targets the longest runs.
- `optimize_nopack` is its own target rather than a mode byte on `optimize`:
  a leading option byte would turn every existing `optimize` seed (a PDF
  starting `%PDF`) into a different input and split that target's budget.
  Its seeds are the same page cuts plus `tools/xref_seeds.rs` (written by
  `seed.sh`): one-page files in a classic table, an xref stream, and a
  hybrid table with `/XRefStm`, carrying the `/Type/XRef/W/Index` trailer a
  Distiller classic table ships (the Adobe PDF 1.7 specification file),
  the generic stream keys, PDF/A-1 labels, and headers 1.0 to 1.7. Real
  small PDFs given a PDF/A-1B catalog XMP (unfiltered, classic table) are
  worth adding by hand. Keep every pipeline seed under 100 ms in the
  release CLI.
- The sanitizer build is ~20x slower than release, so `campaign.sh` gives the
  whole-pipeline targets a 60 s hang limit (10 s for the rest). A `timeout-*`
  artifact that is just one of your seed PDFs, unchanged, is that slowdown,
  not a hang: check it with the release CLI before triaging.
