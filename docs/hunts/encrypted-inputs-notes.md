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
  was not in the supported list); after adding it: 6,860,330 B, +224 B over
  main's unencrypted 6,860,106 B. Reader matrix below.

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
