#!/usr/bin/env python3 -I
"""Resumo de um quadro do desenho (só leitura): as regiões de 150 px ou mais e os textos de 11 px ou mais, com posições
relativas à janela do app quando o quadro tem "Janela · Kalango Cast". Uso: scripts/resumo.py <ds.json> "<quadro>" [prof] [min]"""
import json, sys
d = json.load(open(sys.argv[1])); N = d["nodes"]; alvo = sys.argv[2]
prof = int(sys.argv[3]) if len(sys.argv) > 3 else 6
minw = int(sys.argv[4]) if len(sys.argv) > 4 else 150
fr = [n for n in N.values() if n.get("name") == alvo]
if not fr: sys.exit("quadro não achado: " + alvo)
fr = fr[0]
def find(i):
    n = N[str(i)]
    if n.get("name") == "Janela · Kalango Cast": return n
    for c in n.get("children", []):
        r = find(c)
        if r: return r
win = None
for c in fr["children"]:
    win = win or find(c)
root = win or fr
tf0 = root.get("transform") or [1, 0, 0, 1, 0, 0]
SKIP = ("Trilho", "Barra de ferramentas", "app/", "Controles", "Buscar", "Barra superior", "Dock")
def walk(i, ox, oy, dep):
    n = N[str(i)]; tf = n.get("transform") or [1, 0, 0, 1, 0, 0]; x, y = tf[4] + ox, tf[5] + oy
    if n.get("name", "").startswith(SKIP): return
    if n["type"] in ("frame", "instance") and n.get("width", 0) >= minw:
        lay = n.get("layout") or {}
        extra = " {%s gap%s pad%s}" % (lay.get("mode"), lay.get("gap"), lay.get("padding")) if isinstance(lay, dict) and lay.get("mode") not in (None, "none") else ""
        print("  " * dep + "%s %d,%d %dx%d%s" % (n["name"][:64], x - tf0[4], y - tf0[5], n["width"], n["height"], extra))
    if n["type"] == "text" and n.get("style", {}).get("font_size", 0) >= 11:
        st = n["style"]
        print("  " * dep + '"%s" %d,%d %s %s' % (n["characters"][:110].replace("\n", " / "), x - tf0[4], y - tf0[5], st.get("font_size"), st.get("font_style")))
    if dep < prof:
        for c in n.get("children", []): walk(c, x, y, dep + 1)
for c in root["children"]: walk(c, tf0[4], tf0[5], 1)
