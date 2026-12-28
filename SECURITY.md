# Security policy

## Supported versions

Only the latest tagged release receives security fixes.

## Reporting a vulnerability

Email **xjdom2@gmail.com** with the subject prefix `[picamatl security]`.
Please include a reproducing input (or a minimal PDF) if you can. You will
get an acknowledgment within 72 hours. Do not open a public GitHub issue
for an unpatched vulnerability.

## Security model

Picamatl's pitch is that it is safe to point at untrusted PDFs. The design
that backs that claim:

1. **Fail-safe boundary.** The whole optimization pipeline runs inside a
   `std::panic::catch_unwind`. A panic anywhere — the PDF parser, the JPEG
   decoder, the mozjpeg encoder — becomes an ordinary error, and `optimize`
   returns the input bytes unchanged. Regression tests pin the three
   failure shapes: panic, degenerate input, parse error.

   Known limits, stated plainly: the boundary does not catch a consumer
   build with `panic = "abort"`, running out of memory, or an abort/segfault
   inside the compiled C JPEG codec. The next point is the defence against
   the second. Mitigation for the last is narrow
   attack surface (a JPEG codec is not a PostScript interpreter) plus
   decode-back verification.

2. **Decompression-bomb guards.** Every full-raster decode checks a
   pre-decoded byte ceiling *before* allocating; malformed dimensions or
   overflowing geometry decline rather than clamp. Bytes are not the only
   price: parsed objects are far larger than their text, so object and
   content streams are counted in tokens before they are kept in memory, and content
   is then read one operation at a time; walks that
   revisit a stream are bounded by the bytes they process; and a JPEG is
   priced by its scans and coefficient storage as well as its raster
   (`src/limits.rs`). A JPEG whose header cannot be read is not decoded.
   JPEG 2000 is priced by its components, tiles, precincts and code blocks
   too (`src/jpx.rs`).

3. **No network.** `optimize` performs zero I/O beyond the caller's bytes.
   The dependency tree contains no network crates.

4. **Decode-back verification.** Re-encoded candidates are decoded again and
   compared with the pixels that went in: exactly for lossless formats,
   within a wide tolerance for JPEG, where it catches gross failures only.
   The decoder is often from the same library as the encoder (mozjpeg for
   JPEG, `fax` for CCITT) or our own (JBIG2), so a mistake both share would
   pass. Independent readers (poppler, Ghostscript, jbig2dec) check the
   results in development, not at run time.

5. **Conservative decline.** Any parse uncertainty disables the affected
   transformation. So does an object the parser could not load: a rewrite
   would lose it, so the input comes back. In a PDF/A-declared document
   most passes are off (`docs/ARCHITECTURE.md` lists which run), and a
   PDF/A-1 file keeps the file structure that standard requires. An
   encrypted document is optimized only when it opens without a password
   and its encryption is one picamatl re-applies and proves (the output is
   decrypted again and must match); otherwise it is returned unchanged. It
   is never written out unencrypted. A file that is only partly encrypted is
   returned unchanged too.

## Known caveats

- Optimizing a digitally signed PDF invalidates the signature (the whole
  document is re-serialized). This is documented, not a bug.
- `optimize` is not sandboxed; it should run in the same trust domain as any
  code that would parse the input anyway. If you need hard process
  isolation, run it in a subprocess/jail of your own.

## Fuzzing

cargo-fuzz targets live in `fuzz/` (see `fuzz/README.md`): the whole
pipeline under default, all-options and no-packing settings, plus focused
targets for the JPEG, Type1, CFF, TrueType, Flate/PNG-predictor, legacy-filter
(LZW, ASCII85, ASCIIHex, RunLength), JBIG2, CCITT and content-stream parsers.
They are run locally; CI only checks that they compile. The rest of the evidence is regression tests
for crafted, truncated, and degenerate inputs. Reports from fuzzers you run
yourself are welcome and will be credited.
