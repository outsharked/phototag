"""Draws the phototag icon: favicon.ico, apple-touch-icon.png and a 512 px PNG.

Usage: python3 make-icon.py <out-dir>   (needs Pillow). Copy favicon.ico, icon-32.png and
apple-touch-icon.png into this folder afterwards.
"""
import math, sys
from PIL import Image, ImageDraw

S = 1024
BLUE, DEEP = (47, 111, 222), (30, 74, 168)

def rot(pts, cx, cy, deg):
    a = math.radians(deg); c, s = math.cos(a), math.sin(a)
    return [(cx + (x-cx)*c - (y-cy)*s, cy + (x-cx)*s + (y-cy)*c) for x, y in pts]

def draw():
    im = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    # background: rounded square, vertical gradient
    grad = Image.new("RGBA", (S, S))
    gd = ImageDraw.Draw(grad)
    for y in range(S):
        t = y / S
        gd.line([(0, y), (S, y)], fill=tuple(int(BLUE[i]*(1-t) + DEEP[i]*t) for i in range(3)) + (255,))
    mask = Image.new("L", (S, S), 0)
    ImageDraw.Draw(mask).rounded_rectangle([0, 0, S-1, S-1], radius=220, fill=255)
    im.paste(grad, (0, 0), mask)

    # photo: white frame with a landscape, tilted slightly
    ph = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(ph)
    x0, y0, x1, y1 = 150, 210, 810, 740
    d.rounded_rectangle([x0, y0, x1, y1], radius=48, fill=(255, 255, 255, 255))
    b = 52
    ix0, iy0, ix1, iy1 = x0+b, y0+b, x1-b, y1-b
    sky = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    sd = ImageDraw.Draw(sky)
    sd.rectangle([ix0, iy0, ix1, iy1], fill=(214, 232, 255, 255))
    sd.ellipse([ix1-200, iy0+45, ix1-90, iy0+155], fill=(255, 196, 61, 255))       # sun
    sd.polygon([(ix0, iy1), (ix0+190, iy0+175), (ix0+330, iy0+330), (ix0+420, iy0+250), (ix1, iy1)], fill=(47, 111, 222, 255))  # hills
    sd.polygon([(ix0+150, iy1), (ix0+420, iy0+250), (ix1, iy1-30), (ix1, iy1)], fill=(30, 74, 168, 255))
    inner = Image.new("L", (S, S), 0)
    ImageDraw.Draw(inner).rounded_rectangle([ix0, iy0, ix1, iy1], radius=14, fill=255)
    ph.paste(sky, (0, 0), inner)
    ph = ph.rotate(6, resample=Image.BICUBIC, center=(480, 475))
    shadow = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    shadow.paste((0, 0, 0, 70), (0, 0), ph.split()[3].point(lambda a: a))
    im.alpha_composite(shadow, (0, 18))
    im.alpha_composite(ph)

    # tag: amber, bottom right, pointing up-left, with a hole and a white outline
    tg = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    t = ImageDraw.Draw(tg)
    cx, cy = 705, 705
    w, h, nose = 250, 420, 130
    body = [(cx-w/2, cy-h/2+nose), (cx, cy-h/2), (cx+w/2, cy-h/2+nose), (cx+w/2, cy+h/2), (cx-w/2, cy+h/2)]
    poly = rot(body, cx, cy, 135)
    t.polygon(rot([(cx-w/2-28, cy-h/2+nose-12), (cx, cy-h/2-40), (cx+w/2+28, cy-h/2+nose-12), (cx+w/2+28, cy+h/2+28), (cx-w/2-28, cy+h/2+28)], cx, cy, 135), fill=(255, 255, 255, 255))
    t.polygon(poly, fill=(255, 176, 32, 255))
    hx, hy = rot([(cx, cy-h/2+nose+5)], cx, cy, 135)[0]
    r = 40
    t.ellipse([hx-r, hy-r, hx+r, hy+r], fill=(255, 255, 255, 255))
    # keep the tag inside the rounded square
    tg.putalpha(Image.composite(tg.split()[3], Image.new("L", (S, S), 0), mask))
    im.alpha_composite(tg)
    return im

big = draw()
out = sys.argv[1]
big.resize((512, 512), Image.LANCZOS).save(f"{out}/icon-512.png")
big.resize((180, 180), Image.LANCZOS).save(f"{out}/apple-touch-icon.png")
big.resize((32, 32), Image.LANCZOS).save(f"{out}/icon-32.png")
sizes = [16, 24, 32, 48, 64, 128, 256]
big.resize((256, 256), Image.LANCZOS).save(f"{out}/favicon.ico", sizes=[(s, s) for s in sizes])
# preview sheet at real small sizes, on light and dark
sheet = Image.new("RGBA", (760, 300), (255, 255, 255, 255))
ImageDraw.Draw(sheet).rectangle([0, 150, 760, 300], fill=(32, 33, 36, 255))
x = 10
for s in [256, 128, 64, 32, 16]:
    sm = big.resize((s, s), Image.LANCZOS)
    show = sm if s >= 128 else sm
    sheet.alpha_composite(sm.resize((min(s, 128), min(s, 128)), Image.LANCZOS) if s > 128 else sm, (x, 10))
    sheet.alpha_composite(sm.resize((min(s, 128), min(s, 128)), Image.LANCZOS) if s > 128 else sm, (x, 160))
    x += min(s, 128) + 30
sheet.save(f"{out}/preview.png")
