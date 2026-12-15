"""Draws the application icon and writes `app.ico`.

The artwork is original to this project and is drawn procedurally; no existing icon or bitmap is read, traced or converted.
Run `python make-icon.py` from this directory; it needs Pillow.
"""

from PIL import Image, ImageChops, ImageDraw, ImageFilter

SIZES = [16, 24, 32, 48, 64, 128, 256]
CANVAS = 1024


def vertical_gradient(width, height, top, bottom):
    gradient = Image.new("RGBA", (1, height))
    for y in range(height):
        t = y / max(height - 1, 1)
        gradient.putpixel((0, y), tuple(round(a + (b - a) * t) for a, b in zip(top, bottom)))
    return gradient.resize((width, height))


def diagonal_gradient(width, height, start, end):
    base = Image.new("RGBA", (width, height))
    pixels = base.load()
    for y in range(height):
        for x in range(width):
            t = (x / max(width - 1, 1) + y / max(height - 1, 1)) / 2
            pixels[x, y] = tuple(round(a + (b - a) * t) for a, b in zip(start, end))
    return base


def rounded_mask(box, radius):
    mask = Image.new("L", (CANVAS, CANVAS), 0)
    ImageDraw.Draw(mask).rounded_rectangle(box, radius=radius, fill=255)
    return mask


def paste_gradient(canvas, box, radius, gradient):
    left, top, right, bottom = box
    layer = Image.new("RGBA", (CANVAS, CANVAS), (0, 0, 0, 0))
    layer.paste(gradient.resize((right - left, bottom - top)), (left, top))
    layer.putalpha(rounded_mask(box, radius))
    canvas.alpha_composite(layer)


def draw_arrow(draw, y, left, right, pointing_right, thickness, head):
    body_top, body_bottom = y - thickness // 2, y + thickness // 2
    if pointing_right:
        tip = right
        draw.rectangle((left, body_top, tip - head, body_bottom), fill="white")
        draw.polygon([(tip - head, y - head), (tip, y), (tip - head, y + head)], fill="white")
    else:
        tip = left
        draw.rectangle((tip + head, body_top, right, body_bottom), fill="white")
        draw.polygon([(tip + head, y - head), (tip, y), (tip + head, y + head)], fill="white")


def draw_icon():
    canvas = Image.new("RGBA", (CANVAS, CANVAS), (0, 0, 0, 0))

    # Soft shadow under the monitor.
    shadow = Image.new("RGBA", (CANVAS, CANVAS), (0, 0, 0, 0))
    ImageDraw.Draw(shadow).ellipse((170, 880, 854, 960), fill=(0, 0, 0, 90))
    canvas.alpha_composite(shadow.filter(ImageFilter.GaussianBlur(14)))

    # Stand: neck and base.
    paste_gradient(canvas, (430, 700, 594, 850), 16, vertical_gradient(164, 150, (170, 178, 190, 255), (112, 120, 134, 255)))
    paste_gradient(canvas, (280, 830, 744, 910), 36, vertical_gradient(464, 80, (196, 203, 214, 255), (120, 128, 142, 255)))

    # Bezel and screen.
    paste_gradient(canvas, (64, 96, 960, 744), 70, vertical_gradient(896, 648, (62, 78, 104, 255), (26, 34, 52, 255)))
    screen = (112, 144, 912, 696)
    paste_gradient(canvas, screen, 36, diagonal_gradient(800, 552, (92, 190, 255, 255), (16, 88, 214, 255)))

    # Glossy highlight across the upper left of the screen.
    gloss = Image.new("RGBA", (CANVAS, CANVAS), (0, 0, 0, 0))
    ImageDraw.Draw(gloss).polygon([(112, 144), (620, 144), (112, 520)], fill=(255, 255, 255, 56))
    gloss.putalpha(ImageChops.multiply(gloss.getchannel("A"), rounded_mask(screen, 36)))
    canvas.alpha_composite(gloss)

    # Two opposing arrows: the remote session.
    draw = ImageDraw.Draw(canvas)
    draw_arrow(draw, 340, 236, 788, True, 62, 92)
    draw_arrow(draw, 500, 236, 788, False, 62, 92)
    return canvas


def main():
    master = draw_icon()
    frames = [master.resize((size, size), Image.LANCZOS) for size in SIZES]
    frames[-1].save("app.ico", format="ICO", sizes=[(size, size) for size in SIZES], append_images=frames[:-1])


if __name__ == "__main__":
    main()
