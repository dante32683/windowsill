"""Regenerate the phase 3 set from the manifest's downloaded source photos.

Usage: python apps/flip/scripts/generate-presets-fixtures.py <root>
<root>/dl holds portrait.jpg, night-city.jpg, macro.jpg, and fabric.jpg;
<root>/set receives derived fixtures. Requires the existing Pillow and NumPy tooling.
The sources and licenses live in tests/fixtures/presets-manifest.json.
"""
import sys
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont, ImageFilter, ImageOps
import random, os
os.chdir(Path(sys.argv[1]).resolve())
random.seed(3)
os.makedirs("set", exist_ok=True)
dl = "dl"
# Match the former portrait fixture's 3168x4752 raster without distortion. This is a center crop
# of NASA jsc2018e095073_alt; the manifest records its public-domain source and the crop.
if Path(dl, "portrait-nasa-original.jpg").exists():
    ImageOps.fit(Image.open(Path(dl, "portrait-nasa-original.jpg")).convert("RGB"),
                 (3168, 4752), method=Image.Resampling.LANCZOS).save(Path(dl, "portrait.jpg"), quality=98, subsampling=0)
for source_name in ("portrait.jpg", "night-city.jpg", "macro.jpg", "fabric.jpg"):
    import shutil
    shutil.copy2(Path(dl, source_name), Path("set", source_name))
portrait = Image.open(f"{dl}/portrait.jpg"); night = Image.open(f"{dl}/night-city.jpg")
macro = Image.open(f"{dl}/macro.jpg"); fabric = Image.open(f"{dl}/fabric.jpg")
# 12 MP: a 4000x3000 crop of the fabric, saved as a camera-like 4:2:0 JPEG at 92.
fabric.crop((100, 1000, 4100, 4000)).save("set/fabric-12mp.jpg", quality=92, subsampling=2)
# 50 MP mosaic of the four photos at native pixels (8192x6144), no resampling: each tile is a crop or a
# repeat of real pixels.
m = Image.new("RGB", (8192, 6144))
m.paste(portrait.crop((0, 0, 3168, 4752)), (0, 0)); m.paste(night.crop((0, 0, 4608, 3456)), (3168, 0))
m.paste(macro.crop((0, 0, 3456, 1974)), (0, 4752)); m.paste(fabric.crop((0, 0, 4284, 2688)), (3456, 3456))
m.paste(night.crop((0, 0, 416, 1392)), (7776, 0))
m.save("set/mosaic-50mp.jpg", quality=92, subsampling=2)
# Photo as PNG (lossless source), 1.4 MP crop of the macro.
macro.crop((800, 300, 2200, 1300)).save("set/macro-photo.png")
# Lossy WebP source and AVIF-less: a 2 MP crop of the night city at WebP 88.
night.crop((1000, 800, 3000, 1800)).save("set/night-crop.webp", quality=88)
# Graphics: a text page, a chart, a two-color logo, a gradient (1920x1080 PNGs).
font = ImageFont.truetype("C:/Windows/Fonts/segoeui.ttf", 22) if os.path.exists("C:/Windows/Fonts/segoeui.ttf") else ImageFont.load_default()
page = Image.new("RGB", (1920, 1080), "white"); d = ImageDraw.Draw(page)
for i in range(38): d.text((80, 40 + i * 26), f"Line {i}: the quick brown fox jumps over the lazy dog; 0123456789 and Flip keeps originals safe.", fill=(20, 20, 20), font=font)
page.save("set/text-page.png")
chart = Image.new("RGB", (1920, 1080), (250, 250, 252)); d = ImageDraw.Draw(chart)
for i in range(12): d.rectangle((150 + i * 140, 950 - random.randint(100, 800), 250 + i * 140, 950), fill=(40, 90, 200) if i % 2 else (230, 120, 40))
for y in range(150, 951, 100): d.line((120, y, 1850, y), fill=(200, 200, 200))
chart.save("set/chart.png")
logo = Image.new("RGB", (1024, 1024), (255, 255, 255)); d = ImageDraw.Draw(logo)
d.ellipse((112, 112, 912, 912), fill=(0, 60, 180)); d.polygon([(512, 250), (750, 700), (274, 700)], fill=(255, 255, 255))
logo.save("set/logo.png")
grad = Image.new("RGB", (1920, 1080)); px = grad.load()
for x in range(1920):
    for y in range(1080): px[x, y] = (x * 255 // 1919, y * 255 // 1079, 128)
grad.save("set/gradient.png")
# UI with photos: a chart background with a photo pasted in.
ui = chart.copy(); ui.paste(macro.crop((0, 0, 900, 600)), (900, 100)); ui.save("set/ui-with-photo.png")
# Alpha PNGs: a photo cutout with a soft edge, and a logo with transparency.
cut = macro.crop((800, 300, 1800, 1000)).convert("RGBA"); a = Image.new("L", cut.size, 0)
ImageDraw.Draw(a).ellipse((50, 50, 950, 650), fill=255); a = a.filter(ImageFilter.GaussianBlur(20)); cut.putalpha(a); cut.save("set/alpha-photo.png")
lt = Image.new("RGBA", (800, 800), (0, 0, 0, 0)); ImageDraw.Draw(lt).ellipse((100, 100, 700, 700), fill=(200, 30, 30, 255)); lt.save("set/alpha-logo.png")
# 16-bit PNGs: a photo crop and a gradient at 16 bits per channel.
import numpy as np
arr = (np.asarray(macro.crop((0, 0, 1200, 900))).astype(np.uint16) * 257)
# Pillow cannot write RGB 16-bit; write with a tiny PNG writer via numpy + zlib.
import zlib, struct
def write_png16(path, arr):
    h, w, _ = arr.shape
    raw = b"".join(b"\x00" + arr[y].astype(">u2").tobytes() for y in range(h))
    def chunk(t, d): return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 16, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 6)) + chunk(b"IEND", b""))
write_png16("set/photo-16bit.png", arr)
g16 = np.zeros((600, 800, 3), dtype=np.uint16)
for x in range(800): g16[:, x, 0] = x * 65535 // 799
for y in range(600): g16[y, :, 1] = y * 65535 // 599
write_png16("set/gradient-16bit.png", g16)
# Screenshot-like images that are photos: Display P3 and the other phone categories can't be generated.
print("done")
