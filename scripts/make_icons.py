#!/usr/bin/env python3
"""Generates the s3ops app icons (NFR-4) into assets/. Requires Pillow.

assets/icon.png            512 px, window icon and Linux desktop icon
assets/icon.ico            Windows executable icon (16-256 px)
assets/bundle/*.png        macOS bundle icons for cargo-bundle (32, 128, 256, 512 px)
assets/linux/<n>.png       Linux hicolor theme icons (16-512 px), installed by install.sh

Rerun after changing the drawing: python3 scripts/make_icons.py
"""

from pathlib import Path

from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
SIZE = 1024  # drawn large, downscaled with antialiasing

BACKGROUND = (35, 99, 196, 255)
BUCKET = (255, 255, 255, 255)
RIM = (214, 228, 250, 255)
ARROW = (255, 170, 40, 255)


def draw() -> Image.Image:
    img = Image.new("RGBA", (SIZE, SIZE), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    s = SIZE / 1024
    # Rounded square background.
    d.rounded_rectangle([40 * s, 40 * s, 984 * s, 984 * s], radius=200 * s, fill=BACKGROUND)
    # Bucket: trapezoid body with an elliptical rim.
    top, bottom = 330 * s, 800 * s
    d.polygon(
        [(230 * s, top), (794 * s, top), (700 * s, bottom), (324 * s, bottom)],
        fill=BUCKET,
    )
    d.ellipse([324 * s, bottom - 40 * s, 700 * s, bottom + 40 * s], fill=BUCKET)
    d.ellipse([230 * s, top - 70 * s, 794 * s, top + 70 * s], fill=RIM, outline=BUCKET, width=int(18 * s))
    # Up/down transfer arrows on the bucket body.
    def arrow(cx: float, up: bool) -> None:
        shaft_top, shaft_bottom = 470 * s, 700 * s
        d.rectangle([cx - 28 * s, shaft_top, cx + 28 * s, shaft_bottom], fill=ARROW)
        if up:
            d.polygon([(cx - 80 * s, shaft_top + 10 * s), (cx + 80 * s, shaft_top + 10 * s), (cx, shaft_top - 90 * s)], fill=ARROW)
        else:
            d.polygon(
                [(cx - 80 * s, shaft_bottom - 10 * s), (cx + 80 * s, shaft_bottom - 10 * s), (cx, shaft_bottom + 90 * s)],
                fill=ARROW,
            )

    arrow(430 * s, up=True)
    arrow(594 * s, up=False)
    return img


def main() -> None:
    big = draw()
    ASSETS.mkdir(exist_ok=True)
    bundle = ASSETS / "bundle"
    bundle.mkdir(exist_ok=True)
    resized = lambda px: big.resize((px, px), Image.LANCZOS)
    resized(512).save(ASSETS / "icon.png", optimize=True)
    resized(256).save(ASSETS / "icon.ico", sizes=[(n, n) for n in (16, 24, 32, 48, 64, 128, 256)])
    for name, px in [("32x32.png", 32), ("128x128.png", 128), ("128x128@2x.png", 256), ("512x512.png", 512)]:
        resized(px).save(bundle / name, optimize=True)
    linux = ASSETS / "linux"
    linux.mkdir(exist_ok=True)
    for px in (16, 24, 32, 48, 64, 128, 256, 512):
        resized(px).save(linux / f"{px}.png", optimize=True)
    print(f"icons written to {ASSETS}")


if __name__ == "__main__":
    main()
