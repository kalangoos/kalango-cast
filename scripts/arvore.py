#!/usr/bin/env python3 -I
"""Imprime a árvore de camadas de um quadro do desenho (só leitura): nome, tipo, x/y relativos à janela, tamanho,
preenchimento, raio, texto e fonte. Uso: scripts/arvore.py <ds.json> "<nome do quadro>" [profundidade] [filtro]"""
import json, sys
d = json.load(open(sys.argv[1])); N = d["nodes"]; alvo = sys.argv[2]
prof = int(sys.argv[3]) if len(sys.argv) > 3 else 6
filtro = sys.argv[4] if len(sys.argv) > 4 else None
page = [N[str(p)] for p in d["pages"] if "Kalango Cast" in N[str(p)]["name"]][0]
def find(i):
    n = N[str(i)]
    if n.get("name") == alvo: return n
    for c in n.get("children", []):
        r = find(c)
        if r: return r
quadro = None
for c in page["children"]:
    quadro = find(c)
    if quadro: break
if not quadro: sys.exit("quadro não achado: " + alvo)
def cor(c):
    if isinstance(c, str): return c
    if isinstance(c, dict):
        v = [c.get(k, 0) for k in ("r", "g", "b")]
        if all(isinstance(x, (int, float)) and x <= 1 for x in v): v = [round(x * 255) for x in v]
        a = c.get("a", 1)
        return "#%02X%02X%02X" % tuple(int(x) for x in v) + ("" if a >= 1 else "@%.2f" % a)
    return str(c)
def fill(n):
    for f in n.get("fills") or []:
        if f.get("visible", True) and f.get("type") == "solid":
            return cor(f.get("color", "")) + ("" if f.get("opacity", 1) >= 1 else "@%.2f" % f["opacity"])
    return ""
def stroke(n):
    s = n.get("stroke") or {}
    for f in n.get("strokes") or []:
        if f.get("visible", True) and f.get("type") == "solid": return "borda " + cor(f.get("color", "")) + " %s" % s.get("weight", "")
    return ""
def show(n, ox, oy, dep):
    tf = n.get("transform") or [1, 0, 0, 1, 0, 0]
    x, y = tf[4] + ox, tf[5] + oy
    if filtro is None or filtro.lower() in (n.get("name") or "").lower() or n["type"] == "text":
        t = n.get("characters", "")
        st = n.get("style") or {}
        txt = (' "%s" %s %s %s' % (t[:60].replace("\n", " / "), st.get("font_family", ""), st.get("font_size", ""), st.get("font_style", ""))) if t else ""
        co = n.get("corners")
        r = (co.get("radius") if isinstance(co, dict) and co.get("radius") else (co if not isinstance(co, dict) else None)) if co else None
        lay = n.get("layout")
        if isinstance(lay, dict) and lay.get("mode") not in (None, "none"):
            txt += " {%s gap%s pad%s}" % (lay.get("mode"), lay.get("gap", lay.get("item_spacing", "")), lay.get("padding", ""))
        print("  " * dep + "%s [%s] %g,%g %gx%g %s %s%s%s" % (n.get("name"), n["type"], x, y, n.get("width", 0), n.get("height", 0),
              fill(n), stroke(n), (" r%s" % r) if r else "", txt))
    if dep < prof:
        # children of frames are relative to the frame; groups do not count
        bx, by = (x, y)
        for c in n.get("children", []):
            show(N[str(c)], bx, by, dep + 1)
tf0 = quadro.get("transform") or [1,0,0,1,0,0]
show(quadro, -tf0[4], -tf0[5], 0)
