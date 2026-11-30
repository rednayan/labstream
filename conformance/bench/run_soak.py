#!/usr/bin/env python3
"""Long-duration live EEG hardware soak runner and editorial SVG plotter.

Usage:
  python3 conformance/bench/run_soak.py --hours 8 --interval 60
  python3 conformance/bench/run_soak.py --plot conformance/bench/results/soak-timeseries.jsonl
"""

import argparse
import json
import math
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
BENCH_DIR = Path(__file__).resolve().parent
BUILD_DIR = BENCH_DIR / ".build"
RESULTS_DIR = BENCH_DIR / "results"
ORACLE_INC = ROOT / "conformance" / ".build" / "install" / "include"
LABSTREAM_LIB_DIR = ROOT / "target" / "release"
WORKER_SRC = BENCH_DIR / "live_soak_worker.c"
WORKER_BIN = BUILD_DIR / "live_soak_worker"

FONT_SANS = "Inter, 'Helvetica Neue', 'Liberation Sans', Arial, sans-serif"
FONT_MONO = "'JetBrains Mono', 'Liberation Mono', monospace"


def build_worker():
    BUILD_DIR.mkdir(parents=True, exist_ok=True)
    if not (LABSTREAM_LIB_DIR / "liblsl.so").exists():
        sys.exit(f"missing {LABSTREAM_LIB_DIR / 'liblsl.so'}; build labstream-capi --release first")
    subprocess.run(
        [
            "gcc", "-O2", "-Wall", "-Wextra",
            str(WORKER_SRC),
            f"-I{ORACLE_INC}",
            f"-L{LABSTREAM_LIB_DIR}",
            f"-Wl,-rpath,{LABSTREAM_LIB_DIR}",
            "-llsl", "-lm", "-ldl",
            "-o", str(WORKER_BIN),
        ],
        check=True,
    )


def plot_soak(jsonl_path: Path):
    rows = [json.loads(line) for line in jsonl_path.read_text().splitlines() if line.strip()]
    if len(rows) < 2:
        sys.exit("need at least 2 checkpoints to plot")

    xs_hr = [r["elapsed_s"] / 3600.0 for r in rows]
    max_hr = max(xs_hr[-1], 0.1)
    rss = [r["rss_mb"] for r in rows]
    fds = [r["open_fds"] for r in rows]
    tc = [r["time_corr_ms"] for r in rows]
    tc0 = tc[0]
    drift_ms = [v - tc0 for v in tc]
    s_rows = [r["sync_rows_win"] for r in rows]
    s_gaps = [r["sync_gaps_win"] for r in rows]
    comp = [r["comp_ratio"] for r in rows]
    cpus = [r["cpu_pct"] for r in rows]

    W, H = 960, 620
    px, pw = 86, 834

    def pts(vals, y_top, h, ymin, ymax):
        span = max(ymax - ymin, 1e-6)
        return " ".join(
            f"{px + (xs_hr[i] / max_hr) * pw:.1f},{y_top + h - ((vals[i] - ymin) / span) * h:.1f}"
            for i in range(len(vals))
        )

    lines = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}">',
        f'  <rect width="{W}" height="{H}" fill="#ffffff"/>',
        f'  <text x="36" y="34" fill="#111827" font-family="{FONT_SANS}" font-size="16" font-weight="700">Figure 5. Live Wireless EEG Overnight Soak Test ({max_hr:.2f} Hours Over LAN)</text>',
        f'  <text x="36" y="53" fill="#4b5563" font-family="{FONT_SANS}" font-size="11.5">{rows[0]["channels"]} ch @ {rows[0]["nominal_srate"]:.0f} Hz + {rows[0]["secondary_srate"]:.0f} Hz dual-stream SyncGroup | {rows[-1]["samples_total"]:,} samples | {rows[-1]["sync_rows_total"]:,} aligned rows | median comp/1 {sorted(comp)[len(comp)//2]:.3f}x</text>',
        f'  <line x1="36" y1="64" x2="{W - 36}" y2="64" stroke="#e5e7eb" stroke-width="1"/>',
    ]

    # Panel A: RSS (MB) & Open FDs
    y1, h1 = 92, 130
    rss_max = max(max(rss) * 1.3, 15.0)
    lines.append(f'  <text x="{px}" y="{y1 - 8}" fill="#111827" font-family="{FONT_SANS}" font-size="12" font-weight="600">a. Resident Memory (RSS, MB) — Zero-Leak Check (min {min(rss):.1f}, max {max(rss):.1f} MB | FDs {min(fds)}–{max(fds)})</text>')
    for frac in [0.0, 0.5, 1.0]:
        yy = y1 + h1 - frac * h1
        lines.append(f'  <line x1="{px}" y1="{yy:.1f}" x2="{px + pw}" y2="{yy:.1f}" stroke="#e5e7eb" stroke-width="0.9"/>')
        lines.append(f'  <text x="{px - 8}" y="{yy + 3.5:.1f}" text-anchor="end" fill="#6b7280" font-family="{FONT_MONO}" font-size="10">{frac * rss_max:.0f}</text>')
    lines.append(f'  <line x1="{px}" y1="{y1}" x2="{px}" y2="{y1 + h1}" stroke="#1f2937" stroke-width="1.2"/>')
    lines.append(f'  <line x1="{px}" y1="{y1 + h1}" x2="{px + pw}" y2="{y1 + h1}" stroke="#1f2937" stroke-width="1.2"/>')
    lines.append(f'  <polyline fill="none" stroke="#0f766e" stroke-width="1.8" points="{pts(rss, y1, h1, 0.0, rss_max)}"/>')

    # Panel B: Cross-PC Clock Drift (ms relative to t=0)
    y2, h2 = 262, 130
    dmin, dmax = min(drift_ms), max(drift_ms)
    pad = max((dmax - dmin) * 0.15, 1.0)
    dmin -= pad
    dmax += pad
    lines.append(f'  <text x="{px}" y="{y2 - 8}" fill="#111827" font-family="{FONT_SANS}" font-size="12" font-weight="600">b. Relative Cross-PC Quartz Clock Drift (ms from start)</text>')
    for frac in [0.0, 0.5, 1.0]:
        yy = y2 + h2 - frac * h2
        val = dmin + frac * (dmax - dmin)
        lines.append(f'  <line x1="{px}" y1="{yy:.1f}" x2="{px + pw}" y2="{yy:.1f}" stroke="#e5e7eb" stroke-width="0.9"/>')
        lines.append(f'  <text x="{px - 8}" y="{yy + 3.5:.1f}" text-anchor="end" fill="#6b7280" font-family="{FONT_MONO}" font-size="10">{val:+.1f}</text>')
    lines.append(f'  <line x1="{px}" y1="{y2}" x2="{px}" y2="{y2 + h2}" stroke="#1f2937" stroke-width="1.2"/>')
    lines.append(f'  <line x1="{px}" y1="{y2 + h2}" x2="{px + pw}" y2="{y2 + h2}" stroke="#1f2937" stroke-width="1.2"/>')
    lines.append(f'  <polyline fill="none" stroke="#2563eb" stroke-width="1.6" points="{pts(drift_ms, y2, h2, dmin, dmax)}"/>')

    # Panel C: SyncGroup aligned rows/min & gaps
    y3, h3 = 432, 130
    rmax = max(max(s_rows) * 1.15, 100.0)
    lines.append(f'  <text x="{px}" y="{y3 - 8}" fill="#111827" font-family="{FONT_SANS}" font-size="12" font-weight="600">c. SyncGroup Throughput (aligned rows / interval) &amp; Isolated RF Gaps (total gaps: {rows[-1]["sync_gaps_total"]:,})</text>')
    for frac in [0.0, 0.5, 1.0]:
        yy = y3 + h3 - frac * h3
        lines.append(f'  <line x1="{px}" y1="{yy:.1f}" x2="{px + pw}" y2="{yy:.1f}" stroke="#e5e7eb" stroke-width="0.9"/>')
        lines.append(f'  <text x="{px - 8}" y="{yy + 3.5:.1f}" text-anchor="end" fill="#6b7280" font-family="{FONT_MONO}" font-size="10">{frac * rmax:.0f}</text>')
    lines.append(f'  <line x1="{px}" y1="{y3}" x2="{px}" y2="{y3 + h3}" stroke="#1f2937" stroke-width="1.2"/>')
    lines.append(f'  <line x1="{px}" y1="{y3 + h3}" x2="{px + pw}" y2="{y3 + h3}" stroke="#1f2937" stroke-width="1.2"/>')
    lines.append(f'  <polyline fill="none" stroke="#0f766e" stroke-width="1.6" points="{pts(s_rows, y3, h3, 0.0, rmax)}"/>')
    if max(s_gaps) > 0:
        lines.append(f'  <polyline fill="none" stroke="#b91c1c" stroke-width="1.4" points="{pts(s_gaps, y3, h3, 0.0, rmax)}"/>')

    # Shared X-axis hour ticks
    n_ticks = min(8, max(2, int(math.ceil(max_hr))))
    for k in range(n_ticks + 1):
        hr = (k / n_ticks) * max_hr
        xx = px + (hr / max_hr) * pw
        lines.append(f'  <line x1="{xx:.1f}" y1="{y3 + h3}" x2="{xx:.1f}" y2="{y3 + h3 + 4}" stroke="#1f2937" stroke-width="1"/>')
        lines.append(f'  <text x="{xx:.1f}" y="{y3 + h3 + 17}" text-anchor="middle" fill="#6b7280" font-family="{FONT_MONO}" font-size="10">{hr:.1f}h</text>')
    lines.append(f'  <text x="{px + pw/2:.1f}" y="{H - 18}" text-anchor="middle" fill="#4b5563" font-family="{FONT_SANS}" font-size="11">Elapsed Time (hours) | Mean CPU: {sum(cpus)/len(cpus):.2f}% | Final RSS: {rss[-1]:.1f} MB</text>')
    lines.append("</svg>")

    out_svg = RESULTS_DIR / "fig5_8hr_soak.svg"
    out_svg.write_text("\n".join(lines) + "\n")
    print(f"[soak] wrote {out_svg}")

    md = [
        f"# Overnight Live Wireless EEG Soak Report ({max_hr:.2f} Hours)",
        "",
        "| Metric | Measured Result |",
        "|---|---|",
        f"| **Duration / Checkpoints** | `{max_hr:.2f} h` (`{len(rows)}` checkpoints) |",
        f"| **Streams** | `{rows[0]['channels']} ch @ {rows[0]['nominal_srate']:.0f} Hz` + `{rows[0]['secondary_srate']:.0f} Hz` (`sync_streams={rows[0]['sync_streams']}`) |",
        f"| **Total Samples Received** | `{rows[-1]['samples_total']:,}` (`min finite = {min(r['finite_pct'] for r in rows):.2f}%`) |",
        f"| **Total SyncGroup Aligned Rows** | `{rows[-1]['sync_rows_total']:,}` (`total isolated gaps = {rows[-1]['sync_gaps_total']:,}`) |",
        f"| **Memory (RSS)** | start `{rss[0]:.2f} MB` → end `{rss[-1]:.2f} MB` (min `{min(rss):.2f}`, max `{max(rss):.2f} MB`) |",
        f"| **Open File Descriptors** | min `{min(fds)}`, max `{max(fds)}` |",
        f"| **Mean CPU** | `{sum(cpus)/len(cpus):.2f}%` |",
        f"| **Median `comp/1` Wire Ratio** | `{sorted(comp)[len(comp)//2]:.4f}x` (`{(1 - sorted(comp)[len(comp)//2]) * 100:.1f}%` wire saved) |",
        f"| **Cross-PC Clock Drift Range** | `{min(drift_ms):+.2f} ms` to `{max(drift_ms):+.2f} ms` |",
    ]
    out_md = RESULTS_DIR / "soak-summary.md"
    out_md.write_text("\n".join(md) + "\n")
    print(f"[soak] wrote {out_md}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--hours", type=float, default=8.0, help="soak duration in hours (default 8)")
    ap.add_argument("--interval", type=float, default=60.0, help="checkpoint interval in seconds (default 60)")
    ap.add_argument("--out", default=str(RESULTS_DIR / "soak-timeseries.jsonl"), help="output JSONL path")
    ap.add_argument("--plot", default="", help="render SVG + Markdown summary from existing JSONL")
    args = ap.parse_args()

    RESULTS_DIR.mkdir(parents=True, exist_ok=True)
    if args.plot:
        plot_soak(Path(args.plot))
        return

    build_worker()
    fd, cfg = tempfile.mkstemp(prefix="soak_", suffix=".cfg")
    with os.fdopen(fd, "w") as f:
        f.write("[lab]\nKnownPeers = {127.0.0.1}\n\n[labstream]\nFeatures = {seq, resume, comp}\n")
    env = os.environ.copy()
    env.pop("LD_LIBRARY_PATH", None)
    env["LSLAPICFG"] = cfg

    try:
        subprocess.run(
            [str(WORKER_BIN), str(args.hours), str(args.interval), args.out],
            env=env, check=True,
        )
    finally:
        if os.path.exists(cfg):
            os.unlink(cfg)

    plot_soak(Path(args.out))


if __name__ == "__main__":
    main()
