#!/usr/bin/env python3
"""Compose side-by-side comparison images from the two mockup screenshots."""
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "artifacts" / "comparisons"
OUT.mkdir(parents=True, exist_ok=True)
FONT = "/usr/share/fonts/noto/NotoSans-Regular.ttf"
FONT_B = "/usr/share/fonts/noto/NotoSans-Bold.ttf"
FONT_CON = ROOT / "common/fonts/RobotoCondensed-Variable.ttf"
BG = (17, 16, 21)
INK = (235, 232, 233)
MUTED = (150, 147, 150)
ACCENT = (45, 75, 228)

THEMES = [
    ("dsh-dark", "DeepSeek Harness · dark"),
    ("wagecage-dark", "WAGECAGE.WTF · dark"),
    ("wagecage-light", "WAGECAGE.WTF · light"),
]
COLS = [("egui", "egui / eframe 0.38.1"), ("gpui", "GPUI 0.3 + gpui-component 1.1")]

def font(path, size):
    try:
        return ImageFont.truetype(str(path), size)
    except Exception:
        return ImageFont.truetype(FONT, size)

def label_font(size):
    return font(FONT_CON, size) if Path(FONT_CON).exists() else font(FONT_B, size)

def side_by_side(theme, label):
    margin, gap, head = 24, 20, 74
    w, h = 1600, 1000
    img = Image.new("RGB", (margin * 2 + w * 2 + gap, head + 28 + h + margin), BG)
    d = ImageDraw.Draw(img)
    d.rectangle((margin, 22, margin + 6, 58), fill=ACCENT)
    d.text((margin + 18, 18), f"Harutal GUI mockup · {label} · 1600×1000", font=font(FONT_B, 26), fill=INK)
    for i, (fam, name) in enumerate(COLS):
        x = margin + i * (w + gap)
        d.text((x, 58), name, font=label_font(22), fill=MUTED)
        shot = Image.open(ROOT / "artifacts" / fam / f"{theme}.png").convert("RGB")
        if shot.size != (w, h):
            shot = shot.resize((w, h), Image.LANCZOS)
        img.paste(shot, (x, head + 28))
    path = OUT / f"egui-vs-gpui-{theme}.png"
    img.save(path, optimize=True)
    return path

def overview():
    margin, gap = 24, 20
    cw, ch = 800, 500
    top = 78
    head = 34
    row_label_h = 26
    row_gap = 14
    height = top + head + len(THEMES) * (row_label_h + ch + row_gap) + margin
    width = margin * 2 + cw * 2 + gap
    img = Image.new("RGB", (width, height), BG)
    d = ImageDraw.Draw(img)
    d.rectangle((margin, 20, margin + 6, 58), fill=ACCENT)
    d.text((margin + 18, 14), "Harutal native GUI mockup — egui/eframe vs GPUI + gpui-component", font=font(FONT_B, 26), fill=INK)
    d.text((margin + 18, 48), "Same scene, same themes, 1600×1000 source renders (shown at 50%). See artifacts for full-size captures and measurements.", font=font(FONT, 14), fill=MUTED)
    y = top
    for i, (fam, name) in enumerate(COLS):
        x = margin + i * (cw + gap)
        d.text((x, y), name, font=label_font(20), fill=MUTED)
        d.line((x, y + 25, x + cw, y + 25), fill=(58, 56, 62), width=1)
    y += head + 4
    for theme, label in THEMES:
        d.text((margin, y), label.upper(), font=label_font(16), fill=INK)
        y += row_label_h
        for i, (fam, name) in enumerate(COLS):
            x = margin + i * (cw + gap)
            shot = Image.open(ROOT / "artifacts" / fam / f"{theme}.png").convert("RGB")
            img.paste(shot.resize((cw, ch), Image.LANCZOS), (x, y))
            d.rectangle((x - 1, y - 1, x + cw, y + ch), outline=(58, 56, 62), width=1)
        y += ch + row_gap
    path = OUT / "overview.png"
    img.save(path, optimize=True)
    return path

if __name__ == "__main__":
    for theme, label in THEMES:
        print(side_by_side(theme, label))
    print(overview())
