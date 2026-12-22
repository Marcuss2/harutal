#!/usr/bin/env python3
"""Plot the release-build comparison metrics into artifacts/comparisons/benchmarks.png."""
from pathlib import Path
import matplotlib
matplotlib.use('Agg')
import matplotlib.pyplot as plt
from matplotlib import rcParams

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / 'artifacts' / 'comparisons'
OUT.mkdir(parents=True, exist_ok=True)

BG = '#111015'; PANEL = '#17161d'; INK = '#ebe8e9'; MUTED = '#969396'; GRID = '#3a383e'
EGUI = '#2d4be4'; GPUI = '#54b394'; ACCENT = '#5686fe'
rcParams.update({'font.family': 'DejaVu Sans', 'text.color': INK, 'axes.labelcolor': INK,
                 'xtick.color': MUTED, 'ytick.color': MUTED, 'axes.edgecolor': GRID,
                 'figure.facecolor': BG, 'axes.facecolor': PANEL, 'savefig.facecolor': BG})

fig, axes = plt.subplots(2, 2, figsize=(16, 9.8), dpi=120)
fig.text(0.02, 0.965, 'Harutal GUI mockups — release-build comparison', color=INK, fontsize=22, fontweight='bold', ha='left', va='top')
fig.text(0.02, 0.915, 'Same 1600x1000 scene, same machine (Ryzen 9 9950X3D, RX 9070 XT / RADV, Hyprland 120 Hz).', color=MUTED, fontsize=10.5, ha='left', va='top')
plt.subplots_adjust(left=0.07, right=0.975, top=0.85, bottom=0.14, hspace=0.5, wspace=0.22)

def style(ax, title, ylabel=None):
    ax.set_title(title, loc='left', color=INK, fontsize=14, fontweight='bold', pad=12)
    ax.grid(axis='y', color=GRID, linewidth=0.8, alpha=0.55)
    ax.set_axisbelow(True)
    for s in ['top', 'right']:
        ax.spines[s].set_visible(False)
    if ylabel:
        ax.set_ylabel(ylabel, color=MUTED, fontsize=10)
    ax.tick_params(axis='both', labelsize=10)

# A: Memory
ax = axes[0][0]
style(ax, 'Idle native memory (lower is better)', 'MiB')
import numpy as np
x = np.arange(2); w = 0.32
rss = [88.4, 114.0]; pss = [50.3, 69.2]
b1 = ax.bar(x - w/2, rss, w, label='VmRSS', color=EGUI)
b2 = ax.bar(x + w/2, pss, w, label='PSS', color=ACCENT)
ax.set_xticks(x, ['egui/eframe 0.38.1', 'GPUI 0.3 + gpui-component 1.1'])
ax.set_ylim(0, 130)
for bars in (b1, b2):
    for bar in bars:
        ax.text(bar.get_x()+bar.get_width()/2, bar.get_height()+2.5, f'{bar.get_height():.1f}', ha='center', va='bottom', color=INK, fontsize=10, fontweight='bold')
ax.legend(frameon=False, labelcolor=INK, fontsize=10, loc='upper left', bbox_to_anchor=(0.0, 0.98))

# B: Binary size
ax = axes[0][1]
style(ax, 'Release binary size (MiB)', 'MiB')
sizes = [21.93, 65.93]
bars = ax.bar(['egui/eframe 0.38.1', 'GPUI 0.3 + gpui-component 1.1'], sizes, color=[EGUI, GPUI], width=0.5)
ax.set_ylim(0, 78)
for bar, v in zip(bars, sizes):
    ax.text(bar.get_x()+bar.get_width()/2, v+1.8, f'{v:.1f} MiB', ha='center', va='bottom', color=INK, fontsize=11, fontweight='bold')

# C: Offscreen frame time
ax = axes[1][0]
style(ax, 'Offscreen full-scene frame, 1600x1000 (ms mean)', 'ms / frame')
labels = ['egui full frame\nGPU wait, no readback', 'GPUI draw submit\nCPU layout/paint/submit', 'GPUI submit + GPU sync\n+ full readback']
vals = [0.2736, 0.979, 2.943]
cols = [EGUI, GPUI, GPUI]
bars = ax.bar(range(3), vals, color=cols, width=0.55)
ax.set_xticks(range(3), labels, fontsize=9)
ax.set_ylim(0, 3.5)
for bar, v in zip(bars, vals):
    ax.text(bar.get_x()+bar.get_width()/2, v+0.09, f'{v:.3f} ms', ha='center', va='bottom', color=INK, fontsize=10, fontweight='bold')

# D: On-screen vsync
ax = axes[1][1]
style(ax, 'On-screen 120 Hz vsync run (p50 frame interval, ms)', 'ms')
vals = [8.332, 8.325]
bars = ax.bar(['egui/eframe', 'GPUI'], vals, color=[EGUI, GPUI], width=0.42)
ax.set_ylim(0, 10)
for bar, v in zip(bars, vals):
    ax.text(bar.get_x()+bar.get_width()/2, v+0.18, f'{v:.2f} ms ≈ {1000/v:.0f} fps', ha='center', va='bottom', color=INK, fontsize=10, fontweight='bold')
fig.text(0.02, 0.045, 'Caveats: egui release profile strips symbols + thin LTO; GPUI uses the default release profile. Memory excludes GPU/driver memory.', color=MUTED, fontsize=10)
fig.text(0.02, 0.018, 'Frame methods differ: egui includes GPU wait without readback; GPUI 0.979 ms is submit-only and 2.943 ms adds GPU sync + readback. On-screen runs are vsync-capped at 120 Hz, not raw render cost. Full notes: README.md and measurements.md.', color=MUTED, fontsize=10)

out = OUT / 'benchmarks.png'
fig.savefig(out, bbox_inches='tight', pad_inches=0.35)
print(out)
