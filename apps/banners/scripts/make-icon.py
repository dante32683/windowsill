"""Draws the suite's app logos (design decided 2026-11-11).

One shared system for Banners, Flip, Glimpse, Peep, Scout, and Stash: a rounded tile tinted dark in
the app's own color, an off-white glyph, and one accent shape that sits on the tile (never on the off-white glyph,
where light accents vanish). Each app's hue is spaced around the OKLCH color wheel at equal lightness and chroma,
skipping yellow (a dark yellow tile reads as olive). The same file is copied into every app as scripts/make-icon.py;
run it from the repo root (`python scripts/make-icon.py`). It reads the app from Cargo.toml and writes that app's
icon files. Needs Pillow."""
import math, re, sys
from PIL import Image, ImageDraw

# OKLCH hues per app.
HUE = {"banners": 70, "flip": 155, "glimpse": 30, "peep": 350, "scout": 205, "stash": 305}
ACCENT_L, ACCENT_C = 0.74, 0.15      # accent lightness and chroma; chroma steps down until the color fits sRGB
TILE_TOP, TILE_BOTTOM = (0.38, 0.07), (0.26, 0.055)  # tile gradient (lightness, chroma), top-left to bottom-right
INK = (244, 244, 241, 255)           # off-white
SUPERSAMPLE = 8
SIZES = [256, 64, 48, 40, 32, 24, 20, 16]

def oklch(L, C, h):
    a, b = C * math.cos(math.radians(h)), C * math.sin(math.radians(h))
    l, m, s = ((L + 0.3963377774 * a + 0.2158037573 * b) ** 3, (L - 0.1055613458 * a - 0.0638541728 * b) ** 3,
               (L - 0.0894841775 * a - 1.2914855480 * b) ** 3)
    lin = (4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s, -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
           -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s)
    return lin

def srgb(lin):
    return tuple(round(255 * (12.92 * c if c <= 0.0031308 else 1.055 * c ** (1 / 2.4) - 0.055)) for c in (max(0, min(1, v)) for v in lin))

def accent(h):
    C = ACCENT_C
    while not all(-1e-4 <= v <= 1 + 1e-4 for v in oklch(ACCENT_L, C, h)):
        C -= 0.01
    return srgb(oklch(ACCENT_L, C, h)) + (255,)

def bezier(a, b, c, d, n=24):
    return [tuple((1 - t) ** 3 * a[k] + 3 * (1 - t) ** 2 * t * b[k] + 3 * (1 - t) * t * t * c[k] + t ** 3 * d[k] for k in (0, 1))
            for t in (i / n for i in range(n + 1))]

# Glyphs on a 64-unit grid. Roles: ink (off-white), accent (app color, on the tile), accent_dim (app color, faded),
# cut (punched out in the tile's own color).
def glyph(app):
    if app == "banners":   # a new notification card over an older one; the older card carries the color
        return [("accent", "rrect", ((16, 40, 48, 50), 4)), ("ink", "rrect", ((12, 14, 52, 36), 6)),
                ("cut", "disc", ((22.5, 25), 5.5)), ("cut", "rrect", ((31, 20.5, 46, 23.5), 1.5)),
                ("cut", "rrect", ((31, 26.5, 41, 29.5), 1.5))]
    if app == "flip":      # one file becoming another: a colored page behind an off-white page with a swap arrow
        return [("accent", "rrect", ((12, 10, 38, 44), 4)), ("ink", "rrect", ((26, 20, 52, 54), 4)),
                ("cut", "line", ([(32, 32), (43, 32)], 3.5)), ("cut", "poly", [(47, 32), (42, 27.5), (42, 36.5)]),
                ("cut", "line", ([(46, 42), (35, 42)], 3.5)), ("cut", "poly", [(31, 42), (36, 37.5), (36, 46.5)])]
    if app == "glimpse":   # capture brackets around a spark
        ops = []
        for x, sx in ((16, 1), (48, -1)):
            for y, sy in ((16, 1), (48, -1)):
                ops.append(("ink", "line", ([(x + sx * 9, y), (x, y), (x, y + sy * 9)], 5)))
        arcs = [((32, 22), (33, 29), (35, 31), (42, 32)), ((42, 32), (35, 33), (33, 35), (32, 42)),
                ((32, 42), (31, 35), (29, 33), (22, 32)), ((22, 32), (29, 31), (31, 29), (32, 22))]
        return ops + [("accent", "poly", [p for arc in arcs for p in bezier(*arc)])]
    if app == "peep":      # an eye with a colored pupil
        top = [(14 + i * 36 / 24, 32 - 14 * math.sin(math.pi * i / 24)) for i in range(25)]
        bottom = [(14 + i * 36 / 24, 32 + 14 * math.sin(math.pi * i / 24)) for i in range(25)]
        return [("ink", "line", (top, 5)), ("ink", "line", (bottom, 5)), ("accent", "disc", ((32, 32), 7))]
    if app == "scout":     # a magnifier with a colored handle
        return [("ink", "ring", ((28, 28), 13.5, 5)), ("accent", "line", ([(36.5, 36.5), (47, 47)], 7))]
    if app == "stash":     # a stack of clips; the cards behind carry the color
        return [("accent_dim", "rrect", ((16, 13, 48, 37), 5)), ("accent", "rrect", ((16, 19, 48, 43), 5)),
                ("ink", "rrect", ((16, 25, 48, 49), 5)), ("cut", "rrect", ((22, 33, 42, 36), 1.5)),
                ("cut", "rrect", ((22, 39, 35, 42), 1.5))]
    raise SystemExit(f"no glyph for {app}")

def render(app, size):
    px, h = size * SUPERSAMPLE, HUE[app]
    u = px / 64
    top, bottom = srgb(oklch(*TILE_TOP, h)), srgb(oklch(*TILE_BOTTOM, h))
    tile = Image.new("RGBA", (px, px))
    pixels = tile.load()
    for y in range(px):
        for x in range(px):
            t = (x + y) / (2 * (px - 1))
            pixels[x, y] = tuple(round(top[i] + (bottom[i] - top[i]) * t) for i in range(3)) + (255,)
    mask = Image.new("L", (px, px))
    # The tile: 240 of 256 units with radius 56, which is 2..62 with radius 14 on this grid.
    ImageDraw.Draw(mask).rounded_rectangle([2 * u, 2 * u, 62 * u, 62 * u], radius=14 * u, fill=255)
    image = Image.new("RGBA", (px, px))
    image.paste(tile, mask=mask)
    draw = ImageDraw.Draw(image)
    color = accent(h)
    fills = {"ink": INK, "accent": color, "accent_dim": color[:3] + (140,),
             "cut": tuple(round((top[i] + bottom[i]) / 2) for i in range(3)) + (255,)}
    for role, kind, args in glyph(app):
        fill = fills[role]
        if kind == "rrect":
            box, r = args
            draw.rounded_rectangle([v * u for v in box], radius=r * u, fill=fill)
        elif kind == "disc":
            (cx, cy), r = args
            draw.ellipse([(cx - r) * u, (cy - r) * u, (cx + r) * u, (cy + r) * u], fill=fill)
        elif kind == "ring":   # Pillow strokes inward from the box, so the box is the outer edge
            (cx, cy), r, w = args
            draw.ellipse([(cx - r) * u, (cy - r) * u, (cx + r) * u, (cy + r) * u], outline=fill, width=round(w * u))
        elif kind == "poly":
            draw.polygon([(x * u, y * u) for x, y in args], fill=fill)
        elif kind == "line":   # round caps
            points, w = args
            scaled = [(x * u, y * u) for x, y in points]
            draw.line(scaled, fill=fill, width=round(w * u), joint="curve")
            for x, y in (scaled[0], scaled[-1]):
                draw.ellipse([x - w * u / 2, y - w * u / 2, x + w * u / 2, y + w * u / 2], fill=fill)
    return image.resize((size, size), Image.Resampling.LANCZOS)

def save_ico(path, frames):
    frames[0].save(path, append_images=frames[1:], sizes=[f.size for f in frames])

def main():
    app = sys.argv[1] if len(sys.argv) > 1 else re.search(r'^name\s*=\s*"([^"]+)"', open("Cargo.toml").read(), re.M).group(1)
    frames = [render(app, s) for s in SIZES]
    save_ico(f"assets/{app}.ico", frames)
    if app == "banners":
        # The tray's paused state: the same logo at PAUSED_OPACITY, embedded as icon resource 2 by build.rs.
        PAUSED_OPACITY = 0.45
        paused = []
        for s in (32, 24, 20, 16):
            im = render(app, s)
            im.putalpha(im.getchannel("A").point(lambda a: round(a * PAUSED_OPACITY)))
            paused.append(im)
        save_ico("assets/banners-paused.ico", paused)
        for name, size in (("logo.png", 50), ("logo44.png", 44), ("logo150.png", 150)):
            render(app, size).save(f"pkg/Assets/{name}")
    if app == "flip":   # the sparse package's logos (pkg/AppxManifest.xml)
        render(app, 150).save("pkg/Assets/logo150.png")
        render(app, 44).save("pkg/Assets/logo44.png")
    print(f"wrote {app} icons")

if __name__ == "__main__":
    main()
