"""Positive controls for the pixel comparator: remove exactly ONE group-form Do from
arxiv-attention: mode 'max' = the cell painted with the largest ca, 'min' = smallest ca > 0.
Usage: python -I control.py in.pdf out.pdf max|min"""
import sys, pikepdf
pdf = pikepdf.open(sys.argv[1]); mode = sys.argv[3]
best = None
for o in pdf.objects:
    if not isinstance(o, pikepdf.Stream) or o.get('/Subtype') != '/Form': continue
    res = o.get('/Resources')
    if res is None or '/XObject' not in res: continue
    egs = res.get('/ExtGState', {}); xo = res.XObject
    st = [1.0]
    for i, (operands, op) in enumerate(pikepdf.parse_content_stream(o)):
        op = str(op)
        if op == 'q': st.append(st[-1])
        elif op == 'Q': st.pop()
        elif op == 'gs':
            g = egs.get(str(operands[0]))
            if g is not None and '/ca' in g: st[-1] = float(g['/ca'])
        elif op == 'Do':
            f = xo.get(str(operands[0]))
            if f is None or f.get('/Group') is None or st[-1] <= 0: continue
            key = st[-1] if mode == 'max' else -st[-1]
            if best is None or key > best[0]: best = (key, o, i, st[-1])
_, holder, idx, ca = best
ops = list(pikepdf.parse_content_stream(holder))
del ops[idx]
holder.write(pikepdf.unparse_content_stream(ops))
pdf.save(sys.argv[2])
print('removed one Do at ca', ca)
