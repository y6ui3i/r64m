"""The graph at the README's top (R093, R198): docs/bench-graviton-light.svg and
docs/bench-graviton-dark.svg, drawn from a table of medians.

    python3 tools/bench-graph.py docs/bench-graviton.json

FILE.json: {"note": "the line under the graphs", "rows": [[label, native, r64m,
qemu], ...]}, each time in seconds (or any one unit along a row). The first graph is
r64m's time over native's (the line: three times, the owner's of 2026-12-03); the
second QEMU's over r64m's (the aim: twice, ADR 0020).
"""

import json
import sys
from pathlib import Path

THEMES = {
    "light": {"bg": "#fcfcfb", "ink": "#0b0b0b", "soft": "#52514e", "grid": "#e4e3df", "bar": "#2a78d6"},
    "dark": {"bg": "#1a1a19", "ink": "#f0efec", "soft": "#c3c2b7", "grid": "#34332f", "bar": "#3987e5"},
}
LEFT, RIGHT, ROW = 300, 840, 30


def panel(out, top, title, sub, rows, ticks, line, line_label, t):
    """One graph: its title at `top`, a bar for each row, the ticks, a dashed line."""
    most = ticks[-1]
    x = lambda v: LEFT + (RIGHT - LEFT) * v / most
    out.append(f'<text x="24" y="{top + 34}" class="t">{title}</text>')
    out.append(f'<text x="24" y="{top + 54}" class="s">{sub}</text>')
    first, last = top + 78, top + 78 + ROW * len(rows)
    for v in ticks:
        out.append(f'<line x1="{x(v):.1f}" y1="{first}" x2="{x(v):.1f}" y2="{last}" stroke="{t["grid"]}" stroke-width="1"/>')
        out.append(f'<text x="{x(v):.1f}" y="{last + 16}" class="s" text-anchor="middle">{v:g}×</text>')
    # The line first, so that the bars and their numbers lie over it.
    out.append(
        f'<line x1="{x(line):.1f}" y1="{first - 6}" x2="{x(line):.1f}" y2="{last}" stroke="{t["soft"]}" '
        'stroke-width="1.5" stroke-dasharray="4 3"/>'
    )
    out.append(f'<text x="{x(line) + 5:.1f}" y="{first - 8}" class="s">{line_label}</text>')
    for i, (label, value) in enumerate(rows):
        y = first + 7 + ROW * i
        end = max(x(min(value, most)) - 4, LEFT)
        out.append(f'<text x="{LEFT - 10}" y="{y + 12}" class="l" text-anchor="end">{label}</text>')
        out.append(
            f'<path d="M{LEFT},{y} H{end:.1f} a4,4 0 0 1 4,4 v8 a4,4 0 0 1 -4,4 H{LEFT} Z" fill="{t["bar"]}">'
            f"<title>{label}: {value:.2f}×</title></path>"
        )
        out.append(f'<text x="{end + 10:.1f}" y="{y + 12}" class="v">{value:.2f}×</text>')
    return last + 24


def draw(data, t):
    rows = data["rows"]
    native = [(label, r / n) for label, n, r, q in rows]
    qemu = [(label, q / r) for label, n, r, q in rows]
    height = 2 * (78 + ROW * len(rows) + 24) + 60
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 920 {height}" width="920" height="{height}" role="img" '
        'aria-label="r64m beside native arm64 and QEMU user mode on Graviton3">',
        '<style>text{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Helvetica,Arial,sans-serif}'
        f'.t{{font-size:15px;font-weight:600;fill:{t["ink"]}}}.s{{font-size:12px;fill:{t["soft"]}}}'
        f'.l{{font-size:12.5px;fill:{t["ink"]}}}.v{{font-size:12.5px;font-weight:600;fill:{t["ink"]}}}</style>',
        f'<rect width="920" height="{height}" rx="8" fill="{t["bg"]}"/>',
    ]
    most = max(v for _, v in native)
    step = 2 if most <= 10 else 4
    ticks = list(range(0, int(most // step + 2) * step, step))
    top = panel(out, 0, "r64m against the same work built for arm64: times as long",
                "r64m's time ÷ native's time. Shorter is better.", native, ticks, 3, "the line: 3×", t)
    top = panel(out, top, "r64m against QEMU 9.2.2 user mode: times as fast",
                "QEMU's time ÷ r64m's time, the same x86-64 image. Longer is better.", qemu,
                list(range(0, int(max(v for _, v in qemu)) + 2)), 2, "the aim: 2×", t)
    out.append(f'<text x="24" y="{top + 12}" class="s">{data["note"]}</text>')
    out.append("</svg>")
    return "\n".join(out) + "\n"


def main():
    data = json.loads(Path(sys.argv[1]).read_text())
    docs = Path(__file__).resolve().parent.parent / "docs"
    for name, t in THEMES.items():
        (docs / f"bench-graviton-{name}.svg").write_text(draw(data, t))


if __name__ == "__main__":
    main()
