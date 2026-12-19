"""Draws the small app icons res/chip 16.png, chip 20.png, chip 24.png and
chip 32.png: the chip from res/chip.png simplified for small sizes, on an
exact pixel grid so straight edges stay crisp. Run: python res/draw_small_icons.py
(needs Pillow). The PNGs can also be edited by hand; the build only reads them.
"""
import os
from PIL import Image, ImageDraw
OUT = os.path.dirname(os.path.abspath(__file__))
K = 16  # supersampling
DARK = (10, 128, 109, 255)    # outlines and pins
LIGHT = (80, 190, 158, 255)   # body
GREY = (219, 222, 225, 255)   # die

def canvas(n):
    im = Image.new('RGBA', (n*K, n*K), (0, 0, 0, 0)); return im, ImageDraw.Draw(im)
def R(x0, y0, x1, y1): return [x0*K, y0*K, x1*K-1, y1*K-1]
def rrect(d, box, r, fill, outline=None, w=0):
    d.rounded_rectangle(R(*box), radius=r*K, fill=fill, outline=outline, width=w*K)
def rect(d, box, fill): d.rectangle(R(*box), fill=fill)
def done(im, n): return im.resize((n, n), Image.BOX)

def chip(n, body, radius, line, inner, die, pins, pin_w, pin_len):
    """Body box, its corner radius and outline width; inner square box and
    the grey die inside it; pin start positions along each side."""
    im, d = canvas(n)
    b0, b1 = body
    for p in pins:  # pins on all four sides, under the body
        rect(d, (p, b0 - pin_len, p + pin_w, b0), DARK)
        rect(d, (p, b1, p + pin_w, b1 + pin_len), DARK)
        rect(d, (b0 - pin_len, p, b0, p + pin_w), DARK)
        rect(d, (b1, p, b1 + pin_len, p + pin_w), DARK)
    rrect(d, (b0, b0, b1, b1), radius, LIGHT, DARK, line)
    rect(d, (inner[0], inner[0], inner[1], inner[1]), DARK)
    rect(d, (die[0], die[0], die[1], die[1]), GREY)
    return done(im, n)

ICONS = {
    16: lambda: chip(16, (3, 14), 2, 1, (6, 11), (7, 10), (5, 8, 11), 1, 2),
    20: lambda: chip(20, (3, 17), 2.5, 1, (6, 14), (8, 12), (5, 9, 13), 2, 3),
    24: lambda: chip(24, (4, 20), 3, 2, (8, 16), (10, 14), (7, 11, 15), 2, 3),
    32: lambda: chip(32, (5, 27), 4.5, 2, (10, 22), (12, 20), (10, 15, 20), 2, 5),
}

for n, f in ICONS.items():
    f().save(os.path.join(OUT, f'chip {n}.png'))
