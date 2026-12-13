"""Checks each oracle case's GIF against its expected screens and durations with
two independent decoders, and prints oracle.tsv on success.

1. ImageMagick: `magick -coalesce` composites every frame; `identify` gives delays.
2. giflib: `giftext -r` decodes every image's indices and `giftext -c` gives
   placements, palettes and control blocks; this script composites them.

Both timelines must match the expected one: the same total length, and every
overlap of an expected screen with a decoded frame of positive length shows the
same pixels, with alpha reduced to one bit.
"""

import hashlib
import os
import re
import subprocess
import sys
import tempfile


def run(*args):
    return subprocess.run(args, check=True, capture_output=True).stdout


def normalize(rgba):
    out = bytearray(len(rgba))
    for i in range(0, len(rgba), 4):
        if rgba[i + 3]:
            out[i : i + 3] = rgba[i : i + 3]
            out[i + 3] = 255
    return bytes(out)


def intervals(durations):
    start = 0
    for duration in durations:
        yield start, start + duration
        start += duration


def compare(expected, decoded, same):
    """expected, decoded: lists of (screen, duration). Returns a problem or None."""
    total = sum(d for _, d in expected)
    got = sum(d for _, d in decoded)
    if total != got:
        return f"lasts {got} cs, expected {total}"
    spans = list(zip(intervals(d for _, d in decoded), (s for s, _ in decoded)))
    for index, ((start, end), (screen, _)) in enumerate(
        zip(intervals(d for _, d in expected), expected)
    ):
        for (frame_start, frame_end), frame in spans:
            if min(end, frame_end) > max(start, frame_start):
                problem = same(screen, frame)
                if problem:
                    return f"screen {index} (from {start} cs): {problem}"
    return None


def same_rgba(expected, got):
    if expected == got:
        return None
    for i in range(0, len(expected), 4):
        if expected[i : i + 4] != got[i : i + 4]:
            return f"pixel {i // 4} is {tuple(got[i:i+4])}, expected {tuple(expected[i:i+4])}"
    return "length differs"


def imagemagick(path, size):
    raw = run("magick", path, "-coalesce", "-depth", "8", "RGBA:-")
    screens = [normalize(raw[i : i + size * 4]) for i in range(0, len(raw), size * 4)]
    delays = [int(d) for d in run("magick", "identify", "-format", "%T\n", path).split()]
    assert len(screens) == len(delays), (len(screens), len(delays))
    return list(zip(screens, delays))


COLOR = re.compile(r"(\d+): ([0-9a-f]{2})h ([0-9a-f]{2})h ([0-9a-f]{2})h")


def giflib(path, width, height):
    """giflib decodes (`giftext -r` dumps every image's indices, `giftext -c`
    its placement, palette and control block); compositing is done here."""
    text = run("giftext", "-c", path).decode()
    raw = run("giftext", "-r", path)
    global_map = []
    images = []
    control = {"disposal": 0, "transparent": -1, "delay": 0}
    section = None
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
            found = re.search(r"Left = (\d+), Top = (\d+), Width = (\d+), Height = (\d+)", line)
            image = dict(control)
            image.update(
                left=int(found.group(1)),
                top=int(found.group(2)),
                width=int(found.group(3)),
                height=int(found.group(4)),
                colors=None,
            )
            images.append(image)
            control = {"disposal": 0, "transparent": -1, "delay": 0}
            section = None
        elif "Image is Interlaced" in line:
            raise SystemExit("interlaced frames are not handled here")
        elif "Image Has Color Map." in line:
            images[-1]["colors"] = []
            section = images[-1]["colors"]
        elif section is not None:
            for found in COLOR.finditer(line):
                section.append(bytes(int(found.group(i), 16) for i in (2, 3, 4)))
    canvas = bytearray(width * height * 4)
    saved = None
    previous = None
    offset = 0
    timeline = []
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
        count = image["width"] * image["height"]
        indices = raw[offset : offset + count]
        offset += count
        for i, index in enumerate(indices):
            if index == image["transparent"] or index >= len(colors):
                continue
            x = image["left"] + i % image["width"]
            y = image["top"] + i // image["width"]
            if x < width and y < height:
                at = (y * width + x) * 4
                canvas[at : at + 3] = colors[index]
                canvas[at + 3] = 255
        timeline.append((bytes(canvas), image["delay"]))
        previous = image
    assert offset == len(raw), (offset, len(raw))
    return timeline


def main():
    cases_dir, table = sys.argv[1], sys.argv[2]
    failures = []
    rows = []
    for line in open(table):
        name, dims, byte_count, digest = line.rstrip("\n").split("\t")
        byte_count = byte_count.split()[0]
        width, height = (int(v) for v in dims.split("x"))
        size = width * height
        path = os.path.join(cases_dir, name + ".gif")
        with open(path, "rb") as f:
            assert hashlib.sha256(f.read()).hexdigest() == digest
        with open(os.path.join(cases_dir, name + ".screens"), "rb") as f:
            raw = f.read()
        durations = [int(d) for d in open(os.path.join(cases_dir, name + ".durations")).read().split()]
        screens = [raw[i : i + size * 4] for i in range(0, len(raw), size * 4)]
        expected = list(zip(screens, durations))
        for decoder, decoded, same in [
            ("ImageMagick", imagemagick(path, size), same_rgba),
            ("giflib", giflib(path, width, height), same_rgba),
        ]:
            problem = compare(expected, decoded, same)
            if problem:
                failures.append(f"{name}: {decoder}: {problem}")
        rows.append(f"{name}\t{digest}\t{byte_count}")
        print(f"{name}: checked ({len(expected)} screens)", file=sys.stderr)
    if failures:
        print("\n".join(failures), file=sys.stderr)
        sys.exit(1)
    print("# case\tSHA-256 of the GIF the animation encoder writes, verified by verify.sh\tbytes")
    print("\n".join(rows))


main()
