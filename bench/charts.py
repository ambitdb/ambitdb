"""Draws the README benchmark charts from a results file written by bench/run.py.

Usage:  python3 bench/charts.py [bench/results/FILE.json]    (default: the newest results file)

Writes assets/bench/{reach,diff,pairs}.svg and a -dark.svg of each, for GitHub's dark theme. Every number comes from the results file; nothing is
typed in by hand. Bars use a log scale, because the engines differ by up to four orders of
magnitude. AmbitDB (the server) is purple; every other engine is gray, and every bar carries its
name and value, so color is never the only way to tell them apart.
"""

import json
import math
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT = ROOT / "assets" / "bench"

# Which engines appear, in the README's names. The CLI row stays in the full table only.
SHOW = {
    "ambitdb-server": "AmbitDB",
    "duckdb": "DuckDB",
    "postgres": "PostgreSQL",
    "neo4j": "Neo4j",
    "kuzu": "Kuzu",
}

W = 760
LABEL_X = 150  # right edge of engine names
BAR_X0 = 162  # where bars start
BAR_X1 = 600  # where the longest bar may end
ROW_H = 34
BAR_H = 16
TOP = 40
FONT = "-apple-system, BlinkMacSystemFont, 'Segoe UI', Helvetica, Arial, sans-serif"

THEMES = {
    # GitHub's own text and border colors for each theme; bars validated for contrast on both.
    "light": {"text": "#1f2328", "muted": "#59636e", "grid": "#eaeef2", "us": "#7C3AED", "them": "#8C959F"},
    "dark": {"text": "#f0f6fc", "muted": "#9198a1", "grid": "#262c36", "us": "#8B5CF6", "them": "#6E7681"},
}


def style(theme: str) -> str:
    c = THEMES[theme]
    return (
        f".t{{font:13px {FONT};fill:{c['text']}}} .m{{font:12px {FONT};fill:{c['muted']}}} .b{{font-weight:600}} "
        f".grid{{stroke:{c['grid']};stroke-width:1}} .us{{fill:{c['us']}}} .them{{fill:{c['them']}}}"
    )


def why_failed(error: str) -> str:
    """A short, true reason for a bar that has no time."""
    e = error.lower()
    if "temp_file_limit" in e or "no space left" in e:
        return "failed: temporary files passed the 8 GB limit"
    if "memory" in e:
        return "failed: out of memory"
    return "failed"


def fmt(ms: float) -> str:
    if ms >= 1000:
        s = ms / 1000
        return f"{s:.0f} s" if s >= 10 else f"{s:.1f} s"
    if ms >= 10:
        return f"{ms:.0f} ms"
    if ms >= 1:
        return f"{ms:.1f} ms"
    return f"{ms:.2f} ms"


def bar_path(x0: float, y: float, x1: float, h: float, r: float = 4) -> str:
    """A bar square at the baseline (left) with a rounded data end (right)."""
    r = min(r, (x1 - x0) / 2, h / 2)
    return (
        f"M{x0:.1f},{y:.1f} H{x1 - r:.1f} Q{x1:.1f},{y:.1f} {x1:.1f},{y + r:.1f} "
        f"V{y + h - r:.1f} Q{x1:.1f},{y + h:.1f} {x1 - r:.1f},{y + h:.1f} H{x0:.1f} Z"
    )


def chart(title: str, rows: list[tuple[str, float | None, bool]], theme: str) -> str:
    """rows: (engine, milliseconds or a reason it has none, is_ambitdb). Fastest first."""
    vals = [v for _, v, _ in rows if isinstance(v, float)]
    # Start the scale a decade below the fastest bar when it sits near a power of ten, so the
    # fastest engine still gets a visible bar.
    m = math.log10(min(vals))
    lo = 10 ** (math.floor(m) - (1 if m - math.floor(m) < 0.3 else 0))
    hi = 10 ** math.ceil(math.log10(max(vals) * 1.0001))
    span = math.log10(hi) - math.log10(lo)

    def x(v: float) -> float:
        return BAR_X0 + (math.log10(v) - math.log10(lo)) / span * (BAR_X1 - BAR_X0)

    h = TOP + ROW_H * len(rows) + 34
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {h}" width="{W}" height="{h}" role="img" '
        f'aria-label="{title}">',
        f"<style>{style(theme)}</style>",
        f'<text class="m" x="{BAR_X0}" y="20">{title}</text>',
    ]
    # Gridlines at every power of ten, labelled under the bars.
    axis_y = TOP + ROW_H * len(rows) + 4
    p = lo
    while p <= hi * 1.0001:
        gx = x(p)
        out.append(f'<line class="grid" x1="{gx:.1f}" x2="{gx:.1f}" y1="{TOP - 8}" y2="{axis_y}"/>')
        out.append(f'<text class="m" x="{gx:.1f}" y="{axis_y + 18}" text-anchor="middle">{fmt(p)}</text>')
        p *= 10
    for i, (name, v, us) in enumerate(rows):
        y = TOP + i * ROW_H
        cls = "t b" if us else "t"
        out.append(f'<text class="{cls}" x="{LABEL_X}" y="{y + BAR_H - 3}" text-anchor="end">{name}</text>')
        if isinstance(v, str):
            out.append(f'<text class="m" x="{BAR_X0 + 6}" y="{y + BAR_H - 3}">{v}</text>')
            continue
        x1 = max(x(v), BAR_X0 + 3)
        out.append(f'<path class="{"us" if us else "them"}" d="{bar_path(BAR_X0, y, x1, BAR_H)}"/>')
        out.append(f'<text class="{cls}" x="{x1 + 8:.1f}" y="{y + BAR_H - 3}">{fmt(v)}</text>')
    out.append("</svg>")
    return "\n".join(out) + "\n"


def main():
    files = sorted((ROOT / "bench" / "results").glob("*.json"), key=lambda f: f.stat().st_mtime)
    path = Path(sys.argv[1]) if len(sys.argv) > 1 else files[-1]
    res = json.loads(path.read_text())
    size = max(res["sizes"], key=lambda s: s["people"])
    who = f"{size['people']:,} people, {size['edges'] / 1e6:.1f}M connections"
    OUT.mkdir(parents=True, exist_ok=True)

    def rows(field: str):
        r = []
        for key, label in SHOW.items():
            e = size["engines"].get(key)
            if not e or "error" in e:
                continue
            v = e.get(field)
            v = float(v) if isinstance(v, (int, float)) else v
            if field == "pairs_s":
                if e.get("pairs") == "timeout":
                    v = "did not finish in 10 min"
                elif e.get("pairs") == "failed":
                    v = why_failed(e.get("pairs_error", ""))
                else:
                    v = v * 1e3
            r.append((label, v, key == "ambitdb-server"))
        return sorted(r, key=lambda t: (isinstance(t[1], str), t[1] if isinstance(t[1], float) else 0))

    charts = {
        "reach": ("reach_p50_ms", f"Median time · {who} · lower is better"),
        "diff": ("diff_p50_ms", f"Median time · {who} · lower is better"),
        "pairs": ("pairs_s", f"Total time · {who} · lower is better"),
    }
    for name, (field, title) in charts.items():
        for theme, suffix in (("light", ""), ("dark", "-dark")):
            (OUT / f"{name}{suffix}.svg").write_text(chart(title, rows(field), theme))
        print(f"wrote {OUT / name}.svg and {name}-dark.svg")


if __name__ == "__main__":
    main()
