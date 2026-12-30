"""Draws the charts of RESULTS.md as SVG: ranked bars, Windgap highlighted.

The numbers are at the end of this file and come from the tables of
RESULTS.md. After a new run, change them here and run `task bench:charts`,
which writes docs/images/benchmark-*.svg. Needs Python 3 and nothing else.
"""
import pathlib
import sys
from xml.sax.saxutils import escape

SURFACE, INK, INK2, GRID, AXIS = "#ffffff", "#191919", "#666666", "#e7e7e7", "#c2c2c2"
ACCENT, REST = "#257de0", "#b0b0b0"
FONT = 'system-ui, -apple-system, "Segoe UI", Helvetica, Arial, sans-serif'
NAMES = {"agentgateway": "Agentgateway", "envoy": "Envoy Gateway", "istio": "Istio", "kgateway": "Kgateway",
         "nginx": "NGINX Gateway Fabric", "traefik": "Traefik", "windgap": "Windgap"}
PANEL_W, LABEL_W, VALUE_W, ROW, BAR, HEAD = 470, 150, 78, 24, 14, 58

def fmt(value, unit):
    if unit == "$": return f"${value:,.0f}"
    if isinstance(value, float) and value < 10: text = f"{value:.2f}".rstrip("0").rstrip(".")
    elif isinstance(value, float) and value < 100: text = f"{value:.1f}".rstrip("0").rstrip(".")
    else: text = f"{value:,.0f}"
    return f"{text} {unit}".strip()

def nice_max(top):
    from math import log10, floor
    step = 10 ** floor(log10(top))
    for m in (1, 1.5, 2, 2.5, 3, 4, 5, 6, 8, 10):
        if top <= m * step: return m * step
    return 10 * step

def panel(x, y, title, subtitle, unit, rows, better, notes=()):
    """rows: (key, value, mark). Sorted best first."""
    rows = sorted(rows, key=lambda r: r[1], reverse=(better == "higher"))
    plot_x, plot_w = x + LABEL_W, PANEL_W - LABEL_W - VALUE_W
    top = nice_max(max(r[1] for r in rows))
    out = [f'<text x="{x}" y="{y + 16}" font-size="14" font-weight="600" fill="{INK}">{escape(title)}</text>',
           f'<text x="{x}" y="{y + 34}" font-size="12" fill="{INK2}">{escape(subtitle)}</text>']
    y0 = y + HEAD
    height = ROW * len(rows)
    for frac in (0.5, 1.0):
        gx = plot_x + plot_w * frac
        out.append(f'<line x1="{gx:.1f}" y1="{y0 - 4}" x2="{gx:.1f}" y2="{y0 + height}" stroke="{GRID}" stroke-width="1"/>')
        out.append(f'<text x="{gx:.1f}" y="{y0 + height + 15}" font-size="11" fill="{INK2}" text-anchor="middle" style="font-variant-numeric: tabular-nums">{escape(fmt(top * frac, unit))}</text>')
    out.append(f'<text x="{plot_x}" y="{y0 + height + 15}" font-size="11" fill="{INK2}" text-anchor="middle">0</text>')
    for i, (key, value, mark) in enumerate(rows):
        cy = y0 + i * ROW + ROW / 2
        own = key == "windgap"
        weight = ' font-weight="600"' if own else ""
        out.append(f'<text x="{plot_x - 10}" y="{cy + 4:.1f}" font-size="12" fill="{INK}" text-anchor="end"{weight}>{escape(NAMES[key] + mark)}</text>')
        w = max(plot_w * value / top, 2)
        r = min(4, w / 2)
        by = cy - BAR / 2
        path = f"M{plot_x},{by} h{w - r:.1f} a{r},{r} 0 0 1 {r},{r} v{BAR - 2 * r} a{r},{r} 0 0 1 -{r},{r} h-{w - r:.1f} z"
        out.append(f'<path d="{path}" fill="{ACCENT if own else REST}"/>')
        out.append(f'<text x="{plot_x + w + 6:.1f}" y="{cy + 4:.1f}" font-size="12" fill="{INK}"{weight} style="font-variant-numeric: tabular-nums">{escape(fmt(value, unit))}</text>')
    out.append(f'<line x1="{plot_x}" y1="{y0 - 4}" x2="{plot_x}" y2="{y0 + height}" stroke="{AXIS}" stroke-width="1"/>')
    ny = y0 + height + 34
    for note in notes:
        out.append(f'<text x="{x}" y="{ny}" font-size="11" fill="{INK2}">{escape(note)}</text>')
        ny += 15
    return "\n".join(out)

def chart(path, label, panels, columns=2, note_rows=1):
    gap_x, gap_y, pad = 40, 30, 28
    panel_h = HEAD + ROW * 7 + 22 + 15 * note_rows + 8
    rows_n = -(-len(panels) // columns)
    width = pad * 2 + columns * PANEL_W + (columns - 1) * gap_x
    height = pad * 2 + rows_n * panel_h + (rows_n - 1) * gap_y
    body = []
    for i, spec in enumerate(panels):
        px = pad + (i % columns) * (PANEL_W + gap_x)
        py = pad + (i // columns) * (panel_h + gap_y)
        body.append(panel(px, py, **spec))
    svg = (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{width}" height="{height}" '
           f'role="img" aria-label="{escape(label)}" font-family=\'{FONT}\'>\n'
           f'<rect width="{width}" height="{height}" rx="8" fill="{SURFACE}"/>\n' + "\n".join(body) + "\n</svg>\n")
    open(path, "w").write(svg)

def rows(values, marks=None):
    marks = marks or {}
    return [(key, value, marks.get(key, "")) for key, value in values.items()]

# Where the charts go: the first argument, or docs/images of this repository.
out = sys.argv[1] if len(sys.argv) > 1 else pathlib.Path(__file__).resolve().parent.parent / "docs" / "images"
G = ["agentgateway", "envoy", "istio", "kgateway", "nginx", "traefik", "windgap"]
z = lambda *v: dict(zip(G, v))
chart(f"{out}/benchmark-data-plane.svg",
      "Data plane benchmark: Windgap next to six other Gateway API implementations",
      [dict(title="Throughput", subtitle="Requests a second, 256 connections. Higher is better", unit="",
            rows=rows(z(110456, 132135, 142798, 154692, 110722, 110412, 216439), {"nginx": " *"}),
            better="higher", notes=["* 1.0% of the requests failed"]),
       dict(title="Throughput for each CPU core", subtitle="Requests a second for each proxy core, 256 connections. Higher is better", unit="",
            rows=rows(z(23641, 28412, 25163, 30517, 39918, 20658, 52975), {"nginx": " *"}),
            better="higher", notes=["* 1.0% of the requests failed"]),
       dict(title="Proxy memory", subtitle="At 256 connections under full load. Lower is better", unit="MiB",
            rows=rows(z(69, 71, 66, 46, 78, 191, 47)), better="lower"),
       dict(title="Latency, 99th percentile", subtitle="At 5,000 requests a second over 64 connections. Lower is better", unit="ms",
            rows=rows(z(0.36, 0.35, 0.39, 0.38, 0.29, 0.36, 0.29)), better="lower")])
chart(f"{out}/benchmark-control-plane.svg",
      "Control plane benchmark with 5,000 routes: Windgap next to six other Gateway API implementations",
      [dict(title="Cost a year", subtitle="CPU and memory of 3 controllers and 30 proxies, 5,000 routes. Lower is better", unit="$",
            rows=rows(z(367, 11705, 7951, 7245, 24127, 9717, 158)), better="lower"),
       dict(title="All 5,000 routes served", subtitle="Seconds after the last route is created. Lower is better", unit="s",
            rows=rows(z(0.7, 3.6, 1.8, 2.3, 16.7, 36.3, 0.8)), better="lower"),
       dict(title="Proxy memory", subtitle="Most memory of the proxy with 5,000 routes. Lower is better", unit="MiB",
            rows=rows(z(90, 890, 1450, 969, 2998, 528, 33), {"traefik": " *"}), better="lower",
            notes=["* Traefik runs controller and proxy as one process"]),
       dict(title="Controller memory", subtitle="Most memory of the controller with 5,000 routes. Lower is better", unit="MiB",
            rows=rows(z(395, 1129, 1010, 1331, 451, 528, 119), {"traefik": " *"}), better="lower",
            notes=["* Traefik runs controller and proxy as one process"])])
