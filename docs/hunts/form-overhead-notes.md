# Form XObject overhead (arxiv-attention class): measure-first notes

Card: Compression #12. Owner rule: every change must be PIXEL-IDENTICAL —
zero differing pixels in poppler, PDFium and Ghostscript, at 100 and 300 dpi,
against main's output and against the original. Rounding-level differences
(the earlier alpha-safe inline probe: <= 2 gray levels on 268 px) are out.

Base: main `f7160e1`, reference binary `workspace/bin/picamatl-f7160e1`.
Files: the 32 of `workspace/acc-files.txt`. Main totals reproduced first:
defaults 95,971,881 B, all options (label kept, no zopfli) 86,492,700 B.

## Where the bytes are (main defaults output, raw census)

Only 8 of the 32 files carry any Form XObject: arxiv-attention (2,565 forms
in the input), arxiv-gpt4 (138), irs-w2 (120), irs-1040gi (25),
arxiv-diffusion (4), wiki-cmyk-topic (4), census-brief (2),
xfa_filled_imm1344e (1). Form streams cannot live in object streams, so their
dicts are written uncompressed: 2,687 form objects, 983,081 B of objects,
432,727 B of dicts, 661,870 B of it in arxiv-attention.

arxiv-attention, per heat-map cell (2,503 in main's output): one
`/S /Transparency /I false /K false` group holding `r g b rg /GS0 gs x y w h re f`
(~57 B), a dict `/Subtype/Form/BBox[..]/Group N 0 R/Length L/Matrix[1 0 0 1 0 0]
/Resources<</ExtGState<</GS0 M 0 R>>>>`, ~242 B on disk each. The cells are
painted from the five Illustrator figures (`/PTEX.FileName ./vis/*.pdf`), each
cell preceded by an ExtGState that sets its attention weight as `/ca`.

**2,167 of the 2,555 cell paints are at `/ca 0` exactly** (the literal `0`;
135 distinct alpha values in all). Every other cell has 0 < ca <= 1.

## Candidates, measured one at a time

Method: each candidate is applied to the ORIGINAL with pikepdf, the result is
run through the main binary, and compared with a `null` run (the same pikepdf
load/save and the same content-stream parse/unparse of every holder, no
candidate) so the pikepdf round trip itself cancels out. Probe:
`scripts/form-overhead-probe.py <in> <out> <candidate>`.
Deltas are vs `null`, bytes.

1. `matrix` — drop `/Matrix [1 0 0 1 0 0]` from form dicts. ISO 32000-1
   8.10.2, Table 95: `Matrix` is optional, "Default value: the identity
   matrix [1 0 0 1 0 0]". Defaults -50,293 (arxiv-attention -50,071,
   census-brief -66, irs-w2 -97, arxiv-diffusion -42, arxiv-gpt4 -17); all
   options -50,170.
2. `resdedupe` — hoist byte-identical DIRECT form `/Resources` dicts into one
   shared indirect dict. 7.3.10: an indirect reference is equivalent to the
   object it names; 7.8.3 sets no direct-object requirement on `/Resources`.
   Defaults -54,413 (arxiv-attention -52,455, arxiv-gpt4 -1,895,
   wiki-cmyk-topic -60, census-brief -5, irs-w2 +2); all options -54,426.
3. `formtype` — drop `/FormType 1`. Table 95: optional, "Default value: 1"
   (the only valid value). Defaults -1,091; all options -1,051.
4. `type` — drop `/Type /XObject` from form dicts. Table 95: optional, "if
   present, shall be XObject". NOT a default value but an optional
   identifier; some consumers dispatch on it. Defaults -2,350 (arxiv-gpt4
   -1,746); all options -2,323. Not built (see decisions).
5. `inline_nogroup` — replace `/Fm Do` of a single-use form with no `/Group`
   by `q <Matrix> cm <BBox> re W n <content> Q` (the 8.10.1 expansion).
   Defaults -22,364 (arxiv-gpt4 -16,987, irs-1040gi -3,242, arxiv-diffusion
   -1,166, arxiv-attention -969). REJECTED: PDFium differs from main on
   arxiv-gpt4 (1,083 px at 100 dpi, 27,249 at 300), irs-1040gi (178 / 8,100)
   and arxiv-diffusion (7 / 43); poppler and Ghostscript identical. PDFium
   clips a form to its device-space BBox rectangle, not to the exact path a
   `re W n` builds, so the expansion is not the same arithmetic in every
   renderer. Also unsound for forms that paint with patterns (pattern space
   maps to the FORM's space, 8.7.3.1), which the probe did not exclude.
6. `inline_group_a1` — inline a single-use non-isolated, non-knockout group
   painted at ca = CA = 1, Normal, no soft mask. 0 candidates on the 32
   files: arxiv-gpt4's 20 alpha-1 group paints are ISOLATED groups (61 of its
   71 groups are `/I true`), arxiv-attention's 5 alpha-1 groups are the
   multi-object Illustrator figures. Nothing to build.
7. `drop_alpha0` (new) — delete the `Do` of a transparency-group form painted
   at nonstroking alpha constant exactly 0, then drop the form if nothing
   else references it. Defaults -541,076 (arxiv-attention only, 2,167 paints
   removed); all options -541,056.

   Why this cannot change a pixel (ISO 32000-1, clause 11): a transparency
   group XObject is composited as ONE object using the alpha constant `ca`,
   blend mode and soft mask in effect at the `Do` (11.6.6; `ca` applies to
   all non-stroking painting including XObjects, 11.6.4.4). Source opacity is
   the product of the object's own opacity, the soft mask value and the
   constant alpha (11.3.7), so it is 0 here whatever the group contains. With
   source alpha 0 the basic compositing formula (11.3.3) gives result alpha
   = backdrop alpha and result colour = backdrop colour: the paint is the
   identity on the page. The two contexts where that is not true are
   excluded outright: inside a KNOCKOUT group an element's SHAPE replaces
   earlier elements even at opacity 0 (11.4.6 / 11.4.8.2), so any
   `/K true` group anywhere declines the whole document; and an uncoloured
   Type 3 glyph (`d1`, 9.6.5) uses the shape as a stencil and ignores colour
   state, so any Type 3 CharProc that invokes an XObject also declines it.
   Further conservatism, none of which costs a byte on the corpus: blend
   mode must be known Normal/Compatible and the soft mask known None at the
   Do; the removed form must hold only path, clipping, colour and graphics-
   state operators (no text — text extraction must not change — no marked
   content, no nested XObject, no inline image, no shading), and carry no
   `/StructParent(s)`, `/Metadata`, `/PieceInfo`, `/OC`, `/Ref` or `/OPI`;
   the `Do` must not sit inside text or a marked-content sequence with an
   `/MCID`.

## Pixel check (every page, 100 and 300 dpi, RGB, three renderers)

Comparator: `scripts/pixcmp3.py` renders each document with pdftoppm (`-png`),
PDFium (pypdfium2, one process per document — PDFium is not thread-safe) and
Ghostscript 10.08.0 (`-sDEVICE=png16m`) and counts pixels differing in ANY
channel. Proven on controls (`scripts/form-overhead-control.py`, arxiv-attention, page 13, 100 dpi): removing the
single cell painted at ca 1 is flagged (poppler 19,023 px, PDFium 20,292,
gs 14,677); removing the single cell at the SMALLEST alpha, ca 0.003922
(1/255), is still flagged (185 / 187 / 204 px); the original against itself
is 0 / 0 / 0.

Defaults lane, candidate vs main's output: 0 differing pixels in all three
renderers at both resolutions for `null`, `matrix`, `resdedupe`,
`formtype`, `type` and `drop_alpha0`, on every file each one changed
(`inline_nogroup`: the PDFium differences above). Against the ORIGINAL, every
candidate differs exactly where main's own output differs (main downsamples
images on arxiv-diffusion, arxiv-gpt4, irs-1040gi, irs-w2 and
wiki-cmyk-topic by design); on arxiv-attention, census-brief and
xfa_filled_imm1344e, where main is pixel-identical to the original, so is
every candidate. Exact lane (`--target-dpi 0`, no downsampling): every
candidate except `inline_nogroup` is 0 px against the ORIGINAL (and against
main's exact output) in all three renderers at both resolutions, on every
file it changed; `inline_nogroup` again differs in PDFium only, by the same
counts as on defaults.

## Stop bar

Bar: pixel-identical candidates together >= 100 KB on defaults over the 32
files. Measured: `drop_alpha0` alone -541,076 B; `matrix` -50,293 and
`resdedupe` -54,413 (mostly the cells `drop_alpha0` removes, so they
overlap); `formtype` -1,091. Cleared; Phase 2 builds `drop_alpha0`,
`matrix`, `formtype` and `resdedupe`.

## Not pursued (measured, small)

Other spec-default keys in top-level stream dicts of the main outputs:
`/Decode [0 1]` 204 x (2,448 B, only a default for some image types),
DecodeParms `/BitsPerComponent 8` 127 x (4,675 B), `/Colors 1` 104 x
(936 B), group `/Type /Group` 58 x (638 B), `/Interpolate false` and
`/ImageMask false` 0. Image dicts are outside this card.

## Phase 2: what shipped (`src/formslim.rs`) and what it measured

Built: `drop_alpha0` (`drop_invisible_group_paints`), `matrix` + `formtype`
(`slim_form_dicts`) and `resdedupe` (`share_form_resources`). Not built:
`type` (an optional identifier, not a default value), `inline_nogroup`
(PDFium pixels move), `inline_group_a1` (nothing to inline).

Gates decided once on the input (`formslim::Gate::decide`): encrypted,
signed (any `detect_signatures` finding, which includes `/Perms /UR3`)
and PDF/A-claiming documents get none of the three passes; the removal
also needs no knockout group anywhere and no Type 3 glyph that invokes an
XObject; the removal and the matrix/FormType slimming need the raw file to
hold no real literal that lopdf's `f32` loads as exactly 0 (removal) or as
0 or 1 (slimming) while its decimal value differs, and every object stream
readable (`reals::literals_may_collapse_to`). irs-w2 carries a UR3
usage-rights signature, so its forms are left as main writes them.

32 files, NEW (branch head) vs main `f7160e1`:

- defaults: main 95,971,881 B -> 95,414,287 B (-557,594, -0.58%)
- all options (label kept): 86,492,700 -> 85,935,049 B (-557,651, -0.64%)
- `--target-dpi 0`: 125,610,337 -> 125,052,730 B (-557,607)

Changed files (defaults / all options): arxiv-attention -554,531 / -554,523
(1,468,250 -> 913,719; 984,122 -> 429,599), arxiv-gpt4 -2,761 / -2,757,
irs-1040gi -112 / -122, arxiv-diffusion -82 / -82, census-brief -64 / -65,
wiki-cmyk-topic -44 / -102. The other 26 files are byte-identical to main in
every lane, the five PDF/A files included.

Checks on NEW: every output never larger than main or the input; second
pass byte-identical on all 96 (file, lane) pairs; `stale.py` clean on all
96; for the 18 changed pairs `pdftotext` identical to main and to the
original and Ghostscript nullpage silent. Three-renderer pixel check of the
18 changed pairs (every page, 100 and 300 dpi): 0 px against main's output
everywhere; in the exact lane also 0 px against the original. Positive
control re-run against the new output (one cell at ca 1/255 removed):
poppler 185, PDFium 187, gs 204 px flagged. veraPDF on the five PDF/A files
(original, main and new, defaults and all options): all 25 compliant, 0
failed rules; new is byte-identical to main on all ten PDF/A outputs.

arxiv-attention after the change: 388 cells remain (0 < ca <= 1), every
one still a separate form; their remaining overhead is the price of the
pixel-identity rule (merging them is the rounding-level change X rejected).
