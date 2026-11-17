"""Measure-first probe for card t_baa10fa5 (form XObject overhead, pixel-identical only).
Applies ONE candidate to the ORIGINAL with pikepdf; the result is then run through the main
binary so the number includes picamatl's own passes. Every candidate run first re-serializes
every content stream that holds a form Do (parse+unparse) so 'null' is the right baseline.
Usage: python -I probe.py <in.pdf> <out.pdf> <null|matrix|resdedupe|formtype|type|inline_nogroup|inline_group_a1|drop_alpha0>
Prints one JSON line of counts."""
import sys, json, collections
import pikepdf
from pikepdf import Name

src, dst, cand = sys.argv[1], sys.argv[2], sys.argv[3]
pdf = pikepdf.open(src)
cnt = collections.Counter()

forms = [o for o in pdf.objects if isinstance(o, pikepdf.Stream) and o.get('/Subtype') == '/Form']
IDENT = [1, 0, 0, 1, 0, 0]
PATH_ONLY = {'m', 'l', 'c', 'v', 'y', 'h', 're', 'f', 'F', 'f*', 'S', 's', 'B', 'B*', 'b', 'b*', 'n',
             'W', 'W*', 'q', 'Q', 'cm', 'g', 'G', 'rg', 'RG', 'k', 'K', 'cs', 'CS', 'sc', 'SC', 'scn',
             'SCN', 'gs', 'w', 'J', 'j', 'M', 'd', 'ri', 'i'}

def any_knockout():
    for o in pdf.objects:
        if isinstance(o, (pikepdf.Dictionary, pikepdf.Stream)):
            g = o.get('/Group') if isinstance(o, (pikepdf.Dictionary, pikepdf.Stream)) else None
            if isinstance(g, pikepdf.Dictionary) and bool(g.get('/K', False)):
                return True
    return False

# --- holders: every page and every form whose resources name a form XObject
def holders():
    out = []
    for p in pdf.pages:
        out.append(('page', p.obj))
    for f in forms:
        out.append(('form', f))
    return out

def content_ops(kind, h):
    if kind == 'page':
        return list(pikepdf.parse_content_stream(h))
    return list(pikepdf.parse_content_stream(h))

def write_back(kind, h, ops):
    data = pikepdf.unparse_content_stream(ops)
    if kind == 'page':
        h.Contents = pdf.make_stream(data)
    else:
        h.write(data)

def egs_of(res):
    return res.get('/ExtGState', {}) if res is not None else {}

def num(x):
    try: return float(x)
    except Exception: return None

def is_default_egs(g):
    return (str(g.get('/BM', '/Normal')) in ('/Normal', '/Compatible') and num(g.get('/CA', 1)) == 1
            and num(g.get('/ca', 1)) == 1 and str(g.get('/SMask', '/None')) == '/None')

# uses of each form across all resource dicts (by objgen), and as annotation appearances
uses = collections.Counter()
for kind, h in holders():
    res = h.get('/Resources')
    xo = res.get('/XObject', {}) if res is not None else {}
    for k in xo.keys():
        v = xo[k]
        if isinstance(v, pikepdf.Stream): uses[v.objgen] += 1
for p in pdf.pages:
    for a in p.obj.get('/Annots', []) or []:
        ap = a.get('/AP') if isinstance(a, pikepdf.Dictionary) else None
        if ap is None: continue
        for k in ap.keys():
            v = ap[k]
            vs = [v] if isinstance(v, pikepdf.Stream) else ([v[x] for x in v.keys()] if isinstance(v, pikepdf.Dictionary) else [])
            for s in vs:
                if isinstance(s, pikepdf.Stream): uses[s.objgen] += 100  # never inline/remove AP forms

def null_roundtrip():
    for kind, h in holders():
        res = h.get('/Resources')
        if res is None or '/XObject' not in res: continue
        if not any(isinstance(res.XObject[k], pikepdf.Stream) and res.XObject[k].get('/Subtype') == '/Form'
                   for k in res.XObject.keys()):
            continue
        write_back(kind, h, content_ops(kind, h)); cnt['holders_rewritten'] += 1

null_roundtrip()

if cand == 'matrix':
    for f in forms:
        m = f.get('/Matrix')
        if m is not None and [num(v) for v in m] == IDENT:
            del f['/Matrix']; cnt['matrix_dropped'] += 1
elif cand == 'resdedupe':
    groups = collections.defaultdict(list)
    for f in forms:
        r = f.get('/Resources')
        if r is not None and not r.is_indirect:
            groups[r.unparse()].append(f)
    for key, fs in groups.items():
        if len(fs) < 2: continue
        shared = pdf.make_indirect(pikepdf.Dictionary(fs[0].Resources))
        for f in fs: f.Resources = shared
        cnt['res_groups'] += 1; cnt['res_forms'] += len(fs)
elif cand == 'formtype':
    for f in forms:
        if num(f.get('/FormType', 0)) == 1:
            del f['/FormType']; cnt['formtype_dropped'] += 1
elif cand == 'type':
    for f in forms:
        if str(f.get('/Type', '')) == '/XObject':
            del f['/Type']; cnt['type_dropped'] += 1
elif cand in ('inline_nogroup', 'inline_group_a1', 'drop_alpha0'):
    knock = any_knockout()
    cnt['file_has_knockout'] = int(knock)
    for kind, h in holders():
        res = h.get('/Resources')
        if res is None or '/XObject' not in res: continue
        xo = res.XObject; egs = egs_of(res)
        ops = content_ops(kind, h)
        # alpha tracking: page starts at ca=1; a transparency-group form starts at 1 (11.6.6);
        # any other form starts unknown (inherits from its caller).
        start = 1.0 if (kind == 'page' or h.get('/Group') is not None) else None
        st = [{'ca': start, 'CA': start, 'BM': '/Normal' if start is not None else None,
               'SMask': '/None' if start is not None else None}]
        new_ops = []; changed = False; removed_names = collections.Counter(); kept_names = collections.Counter()
        for operands, op in ops:
            o = str(op)
            if o == 'q': st.append(dict(st[-1]))
            elif o == 'Q':
                if len(st) > 1: st.pop()
            elif o == 'gs':
                g = egs.get(str(operands[0]))
                if g is not None:
                    for k in ('ca', 'CA'):
                        if '/' + k in g: st[-1][k] = num(g['/' + k])
                    if '/BM' in g: st[-1]['BM'] = str(g['/BM'])
                    if '/SMask' in g:
                        st[-1]['SMask'] = str(g['/SMask']) if isinstance(g['/SMask'], pikepdf.Name) else 'set'
            if o == 'Do':
                name = str(operands[0]); f = xo.get(name)
                if isinstance(f, pikepdf.Stream) and f.get('/Subtype') == '/Form':
                    s = st[-1]
                    if cand == 'drop_alpha0' and not knock and s['ca'] == 0 and uses[f.objgen] < 100:
                        fops = list(pikepdf.parse_content_stream(f))
                        sub = f.get('/Resources')
                        if all(str(x[1]) in PATH_ONLY for x in fops):
                            changed = True; removed_names[name] += 1; cnt['do_removed'] += 1
                            continue
                        cnt['alpha0_declined_ops'] += 1
                    if cand.startswith('inline') and uses[f.objgen] == 1 and not any(
                            k in f for k in ('/SMask', '/Ref', '/OC', '/OPI', '/StructParents', '/StructParent')):
                        grp = f.get('/Group')
                        ok = False
                        if cand == 'inline_nogroup' and grp is None: ok = True
                        if cand == 'inline_group_a1' and grp is not None and s['ca'] == 1 and s['CA'] == 1 \
                                and s['BM'] in ('/Normal', '/Compatible') and s['SMask'] == '/None' \
                                and not bool(grp.get('/K', False)) and not bool(grp.get('/I', False)):
                            ok = True
                        fops = list(pikepdf.parse_content_stream(f)) if ok else []
                        if ok and any(str(x[1]) == 'INLINE IMAGE' or str(x[1]) == 'BI' for x in fops): ok = False
                        if ok:
                            sub = f.get('/Resources') or pikepdf.Dictionary()
                            ren = {}
                            for cat in sub.keys():
                                d = sub[cat]
                                if not isinstance(d, pikepdf.Dictionary): continue
                                if cat not in res: res[cat] = pikepdf.Dictionary()
                                for k in list(d.keys()):
                                    cnt['ren'] += 1
                                    nk = f"{k[1:]}_i{cnt['ren']}"
                                    res[cat][Name('/' + nk)] = d[k]
                                    ren[k] = Name('/' + nk)
                            def rn(v):
                                if isinstance(v, pikepdf.Name) and str(v) in ren: return ren[str(v)]
                                return v
                            m = f.get('/Matrix', pikepdf.Array(IDENT)); bb = [num(v) for v in f.BBox]
                            x0, y0, x1, y1 = min(bb[0], bb[2]), min(bb[1], bb[3]), max(bb[0], bb[2]), max(bb[1], bb[3])
                            new_ops.append(pikepdf.ContentStreamInstruction([], pikepdf.Operator('q')))
                            if [num(v) for v in m] != IDENT:
                                new_ops.append(pikepdf.ContentStreamInstruction(list(m), pikepdf.Operator('cm')))
                            new_ops.append(pikepdf.ContentStreamInstruction([x0, y0, x1 - x0, y1 - y0], pikepdf.Operator('re')))
                            new_ops.append(pikepdf.ContentStreamInstruction([], pikepdf.Operator('W')))
                            new_ops.append(pikepdf.ContentStreamInstruction([], pikepdf.Operator('n')))
                            for operands2, op2 in fops:
                                new_ops.append(pikepdf.ContentStreamInstruction([rn(v) for v in operands2], op2))
                            new_ops.append(pikepdf.ContentStreamInstruction([], pikepdf.Operator('Q')))
                            removed_names[name] += 1; changed = True; cnt['inlined'] += 1
                            continue
                    kept_names[name] += 1
            new_ops.append(pikepdf.ContentStreamInstruction(operands, op))
        if changed:
            write_back(kind, h, new_ops)
            for n in removed_names:
                if kept_names[n] == 0 and n in xo:
                    del xo[n]
pdf.remove_unreferenced_resources() if False else None
pdf.save(dst)
print(json.dumps(dict(cnt)))
