# picamatl architecture

The design map for this codebase. README.md has the *why*; this has the *how*.
Hunt notes (`docs/hunts/huntN-notes.md`) have the *history* — each phase's
investigation, rejected alternatives, and measured tradeoffs.

## The one-line mental model

**Plan everything against an immutable document, then apply. Nothing ships
unless it is provably strictly-smaller, and anything we can't prove is left
byte-for-byte untouched.**

That posture — not any individual optimization — is the thing that makes picamatl
picamatl. Every feature below is a special case of it.

## Non-negotiable invariants (do not break these)

1. **Never-larger.** No stream is replaced unless the candidate is strictly
   smaller (`out.len() >= original` ⇒ decline). A higher target DPI produces a
   bigger candidate that either wins or is declined; nothing regresses.
2. **Fail-safe.** `optimize` never panics. A `catch_unwind` boundary around the
   whole pipeline turns any panic (deep in a decoder, the parser, the encoder)
   into the same graceful fallback as an ordinary error: **return the input
   bytes unchanged**.
3. **Consent-tiered.** Defaults may resample an image that is over-resolved
   for its page and re-encode a JPEG as a JPEG (`--target-dpi`,
   `--jpeg-quality`); nothing stored losslessly becomes lossy. Flags opt into
   everything else (stripping, encoding-class changes). A
   quality knob like `--figure-dpi` only ever makes output *larger and more
   faithful* — it is not a consent tier.
4. **Idempotence.** `optimize(optimize(x)) == optimize(x)` byte-for-byte.
   Pinned by tests; subtle breakers (masked Flate→JPEG conversions) are
   handled in the plan logic. One known exception in 1,134 public test files:
   a font shared by two copies of one font dictionary, only one of them drawn
   with, is subset by the second run (17 bytes; pdf.js `issue16633.pdf`).
5. **Verify by decode-back.** Every re-encoded candidate is decoded back and
   checked against the exact pixels handed to the encoder (geometry + channel
   count + MAD ceiling). At run time the decoder may be the library that
   encoded; independent decoders check the results in development.
6. **Untrusted-input safety.** Malformed/truncated/crafted bytes decline, never
   corrupt. The CMYK-color-space bug class (writing 3 channels under a 4-channel
   `/ColorSpace`) is guarded by explicit dict/payload consistency checks.

## Pipeline (src/lib.rs `try_optimize`)

Executed in this order; each pass reports whether it did work.

**Before anything — encryption (`src/encrypt.rs`), decided once on the
input.** lopdf decrypts a document whose user password is empty while it
loads it and removes `/Encrypt` from the trailer, so every pass below sees
plaintext and `Document::is_encrypted()` is false. `encrypt::decide`
returns `Plain` (not encrypted), `Decline` (still encrypted: a user
password is needed, so nothing was loaded; or a variant the module does
not cover) — the input comes back unchanged — or `Reencrypt(plan)`, which
carries the input's `/Encrypt` dictionary (re-read from the input bytes,
proven by deriving lopdf's file key from it again), file key and first
`/ID` string. There are no per-pass encryption declines: the old
`is_encrypted()` checks guarded ciphertext bytes and could never fire.

**Declines on the loaded document.** Before the real load, a census load
(`limits::load_limit`) lets lopdf find, decrypt and decode every object
stream, counts its tokens and drops it; a document past the budget is not
parsed. After loading, the input comes back unchanged when a
page's `/Contents` did not load, or when anything reachable from the trailer
refers to an object the cross-reference data lists as in use but lopdf
skipped (`lost_objects`): a rewrite would lose it for good. The same goes for
a stream whose `/Length` could not be read, which lopdf leaves empty; for a
page the tree lists twice; and for page templates, whose hidden pages turn
off font subsetting and image downsampling only. `src/intake.rs`
holds the doubts about a load that succeeded: cross-reference data rebuilt by
scanning in a file that may hold two versions of an object, an unreadable update whose old copy an object stream supplied, an
object that is only a reference, a number too large for a double, and a file
only partly encrypted. A rebuilt file is trusted when nothing is left to choose: every
object is defined once, plain or in an object stream, all of them loaded, no
index calls one deleted, and all trailers name the same catalog. A file that
ends in an update without its index comes back unchanged as well.

**Phase A — coalescing (pre-plan):**
- Legacy-filter transcode (`src/legacy.rs`) — always on: streams stored with
  `/LZWDecode`, `/ASCII85Decode`, `/ASCIIHexDecode`, `/RunLengthDecode` (or a
  chain of them, optionally ending in Flate) are decoded with strict
  decoders and re-stored as one `/FlateDecode`, strictly smaller counting the
  dictionary text, decode-back verified. A last-filter predictor carries over
  unchanged. Non-image streams are rewritten first, so the dedup passes and
  the minifier below treat them as ordinary Flate streams; image XObjects
  are planned here but applied only after the image planners (Phase C), so
  the transcode never newly exposes an image to a resampling path.
- `formslim::drop_invisible_group_paints` (`src/formslim.rs`) — always on:
  deletes every `Do` of a transparency-group Form XObject painted at
  nonstroking alpha constant exactly 0 (with Normal blend and no soft
  mask), in page content and in form content, and drops the name from the
  owner's `/XObject` dict when that dict is the owner's alone, so the form
  is orphaned for `prune_objects()`. Pixel-identical by construction (a
  group composites as one object at the `ca` of its `Do`, 11.6.6, and
  source alpha 0 is the identity, 11.3.3); counts as work. The state at
  each `Do` is tracked from a known start only: a page and a transparency
  group start at alpha 1 / Normal / no mask, any other form starts unknown.
  A form is removable only if its dict carries no `/Metadata`,
  `/PieceInfo`, `/StructParent(s)`, `/OC`, `/Ref` or `/OPI` and its content
  holds only path, clip, colour and graphics-state operators; the `Do`
  must not sit in text or in marked content with an `/MCID`. Page content
  is edited only when it is one stream referenced by that page alone. The
  edit cuts byte spans (`formslim::op_spans`, cross-checked against
  lopdf's strict parse) and re-parses the result to exactly the original
  operations minus the removed ones.
- `dedup_streams` — merge byte-identical stream objects (repeated logos/product
  shots). Run *before* image planning so a repeated image is decoded, resized,
  and deduped once.
- `dedup_decoded_streams` — second dedup on *decoded* payloads; collapses
  embedded font programs that differ only in serialization.
- Form flattening (opt-in) — `forms::apply_flatten`, runs BEFORE all other
  planners so moved appearance streams get minified/re-deflated. A `None` plan
  is a decline (17 documented rules in `docs/FORMS-PLAN.md`).
- `minify_content_streams` — always on, not gated by any flag: rewrites sloppy
  number literals and merges a page's multiple content streams into one.

**Phase B — plan against immutable doc:**
- Image placements (`src/placements.rs`): walk each page content stream
  tracking the CTM, from the page's `/UserUnit` → `rendered_w/h_pts` per
  image XObject → **effective DPI** per axis (`px / rendered_inches`). This is
  the core idea: downsample only images that are genuinely over-resolved *for
  how they are drawn*. An image is sized to its LARGEST use, so one use that
  goes unseen blurs it. The map therefore lists only images whose every use
  was measured. Anything not measured blocks the images it can reach:
  annotation appearances, tiling patterns, Type 3 glyphs, soft-mask groups,
  soft masks that are also images,
  forms no page content draws, and any stream that cannot be read in full.
- Font subsets: plan per embedded font program, grouping every font
  dictionary and descriptor that shares it (read-only). Type0/CIDFontType2
  Identity-H/V + simple TrueType + Type1 → Type1C; Type1C merges. Never
  rewrites content-stream text bytes.
- Bitonal re-encodes (`src/bitonal.rs`): CCITT → JBIG2 generic region
  (default on; `--no-jbig2-bitonal-images` opts out) and → CCITT G4 (opt-in
  `--recompress-bitonal-images`). One planner decodes each 1-bit image with
  the strict CCITT (or Flate) decoder and builds every enabled candidate;
  `/EncodedByteAlign true` G4 goes through the in-house strict T.6 decoder
  (`src/ccitt.rs`: own reference-line coding over the `fax` crate's code
  tables, zero fill bits, exactly `/Height` lines, a byte-aligned EOFB and
  nothing after it), because fax's `Group4Decoder` cannot skip fill bits;
  byte-aligned `/K >= 0` stays declined;
  the cheapest that is strictly smaller than the stored stream ships, decode-
  back verified. JBIG2 (`src/jbig2.rs`, in-house MQ coder + generic-region
  codec from T.88, no dependency) tries all four templates × TPGD plus three
  moved AT pixels per image (each candidate stops as soon as its finished
  bytes show it cannot be strictly smaller than the stored stream or the
  best so far; the first runs alone and the rest in parallel, ties going to
  the earlier candidate, so the pick is that of an exhaustive sequential
  search), writes a page-information + one immediate
  generic-region segment (embedded organization, no `/JBIG2Globals`), drops
  `/DecodeParms`, and leaves every other key (`/Decode`, `/ColorSpace`,
  `/ImageMask`) as is: the samples are identical, so they paint identically.
  JBIG2 sources are CCITT images — plus Flate 1-bit images only when G4 is
  also on, because a G4 output is a CCITT source on the next run (the
  idempotence reason; the G4-vs-JBIG2 tie-break charges G4 its 80 B parms
  overhead on both runs). It is one of
  the two lossless re-encodes exempt from the PDF/A decline (it ignores
  `pdfa`; the other is the page-content re-deflate in Phase D, and every
  other `pdfa`-gated pass still declines): the samples are identical, and
  veraPDF finds no new failed rule on the PDF/A-1b and PDF/A-2b scans it
  rewrites (docs/hunts/pdfa-jbig2-notes.md). Existing `/JBIG2Decode`
  images are never touched. The JBIG2 it writes (PDF 1.4) is covered by
  the header floor `serialize::save_document` sets from the whole output
  (Phase D). Memory: planned in
  `budget_batches` of 1 GiB at 4x each image's packed sample size.
- JPX→DCT conversion (opt-in `--allow-lossy`).
- Gray-collapse detection (`--collapse-gray-images`).

**The "any work at all" check:** when nothing above qualified (no image,
font, bitonal, JPX or gray-collapse plan, no strip, dedup, minify, flatten or
transcode), the JPEG Huffman re-table runs right here as the last question;
if it, and the opt-in Type1C hint strip, find nothing either, the input is
returned byte for byte. The serialization passes in Phase D never count as
work.

**Phase C — apply:**
- Each `Replacement` applied; every candidate that fails strictly-smaller is
  skipped (per-stream guard). Then the bitonal, JPX and legacy-filter image
  plans, then the gray collapse (planned now, against the post-replacement
  pixels).
- Fonts applied (subsets, Type1C merges, then the opt-in Type1C hint
  strip); strips (accessibility / metadata / private-data) applied;
  `formslim::slim_form_dicts` drops `/Matrix [1 0 0 1 0 0]` and
  `/FormType 1` from form dicts (Table 95 defaults; before the fixpoint, so
  forms that differed only in spelling a default merge in the same run);
  then `dedup_objects` + `dedup_streams` to a fixpoint (the dedup passes are
  mutually-interfering, so they run both sides of the apply phase; keys are
  the exact bytes written, and pages, annotations, form fields, structure
  elements and layers are never merged, because two identical ones are still
  two things); then
  `formslim::share_form_resources` stores byte-identical direct form
  `/Resources` dicts once (after the fixpoint, so their references are
  already canonical; the fixpoint re-runs when it changed anything). Neither
  slimming pass counts as work.

**Phase D — prune & serialize:**
- `doc.prune_objects()` — drop now-orphaned objects (struct elems, stripped
  metadata/private-data, unused font programs).
- PDF/A-1 only: the catalog `/Metadata` stream is exempted from the next
  step (see the PDF/A decisions below).
- `doc.compress()` — lopdf's stream compression.
- `reoptimize_jpeg_streams` — rebuild Huffman tables on JPEGs
  (jpegtran-equivalent), strictly lossless, verified by decode-back. Skipped
  here when the "any work" check already ran it.
- `refilter_flate_images` — lossless row-filter choice for 8-bit Flate image
  XObjects and soft masks: decode to samples, re-encode under plain rows or
  the best uniform PNG filter (None/Sub/Up/Avg/Paeth, predictor charged
  70 B for its `/DecodeParms`), ship only when strictly cheaper than the
  stored payload AND its level-9 re-deflate, decode-back verified. Runs here,
  after every planner, because the planners' never-larger guards decide
  WHETHER an image is downsampled — they keep plain-vs-Up so a better
  encoder never flips a downsample decision. Filter chosen on zlib; under
  `--deflate-backend zopfli` the winner and the stored rows are both
  zopflied and the smaller ships. Dedup fixpoint re-runs when it changed
  anything (two copies under different filters can converge). Not counted as
  work, like the re-deflate.
- `redeflate_flate_streams` — re-deflate every Flate stream at max level via
  zlib-rs (or zopfli backend), strictly-smaller-guarded (skips the images the
  row-filter pass just wrote). Under `pdfa` it re-deflates page content
  streams only (every stream a page names in `/Contents`): the decoded bytes,
  `/Filter` and `/DecodeParms` are unchanged and every PDF/A part allows
  Flate, so veraPDF raises nothing new on the five PDF/A scans
  (docs/hunts/pdfa-content-redeflate-notes.md). Form XObjects, the catalog
  XMP and every other stream of a PDF/A file keep their stored bytes, and the
  content minifier still declines (its `1.0` -> `1` re-spelling could push a
  PDF/A-2 real past the integer limit).
- `null_dangling_references` — a reference to an object that does not exist
  means null; left alone, its number would name some other object after the
  next step.
- `renumber_objects`, then `strip_stale_xref_trailer_keys` (the input's xref
  keys and the generic stream keys, every path).

Then `save_document` in `src/serialize.rs`, the single exit every optimized
document takes, in this order:
- `raise_header_to_feature_floor` — the one place the `%PDF-` header is
  set: the higher of the input's header and the minimum version of every
  feature in the objects about to be written (Flate 1.2, JBIG2 1.4,
  JPX/Crypt 1.5, FontFile2 1.1, FontFile3 1.2 with Type1C 1.2 /
  CIDFontType0C 1.3 / OpenType 1.6), of the xref form the chosen path
  writes (stream: 1.5) and, for a re-encrypted document, of the security
  handler (RC4 R2 1.1, R3 1.4, V4 RC4 1.5, AES-128 1.6, AES-256 R6 1.7).
  Never lowered; catalog `/Version` untouched; a version that is not
  `<digits>.<digits>` is left alone.
- `pack_object_streams` (default ON) → object streams behind an xref
  stream, a PDF 1.5 floor on output; opt out for pre-Acrobat-6 readers.
  Overridden for PDF/A-1 (below). Otherwise lopdf's plain writer, which
  keeps the input's xref form; a classic table's trailer also drops
  `/Type /XRef`, `/W`, `/Index`.
- Under `--deflate-backend zopfli`, every `ObjStm` is re-deflated with
  zopfli.
- Compressed xref stream (PNG-Up-predicted when strictly smaller), applied
  last, after the passes that rewrite raw xref rows.

Then, for `Reencrypt(plan)` only, `encrypt::reencrypt` encrypts the
finished plaintext FILE, not the `Document`: lopdf's own encrypted save
writes no object streams and re-serializes every object. Each indirect object keeps its bytes except its
string tokens and stream payload (and `/Length`), replaced by what lopdf's
`encryption::encrypt_object` makes of the parsed object; an object stream
is encrypted as one stream; the input's `/Encrypt` dictionary is written
unencrypted outside every object stream (it takes the number of the old
xref stream); the cross-reference section is rebuilt and re-compressed.
Proof: lopdf loads the result with the empty password, and the parameters
and file key must be the input's, every object must equal the plaintext
file's, every xref row must land on its `<id> <gen> obj` header or name the
member its object stream holds at that index, and the catalog must be a
top-level object. Anything short of that returns the input unchanged.

**Rule: in an encrypted output the catalog (trailer `/Root`) is never in an
object stream.** Apple's viewer shows blank pages otherwise (measured on an
iPhone and an iPad, 2026-12-25); poppler, PDFium, Ghostscript, pdf.js and
qpdf do not notice, so only the proof and a device test guard it. The
errata to ISO 32000-2:2020 7.5.7 state the same rule. lopdf's packer has no
setting for it, so `encrypt::lift_catalog` takes the catalog out of the
finished plaintext file's object stream; everything else stays packed, and
unencrypted outputs keep their catalog packed.

**PDF/A decisions (both made once, on the input, at the top of
`try_optimize`).** `pdfa` (`fonts::pdfa_declined`): any PDF/A claim the
output will carry makes these passes decline: the legacy-filter transcode,
form flattening, the content minifier, font subsetting, Type1 → Type1C
conversion, Type1C merges and hint stripping, the JPEG Huffman re-table,
the row-filter choice, and the three Form XObject passes of
`src/formslim.rs`. The final re-deflate under `pdfa` re-deflates page
content streams and nothing else. The JBIG2 re-store ignores `pdfa`. The
passes that take no `pdfa` argument run on PDF/A files as on any other:
the dedup passes, the image downsampling and requantization planners
(`plan_replacement`), JPX conversion and gray collapse when their flags are
on, the opt-in strips, and packing (except under `pdfa1`).
`pdfa1` (`fonts::pdfa1_kept`): the catalog XMP claims `pdfaid:part` = 1
(element or attribute spelling, any prefix bound to the PDF/A id
namespace) and `--strip-metadata` is off. It changes two things and
nothing else: the catalog `/Metadata` stream is exempted from
`doc.compress()` (ISO 19005-1 6.7.2: no `/Filter`; its bytes are never
re-encoded), and `save_document` takes the classic path with a forced
classic xref table whatever `pack_object_streams` says (6.1.4: no xref
streams, so no object streams either); like every classic trailer, its
trailer drops the xref-stream-only keys. Both answers follow the
claim the OUTPUT carries, so a second pass sees the same answer — re-reading
a property a later pass removes is an idempotence bug class. An unreadable
catalog XMP establishes no PDF/A-1 claim (ordinary layout; `pdfa` still
declines). The never-larger guard in `optimize_with_report` applies
unchanged: a PDF/A-1 rewrite that is not strictly smaller ships the input.

## Source layout

Line counts are `wc -l` at 0.4.10 and include each module's unit tests; those
of `lib.rs` are in `tests.rs`.

| File | Lines | What lives there |
|---|---|---|
| `src/lib.rs` | ~5.6K | The orchestrator: `OptimizeOptions`, the `plan_*` family, `try_optimize`, the fail-safe boundary, the `fuzz_api` module (`fuzzing` feature only) |
| `src/tests.rs` | ~6.8K | Tests of the pipeline and the planners in `lib.rs`, and the PDF builders other modules' tests share |
| `src/fonts.rs` | ~4.4K | Font subsetting + Type1→CFF conversion, and the PDF/A decisions (`pdfa_declined`, `pdfa1_kept`) |
| `src/type1.rs` | ~2.1K | Type1 interpreter |
| `src/jpeghuff.rs` | ~1.9K | Lossless Huffman-table re-encoder |
| `src/serialize.rs` | ~1.9K | `save_document`: the header feature floor, both save paths + the xref-stream / `ObjStm` byte-level post-passes |
| `src/encrypt.rs` | ~1.8K | Encrypted inputs: the once-per-input decision, the input's `/Encrypt` dictionary, re-encryption of the finished file (catalog lifted out of its object stream) and its decode-back proof |
| `src/bitonal.rs` | ~1.6K | Bitonal re-encodes: strict CCITT/Flate 1-bit decode, G4 and JBIG2 candidates, the never-larger choice |
| `src/forms.rs` | ~1.5K | Form flattening |
| `src/formslim.rs` | ~1.4K | Form XObject overhead: the alpha-0 group-paint removal, form-dict default slimming, shared form resources, and the content operator-span lexer |
| `src/cffhint.rs` | ~1.1K | Type2 hint stripping |
| `src/signatures.rs` | ~1.1K | Digital-signature detection (`SignatureInfo`/`SignatureKind` live here; re-exported from `lib.rs`) |
| `src/cmyk.rs` | ~1.1K | CMYK/YCCK JPEG decode/resample/encode/verify + the shared JPEG frame-header reader |
| `src/jbig2.rs` | ~1.1K | JBIG2 generic region: T.88 MQ arithmetic encoder/decoder, templates 0-3, TPGD, AT pixels, PDF embedded-stream framing and its strict decode-back parser |
| `src/encodings.rs` | ~0.9K | Font encoding tables, generated mechanically from ISO 32000-1 Annex D.1/D.2 plus Adobe's BSD-3-Clause Adobe Glyph List, cross-checked against Python's `cp1252`/`mac_roman` (provenance in the module header) |
| `src/cffmerge.rs` | ~0.8K | Type1C same-family union merges |
| `src/truetype.rs` | ~0.8K | TrueType subset cmap synthesis |
| `src/classify.rs` | ~0.7K | Line-art guard, the `--figure-dpi` figure classifier, the `--text-dpi` page classifier and the flat-ink mask test (D-M4), with their tuning constants |
| `src/legacy.rs` | ~0.7K | Legacy-filter → Flate transcode: chain/parms rules, strict ASCII85/ASCIIHex/RunLength decoders |
| `src/main.rs` | ~0.8K | CLI (every flag maps 1:1 to an `OptimizeOptions` builder method) and the atomic `--force` write |
| `src/ccitt.rs` | ~0.6K | Strict CCITT G4 (T.6) decoder with `/EncodedByteAlign` support: own 2D line coding and bit positioning over the `fax` code tables (plus a fuzzing/test-only byte-aligned encoder) |
| `src/placements.rs` | ~0.5K | How large every image is drawn, or that it cannot be known |
| `src/intake.rs` | ~0.5K | Doubts about a document that did load |
| `src/jpx.rs` | ~0.3K | Prices a JPEG 2000 payload before the decoder allocates by its headers, and declines the shapes it decodes wrong |
| `src/limits.rs` | ~0.4K | Budgets a byte cap does not cover: tokens before parsing, bytes per walk, JPEG scans and coefficients |
| `src/lzw.rs` | ~0.4K | Strict, capped `/LZWDecode` decoder (EarlyChange 0/1) |
| `src/deflate.rs` | ~0.2K | Deflate/inflate backends, the capped inflate, PNG row-filter codec |

`try_optimize` and the `plan_*` family deliberately stay together in `lib.rs`:
they are one pipeline, and the pass ordering above is the reason.

## Key mechanisms

- **Effective-DPI gate** (the core): `over_resolution = max(eff_w, eff_h) >
  target_dpi × dpi_margin && target < stored`. Evaluated on BOTH axes so a
  non-uniformly scaled image is caught even if one axis looks fine.
- **Masked-image handling** (Phase 5/6): D-M1 (dimension-preserving
  requant), D-M2 (coupled downsample of JPEG base + `/SMask` as an atomic
  pair), D-M3 (same for Flate base), D-M4 (D-M3 for an 8-bit `/Indexed`
  Flate base: the palette is expanded into its base space — Gray/RGB/ICCBased
  N=1,3 only — then resampled; indices are never interpolated, and the base
  is re-indexed into its own palette only when every resampled pixel is
  exactly an entry; text drawn as an image — one flat painted color under a
  hard-edged mask, `classify::mask_carries_flat_ink` — is left untouched),
  P-M1 (shared-mask refcount guard — a
  shared mask is never resized). The mask always follows the base's target
  geometry.
- **`--text-dpi`** (2026-12-30): scanned pages of text get 150 DPI at quality
  70. Classifier: tiles of 24 px at about 150 DPI; of those with contrast, 80%
  must be two-toned, mostly paper, and on paper of the page's brightness (70%
  for an image already at the target, so a second run agrees with the first).
  Text pages of the test scans score 0.82 and up. Only images at least 4.5
  inches on the shorter side count, which keeps screenshots out. A figure
  takes precedence. CMYK images are never text.
- **`--figure-dpi`** (2026-08-26): heuristic text/chart-aware DPI. Classifier:
  `background ∈ [0.25, 0.75) && edges ≥ 0.10` on full-resolution decoded
  pixels (three decode routes: RGB JPEG / CMYK JPEG / Flate). Promotes figure-
  like images to a higher target so zooming stays legible. On by default (195)
  since 0.4.12. An image already at exactly that size counts as a figure,
  because resampling softens the edges the classifier looks for. Known v1 boundary:
  busy-background charts (bg < 0.25) are not promoted — that band would need
  OCR, deliberately deferred.
- **CMYK/YCCK**: four-component JPEGs take a dedicated path — decode to raw
  CMYK samples (libjpeg `JCS_CMYK`), resample all four channels, re-encode as
  YCCK with APP14 written by libjpeg. Never converted to RGB; `/Decode` arrays
  decline. See `docs/CMYK-JPEG.md`.
- **Digital signatures**: a `/ByteRange` digest covers file offsets, and every
  run re-serializes the whole document, so optimizing a signed PDF always
  invalidates its signature. Picamatl therefore detects rather than declines:
  `--on-signature warn` (default) names each affected signature on stderr.
  The full rationale is the module header of `src/signatures.rs`.

## Consent ladder (README calls these levels)

| Level | Flag | What it allows |
|---|---|---|
| Defaults (visually faithful) | — | dedup, re-deflate, Huffman re-table, subset fonts, ObjStm packing, JPEG/Flate downsample-at-target (encoding class preserved), CCITT → lossless JBIG2 (samples preserved; opt out with `--no-jbig2-bitonal-images` for readers without JBIG2) |
| Quality knob | `--text-dpi` | higher target for scanned pages of text, at quality 70; 150 by default |
| Quality knob | `--figure-dpi` | higher target for figure-like images (never lossier); 195 by default |
| Presets | `--preset` | `email` accepts the lossy level and strips private data; `print` and `full-quality` stay within the defaults plus lossless opt-ins (`OptimizeOptions::preset`) |
| Lossy | `--allow-lossy` | Flate photos → JPEG (line-art auto-declined), JPX → DCT, CMYK requant |
| Strips | `--strip-*` | accessibility, metadata (breaks PDF/A+UA), private data, hinting |
| Form flatten | `--flatten-forms` | burn widget appearances, drop form layer (declines unless value provably preserved) |

## Reading the tests

The suite is the best documentation of the invariants. Key groups:
- `tests/fixture_sweep.rs` — never larger, loadable and idempotent, for every
  committed PDF under every main option set
- `tests/hard_cases.rs` — valid PDFs an optimizer easily gets wrong (images
  also drawn by patterns or annotations, twins that are not duplicates,
  inherited names) and small files that ask for too much
- `panic_in_the_pipeline_returns_the_input` — the fail-safe boundary, with an
  injected panic
- `redeflate_is_never_larger_and_idempotent`, `mutated_cmyk_streams_never_
  corrupt_or_escape` — the two scary failure classes
- The `figure_metrics_separate_charts_from_photos_and_line_art` /
  `line_art_metrics_*` tests — the classifier calibration

## Fuzzing

`fuzz/` is a cargo-fuzz harness (campaigns run locally; CI only checks that
it compiles; how to seed and run it is in `fuzz/README.md`). Thirteen targets:

- Whole pipeline: `optimize` (defaults), `optimize_all` (every opt-in pass
  on), `optimize_nopack` (defaults with `--no-pack-object-streams`, so
  lopdf's classic writer runs on every input; also checks the trailer keys
  and the header version read back from the rewrite).
- Focused, through `picamatl::fuzz_api` (the `fuzzing` feature):
  `jpeghuff`, `type1`, `cff`, `cff_font`, `truetype`, `deflate`, `content`
  (the minifier's number lexer and re-plan, and the operator-span lexer of
  `src/formslim.rs`, checked for in-bounds, ordered spans that end in their
  operator), `lzw` (all four legacy decoders), `jbig2` (decode gate + encoder round
  trip) and `ccitt` (the strict G4 decoder, differential against the
  `fax`-based path, plus byte-aligned round trips).

The other three `[[bin]]`s in `fuzz/Cargo.toml` (`extract_seeds`,
`jbig2_seeds`, `xref_seeds`, under `fuzz/tools/`) build seed corpora; they
are not targets.

## Reproducing benchmarks

- `scripts/bench-full.sh` — five-lane matrix (lossless/lossy/kitchen/gs/
  gs-custom) over the corpus; prints per-file paragraphs. Its kitchen lane
  is the consolidated-table kitchen sink in the README (every opt-in flag,
  `--flatten-forms` and `--deflate-backend zopfli` included); its "lossy"
  lane is that minus `--strip-accessibility` and `--flatten-forms`.
- `scripts/bench-vs-gs.sh` — fixture vs Ghostscript.
- All three Ghostscript scripts source `scripts/require-gs.sh`, which stops
  unless `gs --version` is the pinned 10.08.1 (the version behind the README
  numbers; 10.07.1 gave different sizes with the same commands). Override on
  purpose with `PICAMATL_GS_VERSION=<version>`.
- `scripts/forms-vs-gs.sh` and `scripts/forms-verify.py` — the form
  fixtures and the filled dynamic XFA form, and the page-render comparison
  against the original.
- NASA TM-20210010291: input re-downloadable from
  [ntrs.nasa.gov](https://ntrs.nasa.gov/citations/20210010291). At
  `befc8c7` (2026-12-29): defaults → 5,258,758 B (31.3% of input, 68.7%
  saved); `--figure-dpi 0` → 4,297,941 B (25.6%); `--target-dpi 0` →
  15,587,907 B (92.8%, no image resampled). The commands and every other
  number are in `docs/hunts/docs-refresh-notes.md`.

## Maintenance notes

- Tests run on ubuntu-latest; macOS and Windows are build-verified by the
  release pipeline (`release.yml`). MSRV 1.88 (dependency-driven). Clippy `-D warnings`
  tracks latest stable (a new lint can break CI even on docs-only commits —
  see `9fec5e3`).
- `Cargo.lock` is committed: picamatl is also a binary crate with prebuilt
  release artifacts, so builds must be reproducible.
- mozjpeg (C) is the only native code; libjpeg-turbo compiled in. Build needs
  NASM. No native *runtime* deps.
- Dependencies all permissive (MIT/Apache/BSD/Zlib). AGPL is a hard no
  (jpegli-rs rejected 2026-08-25 for exactly this).
