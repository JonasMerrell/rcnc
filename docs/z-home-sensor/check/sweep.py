"""Crash sweep: Z home sensor bracket + sensor (x carrier) and target (z carrier) against the DMC2.json
machine model over full Z and X travel. Point-cloud distance (KD tree), 0.4 mm surface sampling."""
import json, zlib, base64, struct, sys
import numpy as np, trimesh
from scipy.spatial import cKDTree
HERE = sys.argv[1]
d = json.load(open('/home/jonas/.config/cad-rust-app/machines/DMC2.json'))
tz, tx, ty = d['travel'][2], d['travel'][0], d['travel'][1]
def mesh(p):
    raw = zlib.decompress(base64.b64decode(p['mesh'])); n = len(raw)//4
    v = np.array(struct.unpack('<%df' % n, raw[:n*4])).reshape(-1, 3, 3)
    return trimesh.Trimesh(vertices=v.reshape(-1, 3), faces=np.arange(len(v)*3).reshape(-1, 3), process=True)
def pts(m, spacing=0.7):
    area = m.area; n = int(min(area/spacing**2, 3_000_000))
    p, _ = trimesh.sample.sample_surface(m, n)
    return np.vstack([p, m.vertices])
def cyl_x(r, x0, x1, y, z):
    c = trimesh.creation.cylinder(radius=r, height=x1-x0, sections=48)
    c.apply_transform(trimesh.transformations.rotation_matrix(np.pi/2, [0, 1, 0]))
    c.apply_translation([(x0+x1)/2, y, z]); return c
br = trimesh.load(f'{HERE}/bracket-machine-coords.stl')
xg = {'bracket': br,
      'sensor': cyl_x(4.0, 61.75, 108.75, -250, 330),
      'inner nut+washer': cyl_x(8.0, 63.9, 69.5, -250, 330),
      'outer washer+nut': cyl_x(8.0, 79.5, 85.1, -250, 330),
      'boot + cable bend allowance': trimesh.creation.box(bounds=[[108.75, -262, 318], [150, -200, 345]])}
# sensor slot travel: sensor stack may sit 6 mm higher or lower
target = cyl_x(4.75, 58.0, 60.75, -250, 318)
parts = {c: [] for c in ['base', 'x', 'y', 'z']}
for p in d['parts']:
    parts[p['carrier']].append((p['name'], mesh(p)))
def mind(A, B, shift):
    """min distance between point sets A (moved by shift) and B (KD tree)."""
    dd, _ = B.query(A + shift); return dd.min()
res = []
def sweep(nameA, PA, nameB, PB, axis, rng, step=1.0, M=15.0):
    lo, hi = PA.min(0), PA.max(0); blo, bhi = PB.min(0), PB.max(0)
    for a in range(3):
        if a != axis and (lo[a] > bhi[a] + M or hi[a] < blo[a] - M):
            res.append((M, nameA, nameB, 'xyz'[axis], 'never within (bbox)')); return
    t = cKDTree(PB); best = (1e9, None)
    steps = list(np.arange(rng[0], rng[1]+1e-9, 2.0)) + [rng[1]]
    for s in steps:
        if lo[axis] + s > bhi[axis] + M or hi[axis] + s < blo[axis] - M: continue
        sh = np.zeros(3); sh[axis] = s
        m = mind(PA, t, sh)
        if m < best[0]: best = (m, s)
    if best[0] < M:  # refine around the worst coarse step
        for s in np.arange(max(rng[0], best[1]-2), min(rng[1], best[1]+2)+1e-9, 0.25):
            sh = np.zeros(3); sh[axis] = s; m = mind(PA, t, sh)
            if m < best[0]: best = (m, s)
    print(f'  {nameA} vs {nameB}: {best[0]:.2f}', flush=True)
    res.append((min(best[0], M), nameA, nameB, 'xyz'[axis], best[1] if best[0] < M else '>=15 everywhere')); return best
# group points, plus the slot range (+-6 mm in z) for the sensor stack
XG = {}
for k, m in xg.items():
    p = pts(m)
    if k != 'bracket':
        p = np.vstack([p + [0, 0, dz] for dz in (-6, 0, 6)])
    XG[k] = p
roi = lambda P, lo, hi: P[np.all((P >= lo) & (P <= hi), axis=1)]
# 1) x group vs z carrier over Z travel (z parts move: shift A by -dz)
for nb, mb in parts['z']:
    PB = roi(pts(mb), [30, -300, -1e9], [200, -150, 1e9])
    if len(PB) == 0: continue
    for ka, PA in XG.items():
        sweep(ka, PA, 'Z/' + nb, PB, 2, (-tz[1], -tz[0]), 0.5)
# 2) target vs x carrier (saddle, blocks) and vs the bracket group
PT = pts(target, 0.2)
for nb, mb in parts['x'] + [('bracket+sensor ' + k, None) for k in XG]:
    PB = XG[nb.split('bracket+sensor ', 1)[1]] if mb is None else roi(pts(mb), [30, -300, -1e9], [200, -150, 1e9])
    if len(PB) == 0: continue
    sweep('target', PT, 'X/' + nb, PB, 2, (tz[0], tz[1]), 0.5)
# 3) x group vs base over X travel
for nb, mb in parts['base']:
    PB = roi(pts(mb, 1.0), [-400, -330, 280], [600, -150, 400])
    if len(PB) == 0: continue
    for ka, PA in XG.items():
        sweep(ka, PA, 'base/' + nb, PB, 0, (tx[0], tx[1]), 1.0)
# 4) x group vs y carrier: vertical gap only (y parts max z)
ymax = max(m.bounds[1][2] for _, m in parts['y']); xmin = min(P[:, 2].min() for P in XG.values())
res.append((xmin - ymax, 'x group lowest point', 'y carrier highest point (rack cover/setter/vise)', '-', 0))
res.sort()
for r in res[:40]:
    print(f'{r[0]:8.2f} mm  {r[1]:28s} vs {r[2]:55s} worst at d{r[3]}={r[4]}')
print('pairs checked:', len(res))
