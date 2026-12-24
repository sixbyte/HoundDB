#!/usr/bin/env python3
"""Draw the figures of the README: banner.svg and search-{en,ja}-{light,dark}.svg.

The times are those of the table "Real logs" in docs/benchmarks.md. Usage: python3 docs/assets/figures.py
"""
import random
from pathlib import Path

HERE = Path(__file__).parent
FONT = "-apple-system, BlinkMacSystemFont, 'Segoe UI', 'Noto Sans', 'Hiragino Sans', 'Noto Sans JP', Meiryo, sans-serif"

# Rows found, then milliseconds: HoundDB, Parquet with columns, Parquet with raw lines.
TIMES = [
    ("Blue Coat proxy", "46,083", (125, 366, 411)),
    ("Blue Coat proxy", "4,511", (102, 248, 363)),
    ("Blue Coat proxy", "0", (0.02, 249, 418)),
    ("Zeek HTTP", "10,013", (15, 70, 41)),
    ("Zeek HTTP", "4", (5, 33, 33)),
]
TEXT = {
    "en": {
        "title": "Finding text anywhere in a line of real logs",
        "sub": "Milliseconds, shorter is better",
        "names": ["Common host", "Less common host", "Absent host", "Common host", "One connection id"],
        "rows": "{} rows",
        "series": ["HoundDB", "Parquet, columns", "Parquet, raw lines"],
    },
    "ja": {
        "title": "実ログの行全体から文字列を探す時間",
        "sub": "ミリ秒、短いほど速い",
        "names": ["よく出るホスト", "やや少ないホスト", "存在しないホスト", "よく出るホスト", "1つの接続ID"],
        "rows": "{}行",
        "series": ["HoundDB", "Parquet（列に分割）", "Parquet（行のまま）"],
    },
}
THEMES = {
    "light": {"bg": "#ffffff", "ink": "#191919", "soft": "#666666", "line": "#d9d9d9", "series": ["#257de0", "#f47230", "#00b894"]},
    "dark": {"bg": "#0d1117", "ink": "#efefef", "soft": "#9c9c9c", "line": "#3a3f47", "series": ["#338ced", "#e76624", "#00a888"]},
}


def chart(lang, theme):
    t, c = TEXT[lang], THEMES[theme]
    left, scale, bar, gap = 210, 1.25, 14, 2
    group = 3 * bar + 2 * gap + 20
    top, height = 104, 104 + group * len(TIMES)
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 820 {height}" font-family="{FONT}" role="img" aria-label="{t["title"]}">',
        f'<rect width="820" height="{height}" fill="{c["bg"]}"/>',
        f'<text x="20" y="32" font-size="18" font-weight="600" fill="{c["ink"]}">{t["title"]}</text>',
        f'<text x="20" y="54" font-size="13" fill="{c["soft"]}">{t["sub"]}</text>',
    ]
    for i, name in enumerate(t["series"]):
        x = 20 + i * 170
        out.append(f'<rect x="{x}" y="70" width="12" height="12" rx="3" fill="{c["series"][i]}"/>')
        out.append(f'<text x="{x + 19}" y="81" font-size="13" fill="{c["ink"]}">{name}</text>')
    for g, (log, rows, times) in enumerate(TIMES):
        y = top + g * group
        out.append(f'<text x="{left - 14}" y="{y + 19}" text-anchor="end" font-size="14" fill="{c["ink"]}">{t["names"][g]}</text>')
        out.append(f'<text x="{left - 14}" y="{y + 37}" text-anchor="end" font-size="12" fill="{c["soft"]}">{log}, {t["rows"].format(rows)}</text>')
        for i, ms in enumerate(times):
            by, w = y + i * (bar + gap), max(ms * scale, 1.5)
            r = min(4, w)
            out.append(f'<path d="M{left} {by}h{w - r:g}a{r:g} {r:g} 0 0 1 {r:g} {r:g}v{bar - 2 * r:g}a{r:g} {r:g} 0 0 1 -{r:g} {r:g}h-{w - r:g}z" fill="{c["series"][i]}"/>')
            weight = ' font-weight="600"' if i == 0 else ""
            out.append(f'<text x="{left + w + 7:g}" y="{by + 11.5}" font-size="12"{weight} fill="{c["ink"]}">{ms:g}</text>')
    out.append(f'<path d="M{left - 0.5} {top - 6}V{height - 14}" stroke="{c["line"]}"/></svg>')
    return "\n".join(out) + "\n"


def banner():
    """Name on the left; on the right a field of values, few of which the rules do not explain."""
    r = random.Random(7)
    out = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1280 320" font-family="{FONT}" role="img" aria-label="HoundDB: a compressed log database for threat hunting">',
        '<defs><linearGradient id="bg" x2="1" y2="1"><stop stop-color="#0b1624"/><stop offset="1" stop-color="#13293f"/></linearGradient>',
        '<linearGradient id="fade"><stop stop-color="#fff" stop-opacity="0"/><stop offset=".4" stop-color="#fff"/></linearGradient>',
        '<mask id="m"><rect x="700" width="580" height="320" fill="url(#fade)"/></mask></defs>',
        '<rect width="1280" height="320" rx="16" fill="url(#bg)"/><g mask="url(#m)">',
    ]
    for row in range(10):
        for col in range(18):
            hit = r.random() < 0.07
            fill = 'fill="#f5a742"' if hit else f'fill="#5aa9f0" fill-opacity="{r.choice([0.1, 0.14, 0.2]):g}"'
            out.append(f'<rect x="{716 + col * 30}" y="{13 + row * 30}" width="24" height="24" rx="5" {fill}/>')
    out += [
        '</g><text x="64" y="158" font-size="84" font-weight="700" letter-spacing="-2" fill="#ffffff">Hound<tspan fill="#f5a742">DB</tspan></text>',
        '<text x="68" y="208" font-size="26" fill="#c9d8e8">A compressed log database for threat hunting</text>',
        '<text x="68" y="246" font-size="19" fill="#8fa6bd">Stores the rules behind your logs, and only what they miss.</text></svg>',
    ]
    return "\n".join(out) + "\n"


(HERE / "banner.svg").write_text(banner(), encoding="utf-8")
for lang in TEXT:
    for theme in THEMES:
        (HERE / f"search-{lang}-{theme}.svg").write_text(chart(lang, theme), encoding="utf-8")
