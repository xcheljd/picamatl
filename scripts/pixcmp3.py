"""Three-renderer pixel comparator (poppler pdftoppm, PDFium, Ghostscript png16m), RGB.
Usage: python -I pixcmp.py <workdir> <label> <dpi> <candidate.pdf> <ref1.pdf> [<ref2.pdf> ...]
Renders every page of every PDF with each renderer at <dpi>, and prints, per renderer, the
number of pages and of differing PIXELS (any channel) between the candidate and each ref.
Exit 1 if any candidate-vs-ref pixel differs or page counts differ."""
import os, sys, shutil, subprocess, glob, json
from concurrent.futures import ThreadPoolExecutor
import numpy as np
from PIL import Image
import pypdfium2 as pdfium

Image.MAX_IMAGE_PIXELS = None
if sys.argv[1] == '--pdfium':
    pdf, d, dpi = sys.argv[2], sys.argv[3], int(sys.argv[4])
    doc = pdfium.PdfDocument(pdf)
    for i in range(len(doc)):
        doc[i].render(scale=dpi / 72).to_pil().convert('RGB').save(
            os.path.join(d, f'p{i+1:05d}.png'), compress_level=1)
    sys.exit(0)
work, label, dpi = sys.argv[1], sys.argv[2], int(sys.argv[3])
docs = sys.argv[4:]

def render_poppler(pdf, d):
    subprocess.run(['pdftoppm', '-r', str(dpi), '-png', pdf, os.path.join(d, 'p')], check=True,
                   capture_output=True)
    return sorted(glob.glob(os.path.join(d, 'p*.png')))

def render_gs(pdf, d):
    subprocess.run(['gs', '-q', '-dNOPAUSE', '-dBATCH', '-dSAFER', '-sDEVICE=png16m', f'-r{dpi}',
                    f'-sOutputFile={d}/p%05d.png', pdf], check=True, capture_output=True)
    return sorted(glob.glob(os.path.join(d, 'p*.png')))

def render_pdfium_inproc(pdf, d):
    doc = pdfium.PdfDocument(pdf)
    out = []
    for i in range(len(doc)):
        bm = doc[i].render(scale=dpi / 72)
        p = os.path.join(d, f'p{i+1:05d}.png')
        bm.to_pil().convert('RGB').save(p, compress_level=1)
        out.append(p)
    doc.close()
    return out

def render_pdfium(pdf, d):
    # PDFium is not thread-safe: one process per document
    subprocess.run([sys.executable, '-I', os.path.abspath(__file__), '--pdfium', pdf, d, str(dpi)],
                   check=True, capture_output=True)
    return sorted(glob.glob(os.path.join(d, 'p*.png')))

R = {'poppler': render_poppler, 'pdfium': render_pdfium, 'gs': render_gs}
bad = False
res = {}
for rname, fn in R.items():
    dirs = []
    for k, pdf in enumerate(docs):
        d = os.path.join(work, f'{label}-{rname}-{dpi}-{k}')
        shutil.rmtree(d, ignore_errors=True); os.makedirs(d)
        dirs.append(d)
    with ThreadPoolExecutor(len(docs)) as ex:
        pages = list(ex.map(lambda a: fn(*a), zip(docs, dirs)))
    n = len(pages[0])
    line = {'renderer': rname, 'dpi': dpi, 'pages': n}
    for k in range(1, len(docs)):
        if len(pages[k]) != n:
            line[f'vs{k}'] = f'PAGECOUNT {n} != {len(pages[k])}'; bad = True; continue
        def cmp(i):
            a = np.asarray(Image.open(pages[0][i]).convert('RGB'))
            b = np.asarray(Image.open(pages[k][i]).convert('RGB'))
            if a.shape != b.shape: return -1
            return int(np.any(a != b, axis=2).sum())
        with ThreadPoolExecutor(8) as ex:
            diffs = list(ex.map(cmp, range(n)))
        tot = sum(abs(x) for x in diffs)
        line[f'vs{k}_px'] = tot
        line[f'vs{k}_pages'] = [i + 1 for i, x in enumerate(diffs) if x]
        if tot: bad = True
    for d in dirs: shutil.rmtree(d, ignore_errors=True)
    res[rname] = line
    print(label, json.dumps(line), flush=True)
sys.exit(1 if bad else 0)
