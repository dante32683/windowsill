"""Builds Peep's grab cursors: the open hand (the view can be panned) and the closed fist (it is being panned).

Run: python tools/cursors/make_grab_cursors.py [preview.png]   (needs skia-python, numpy, and Pillow)
Writes apps/peep/viewer/assets/grab.cur and grabbing.cur, which the viewer embeds (apps/peep/viewer/src/cursor.rs),
and, when a path is given, a preview sheet of both on light, dark, and gray.

Windows ships no grab hand. These two follow the Aero Modern cursor style, with the pen, the rim rule, and the
file writer ported from the author's own script for that set: a black body with a thin white rim, on a 48-unit canvas
with the proportions of Windows' own cursors, the rim width chosen per pixel size to stay crisp.

The files hold the dark hand. The viewer shows it when the user's arrow is dark, and when the arrow is light
(Windows' default) it inverts the colors as it loads them, which gives the white glove with a dark outline. So
every color here must be black, white, or a blend of the two.
"""
import math
import struct
import sys
from pathlib import Path

import numpy as np
import skia
from PIL import Image

# The sizes Windows picks from by DPI and the user's pointer size: 32 px at 100%, up to 96 px at 300%. Each
# uncompressed image is embedded in the apps, so the steps between these are left to the next size up.
SIZES = [32, 48, 64, 96]
RIM, BODY = 0xFFFFFFFF, 0xFF000000
# Shapes are drawn on a canvas this many units wide, whatever the pixel size (as the Aero Modern set's are).
CANVAS = 48
# The hands are drawn at this share of the canvas so they stand as tall as the Aero Modern link hand and arrow
# (about 24 of 48 units); at full size they read a size larger than the rest of the set.
HAND_SCALE = 0.8
ASSETS = Path(__file__).resolve().parents[2] / 'apps' / 'peep' / 'viewer' / 'assets'


def rrect(x, y, w, h, r):
    p = skia.Path()
    p.addRoundRect(skia.Rect.MakeXYWH(x, y, w, h), r, r)
    return p


def union(*paths):
    out = paths[0]
    for p in paths[1:]:
        out = skia.Op(out, p, skia.kUnion_PathOp)
    return out


def placed(path, degrees, x, y):
    """`path` turned about the origin, then moved."""
    out = skia.Path(path)
    out.transform(skia.Matrix.RotateDeg(degrees))
    out.transform(skia.Matrix.Translate(x, y))
    return out


class Pen:
    """Draws on one cursor image; `o` is the rim width in design units."""

    def __init__(self, canvas, o):
        self.c, self.o = canvas, o

    def shape(self, path):
        fx = skia.CornerPathEffect.Make(1.0)
        self.c.drawPath(path, skia.Paint(AntiAlias=True, Color=RIM, Style=skia.Paint.kStrokeAndFill_Style,
                                         StrokeWidth=2 * self.o, StrokeJoin=skia.Paint.kRound_Join, PathEffect=fx))
        self.c.drawPath(path, skia.Paint(AntiAlias=True, Color=BODY, PathEffect=fx))

    def line(self, a, b):
        """A crease between two fingers, a little thinner than the rim."""
        self.c.drawLine(*a, *b, skia.Paint(AntiAlias=True, Color=RIM, StrokeWidth=max(self.o * 0.75, 0.75),
                                           StrokeCap=skia.Paint.kRound_Cap))


# Both hands are drawn about the origin, which is the cursor's hot spot: the middle of the palm.
# The index, middle, ring, and little fingers touch side by side; a crease is drawn along each shared edge.
FINGER_W = 4.0
FINGER_X = (-8.0, -4.0, 0.0, 4.0)
PALM_BOTTOM = 13.0
PALM = rrect(-8.0, -3.0, 16.0, PALM_BOTTOM + 3.0, 5.5)
# How far below the lower of two fingertips their crease starts, and the y it runs down to.
CREASE_BELOW_TIP = 2.4


def hand(p, tops, thumb, crease_end):
    """Four fingers standing on the palm, each reaching up to its entry in `tops`, the thumb, and the creases."""
    fingers = [rrect(x, top, FINGER_W, 4.0 - top, FINGER_W / 2) for x, top in zip(FINGER_X, tops)]
    p.shape(union(PALM, thumb, *fingers))
    for x, left, right in zip(FINGER_X[1:], tops, tops[1:]):
        p.line((x, max(left, right) + CREASE_BELOW_TIP), (x, crease_end))


def grab(p):
    # The open hand: four fingers of different lengths, and the thumb held out to the left.
    thumb = placed(rrect(-2.2, -10.5, 4.4, 12.5, 2.2), -48, -5.0, 8.0)
    hand(p, (-14.0, -16.5, -15.5, -11.5), thumb, -1.0)


def grabbing(p):
    # The closed fist: the fingers curled down to the knuckles, and the thumb folded in against the palm.
    thumb = placed(rrect(-2.2, -6.4, 4.4, 8.4, 2.2), -60, -5.6, 6.4)
    hand(p, (-6.5, -7.8, -7.2, -5.2), thumb, 0.5)


def rim_px(size):
    return max(1.0, round(size / CANVAS * 1.1 * 2) / 2)


def render(draw, size):
    """One `size`-pixel image of the cursor `draw` draws, as BGRA, and its hot spot (the center)."""
    surface = skia.Surface.MakeRaster(skia.ImageInfo.MakeN32Premul(size, size))
    canvas = surface.getCanvas()
    canvas.clear(0)
    scale, o = size / CANVAS, rim_px(size)
    canvas.translate(size // 2, size // 2)
    canvas.scale(scale * HAND_SCALE, scale * HAND_SCALE)
    draw(Pen(canvas, o / (scale * HAND_SCALE)))
    bgra = surface.toarray(colorType=skia.kBGRA_8888_ColorType, alphaType=skia.kUnpremul_AlphaType).copy()
    return bgra, (size // 2, size // 2)


def dib(bgra):
    """A cursor image as Windows stores it: a 32-bit bottom-up bitmap of twice the height, then the 1-bit mask."""
    size = bgra.shape[0]
    header = struct.pack('<IiiHHIIiiII', 40, size, size * 2, 1, 32, 0, size * size * 4, 0, 0, 0, 0)
    stride = ((size + 31) // 32) * 4
    rows = np.packbits(bgra[::-1, :, 3] == 0, axis=1)
    mask = np.zeros((size, stride), np.uint8)
    mask[:, :rows.shape[1]] = rows
    return header + bgra[::-1].tobytes() + mask.tobytes()


def cur(images):
    """A .cur file holding every image, each with its hot spot."""
    head = struct.pack('<HHH', 0, 2, len(images))
    offset, entries, blobs = 6 + 16 * len(images), b'', b''
    for bgra, hot in images:
        blob = dib(bgra)
        size = bgra.shape[0]
        entries += struct.pack('<BBBBHHII', size % 256, size % 256, 0, 0, *hot, len(blob), offset)
        blobs += blob
        offset += len(blob)
    return head + entries + blobs


CURSORS = {'grab': grab, 'grabbing': grabbing}


def inverted(bgra):
    """The light hand the viewer makes from the dark one: the colors inverted, the alpha kept."""
    out = bgra.copy()
    out[:, :, :3] = 255 - out[:, :, :3]
    return out


def preview(path, zoom=4):
    """Both cursors on light, dark, and gray, the dark hand above the light one: enlarged at 48 px, then at 32,
    48, 64, and 96 px as they are."""
    panels = ((238, 239, 241), (24, 25, 28), (112, 116, 124))
    big, actual = 48 * zoom, SIZES
    panel_w = max(len(CURSORS) * big, len(CURSORS) * (sum(actual) + 8 * len(actual)) + 16)
    row_h = big + max(actual) + 16
    sheet = Image.new('RGBA', (panel_w * len(panels), row_h * 2))
    for row, tint in enumerate((lambda a: a, inverted)):
        image = lambda draw, size: Image.fromarray(tint(render(draw, size)[0])[:, :, [2, 1, 0, 3]], 'RGBA')
        for n, color in enumerate(panels):
            sheet.paste(Image.new('RGBA', (panel_w, row_h), color + (255,)), (n * panel_w, row * row_h))
            for i, draw in enumerate(CURSORS.values()):
                left = n * panel_w + i * (panel_w // len(CURSORS))
                sheet.alpha_composite(image(draw, 48).resize((big, big), Image.NEAREST), (left, row * row_h))
                x = left + 8
                for size in actual:
                    sheet.alpha_composite(image(draw, size), (x, row * row_h + big + 8))
                    x += size + 8
    sheet.convert('RGB').save(path)


if __name__ == '__main__':
    ASSETS.mkdir(parents=True, exist_ok=True)
    for name, draw in CURSORS.items():
        (ASSETS / f'{name}.cur').write_bytes(cur([render(draw, s) for s in SIZES]))
    if len(sys.argv) > 1:
        preview(Path(sys.argv[1]))
    print('built', ASSETS)
