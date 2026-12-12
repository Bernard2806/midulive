#!/usr/bin/env python3
"""Genera el icono original de CachyCast (docs/icon.png, web/img/icon.png, web/img/favicon.png).

Diseño propio inspirado en CachyOS/Arch Linux (prisma hexagonal cian/esmeralda con
emblema de emisión y punto Live coral), completamente distinto del icono pixel-art
de Midulive en cumplimiento de NOTICE.md y TRADEMARKS.md.

Requiere Pillow. Uso: ./scripts/make-icon.py [salida.png]
"""
import math
import sys
from pathlib import Path

from PIL import Image, ImageDraw

SIZE = 512
SS = 4


def hex_points(cx: float, cy: float, r: float, rot_deg: float = -90.0) -> list[tuple[float, float]]:
    return [
        (cx + r * math.cos(math.radians(rot_deg + i * 60.0)), cy + r * math.sin(math.radians(rot_deg + i * 60.0)))
        for i in range(6)
    ]


def blend_layer(base: Image.Image, draw_fn) -> Image.Image:
    layer = Image.new("RGBA", base.size, (0, 0, 0, 0))
    draw_fn(ImageDraw.Draw(layer))
    return Image.alpha_composite(base, layer)


def draw_icon() -> Image.Image:
    s = SIZE * SS
    cx, cy = s / 2.0, s / 2.0

    # Fondo degradado azul medianoche -> verde petróleo CachyOS
    grad = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    gd = ImageDraw.Draw(grad)
    top_col = (10, 22, 36)
    bot_col = (13, 48, 58)
    for y in range(s):
        t = y / max(s - 1, 1)
        r = int(top_col[0] + (bot_col[0] - top_col[0]) * t)
        g = int(top_col[1] + (bot_col[1] - top_col[1]) * t)
        b = int(top_col[2] + (bot_col[2] - top_col[2]) * t)
        gd.line([(0, y), (s, y)], fill=(r, g, b, 255))

    outer_hex = hex_points(cx, cy, 224 * SS, rot_deg=-90.0)
    mask = Image.new("L", (s, s), 0)
    ImageDraw.Draw(mask).polygon(outer_hex, fill=255)

    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    img.paste(grad, (0, 0), mask)

    # Faceta inferior translúcida (alpha compositing real)
    img = blend_layer(img, lambda d: d.polygon(
        [
            (cx - 190 * SS, cy + 108 * SS),
            (cx, cy + 218 * SS),
            (cx + 190 * SS, cy + 108 * SS),
            (cx, cy + 20 * SS),
        ],
        fill=(0, 212, 170, 28),
    ))

    # Recortar la faceta al hexágono exterior
    clipped = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    clipped.paste(img, (0, 0), mask)
    img = clipped

    # Bordes hexagonales CachyOS (esmeralda exterior + azul interior sutil)
    inner_hex = hex_points(cx, cy, 198 * SS, rot_deg=-90.0)
    img = blend_layer(img, lambda d: d.polygon(inner_hex, outline=(23, 147, 209, 130), width=4 * SS))
    img = blend_layer(img, lambda d: d.polygon(outer_hex, outline=(0, 212, 170, 255), width=11 * SS))

    # Arcos de emisión a la derecha
    arc1 = (cx - 120 * SS, cy - 120 * SS, cx + 120 * SS, cy + 120 * SS)
    arc2 = (cx - 154 * SS, cy - 154 * SS, cx + 154 * SS, cy + 154 * SS)
    img = blend_layer(img, lambda d: d.arc(arc1, start=-38, end=38, fill=(23, 195, 225, 215), width=13 * SS))
    img = blend_layer(img, lambda d: d.arc(arc2, start=-28, end=28, fill=(0, 225, 175, 130), width=9 * SS))

    # Emblema central: prisma "Play / Cast" en 3 facetas
    def draw_prism(d: ImageDraw.ImageDraw) -> None:
        tri_back = [(cx - 78 * SS, cy - 90 * SS), (cx - 78 * SS, cy + 90 * SS), (cx + 80 * SS, cy)]
        tri_top = [(cx - 78 * SS, cy - 90 * SS), (cx + 80 * SS, cy), (cx - 30 * SS, cy + 2 * SS)]
        tri_bot = [(cx - 78 * SS, cy + 90 * SS), (cx + 80 * SS, cy), (cx - 30 * SS, cy + 2 * SS)]
        d.polygon(tri_back, fill=(0, 208, 162, 255))
        d.polygon(tri_top, fill=(92, 242, 226, 255))
        d.polygon(tri_bot, fill=(23, 147, 209, 255))

    img = blend_layer(img, draw_prism)

    # Punto "LIVE" coral-rojo con halo translúcido suave
    lx, ly = cx + 88 * SS, cy - 98 * SS
    lr = 21 * SS
    img = blend_layer(
        img,
        lambda d: d.ellipse((lx - lr * 1.7, ly - lr * 1.7, lx + lr * 1.7, ly + lr * 1.7), fill=(255, 72, 92, 60)),
    )
    img = blend_layer(
        img,
        lambda d: d.ellipse((lx - lr, ly - lr, lx + lr, ly + lr), fill=(255, 72, 96, 255)),
    )
    img = blend_layer(
        img,
        lambda d: d.ellipse((lx - lr * 0.32, ly - lr * 0.32, lx + lr * 0.32, ly + lr * 0.32), fill=(255, 228, 232, 210)),
    )

    return img.resize((SIZE, SIZE), Image.LANCZOS)


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    master = draw_icon()
    if len(sys.argv) > 1:
        master.save(sys.argv[1])
        print(f"Saved: {sys.argv[1]}")
        return
    docs_icon = root / "docs" / "icon.png"
    web_icon = root / "web" / "img" / "icon.png"
    favicon = root / "web" / "img" / "favicon.png"
    master.save(docs_icon)
    master.save(web_icon)
    master.resize((64, 64), Image.LANCZOS).save(favicon)
    print(f"Generated: {docs_icon}, {web_icon}, {favicon}")


if __name__ == "__main__":
    main()
