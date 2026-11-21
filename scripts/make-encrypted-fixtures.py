"""Build the encrypted test fixtures (qpdf via pikepdf).

usage: python -P scripts/make-encrypted-fixtures.py OUTDIR [--all]

The small set lives in fixtures/encrypted/ (read by src/encrypt.rs tests).

Without --all only the small set the Rust tests read is written. With --all the
full variant matrix (every revision x permissions x /EncryptMetadata x object
streams x user password) used by the measurement in
docs/hunts/encrypted-inputs-notes.md is written too.

Every file is the same two-page document, built to be worth rewriting: page
content spelled with six-decimal numbers (the content minifier shortens them),
an uncompressed 64x64 RGB image, a Form XObject whose /BBox carries a real
literal an f32 cannot hold, strings with parentheses, backslashes and a CR in
the Info dictionary, an annotation, an outline, a form field, a catalog and a
page-level XMP packet, and an embedded file whose stream dictionary holds a
string (/Params /CheckSum), so strings in non-stream objects, in a stream
dictionary and inside object streams are all exercised.

Owner password of every fixture: "owner". User password: empty, or "secret"
for the *-userpw files.
"""
import sys
import zlib

import pikepdf
from pikepdf import Array, Dictionary, Name, Stream, String

OWNER = "owner"


def content(page):
    ops = [b"q 0.200000 0.300000 0.700000 RG 1.000000 w"]
    for i in range(150):
        x = 40.000000 + (i * 3.5) % 520
        y = 120.000000 + (i * 7.25) % 560
        ops.append(b"%.6f %.6f m %.6f %.6f l S" % (x, y, x + 20.0, y + 9.0))
    ops.append(b"Q")
    ops.append(b"BT /F1 18.000000 Tf 72.000000 740.000000 Td (Encrypted fixture page %d) Tj ET" % page)
    ops.append(b"q 128.000000 0 0 128.000000 400.000000 600.000000 cm /Im1 Do Q")
    ops.append(b"q 1 0 0 1 72.000000 300.000000 cm /Fx1 Do Q")
    return b"\n".join(ops) + b"\n"


def image_bytes():
    rows = bytearray()
    for y in range(64):
        for x in range(64):
            rows += bytes(((x * 4) & 255, (y * 4) & 255, ((x ^ y) * 4) & 255))
    return bytes(rows)


XMP = b"""<?xpacket begin="\xef\xbb\xbf" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title><rdf:Alt><rdf:li xml:lang="x-default">Encrypted fixture %s</rdf:li></rdf:Alt></dc:title></rdf:Description>
</rdf:RDF></x:xmpmeta>
<?xpacket end="w"?>"""


def build(page_meta=True):
    pdf = pikepdf.new()
    font = pdf.make_indirect(Dictionary(Type=Name.Font, Subtype=Name.Type1, BaseFont=Name.Helvetica))
    img = Stream(pdf, image_bytes())
    img.Type = Name.XObject
    img.Subtype = Name.Image
    img.Width = 64
    img.Height = 64
    img.ColorSpace = Name.DeviceRGB
    img.BitsPerComponent = 8
    img = pdf.make_indirect(img)
    form = Stream(pdf, b"0 0 1 rg 0 0 100.000000 50.000000 re f\n")
    form.Type = Name.XObject
    form.Subtype = Name.Form
    form.BBox = Array([0, 0, 100, 50])
    form = pdf.make_indirect(form)
    for n in (1, 2):
        page = pikepdf.Page(pdf.add_blank_page(page_size=(612, 792)))
        page.obj.Contents = pdf.make_indirect(Stream(pdf, content(n)))
        page.obj.Resources = Dictionary(
            Font=Dictionary(F1=font), XObject=Dictionary(Im1=img, Fx1=form)
        )
        if page_meta:
            meta = Stream(pdf, XMP % b"page")
            meta.Type = Name.Metadata
            meta.Subtype = Name.XML
            page.obj.Metadata = pdf.make_indirect(meta)
        annot = Dictionary(
            Type=Name.Annot, Subtype=Name.Text, Rect=Array([300, 700, 320, 720]),
            Contents=String("Note (with parens) and a \\ backslash"), T=String("Reviewer"),
        )
        page.obj.Annots = pdf.make_indirect(Array([pdf.make_indirect(annot)]))
    cat = pdf.Root
    meta = Stream(pdf, XMP % b"catalog")
    meta.Type = Name.Metadata
    meta.Subtype = Name.XML
    cat.Metadata = pdf.make_indirect(meta)
    # Outline with two entries.
    outlines = pdf.make_indirect(Dictionary(Type=Name.Outlines))
    first = pdf.make_indirect(Dictionary(Title=String("Chapter (one)"), Parent=outlines,
                                         Dest=Array([pdf.pages[0].obj, Name.Fit])))
    second = pdf.make_indirect(Dictionary(Title=String("Chapter two\r\nwith CR"), Parent=outlines,
                                          Dest=Array([pdf.pages[1].obj, Name.Fit]), Prev=first))
    first.Next = second
    outlines.First = first
    outlines.Last = second
    outlines.Count = 2
    cat.Outlines = outlines
    # A text field with a value.
    field = pdf.make_indirect(Dictionary(
        FT=Name.Tx, T=String("name"), V=String("Ada (Lovelace)"), Rect=Array([72, 650, 272, 670]),
        Type=Name.Annot, Subtype=Name.Widget, P=pdf.pages[0].obj, DA=String("/Helv 0 Tf 0 g"),
    ))
    pdf.pages[0].obj.Annots.append(field)
    cat.AcroForm = Dictionary(Fields=Array([field]))
    # Embedded file: its stream dictionary carries a string.
    data = b"embedded payload " * 40
    ef = Stream(pdf, data)
    ef.Type = Name.EmbeddedFile
    import hashlib
    ef.Params = Dictionary(Size=len(data), CheckSum=String(hashlib.md5(data).digest()))
    ef = pdf.make_indirect(ef)
    spec = pdf.make_indirect(Dictionary(Type=Name.Filespec, F=String("note.txt"), UF=String("note.txt"),
                                        EF=Dictionary(F=ef)))
    cat.Names = Dictionary(EmbeddedFiles=Dictionary(Names=Array([String("note.txt"), spec])))
    pdf.docinfo[Name.Title] = String("Fixture (title) with \\ and \r CR")
    pdf.docinfo[Name.Author] = String("picamatl tests")
    pdf.docinfo[Name.Keywords] = String(bytes(range(0, 256, 7)))
    return pdf


RESTRICTED = pikepdf.Permissions(
    accessibility=True, extract=False, modify_annotation=False, modify_assembly=False,
    modify_form=False, modify_other=False, print_lowres=True, print_highres=False,
)
FULL = pikepdf.Permissions()


def variants(full):
    # (name, R, aes, metadata, perms, objstm, user[, page_meta])
    small = [
        ("r3-rc4-128-restricted", 3, False, True, RESTRICTED, False, ""),
        ("r4-aes-objstm", 4, True, True, RESTRICTED, True, ""),
        ("r6-aes256-nometa-catonly-objstm", 6, True, False, RESTRICTED, True, "", False),
        ("r4-aes-nometa-pagemeta", 4, True, False, RESTRICTED, False, ""),
        ("r4-aes-userpw", 4, True, True, RESTRICTED, False, "secret"),
    ]
    if not full:
        return small
    out = []
    for r, aes, label in ((2, False, "r2-rc4-40"), (3, False, "r3-rc4-128"), (4, False, "r4-rc4-128"),
                          (4, True, "r4-aes128"), (6, True, "r6-aes256")):
        for pname, perms in (("full", FULL), ("restricted", RESTRICTED)):
            metas = (True, False) if r >= 4 else (True,)
            for meta in metas:
                for objstm in (False, True):
                    name = f"{label}-{pname}-{'meta' if meta else 'nometa'}-{'objstm' if objstm else 'classic'}"
                    out.append((name, r, aes, meta, perms, objstm, ""))
        out.append((f"{label}-userpw", r, aes, True, RESTRICTED, False, "secret"))
        if r >= 4:
            # /EncryptMetadata false with the catalog XMP as the only
            # metadata stream: the variant picamatl re-encrypts (a page-level
            # packet makes it decline; see src/encrypt.rs).
            for objstm in (False, True):
                name = f"{label}-restricted-nometa-catonly-{'objstm' if objstm else 'classic'}"
                out.append((name, r, aes, False, RESTRICTED, objstm, "", False))
    return out


def main():
    outdir = sys.argv[1]
    full = "--all" in sys.argv
    for name, r, aes, meta, perms, objstm, user, *rest in variants(full):
        pdf = build(page_meta=rest[0] if rest else True)
        # /EncryptMetadata exists from R4 on; qpdf refuses the flag below that.
        # R3 with a 40-bit key (adobe-spec.pdf's variant) is not a qpdf option:
        # R3 is always 128-bit there, R2 is the 40-bit one. The Rust tests build
        # R3/40 with lopdf instead.
        # (pikepdf wants metadata=False below R4; R2/R3 always encrypt the XMP.)
        kw = {"metadata": meta if r >= 4 else False}
        enc = pikepdf.Encryption(owner=OWNER, user=user, R=r, aes=aes, allow=perms, **kw)
        try:
            pdf.save(
                f"{outdir}/{name}.pdf", encryption=enc, compress_streams=False,
                object_stream_mode=pikepdf.ObjectStreamMode.generate if objstm else pikepdf.ObjectStreamMode.disable,
                static_id=True, deterministic_id=False,
            )
        except ValueError as e:
            # qpdf has no RC4 + R4 combination with the XMP encrypted.
            print(f"SKIP {name}: {e}")
            continue
        print(name)


if __name__ == "__main__":
    main()
