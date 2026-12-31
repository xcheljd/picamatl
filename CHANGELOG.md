# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.13] - 2026-12-30

### Added

- `--text-dpi`, and `with_text_dpi` in the library: the target resolution for
  scanned pages of text.

### Changed

- **Small print in scans stays readable.** Scanned pages of text now keep 150
  DPI at JPEG quality 70. Before, they went down to 130 DPI at quality 78 by
  default, and to 110 DPI with `--preset email`. The default stays about as
  large; with `email`, such pages are about 50% larger than in 0.4.12.
  `--text-dpi 0` restores the old behaviour.

## [0.4.12] - 2026-12-29

### Added

- **`--preset email`, `print` and `full-quality`**, and
  `OptimizeOptions::preset` in the library: a set of options for one purpose.
  Options given explicitly win over the preset.

### Fixed

- **`--allow-lossy` could change the picture of some JPEG 2000 images**: those
  whose colour channels differ in size, or that do not start at the origin of
  their grid. They are now left alone, as are images that say they hold their
  own transparency.
- A chart kept at `--figure-dpi` could be taken down to `--target-dpi` when the
  output was optimized again.

### Changed

- **Charts and diagrams stay sharper by default.** `--figure-dpi` is now 195
  instead of off, because small lettering was hard to read at 130 DPI. Files
  with such images get larger: 5.26 MB instead of 4.30 MB for a report full of
  charts, half a percent more over 32 real files. `--figure-dpi 0` restores the
  old behaviour.
- The documentation now says that rewriting removes the fast web view layout
  (linearization). The behaviour has not changed.

## [0.4.11] - 2026-12-29

### Added

- **`--json`** prints one JSON object per input to stdout: sizes, time, broken
  signatures, and why a file was left alone.
- **`--time-limit SECONDS`** and `OptimizeOptions::with_time_limit`: give up on
  a file after about that long and return it unchanged. Off by default.
- `OptimizeReport::unchanged` says in the library why a file was left alone, as
  the new `UnchangedReason`. The note the CLI prints for an unchanged file now names
  it too, instead of always saying that no reduction is possible.

### Fixed

- Fonts and images used by the icon of a form button (`/MK`) keep what the
  icon needs. Before, only the button's present appearance counted.
- The font a form field names for typing (`/DA`) is no longer subset when only
  the field's present appearance lists it. In some viewers, text typed later
  showed empty boxes.
- `--convert-type1` leaves fonts with two sets of subroutines alone; some of
  their glyphs came out empty.
- Two fonts are no longer merged when one spells out a standard glyph name and
  they disagree about that glyph: the wrong letter was drawn.
- Many pages sharing one very long resource dictionary took time in proportion
  to pages times entries: a 1.8 MB file needed a minute, now under a second.

### Changed

- Files whose only possible gain is merging Type 1C fonts are now optimized.

## [0.4.10] - 2026-12-28

### Changed

- **No input is overwritten without `--force`.** `--suffix` could replace
  another PDF in the folder, `a.pdf` and `a.PDF` were written to one output,
  and `./a.pdf` got past the check for `a.pdf`. Such files are now reported
  and skipped, and the exit code is 1. A second run of a `--suffix` batch over
  the same folder is such a case; use `--output-dir`.
- Files with many objects take longer, by 15% on the largest test file: object
  streams are now read once to count them before the document is loaded.
- Release downloads carry a signed build attestation
  (`gh attestation verify <file> --repo xcheljd/picamatl`), and the tests run
  on the tagged commit before anything is published.

### Fixed

- **A page could come out blank.** The data of a stream without a usable
  `/Length` was not loaded, and the rewrite made that final. Such files now
  come back unchanged.
- **`--strip-metadata` and `--strip-private-data` did nothing when nothing
  else in the file could be improved.** They now count as work of their own,
  and also reach `/Metadata` and `/PieceInfo` in nested dictionaries. A run
  that cannot make the file smaller still returns the input, and now says that
  nothing was stripped.
- `--strip-accessibility` kept the structure tree, alternate texts included,
  when a bookmark or link pointed into it.
- **Small crafted files could use gigabytes of memory or run for minutes**: by
  many fonts sharing one large stream, overlapping character maps, object
  streams with unusual filters, index entries in a damaged file (new in
  0.4.9), long chains of duplicate objects and long shared lists; also with
  `--strip-hinting` and `--convert-type1`.
- A page listed twice in the page tree could replace another page.
- Fonts in the `/DR` of a single form field, and fonts of files with page
  templates, are no longer subset: text typed or shown later needs the letters.
- An update that was not completely saved is also left alone when its data
  contains the word `startxref`.
- `--suffix "-small"`, the documented spelling, was rejected. A closed or full
  stderr stopped a batch. File names over about 224 bytes failed. An output
  that is a pipe or device is written to instead of replaced.
- The documentation overstated two things: decode-back checks often use the
  decoder of the same library, and a thread pool does not limit the calls that
  run at once.

## [0.4.9] - 2026-12-27

### Added

- **An embedding guide** (`docs/EMBEDDING.md`, with `examples/embed.rs`):
  memory, threads, async servers, time limits, and what the fail-safe cannot
  catch.

### Changed

- **More damaged files are optimized**: files whose index is damaged, but that
  hold every object exactly once. This now includes files with object streams,
  files prepared for fast web view, and files with a cross-reference stream.
  Of 32 public PDFs damaged in three ways, 16 are now optimized, up from 4 to
  6. Files with real edits still come back unchanged.
- The README and the API documentation no longer call the defaults lossless:
  they may resample over-resolved images and re-encode JPEGs. The behaviour
  has not changed.

### Fixed

- **A file whose last update was not completely saved is left alone.** It opens
  as it was before the update, and a rewrite dropped the rest, which some
  readers can recover.

## [0.4.8] - 2026-12-27

### Changed

- **Damaged files that hold a single version are optimized again.** Since
  0.4.6 every file whose cross-reference data had to be rebuilt came back
  unchanged. Files with one classic trailer and no sign of an earlier version
  of any object are now optimized; other rebuilt files still come back
  unchanged.

### Fixed

- **`--flatten-forms` could drop XFA data that no field shows**: text beside a
  child element, attributes, repeated rows, data in an unusual packet or
  behind an indirect filter, and dynamic forms not marked as such. These forms
  are now kept.
- **A signed field missing from the form's field list** gave no warning, and
  `--flatten-forms` removed it.
- **Files that are only partly encrypted are left alone.** Text that viewers
  showed as blank became visible.
- A second run could still shave a few bytes off a subset font. The first run
  now finishes the job.

## [0.4.7] - 2026-12-26

### Changed

- **lopdf 0.48**, which holds real numbers at double precision. picamatl's own
  pass for putting rounded numbers back is gone, and with it the cases it had
  to give up on. Large files with many objects need less memory (IRS 1040
  instructions: 484 to 206 MB). A number written `.155` may come out as
  `0.155`.

### Fixed

- **A file of a few hundred bytes could exhaust memory** by naming one object
  stream in thousands of cross-reference entries.

## [0.4.6] - 2026-12-26

### Changed

- **Large page content needs far less memory.** Content streams are read one
  operation at a time instead of being held as parsed objects. A crafted
  36 KB file that took 2.2 GB now takes 160 MB; output is unchanged. The
  number of tokens object streams may hold now scales with the file size.
- **Files whose cross-reference data had to be rebuilt are returned
  unchanged.** Rebuilding cannot tell which copy of an object is current.

### Fixed

- **An edit saved into a damaged PDF could be undone.** When the
  cross-reference data was unusable, or an updated object could not be read,
  the output could show the version from before the edit.
- **More pages that could come out looking different** under default options:
  - An image also drawn by a Type 3 glyph, soft-mask group or annotation that
    has no `/Resources` of its own was sized without that use. So was an
    image used both as a soft mask and as a picture.
  - A soft mask with other dimensions than its image but as many pixels was
    scrambled.
  - A JPEG holding palette indices was resampled as if they were colours.
  - An object that is only a reference to another one could vanish in some
    readers. Such files are returned unchanged.
  - Large coordinates (`-4500000.25`) were rounded to a whole number. They
    keep their exact text, as smaller ones already did, and numbers past the
    32-bit range no longer come out as `inf`.
- **`--collapse-gray-images` skips images whose soft mask has a `/Matte`**,
  a colour the conversion made wrong.
- **`--flatten-forms` keeps the form when a field's value is not visible**: a
  text field showing only its background, or a button not showing the state
  its value names. Flattening used to delete the value.
- **JPEG and JPEG 2000 images can no longer exhaust memory through their
  headers.** Small files could hide a JPEG's true cost behind a stray byte, a
  partial scan or a soft mask, or make the JPEG 2000 decoder (`--allow-lossy`
  only) ask for hundreds of gigabytes. Progressive JPEGs above about 89
  megapixels in colour are now left alone as well.
- **Large content that a small file uses many times** (one page listing it
  200 times, or thousands of pages, form fields or glyphs sharing it) no
  longer exhausts memory or runs for minutes: it is read once, or within a
  total limit.
- **A colour or gray JPEG that is cut off is left alone.** The missing part was
  filled with gray and saved as if it were the picture.

## [0.4.5] - 2026-12-26

### Added

- **`--jbig2-bitonal-images` / `--no-jbig2-bitonal-images`** (library:
  `OptimizeOptions::jbig2_bitonal_images`, `with_jbig2_bitonal_images`),
  on by default: the lossless JBIG2 re-store of CCITT images described
  under Changed. `--no-jbig2-bitonal-images` keeps CCITT images as stored.
- A `fuzzing` Cargo feature that exposes internal decoders to the
  in-repository cargo-fuzz harness (`fuzz/`). It is not a public API and
  nothing outside `fuzz/` should enable it.

No CLI flag or library item was removed.

### Fixed

- **Pages that could come out looking different.** Each of these changed a
  page under default options. All but the inherited-name case are in the
  released 0.4.4 as well.
  - An image drawn small on a page and larger somewhere else (a tiling
    pattern, an annotation, a form that could not be read) was downsampled
    to the small use. So was one on a page with a `/UserUnit`. An image is
    now resized only when every use of it was measured.
  - Duplicate removal compared a rendering of each object in which all
    non-UTF-8 bytes look alike, so two different colour palettes could be
    merged. It now compares the exact bytes. It also no longer merges
    layers, structure elements, annotations or form fields that happen to
    be identical. (The IRS 1040 instructions had 1,113 structure elements
    merged this way.) Keeping them costs 8,699 bytes over the 32-file test
    set, 0.01%.
  - Font subsetting did not look inside soft masks, and dropped glyphs used
    only there.
  - A reference to an object that does not exist could end up naming an
    unrelated one after renumbering. It is now written as `null`, which is
    what it means. A file with an object that is in use but unreadable is
    returned unchanged, because a rewrite would lose the object.
  - JPEGs whose colours depend on `/DecodeParms /ColorTransform` are no
    longer re-encoded.
  - The new removal of invisible forms could drop a name that a nested form
    without its own `/Resources` still used.
- **`--flatten-forms` declines widgets that page content cannot express**:
  ones that are not printed, do not zoom, or do not turn with the page.
- **Small crafted files can no longer exhaust memory or run for minutes.**
  Files between 787 bytes and 221 KB made picamatl abort, use up to 5 GB, or
  run past a minute. Content and object streams are now counted in tokens
  before they are parsed, repeated walks are bounded by the bytes they
  process, and JPEGs are priced by their scans and coefficient storage.
  Images are planned within a memory budget.
- **`--force` keeps the file's permissions**, and a symlink stays a symlink.
  The temporary file next to the output has an unpredictable name and is
  never opened if something is already there.
- **Encrypted PDFs stay encrypted.** A PDF encrypted with an empty user
  password (permissions-only encryption: it opens without a password, but
  copying, changing or printing may be restricted) came out of picamatl
  **unencrypted**: lopdf decrypts such a file while loading it, and the
  plain save wrote the result in the clear, so the permissions were gone.
  Every earlier version did this, the released 0.4.4 included (checked
  against qpdf-encrypted RC4-40, RC4-128, AES-128 and AES-256 files:
  "Encrypted: no" after optimization). `corpus/adobe-spec.pdf` (RC4,
  40-bit, copying and changes not allowed) was one of them. The output is
  now encrypted with the input's own `/Encrypt` dictionary and file key:
  same algorithm, key length, revision, permissions, owner and user
  entries, `/EncryptMetadata` and `/ID`, so it opens and is restricted
  exactly as the input was. Covered: the standard security handler with
  RC4 (40 to 128 bits, revisions 2 and 3), revision 4 with one RC4 or
  AES-128 crypt filter, and revision 6 (AES-256). Object streams are kept,
  except that the document catalog is written outside them: Apple's PDF
  viewer (iPhone, iPad) shows blank pages for an encrypted file whose
  catalog is inside one, and the errata to ISO 32000-2:2020 (7.5.7) forbid
  it.
  Before it is returned the output is decrypted again and must match
  object for object; anything else, any other encryption variant, and a
  document whose `/EncryptMetadata false` leaves page-level XMP in a form
  picamatl cannot decrypt correctly come back unchanged, never
  unencrypted. A file that needs a user password to open is returned
  unchanged, as before. The cost is the encryption itself plus the
  separate catalog: 373 bytes on adobe-spec (6,860,106 -> 6,860,479 bytes
  on defaults), 16 to 32 bytes per string and stream under AES. AES output is not byte-reproducible
  across runs (lopdf draws a random IV per string and stream); a second
  pass over an output still returns it unchanged.
- **PDF/A-1 files stay valid PDF/A-1.** ISO 19005-1 forbids cross-reference
  streams (6.1.4) and a filtered catalog `/Metadata` stream (6.7.2). The
  default output packed objects into object streams behind an xref stream
  and deflated the catalog XMP, so a file that passed veraPDF's PDF/A-1b
  profile before optimization failed it after (three USGS scans). When the
  catalog XMP claims PDF/A part 1 and the run keeps it (no
  `--strip-metadata`), the output now uses a classic xref table with no
  object streams, and the catalog XMP keeps the exact bytes it arrived
  with. All three scans now pass. The cost is 142,242 bytes over those
  three files (0.5% of their output); they still shrink by 0.2% to 29.8%
  (7,529 to 7,416,115 bytes each). PDF/A-2 and PDF/A-3 files, files
  with no claim, and `--strip-metadata` runs are unchanged. As always, a
  rewrite that would not be smaller than the input returns the input
  unchanged.
- **`--strip-metadata` runs on PDF/A files are idempotent.** Each pass
  checked for a PDF/A claim on its own, and the passes that run before the
  metadata strip still saw it. So on a PDF/A file the content-stream
  minifier declined on the first run, and so did the font, form-flattening
  and hint passes. A second run over that output found no claim and did the
  work, so it came out smaller (five PDF/A scans, 26 to 9,490 bytes). The
  decision is now made once per run, from the claim the output will carry.
  With `--strip-metadata` no claim survives, so those passes run on the
  first run. Without it, PDF/A files are treated exactly as before.
- **A classic trailer no longer carries the input's xref-stream keys.**
  Some producers end a file in a classic xref table whose trailer still
  lists `/Type /XRef`, `/W` and `/Index` (the PDF 1.7 specification file
  does). With `--no-pack-object-streams` the output kept those three keys,
  describing a cross-reference stream it does not contain; only PDF/A-1
  output dropped them. Every classic trailer now drops them. The generic
  stream keys `/F`, `/FFilter`, `/FDecodeParms` and `/DL` are dropped from
  every trailer too: an input whose xref stream carried them passed them on
  to the output's xref stream, where `/F` would point a reader at an
  external file. No tested reader (libqpdf, Ghostscript, poppler, pypdf)
  complained about either; output with packing on (the default) is
  unchanged on the test corpus.
- **The `%PDF-` header now covers every feature the output uses.** It was
  raised only for object and xref streams (PDF 1.5) and for JBIG2 images
  (PDF 1.4). With `--no-jbig2-bitonal-images --no-pack-object-streams`, two
  PDF 1.1 patent scans came out still saying 1.1 while carrying 60 and 34
  deflated streams (`FlateDecode` is PDF 1.2). The header is now set in one
  place when the file is written: the higher of the input's header and the
  minimum version of every filter, embedded font format and
  cross-reference form in the output (ISO 32000-1 Tables 6, 122, 126 and
  127; sections 7.5.7 and 7.5.8). It is never lowered, and the catalog
  `/Version` is untouched. On the 32-file test set, across eight option
  lanes, only those two outputs change, by their header digit alone (same
  size); everything else is byte-identical.
- **Font subsetting now tracks the text font through `q`/`Q`.** The font is
  part of the graphics state, so text shown after a `Q` is drawn in the font
  that was current at the matching `q`. The glyph walk credited it to the
  last `Tf` instead, and subsetting could drop glyphs the restored font
  really draws.
- **Signature detection and form flattening walk each field node once.** A
  field tree that reaches one node through many paths (`/Kids [A A]` at
  every level) was walked once per path — 2^32 visits from 33 small objects —
  and signature detection runs on every input. Flattening declines such a
  tree.
- **The glyph walk and the image-placement walk each have a total budget.**
  Both re-walk a form per use (the glyph walk when the form inherits its
  font, the placement walk because the drawn size depends on each draw), so
  a short chain of forms each drawing the next one several times demanded
  billions of walks; depth caps bound depth, not width. Past the budget the
  glyph walk gives up and no font is touched; the placement walk discards
  its map and every image is left alone.
- **The JPEG Huffman pass declines frames whose header declares an absurd
  size** before sizing any per-block state from it. A 30-byte progressive
  header declaring 65535 × 65535 made it allocate about 2 GB; under a memory
  limit that aborts the process, which the fail-safe cannot catch.
- **TrueType table parsing bounds the bytes it copies by the font's size**,
  so a table directory that names one range 65535 times no longer copies it
  65535 times.
- **The lossless JPEG table rewrite runs under a 1 GiB memory budget.**
  Every JPEG was re-tabled at once, each needing up to ~72× its size, so a
  32 MB PDF of eight photos peaked at 2.2 GB. JPEGs now run in parallel
  batches that fit the budget (877 MiB peak on the same file, output
  byte-identical). Nothing is skipped: a JPEG too large for the budget on
  its own runs by itself.
- **Type1 → CFF conversion no longer copies a subroutine on every call.**
  `callsubr` cloned the whole subroutine each time, so a large subroutine
  that returns immediately, called up to the per-glyph token budget, meant
  hundreds of GB of copying for one glyph (`--convert-type1` only).
- **`--collapse-gray-images` skips zero-width or zero-height images.** A
  zero-width RGB image with an empty Flate stream passed every length check
  and then made the PNG filter panic on zero-byte rows; the fail-safe
  caught it, but returned the whole document unoptimized.
- **Form flattening reads an orphan widget's inherited value.** A widget no
  `/Fields` entry reaches was checked only for its own `/V`; a value
  inherited from an equally unreachable `/Parent` (a malformed tree) was
  dropped with the widget instead of declining.
- **Hint stripping zeroes `maxSizeOfInstructions`**, not the adjacent
  `maxStackElements`, in `maxp`.
- **Form flattening declines a page whose `/XObject` resources already use
  the `AmXf` burn-name prefix**, instead of overwriting the entry.
- Glyph-name interning in the Type1 → CFF converter and the Type1C merge is
  hashed rather than a linear search per glyph (quadratic in the glyph count
  of an untrusted font).
- The line-art classifier's documented edge threshold (8%) matches the code;
  its metrics function also declines a pixel buffer shorter than its stated
  dimensions instead of indexing past it (callers already size buffers
  exactly; defensive).
- **Unmasked JPEG downsampling now verifies its output by decoding it back**,
  like every other re-encode path (ARCHITECTURE.md invariant 5). The
  unverified copy of the routine is removed; the masked path's verified one
  now serves both.
- **Bounded page-content inflate in the image-placement walk.** A page
  whose content stream inflated past the 128 MiB budget was decompressed
  without limit; it is now skipped (its images are left untouched), so a
  small crafted file can no longer exhaust memory there.
- **The decoded-payload dedup no longer holds every decoded stream in
  memory at once.** It buckets by length + hash and re-inflates only
  candidate duplicates for a byte-for-byte comparison before merging.
- **`--force` writes atomically**: the output goes to a sibling temporary
  file that is synced and renamed over the input, so a crash, full disk or
  kill mid-write can no longer leave the input truncated.
- **Signature detection** now reports a merged field/widget signature
  dictionary stored directly (not by reference) in `/Fields` or `/Kids`.
- `--help` no longer claims the CLI expands quoted glob patterns; it never
  did (shell globs still work as usual).
- **The same first-pass font fix now covers CID (Type0) subsetting and
  Type1 → Type1C conversion.** Both planned per font or per descriptor, so a
  program the stream dedup had merged from byte-identical copies was
  declined and only handled on a second run. They now plan per program,
  like simple TrueType. The CID size guard also counts an old
  `/CIDToGIDMap` stream as freed only when nothing outside the rewrite
  still references it, and counts a shared one once.
- **A second pass could shrink a file further** when a document embedded
  the same simple TrueType font program more than once (one copy per page
  or section, as some producers write). The stream dedup merged the copies
  before font subsetting, the subsetter then declined a program shared by
  several font dictionaries, and a later dedup merged those dictionaries —
  so only the *next* run subset the font. Simple TrueType fonts are now
  planned per font program: when every font dictionary and descriptor that
  references the program is one whose usage was attributed, their glyph
  sets union into one subset on the first pass. Measured on
  `corpus-expanded/arxiv-gpt4.pdf`: the first pass now lands where the
  second used to (defaults 2,001,418 → 2,001,370 B; with every lossy and
  strip flag on, 874,428 → 870,171 B) and a second pass is byte-stable.
  Every other corpus file's output is byte-identical to before the fix.

### Changed

- **The JBIG2 search is about twice as fast** on scanned documents, with
  byte-identical output: it reads whole rows and tries the candidates in
  parallel.
- **Encrypted files need less memory**: the PDF 1.7 specification peaked near
  850 MB and now peaks near 600 MB.
- **Invisible transparency-group paints are removed, and Form XObject dicts
  are slimmer.** A Form XObject that is a transparency group and is painted
  while the fill alpha constant (`/ca`) is exactly 0 cannot change a pixel:
  the group is composited as one object at that alpha (ISO 32000-1 11.6.6),
  and a source alpha of 0 leaves the backdrop's colour and alpha as they
  were (11.3.3). picamatl now deletes such a `Do`, and the form itself once
  nothing else names it. It declines whenever that argument might not hold:
  any knockout group in the document, a Type 3 glyph that invokes an
  XObject, a non-Normal blend mode or a soft mask at the `Do`, a form that
  holds anything besides paths, colours and graphics state (text, marked
  content, images, nested XObjects, shadings), a `Do` inside marked content
  with an `/MCID`, or a `/ca` literal that only rounds to 0. Separately,
  `/Matrix [1 0 0 1 0 0]` and `/FormType 1` (both the spec default, Table
  95) are dropped from form dicts, and byte-identical direct `/Resources`
  dicts of forms are stored once. Form stream dicts cannot live in an
  object stream, so each key or copy cost its full text. Encrypted, signed
  and PDF/A-claiming documents are left exactly as before. On the 32-file
  test set (17 corpus PDFs and 15 scans) default outputs shrink by
  557,594 B (0.58%) and all-options outputs by 557,651 B: arxiv-attention,
  whose attention heat maps paint 2,167 of their 2,555 cells at alpha 0,
  by 554,531 B (1.47 MB to 914 KB, -37.8%; all options 984 KB to 430 KB,
  -56.3%), arxiv-gpt4 by 2,761 B, four more files by 44 to 112 B. Every
  page of the six changed files renders pixel-identical to main's output
  in poppler, PDFium and Ghostscript at 100 and 300 dpi, and with
  downsampling off (`--target-dpi 0`) pixel-identical to the original;
  extracted text is unchanged. Inlining forms into the page was measured
  and rejected: PDFium clips a form to its bounding box differently from an
  inline clip path, so the pixels move (docs/hunts/form-overhead-notes.md).
- **CCITT scans are re-stored as lossless JBIG2.** In a file picamatl
  rewrites, every CCITT image (G3 or G4) that decodes strictly is coded
  again as one JBIG2 generic region by picamatl's own encoder (the ITU-T
  T.88 MQ arithmetic coder, no new dependency). It tries all four templates
  with and without typical prediction, plus three moved adaptive pixels,
  and ships the smallest stream that is strictly smaller than the stored one
  and decodes back to exactly the same samples. `/Decode`, `/ColorSpace`,
  `/ImageMask` and masks are untouched; `/DecodeParms` is dropped. On by
  default; `--no-jbig2-bitonal-images` (library:
  `with_jbig2_bitonal_images(false)`) keeps CCITT for readers without JBIG2
  support. Encrypted documents are declined, existing JBIG2 images are
  never touched, and a pre-1.4 header is raised to 1.4. Documents claiming
  PDF/A are re-stored too (of the other PDF/A-gated passes, only the
  page-content re-deflate below runs on them): PDF/A-1 and PDF/A-2 both
  allow JBIG2Decode, and the veraPDF
  validator finds no new failed rule on the rewritten PDF/A scans; on
  usgs-bul1000 (PDF/A-1b) that is a further 1,001,008 B (23.7% of its
  default output). Before that exemption, over the 17-file corpus and 15
  scans, default outputs shrank by 16,459,255 B (14.3%), all on nine
  scans: us10522188 by 5,470,937 B (74.7%), us20120251502 and us10174323
  by about 3.2 MB each (48%), nasa-tn-d162, gao-104000, fbi-custodial,
  naca-19930081614, us6811268 and gao-077234 by 243,672 to 1,343,318 B
  (14.5% to 41.6%). Scans take longer
  to optimize: each image is encoded up to 14 times, though a candidate
  stops as soon as its finished bytes show it can no longer be strictly
  smaller than the stored stream or the best so far (same pick as the full
  search; a 16384 × 16384 blank CCITT image went from 15.9 s to 3.0 s).
  The bitonal pass also reads `/DecodeParms` given as a one-element array
  or as a reference.
- **Byte-aligned CCITT G4 images reach the JBIG2 re-store.** G4 streams
  stored with `/EncodedByteAlign true` (fill bits before every coding line)
  were skipped, because the `fax` crate's decoder cannot skip fill bits.
  picamatl now decodes them with its own strict T.6 decoder (`src/ccitt.rs`,
  using only `fax`'s code tables): the fill bits must be zero, the stream
  must code exactly `/Height` lines followed by a byte-aligned EOFB with
  nothing after it, and every coding step must move right along the line
  (no uncompressed mode, no backward or zero-length steps); anything else
  leaves the image untouched. The decoded samples
  then go through the existing JBIG2 (and opt-in G4) candidates unchanged.
  Over the 17-file corpus and 15 scans only two files hold such images:
  usgs-bul1100 (PDF/A-1b, 120 page scans) shrinks by a further
  1,554,770 B (23.7% of its default output) and still passes veraPDF's
  PDF/A-1b profile; adobe-spec (four masks) by 61,613 B. Every other file's
  output is byte-identical. Byte-aligned `/K >= 0` (G3) streams are still
  skipped; none occur in those files.
- **Page content in PDF/A files is re-deflated.** The final re-deflate
  skipped every stream of a file claiming PDF/A. It now re-deflates the
  page content streams of such a file (the streams a page names in
  `/Contents`) at the configured level, keeping a new payload only when it
  is strictly smaller and inflates back to the same bytes. The decoded
  content, `/Filter` and `/DecodeParms` do not change, and every PDF/A part
  allows Flate. Every other stream of a PDF/A file keeps its stored bytes,
  and the content minifier still skips these files, because re-spelling a
  real such as `1.0` as the integer `1` could push a PDF/A-2 value past the
  integer limit. The five PDF/A scans still pass veraPDF (PDF/A-1b or
  PDF/A-2b, as each claims). Over the 17-file corpus and 15 scans, default
  outputs shrink by 168,601 B: usgs-pp150 by 125,823 B (0.7%), usgs-bul1100
  by 23,794 B (0.5%), usgs-pp250 by 14,314 B and usgs-bul1000 by 4,670 B
  (0.1% each). nbs-circ539v1 is still returned unchanged on defaults: a
  re-deflate alone never makes picamatl rewrite a file. With every option
  except `--strip-metadata` it shrinks by a further 11,525 B (180,126 B in
  total). Every other file's output is byte-identical, and with
  `--strip-metadata`, which removes the claim, nothing changes.
- **Flate images get the best PNG row filter.** In a file picamatl
  rewrites, every 8-bit `/FlateDecode` image and soft mask is decoded to its
  samples and stored again under plain rows or the best of the four uniform
  PNG filters (Sub, Up, Average, Paeth), when that is strictly smaller than
  what was stored, counting the `/DecodeParms` the filter needs. Lossless:
  the samples are decoded back and compared, and `/Decode`, masks and every
  other image key are untouched. It runs after the image passes, so it never
  changes which images are downsampled. Images the downsample passes re-encode
  get the same treatment. Over the 17-file corpus and 15 scans, default
  outputs shrink by 164,916 B: wiki-pdf by 73,769 B (7.0%), nasa by 64,268
  B, arxiv-gpt4, irs-w2, arxiv-diffusion and adobe-spec by 840 to 11,221 B.
  Every page renders identically at 150 dpi and every other output is
  byte-identical. With `--deflate-backend zopfli` the filter is chosen with
  zlib, then the new and the stored rows are both zopflied and the smaller
  is kept, so that lane is never larger than before; it saves 10,957 B on
  the full-options lane, where most such images become JPEGs. Default runs
  on image-heavy files take longer (nasa 0.66 s to 1.15 s).
- **Streams stored with legacy filters are re-stored as Flate.**
  `/LZWDecode` (common in Acrobat Capture-era scans), `/ASCII85Decode`,
  `/ASCIIHexDecode` and `/RunLengthDecode` streams, and chains of them that
  may end in Flate, are decoded and stored again as one `/FlateDecode`
  stream when that is strictly smaller, dictionary text included. Lossless:
  every candidate is inflated back and compared with the decoded bytes,
  and a predictor in `/DecodeParms` carries over unchanged. The decoders are
  strict and capped — a malformed stream, an LZW table that overflows
  without a clear code, or output past the 128 MiB cap leaves the stream as
  it was. Images are re-stored only after the image passes have run, so an
  LZW image is never newly downsampled. Encrypted and PDF/A-declared
  documents are left alone, unless `--strip-metadata` drops the PDF/A
  claim. Over 15 public scans, default outputs shrink by 391,551 B in
  total: gao-104000, which picamatl used to return unchanged, goes from
  5.28 MB to 4.89 MB (7.3%), and fbi-custodial saves 4,987 B; every other
  scan's default output is byte-identical. The 17-file corpus has no LZW;
  its only change is cmyk-jpeg, whose two ASCII85+Flate streams lose their
  text layer (226 B), and every other corpus output is byte-identical.
- **Over-resolution palette (`/Indexed`) images with a soft mask are
  downsampled.** They were left at full size, because the Flate downsample
  cannot resample palette indices. The palette is now expanded into its
  base color space first (DeviceGray, DeviceRGB, or ICCBased with one or
  three components — the expansion is exact for these), the pixels are
  resampled with the base and its `/SMask` as one unit, and the base ships
  either re-indexed into its own palette (only when every resampled pixel is
  exactly a palette color) or in the base color space, whichever is smaller;
  with `--allow-lossy`, a JPEG competes too. Indices are never interpolated,
  every candidate is decoded back before it ships, and the pair is still
  replaced only when it saves at least 5%. Other base spaces, a `/Decode`
  array, or a `/Matte` mask leave the pair untouched, as before. Text drawn
  as an image — one flat color whose letter shapes live in a hard-edged
  mask, like the nist-ssdf appendix headings and the nist-sp800-63b section
  numbers — also stays at full resolution, so it stays as crisp as the real
  text around it. Over the 17-file corpus, default outputs shrink by
  77,538 B (all in nasa, 1.7%), and by 74,913 B with every lossy and strip
  flag on; every other file's output is byte-identical. The
  `--figure-dpi` classifier now reads these images through their palette
  as well.
- **The cross-reference stream is written with a PNG Up predictor** when
  that makes the file smaller (`/DecodeParms<</Columns <W sum>/Predictor
  12>>`). Consecutive xref rows differ only in their low bytes, so filtering
  each row against the one above turns the table into long zero runs. Both
  encodings are built and decoded back; the predicted one ships only when
  the whole patched file is strictly smaller than the plain-deflate one, so
  no output grows. Lossless — only the table's encoding changes. Over the
  17-file corpus, default outputs shrink by 467,633 B in total (1.76%;
  irs-1040gi 5.71%, adobe-spec 3.40%); with `--deflate-backend zopfli`,
  which already finds most of that redundancy, by 19,017 B.
- **lopdf 0.44 → 0.47.** Upstream's three releases are mostly parser
  robustness for malformed and hostile files (crash fixes, cross-reference
  reconstruction, more stream filters, bounded decompression), plus faster
  parsing. Both upstream bugs picamatl works around are still present in 0.47
  (`Object::Real` stored as `f32`; the object-stream index written as `u16`),
  so the real-literal restoration pass and the 65,535-objects-per-stream cap
  stay. Two tests pinned old lopdf behavior and were updated: a canary for
  lopdf's `d0`/`d1` tokenizing (now correct upstream), and a forms fixture
  whose appearance stream is now built from integers so it stays in compact
  form under lopdf's new whole-number real printing.
- **Documentation re-measured.** Every benchmark table and measured number
  in the README was re-run, last on 2026-12-26 at `aecd742`
  with Ghostscript 10.08.1 (they dated from 0.4.0). Claims the code had outgrown
  are corrected: CCITT scans are now re-stored as lossless JBIG2 by
  default, so the README no longer says picamatl leaves JBIG2 alone in both
  directions, and `docs/ARCHITECTURE.md` lists exactly which passes run on
  PDF/A-labelled files. Notes and commands: `docs/hunts/docs-refresh-notes.md`.

## [0.4.4] - 2026-09-08

### Changed

- **Internal restructuring: `src/lib.rs` split from ~12,300 lines into five
  cohesive modules** (`signatures`, `cmyk`, `serialize`, `classify`,
  `deflate`), leaving the plan/apply pipeline intact in `lib.rs`. No public
  API or behavior change; `picamatl::SignatureInfo` / `SignatureKind` paths
  unchanged.
- Documentation repairs: seven fused doc-comments reattached to their own
  functions (including `try_optimize`'s block, which had been sitting on a
  type alias), a stale cross-reference fixed, and an orphaned duplicate line
  removed.

## [0.4.3] - 2026-09-07

### Changed

- Packaging and documentation polish only; no behavior change. The crates.io
  `description` and `categories` are rewritten (the binary now advertises
  itself as a CLI, and `command-line-utilities` is claimed), and an `exclude`
  list keeps development scaffolding — hunt scripts, hunt notes, spike
  examples, corpus manifests — out of the published tarball.
- Documentation corrections: the architecture doc's encoding-table provenance
  (ISO 32000-1 Annex D + Adobe AGL, never Ghostscript), the README scope
  section brought current with shipped features, the quick-start transcript
  matched to the real CLI output, and the changelog tail backfilled.
- CLI fixes: the multi-input error message's corrupted whitespace, and a
  single failed input no longer prints a meaningless second error line.
- The dependency lockfile no longer pins a yanked crate.

## [0.4.2] - 2026-09-02

### Added

- **Signature detection and warning.** A signed PDF's `/ByteRange` digest is
  invalidated by any re-serialization, and until now nothing at runtime said
  so. Picamatl now detects the signatures a run would invalidate and the CLI
  prints one stderr warning naming each of them and its object number.
  Detection covers:
  - the `/AcroForm` field tree, walked recursively through `/Kids` with
    `/FT` and `/V` inherited (ISO 32000-1 12.7.3.1: only leaf nodes must
    carry `/FT`), depth-guarded against cyclic `/Kids`;
  - merged field/widget nodes that carry `/ByteRange` themselves;
  - the catalog's `/Perms` `/UR3` (Reader-extended usage rights — the
    Reader-extended IRS form profile) and `/DocMDP` (certification) entries,
    whose values *are* the signature dictionaries per Table 258.

  Every reference along the way is resolved: `/AcroForm`, `/Fields`, `/FT`,
  `/V`, `/Kids`, `/Perms` and the `/Perms` entries may each be indirect.
  Findings are deduplicated by object id, so one signature reached through
  both `/AcroForm` and `/Perms` is reported once. An unsigned placeholder
  field — no `/V`, or a `/V` that is not a signature dictionary — is
  deliberately *not* reported: there is no digest to invalidate.

  New `--on-signature warn|silence` flag
  (`OptimizeOptions::on_signature`, `SignatureHandling::Warn` default /
  `Silence` for pre-filtering pipelines). `Silence` skips the walk entirely
  and costs nothing.

- **`optimize_with_report`**, returning `(Vec<u8>, OptimizeReport)` — the
  same bytes `optimize_with_options` returns, plus the `SignatureInfo`
  findings and whether the run rewrote the document or handed the input
  back. The library performs no I/O of its own: the `picamatl` binary owns
  the warning text. New public items: `OptimizeReport`, `SignatureInfo`,
  `SignatureKind`.

### Changed

- README signature paragraph updated to describe the runtime warning.
- `SignatureHandling` is now `#[non_exhaustive]`, matching
  `OptimizeOptions`, so a future variant is not a breaking change.
- The signature warning is emitted only when picamatl actually returned a
  rewritten document. A declined or non-shrinking run hands back the input
  byte for byte, invalidates nothing, and now says nothing — it used to
  print the warning and "wrote a byte-for-byte copy" on the same run.

## [0.4.1] - 2026-08-27

### Added

- **Batch output options.** `<INPUT>` now accepts a directory (its
  non-recursive `*.pdf` entries, sorted) in addition to a single path. Two new
  flags control where outputs go: `--output-dir <DIR>` (same file names, into
  one folder; created on demand) and `--suffix <SUFFIX>` (rename the stem, e.g.
  `report.pdf` → `report-min.pdf`, beside the input unless `--output-dir` is
  also given; combinable). Inputs are never consumed or overwritten by the
  batch forms. Batch semantics: one failing file does not lose the rest, but
  the run exits nonzero with a `N of M input(s) failed` summary.
- **First crates.io release** — `cargo install picamatl` (package 2.6 MiB
  after untracking 24 benchmark-output PDFs that predated the corpus
  ignore rule).

### Changed

- **Renamed `amatl` → `picamatl`** — every release through 0.4.0 built as
  `amatl`; the crates.io name was taken, and *pica-* (tiny) sharpens what the
  tool does to āmatl (fig-bark codex paper) anyway. Crate, binary, library
  and repository all move together. There is no `amatl` on crates.io, so no
  upgrade path is broken.
- README install section now shows only real channels.

## [0.4.0] - 2026-08-26

The "compression hunt" release: ~96 commits since 0.3.1, a wave of new
opt-in passes, several default-on behavioral changes, and a large correctness
sweep. README's "Measured results" and `docs/ARCHITECTURE.md` document the
pipeline in full.

### Added

- **`--figure-dpi <DPI>`** (opt-in quality knob, default off). A cheap
  pixel-statistic heuristic (background ∈ [0.25, 0.75) && edges ≥ 0.10, at
  full resolution across RGB/CMYK/Flate decode routes) classifies chart/
  diagram images carrying rendered text, and gives them this higher target DPI
  instead of `--target-dpi` — so zooming into figures stays legible while
  photographic content keeps compressing. Requires a positive `--target-dpi`.
  On NASA TM-20210010291: `--figure-dpi 195` → 5,404,689 B (67.8% saved) vs
  4,443,883 B defaults; 7 pages measurably closer to original, 0 worse.
  Designed as a quality knob, not a consent tier. Heuristic-only for now —
  the OCR/adaptive-text-height variant is documented as deliberately deferred
  (see the 2026-08-25 investigation).
- **`--flatten-forms`** (opt-in, off by default). Flattens interactive forms:
  burns each widget's appearance stream into the page content stream, then
  removes `/AcroForm`, the field tree, XFA packets, and `/Widget` annotations.
  Declines (13 documented rules in `docs/FORMS-PLAN.md`) unless every field's
  value is provably preserved — including dynamic XFA (`/NeedsRendering true`)
  and any value with no appearance to burn. On the IRS W-2: 1,392,531 → 250,229 B
  with all 11 pages pixel-identical; flips the file from a GS "win" to an
  picamatl win.
- **`--strip-private-data`** (opt-in). Removes every `/PieceInfo` page-piece
  dictionary (Illustrator/InDesign keep editable copies there). On
  `cmyk-jpeg.pdf`: 261,453 B — 96% of picamatl's output — removed, pixel-identical.
- **`--strip-metadata`** (opt-in). Drops every `/Metadata` (XMP) packet;
  breaks PDF/A and PDF/UA identification. adobe-spec: 134 packets, 860 KB.
- **`--strip-hinting`** (opt-in). Now covers Type1C (CFF) programs too, not
  just TrueType — strips Type2 hint operators + Private DICT hinting params,
  outline-verified glyph by glyph.
- **`--collapse-gray-images`** (opt-in). Lossless RGB→Gray collapse for
  images whose RGB channels are identical.
- **`--recompress-bitonal-images`** (opt-in). CCITT G4 recompression for
  bitonal scans (lossless, decode-back verified).
- **`--convert-type1`** (opt-in). Type1 → Type1C (CFF) conversion, planned per
  `/FontDescriptor` (not per font dict), union-merging sibling font variants;
  plus the dvips 3-arg flex other-subr protocol fix.
- **Type1C subset union merge** (under `subset_fonts`): lossless merge of
  same-family Type1C subsets sharing a descriptor (semantic Private compare).
- **Progressive JPEG support** in the Huffman-table re-optimizer — the last
  outright decline in the entropy-recode path is closed (baseline + extended +
  progressive).
- **JPXDecode → DCTDecode conversion** (opt-in, under `--allow-lossy`), via a
  pure-Rust JPEG2000 decoder; header/decode failure leaves the stream untouched.
- **RGB→Gray collapse** (opt-in).
- **`docs/ARCHITECTURE.md`** — the design map (invariants, pipeline order,
  source layout, consent ladder, test guide).

### Changed

- **Font subsetting is now ON by default** (was opt-in since 0.2.1). Covers
  Type0/CIDFontType2 Identity-H/V and nonsymbolic simple TrueType; never
  rewrites content-stream text bytes; text extraction stays bit-identical.
- **Object-stream packing is ON by default** (was off through 0.3.0).
  Lossless, but puts a PDF 1.5 floor on output (pre-Acrobat-6 readers can't
  open ObjStm). Opt out with `--no-pack-object-streams`.
- **Deflate backend switched to zlib-rs** (pure Rust) — better ratios at the
  same level 9; a `--deflate-backend zopfli` option adds an exhaustive-search
  pass for the final re-deflate + xref (≈30× CPU for ~1% more).
- **The signature guard on the entropy-level passes is gone.** It protected
  nothing (picamatl re-serializes the whole doc, so `/ByteRange` digests were
  already invalid); removing it is worth ~507 KB on the Reader-extended IRS
  form. README now states plainly: optimizing a signed PDF invalidates its
  signature.
- **CMYK/YCCK JPEGs now take a dedicated end-to-end path** — decode to raw
  CMYK samples, resample all four channels with Lanczos3, re-encode as YCCK
  with the Adobe APP14 marker written by libjpeg. Fixes a real corruption bug
  (the old fallback wrote 3 RGB channels under an unchanged `/DeviceCMYK`
  `/ColorSpace`), and requires a dict/payload component-count cross-check.
- **lopdf 0.42 → 0.44 with `default-features = false`** — drops the
  chrono/jiff/time datetime backends and lopdf's rayon; output byte-identical,
  binary ~71 KB smaller.
- **Real literals never change value** — the f32-rounding drift (LibreOffice
  `/MediaBox [0 0 595.91998 841.91998]` → `595.92 841.92`) is fixed by splicing
  the input's own literals back into the saved file (value-keyed). 27/28 pages
  of wiki-pdf rendered differently before; 0/28 now.

### Fixed

- Every full-raster decode now caps against a 256 MiB ceiling *before*
  allocation; unreadable headers and overflowing geometry declines instead of
  panicking (decompression-bomb / OOM hardening, pinned by tests).
- Decoded-payload stream dedup must key on the dictionary too (a cross-zlib
  false merge was possible).
- zopfli re-deflates every ObjStm, not just a lone one.
- ObjStm object count capped at 65535 — lopdf's xref stream truncates
  type-2 indices to u16 (upstream issue reported).
- Stale xref trailer keys (`DecodeParms`, `Filter`, `Prev`, `XRefStm`,
  `Length`) stripped from the trailer.
- Type3 `d0`/`d1` glyph-metric operators no longer abort the whole font plan.
- Form flattening declines pages whose content ends inside an open text
  object, and honors the `/DR`-dependent appearance rule.
- Clippy 1.98's `chunks_exact_to_as_chunks` lint satisfied at 4 sites (CI
  was red on every push until this landed).
- JPEG Huffman re-optimization skips nothing: progressive scan models added.
- `--convert-type1` flex handling accepts the dvips 3-arg protocol.
- Masked-base lossy reach for `--allow-lossy` settles in one pass (one-pass
  idempotence for masked Flate pairs restored).

## [0.3.1] - 2026-08-22

Three lossless serialization wins, no consent flag involved: on the 58-page
NASA reference at otherwise-default settings, 4,958,148 → 4,655,752 B
(−302,396 B, −6.10%), byte-identical on a second pass.

### Added

- **Final re-deflate pass** (on by default). Every stream whose `/Filter` is
  exactly `FlateDecode` is inflated and re-deflated at level 9, kept only when
  strictly smaller *and* byte-identical on inflate-back. Reaches streams a
  producer's weaker deflate left behind, which `doc.compress()` never touched.
  Declined wholesale for encrypted, PDF/A-declaring and signed documents.
- **Compressed cross-reference stream.** lopdf hardcodes
  `XRefStreamFilter::None` and synthesizes the xref object during save, so no
  document-level pass could reach it; it is now deflated in both save paths
  (NASA packed 17,486 → 5,804 B). Any structural mismatch — including a
  classic cross-reference table — passes the file through untouched.

### Changed

- **Default flip:** `pack_object_streams` now defaults to `true` (it was
  `false` through 0.3.0). Lossless, measured −163,394 B (3.29%) on NASA. The
  cost is a **PDF 1.5 floor** — a reader older than Acrobat 6 cannot open an
  `ObjStm` file at all. Opt out with `--no-pack-object-streams`.

### Note

The serialization-time passes are not counted as "work" by `try_optimize`'s
early return: a document where nothing semantic was planned still comes back
byte-for-byte identical.

## [0.3.0] - 2026-08-22

### Added

- **Consent-gated lossy Flate→JPEG re-encode** behind the new default-off
  `--allow-lossy` / `OptimizeOptions::allow_lossy_reencode`. Unmasked 8-bit
  DeviceGray/DeviceRGB/ICCBased(N=1,3) Flate images may change encoding class
  to `/DCTDecode`; Indexed, CMYK, non-8-bit and `/SMask`-carrying bases never
  are. Two review-driven guards ship with it: `looks_like_line_art` declines
  thin-line vector-style content (which JPEG mottles for marginal gain), and
  a Flate candidate the never-larger guard would reject now disqualifies the
  JPEG candidate too — consent to re-encode is not consent to re-litigate a
  resampling decision the lossless path already rejected.
- **Requantization reach extensions (Phase 6).** Two JPEG classes the Phase 5
  pipeline never reached now take the dimension-preserving requantization:
  bases whose `/SMask` is shared by several images (P-M1 — the refcount
  fail-safe now blocks resizing only, the one transform that can misalign
  other consumers), and payloads at or below the DPI threshold, normalized in
  place instead of left at scanner grade forever (P-M2).

### Fixed

- **Requantization is now exactly idempotent.** A candidate whose JPEG
  quantization tables are byte-identical to the source's is declined: same
  tables mean the payload is already at the configured quality, so a
  re-encode is pure generation loss. The 5% rule alone did not converge once
  the pipeline started re-reading its own q78 output.

## [0.2.2] - 2026-08-22

### Added

- **Soft-mask-coupled downsampling (Phase 5 D-M1/D-M2/D-M3)** — the masked-image
  work that the README's headline numbers rest on. An over-resolution base and
  its eligible `/SMask` are resampled to the *same* target geometry and
  replaced together or not at all, for JPEG bases (D-M2) and Flate bases
  (D-M3); a masked JPEG pair at or below the threshold instead takes the
  dimension-preserving requantization, which never resizes and never touches
  the mask stream (D-M1). Eligibility is narrow by design — plain 8-bit
  DeviceGray mask, no `/Matte`, not a stencil — and a mask shared by more than
  one base is never resized. On the NASA reference this took the tool from
  11.51 MB to 5.55 MB, byte-stable across passes.
- **The command-line binary.** The crate now ships a CLI over the same library
  API: positional input, `-o/--output` (default `<input>.optimized.pdf`, never
  overwriting without `--force`), and flags mapping to every `OptimizeOptions`
  builder. Defaults — including the boolean states printed under `--help` —
  are read from `OptimizeOptions::default()` at runtime, so CLI and library
  cannot drift.

## [0.2.1] - 2026-08-22

### Added

- **Opt-in lossless bitonal → CCITT G4 recompression (Phase 3 B-M1)**, via the
  `fax` crate. Covers CCITT-stored sources (G4 `/K -1`, EOL-framed G3) and
  1-bit Flate images including `/ImageMask` streams. Pixels are never
  resampled, `/BlackIs1` polarity is normalized at the sample level, and a
  stream is replaced only when the G4 payload is strictly smaller *and* an
  in-process decode-back reproduces the source bits exactly.
- **Opt-in Type0/CIDFontType2 (Identity-H/V) font subsetting (Phase 3 C-M1)**,
  via `subsetter`. The `/CIDToGIDMap`-stream technique replaces only
  `/FontFile2` and `/CIDToGIDMap`, so content-stream text bytes are never
  rewritten and `/W`, `/DW` and `/ToUnicode` stay untouched — text extraction
  is bit-identical pre/post. Glyph discovery walks pages, form XObjects
  (recursive, cycle-guarded), appearance streams, tiling patterns and Type3
  char procs; any parse doubt disables subsetting for that font or the whole
  document.

### Fixed

- **`optimize(optimize(x))` is now byte-stable on real files.** Duplicate-object
  merging ran exactly one generation per call, so merges that only became
  possible after remapping were left to the next call. The non-stream and
  stream dedup passes now alternate to a fixpoint inside a single call.
- **Page-tree nodes are never deduplicated**, even when byte-identical. Two
  blank pages with identical dicts were being collapsed into one object,
  putting the same id in `/Kids` twice — which changes what GoTo destinations
  resolve to and broke lopdf's page-reordering pass. Page identity is
  load-bearing.

## [0.2.0] - 2026-08-21

### Added

- **FlateDecode image downsampling, on by default.** Over-resolution
  Flate-compressed rasters (screenshots, exported bitmaps, lossless scans) are
  downsampled *in the same format* — decoded including PNG predictors 10–15,
  resized with Lanczos3, re-deflated at maximum compression. `/ColorSpace` is
  never touched, so no JPEG-class artifacts enter that content class. Scope:
  8-bit DeviceRGB/DeviceGray/ICCBased(N=1,3) without `/SMask`, `/Mask` or
  `/Decode`. Opt out with `downsample_flate_images = false`, which restores
  0.1.x behavior exactly.
- Decompression-bomb guard on the Flate path: a hard 256 MiB raw-pixel cap
  enforced *during* inflation, plus an exact decoded-length check.

### Fixed

- PNG predictor inversion is performed in-crate (spec-correct, including the
  Avg filter) rather than by lopdf's `Stream::decompressed_content`, whose Avg
  implementation produces incorrect pixels and which returns partial data on
  corrupt zlib streams.

## [0.1.0] - 2026-08-21

### Added

- Initial release: CTM-aware effective-DPI downsampling of over-resolution
  `DCTDecode` images via mozjpeg, duplicate object/stream deduplication,
  optional accessibility-tree stripping, optional PDF 1.5 object-stream
  packing, and the hard fail-safe contract — never larger, never corrupt,
  original bytes on any failure.

---

Releases through 0.4.0 were published under the crate name `amatl`; see the
0.4.1 entry. 0.1.0 and 0.2.0 predate this repository's release tags, so they
have no compare links below.

[Unreleased]: https://github.com/xcheljd/picamatl/compare/v0.4.13...HEAD
[0.4.13]: https://github.com/xcheljd/picamatl/compare/v0.4.12...v0.4.13
[0.4.12]: https://github.com/xcheljd/picamatl/compare/v0.4.11...v0.4.12
[0.4.11]: https://github.com/xcheljd/picamatl/compare/v0.4.10...v0.4.11
[0.4.10]: https://github.com/xcheljd/picamatl/compare/v0.4.9...v0.4.10
[0.4.9]: https://github.com/xcheljd/picamatl/compare/v0.4.8...v0.4.9
[0.4.8]: https://github.com/xcheljd/picamatl/compare/v0.4.7...v0.4.8
[0.4.7]: https://github.com/xcheljd/picamatl/compare/v0.4.6...v0.4.7
[0.4.6]: https://github.com/xcheljd/picamatl/compare/v0.4.5...v0.4.6
[0.4.5]: https://github.com/xcheljd/picamatl/compare/v0.4.4...v0.4.5
[0.4.4]: https://github.com/xcheljd/picamatl/compare/v0.4.3...v0.4.4
[0.4.3]: https://github.com/xcheljd/picamatl/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/xcheljd/picamatl/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/xcheljd/picamatl/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/xcheljd/picamatl/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/xcheljd/picamatl/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/xcheljd/picamatl/compare/v0.2.2...v0.3.0
[0.2.2]: https://github.com/xcheljd/picamatl/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/xcheljd/picamatl/releases/tag/v0.2.1
