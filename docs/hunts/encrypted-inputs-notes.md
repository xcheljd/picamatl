# Encrypted inputs: keep the encryption (card t_98172d06)

## The bug, measured on main (cbf9843)

lopdf 0.47 decrypts a document whose user password is empty while loading it
(`reader.rs`, `load_encrypted_document`), keeps the parameters in
`Document::encryption_state` and removes `/Encrypt` from the trailer and the
dictionary from `objects`. Every `is_encrypted()` decline in picamatl was
therefore dead for these files, and the plain save wrote them unencrypted.

Fixtures: `scripts/make-encrypted-fixtures.py --all` (qpdf 12.3.2 via pikepdf
10.12.0): one two-page document (six-decimal content the minifier shortens,
an uncompressed RGB image, a Form XObject, strings with parentheses, a
backslash and a CR, an annotation, an outline, a text field, catalog and
page XMP, an embedded file whose stream dictionary holds a string), saved as
RC4-40 (R2), RC4-128 (R3), RC4-128 (R4), AES-128 (R4) and AES-256 (R6), each
with full and restricted permissions, with and without object streams, with
and without `/EncryptMetadata false` (R4/R6; qpdf has no R4 RC4 with the XMP
encrypted), with a catalog-only XMP variant for `/EncryptMetadata false`,
and with user password "secret". Owner password "owner" everywhere. 38 files.

Main on the 33 empty-password files (and the lead's `enc.pdf`): every output
`pdfinfo` "Encrypted: no". The 5 user-password files and `enc-pw.pdf`: byte
identical. `corpus/adobe-spec.pdf` (`/V 1/R 3/Length 40/P -28`): 22,491,828
-> 6,860,106 B, "Encrypted: no".

Second finding, also on main: under `/EncryptMetadata false` lopdf exempts
EVERY stream typed `/Metadata` from decryption, while ISO 32000-1 Table 20
exempts only the document (catalog) metadata stream and qpdf encrypts the
page-level ones. Main therefore ships page-level XMP packets as ciphertext
(pikepdf decodes `E\xb1\t\x19...` where the input has `<?xpacket`, fixture
r4-aes128-full-nometa-classic, objects 15 and 21). Re-encrypting with lopdf
cannot fix that (the ciphertext's key belonged to the input's object
number), so those documents take fallback A.

## Why not `Document::encrypt` + save

lopdf's encrypted save writes no object streams (`writer.rs`
`save_with_object_streams` falls back to one indirect object each when the
document is encrypted), and it re-serializes every object, which undoes the
real-literal restoration of `src/reals.rs`. picamatl instead encrypts the
FINISHED plaintext file: each indirect object keeps its exact bytes except
its string tokens and stream payload, replaced by what lopdf's own
`encryption::encrypt_object` makes of the parsed object; object streams are
encrypted as one stream each; the input's own `/Encrypt` dictionary (re-read
from the input bytes, parsed by lopdf and checked by deriving the same file
key from it) is written unencrypted outside every object stream; the
cross-reference section is rebuilt. lopdf then loads the result back with the
empty password and every object must equal the plaintext file's, the
parameters and file key the input's, and every xref row must land on its
`<id> <gen> obj` header. Any failure returns the input unchanged.

## Prototype B, per variant (reader matrix, every page vs the INPUT)

`matrix.py` (pica-builder workspace/reports/enc/): pdfinfo Encrypted line,
poppler / Ghostscript 10.08.0 / PDFium renders at 100 dpi per page against
the ORIGINAL, pdftotext, qpdf (pikepdf open + `check_pdf_syntax`), pikepdf
`allow` + `encryption` (R, V, bits, methods, P, key hash), owner password
opens, every `/Type /Metadata` stream decodes to the input's bytes, stale
trailer keys, pass 2 byte-identical, never larger. Positive control: page 1
vs page 2 of each input differs in all three renderers (it did, every file).
pdf.js (pdfjs-dist, wasm URLs set): 22 files, 44 pages, 0 differing, 0
warnings.

Result on the 38 fixtures: 22 re-encrypted, all PASS; 16 returned unchanged
(5 user password, 11 `/EncryptMetadata false` with page-level XMP). Every
variant passes; none needed fallback A for reader reasons.

- RC4-40 R2 (classic and object streams, full and restricted): PASS, +217 B
  over main's unencrypted output (the `/Encrypt` dictionary).
- RC4-128 R3: PASS. RC4-128 R4 (catalog-only XMP, `/EncryptMetadata false`):
  PASS.
- AES-128 R4 (with and without `/EncryptMetadata false`): PASS; +580 B over
  main (16-32 B per string and stream: IV and padding).
- AES-256 R6: PASS.
- adobe-spec (`/V 1/R 3`, 40-bit): first prototype declined it (V1 with R3
  was not in the supported list; R3 with V1 is what a 40-bit file denying
  any revision-3 permission gets); after adding it: 6,860,330 B, +224 B over
  main's unencrypted 6,860,106 B. Reader matrix below. A small V1/R3 file
  (lopdf V2/R3/40 with the digit flipped; Algorithms 2 and 5 do not read /V)
  opens in poppler, gs, PDFium, qpdf and pdf.js and passes the same matrix.

## Policy (decided once on the input, `encrypt::decide`)

Plain input: unchanged path. Still encrypted after load (user password):
returned unchanged. Decrypted and supported: optimized, then re-encrypted.
Decrypted but any of: `/Filter` not `/Standard`; a key outside Filter V R
Length O U P EncryptMetadata CF StmF StrF OE UE Perms (so `/EFF`, `/SubFilter`,
`/Recipients` decline); (V, R) not one of (1,2) (1,3) (2,3) (4,4) (5,6);
V4/V5 with other than one crypt filter named by both `/StmF` and `/StrF`
(Identity declines), a CF key outside Type CFM Length AuthEvent(DocOpen), or
a CFM other than V2/AESV2 (V4) or AESV3 (V5); a stream with a `/Crypt`
filter; no `/ID`; `/EncryptMetadata false` with any `/Type /Metadata`
dictionary besides the catalog's: returned unchanged.

Header floor (`raise_header_to_feature_floor`): the handler adds V1/R2 1.1,
R3 1.4, V4 RC4 1.5, V4 AES-128 1.6, V5/R6 1.7 (picamatl never lowers the
header; R6 is ISO 32000-2, or 1.7 with Adobe extension level 8 in the
catalog, which is kept as it arrived).

## The former `is_encrypted()` declines

All guarded "the bytes are ciphertext" (the jbig2 commit says it "follows
the re-encoding passes' posture"; the re-deflate doc said "stream bytes are
ciphertext"). With the document decrypted in memory and re-encrypted at the
end, every one of them is safe to run, and main already ran all of them on
these files (the checks were dead): fonts (subset planner, CID planner,
Type1 conversion, Type1C merge), forms flatten (D1), formslim gate, legacy
transcode, content minifier, JBIG2 re-store, JPEG Huffman, re-deflate,
row-filter choice. They were removed; the one check left is `decide`.
Signature and PDF/A declines are unchanged.

## Proof for what ships (branch binary vs main cbf9843)

32-file accuracy list, three lanes (d defaults, a = all options as in
verify_branch.py, n = `--no-pack-object-streams`): 93 of 96 outputs
byte-identical to main. The 3 that change are adobe-spec, the only encrypted
file of the 32:

- d: main 6,860,106 B (unencrypted), branch 6,860,330 B (+224 B).
- a: main 5,315,038 B, branch 5,315,258 B (+220 B).
- n: main 19,254,476 B, branch 19,255,193 B (+717 B; every object is written
  individually there, and RC4 ciphertext in literal strings needs escapes).
- Lane totals: d 95,414,287 -> 95,414,511; a 85,935,049 -> 85,935,269;
  n 113,156,715 -> 113,157,432.

Decrypted through qpdf, every object of each branch output equals main's
(objcmp.py: dictionaries unparsed, stream payloads raw): adobe-spec d 118,000
objects, a 9,073, n 118,000, 0 differing; the 22 re-encrypted fixtures, 0
differing (control: two different fixtures differ in 20 of 21). So
encryption is the only change, and adobe-spec's 19 pages that differ from the
ORIGINAL under defaults are main's downsampling (same 19 in poppler, gs and
PDFium; 97 gs / 117 PDFium under all options, also main's). With
`--target-dpi 0` all 756 pages are pixel-identical to the ORIGINAL in
poppler, gs and PDFium, and in pdf.js (0 warnings); text identical, qpdf
clean, R3/V1/40-bit and P -28 kept, pass 2 byte-identical, stale keys clean.

Fixture lanes (38 fixtures each): all options 22 PASS; all options plus
`--strip-metadata` 22 PASS except the intended catalog XMP removal;
`--no-pack-object-streams` 22 PASS (classic table; header 1.3 stays 1.3 for
R2, 1.4 for R3); `--deflate-backend zopfli` 22 PASS. `--flatten-forms` and
`--strip-private-data` on `fixtures/forms/filled-acroform.pdf` plus a
`/PieceInfo`, encrypted by qpdf as R3 RC4, R4 AES and R6: flattened (no
/AcroForm, widgets gone) and stripped, encryption and permissions kept,
objects equal to main's output; poppler and gs pixel-identical to the
ORIGINAL; PDFium differs on the one page in exactly the way main's
flattening of the UNENCRYPTED fixture does (same render hash), so that is
flattening, not encryption.

Header floor: lopdf-written R3/40, V1/R3 and R4 RC4 seeds carry `%PDF-1.3`;
the branch writes 1.4, 1.4 and 1.5 under `--no-pack-object-streams`, main
1.3. A test pins the floor (fails with the floor removed: "R4Aes: header 1.5
below (1, 6)").

Released 0.4.4 (built from tag v0.4.4): R3 RC4-128, R4 AES-128 objstm, R6,
R2 restricted fixtures all come out "Encrypted: no"; the user-password one
byte-identical. Earlier versions removed this encryption too.

Tests that fail with the fix hunk reverted (the decision in try_optimize
replaced by `None`, EXIT 101, 6 of 9 fail): stays encrypted with its
permissions, second pass identical, unsupported variants unchanged (R5, and
`/EncryptMetadata false` with page XMP), opt-in passes keep the encryption,
qpdf fixtures, formslim on an encrypted document. Passing on main as well:
`user_password_input_is_returned_unchanged` (a pin: main already returns
those unchanged) and the two tokenizer unit tests.

## The catalog stays out of object streams (card t_77e0e9f0)

Found on X's iPhone and iPad (Apple PDFKit, 2026-12-25), after everything
above had passed: the encrypted + packed outputs open as BLANK pages, RC4
and AES alike. Unencrypted packed output and encrypted `--no-pack` output
show fine. One-page variants with byte-identical streams, moving one object
at a time:

- in an object stream: Catalog, Info, Pages, Page (our layout): BLANK
- the same plus an index entry for object 0: BLANK
- Catalog, Info: BLANK
- Info, Pages, Page: ok
- Info: ok
- nothing (xref stream kept): ok
- qpdf's own encrypted object-stream file (catalog at top level): ok

So the catalog alone decides. No local reader shows the difference; the
matrix above passes on both layouts.

What the standard says (only texts read for this card):

- ISO 32000-1:2008 7.5.7 (`corpus/adobe-spec.pdf` is that document): not in
  an object stream: streams; objects with a generation other than zero; the
  encryption dictionary; the `/Length` of an object stream; and, in
  linearized files, the catalog, the linearization dictionary and page
  objects. Nothing about the catalog of an encrypted file.
- PDF Association errata to ISO 32000-2:2020, clause 7
  (https://pdf-issues.pdfa.org/32000-2-2020/clause07.html), 7.5.7: adds "The
  document catalog (see 7.7.2 Document catalog dictionary) in an encrypted
  document" to that list, plus "Any entry's value in an ObjStm dictionary
  shall be either a direct object or an indirect uncompressed object"; 7.7.2
  adds "For encrypted documents, the catalog dictionary shall not be in an
  object stream". The base text of 32000-2 was not read.

The other entries already held: streams and non-zero generations are never
packed by lopdf, `/Encrypt` is written at top level, the object stream's own
dictionary has direct values only, and picamatl does not linearize.

Where: `encrypt::lift_catalog`, on the finished plaintext bytes, not in
`serialize::pack_and_save`. lopdf's `can_be_compressed` packs every catalog
unless the file is linearized and `SaveOptions` cannot change that, so
keeping it out while packing means lying to the writer and patching its
output, on the path unencrypted files take too. Lifting moves the member's
bytes (restored real literals survive), rebuilds that one object stream, and
is covered by the object-for-object proof. `proves_out` now also fails when
the catalog is packed, and when a type 2 row's index names another member
(lopdf ignores that index, so the object comparison could not see it).

Measured, 5adb3c5 -> branch, 32 files x 3 lanes: 94 of 96 outputs byte
identical. adobe-spec defaults 6,860,330 -> 6,860,479 B (+149), all options
5,315,258 -> 5,315,315 B (+57), no-pack unchanged. Its 756 pages at 100 dpi:
0 differ from the 5adb3c5 output in poppler, PDFium and Ghostscript. 38
encrypted fixtures, defaults / zopfli / no-pack: 22 rewritten, all PASS
against the ORIGINAL; 16 returned unchanged, as before.

qpdf quirk: with a space at the end of the rebuilt offset table qpdf 12.3.2
warns "input stream is complete but output may still be valid" on
adobe-spec. The Flate data is intact (stream end reached, Adler-32 right, no
trailing bytes, and the same bytes in an unencrypted PDF pass). Feeding it to
zlib in 64 KiB pieces with a 64 KiB output buffer returns Z_BUF_ERROR at
input offset 524,288, because input and output run out in the same call. The
table ends in a newline instead (+5 B here), which avoids the coincidence on
this file; any large encrypted stream can still meet it.

Update, 2026-12-25: the fixed files were opened on an iPhone and an iPad and
render correctly.
