#!/usr/bin/env python3
"""Generates the s3ops app icons (NFR-4) from assets/logo.png (512 px). Requires Pillow.

assets/icon.png            512 px, window icon and Linux desktop icon
assets/icon.ico            Windows executable icon (16-256 px)
assets/bundle/*.png        macOS bundle icons for cargo-bundle (32, 128, 256, 512 px)
assets/linux/<n>.png       Linux hicolor theme icons (16-512 px), installed by install.sh

Rerun after changing the logo: python3 scripts/make_icons.py
"""

from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"
LOGO = ASSETS / "logo.png"


def main() -> None:
    logo = Image.open(LOGO).convert("RGBA")
    bundle = ASSETS / "bundle"
    bundle.mkdir(exist_ok=True)
    resized = lambda px: logo.resize((px, px), Image.LANCZOS)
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
