#!/usr/bin/env python3
"""Genera resources/AppIcon.icns en estilo pixel-art.

El icono se dibuja en una rejilla de 32×32 y se amplía sin suavizado.
Requiere Pillow e `iconutil` (macOS).  Uso: ./scripts/make-icon.py
"""
import math
import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image

GRID = 32
CENTER = 16.0

BANDS = [  # degradado vertical en franjas, de arriba abajo
    (150, 132, 255),
    (132, 112, 250),
    (116, 96, 240),
    (101, 82, 226),
    (88, 70, 208),
    (76, 59, 188),
]
WHITE = (255, 255, 255, 255)
SOFT = (214, 206, 255, 255)


def arc(radius: float, half_height: int, color) -> dict:
    """Par de arcos enfrentados de una celda de grosor, sin huecos entre filas."""
    cells = {}
    for row in range(-half_height, half_height):
        dy = row + 0.5
        dx = round(math.sqrt(radius * radius - dy * dy))
        y = int(CENTER) + row
        cells[(int(CENTER) + dx, y)] = color
        cells[(int(CENTER) - dx - 1, y)] = color
    return cells


def draw() -> Image.Image:
    # El lila llena todo el lienzo; macOS aplica su propia máscara redondeada.
    img = Image.new("RGBA", (GRID, GRID))
    px = img.load()
    for y in range(GRID):
        t = y / GRID * len(BANDS)
        band = min(int(t), len(BANDS) - 1)
        dither = band > 0 and t - band < len(BANDS) / GRID  # primera fila de cada franja
        for x in range(GRID):
            px[x, y] = (*BANDS[band - 1 if dither and (x + y) % 2 == 0 else band], 255)
    for dy in range(-2, 2):  # punto central de 4×4
        for dx in range(-2, 2):
            px[int(CENTER) + dx, int(CENTER) + dy] = WHITE
    for cell, color in {**arc(6.0, 5, WHITE), **arc(10.4, 7, SOFT)}.items():
        px[cell] = color
    return img


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    master = draw()
    if len(sys.argv) > 1:  # vista previa: ./scripts/make-icon.py preview.png
        master.resize((512, 512), Image.NEAREST).save(sys.argv[1])
        return
    with tempfile.TemporaryDirectory() as tmp:
        iconset = Path(tmp) / "AppIcon.iconset"
        iconset.mkdir()
        big = master.resize((1024, 1024), Image.NEAREST)
        for size in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                px = size * scale
                # Múltiplos de la rejilla: ampliación exacta; el resto, reducción desde 1024.
                img = master.resize((px, px), Image.NEAREST) if px % GRID == 0 else big.resize((px, px), Image.LANCZOS)
                img.save(iconset / f"icon_{size}x{size}{'@2x' if scale == 2 else ''}.png")
        out = root / "resources" / "AppIcon.icns"
        subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(out)], check=True)
        print(f"Listo: {out}")


if __name__ == "__main__":
    main()
