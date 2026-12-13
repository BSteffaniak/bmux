"""Composites every fixture GIF with two independent decoders and prints
composite.tsv: for each fixture, the screens each decoder shows (SHA-256 of
the screen with alpha reduced to one bit, first 12 hex digits, and the
frame's delay), or `err` when it rejects the file.

1. ImageMagick: `magick -coalesce`; `identify` gives delays.
2. giflib: `giftext -r` decodes every image's indices and `giftext -c` its
   placement, palette and control block; this script composites them (the
   screen starts transparent; disposal 2 clears the frame's rectangle, 3
   restores the screen from before it).

Run with the tools on PATH:
  nix shell nixpkgs#imagemagick nixpkgs#giflib nixpkgs#python3 --command \
    python3 -I composite.py FIXTURE_DIR > composite.tsv
"""

import hashlib
import os
import re
import subprocess
import sys

COLOR = re.compile(r"(\d+): ([0-9a-f]{2})h ([0-9a-f]{2})h ([0-9a-f]{2})h")
INTERLACED_ROWS = lambda height: [
    row for start, step in ((0, 8), (4, 8), (2, 4), (1, 2)) for row in range(start, height, step)
]


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, timeout=60).stdout


def digest(screen):
    out = bytearray(len(screen))
    for i in range(0, len(screen), 4):
        if screen[i + 3]:
            out[i : i + 3] = screen[i : i + 3]
            out[i + 3] = 255
    return hashlib.sha256(bytes(out)).hexdigest()[:12]


def imagemagick(path):
    size = run("magick", "identify", "-format", "%W %H\n", path).split(b"\n")[0].split()
    width, height = int(size[0]), int(size[1])
    raw = run("magick", path, "-coalesce", "-depth", "8", "RGBA:-")
    delays = run("magick", "identify", "-format", "%T\n", path).split()
    step = width * height * 4
    screens = [raw[i : i + step] for i in range(0, len(raw), step)] if step else [b""] * len(delays)
    return [(digest(s), int(d)) for s, d in zip(screens, delays)]


def giflib(path):
    text = run("giftext", "-c", path).decode(errors="replace")
    raw = run("giftext", "-r", path)
    found = re.search(r"Width = (\d+), Height = (\d+)", text)
    width, height = int(found.group(1)), int(found.group(2))
    global_map, images, section = [], [], None
    control = {"disposal": 0, "transparent": -1, "delay": 0}
    for line in text.splitlines():
        if "Global Color Map:" in line:
            section = global_map
        elif "graphics control" in line:
            control = {"disposal": 0, "transparent": -1, "delay": 0}
            section = None
        elif "Disposal Mode:" in line:
            control["disposal"] = int(line.split(":")[1])
        elif "Transparent Index:" in line:
            control["transparent"] = int(line.split(":")[1])
        elif "DelayTime:" in line:
            control["delay"] = int(line.split(":")[1])
        elif "Image Size" in line:
            f = re.search(r"Left = (\d+), Top = (\d+), Width = (\d+), Height = (\d+)", line)
            image = dict(control)
            image.update(left=int(f.group(1)), top=int(f.group(2)), width=int(f.group(3)),
                         height=int(f.group(4)), colors=None, interlaced=False)
            images.append(image)
            control = {"disposal": 0, "transparent": -1, "delay": 0}
            section = None
        elif "Image is Interlaced" in line:
            images[-1]["interlaced"] = True
        elif "Image Has Color Map." in line:
            images[-1]["colors"] = []
            section = images[-1]["colors"]
        elif section is not None:
            for c in COLOR.finditer(line):
                section.append(bytes(int(c.group(i), 16) for i in (2, 3, 4)))
    canvas = bytearray(width * height * 4)
    saved, previous, offset, screens = None, None, 0, []
    for image in images:
        if previous is not None:
            if previous["disposal"] == 2:
                for y in range(previous["top"], min(height, previous["top"] + previous["height"])):
                    for x in range(previous["left"], min(width, previous["left"] + previous["width"])):
                        canvas[(y * width + x) * 4 : (y * width + x) * 4 + 4] = bytes(4)
            elif previous["disposal"] == 3 and saved is not None:
                canvas[:] = saved
        if image["disposal"] == 3:
            saved = bytes(canvas)
        colors = image["colors"] if image["colors"] is not None else global_map
        w, h = image["width"], image["height"]
        indices = raw[offset : offset + w * h]
        offset += w * h
        # giftext -r dumps rows as stored; interlaced rows are put in place here.
        rows = INTERLACED_ROWS(h) if image["interlaced"] else list(range(h))
        for stored, row in enumerate(rows):
            for column in range(w):
                index = indices[stored * w + column] if stored * w + column < len(indices) else 0
                if index == image["transparent"] or index >= len(colors):
                    continue
                x, y = image["left"] + column, image["top"] + row
                if x < width and y < height:
                    at = (y * width + x) * 4
                    canvas[at : at + 3] = colors[index]
                    canvas[at + 3] = 255
        screens.append((digest(canvas), image["delay"]))
        previous = image
    return screens


def main():
    directory = sys.argv[1]
    print("# fixture\tdecoder\tscreens (digest:delay, space separated) or err")
    for name in sorted(f for f in os.listdir(directory) if f.endswith(".gif")):
        path = os.path.join(directory, name)
        for decoder, function in (("imagemagick", imagemagick), ("giflib", giflib)):
            try:
                screens = function(path)
                value = " ".join(f"{d}:{t}" for d, t in screens) or "none"
            except Exception:  # A rejected file.
                value = "err"
            print(f"{name}\t{decoder}\t{value}")


main()
