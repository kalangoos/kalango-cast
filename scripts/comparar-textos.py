#!/usr/bin/env python3 -I
"""Compara onde cada texto está na tela do app com onde ele está no desenho (só leitura).

O app grava os textos com `KALANGO_CAST_DUMP_LAYOUT=<arquivo>` (uma linha JSON por texto, em coordenadas da janela);
o desenho vem do JSON do FigCraft (`figcraft-cli convert`). Os textos iguais são comparados: a borda esquerda (ou o
centro, se o texto é centralizado) e o centro vertical; um texto que o desenho repete é comparado com a ocorrência mais
perto. Lista os que estão fora por mais de `tol` px.
Uso: scripts/comparar-textos.py <ds.json> "<quadro>" <layout.jsonl> [tol]
"""
import json, sys

ds, frame_name, layout = sys.argv[1], sys.argv[2], sys.argv[3]
tol = float(sys.argv[4]) if len(sys.argv) > 4 else 2.0
d = json.load(open(ds))
N = d["nodes"]
frames = [n for n in N.values() if n.get("name") == frame_name]
if not frames:
    sys.exit("quadro não achado: " + frame_name)


def find(n):
    if n.get("name") == "Janela · Kalango Cast":
        return n
    for c in n.get("children", []):
        r = find(N[str(c)])
        if r:
            return r
    return None


root = find(frames[0]) or frames[0]
design = {}


def walk(n, ox, oy):
    tf = n.get("transform") or [1, 0, 0, 1, 0, 0]
    x, y = tf[4] + ox, tf[5] + oy
    if n["type"] == "text":
        t = n.get("characters", "").strip()
        if t:
            align = (n.get("style") or {}).get("text_align_horizontal", "left").lower()
            design.setdefault(t, []).append((x, y, n.get("width", 0), n.get("height", 0), align))
    for c in n.get("children", []):
        walk(N[str(c)], x, y)


for c in root.get("children", []):
    walk(N[str(c)], 0, 0)

off = []
seen = 0
for line in open(layout):
    a = json.loads(line)
    if "text" not in a:
        continue
    t = a["text"].strip()
    if t not in design:
        continue
    seen += 1

    def delta(d):
        x, y, w, h, align = d
        centred = a["xalign"] >= 0.4 or align == "center"
        ax = a["x"] + a["w"] / 2 if centred else a["x"]
        return ax - (x + w / 2 if centred else x), (a["y"] + a["h"] / 2) - (y + h / 2)

    best = min(design[t], key=lambda d: abs(delta(d)[0]) + abs(delta(d)[1]))
    dx, dy = delta(best)
    x, y = best[0], best[1]
    if abs(dx) > tol or abs(dy) > tol:
        off.append((abs(dx) + abs(dy), t, round(dx, 1), round(dy, 1), (round(a["x"]), round(a["y"])), (round(x), round(y))))
print(f"textos comparados: {seen}; fora por mais de {tol} px: {len(off)}")
for _, t, dx, dy, app_xy, ref_xy in sorted(off, reverse=True):
    print(f"  dx {dx:+6} dy {dy:+6}  app {app_xy}  desenho {ref_xy}  {t[:60]!r}")
