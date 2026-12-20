"""Write streams made by the reference zlib (CPython's) into the deflate fixtures.

Run once from this directory: python3 -I zlib_streams.py PATH/TO/MoosicBox/packages/switchy/deflate/tests/fixtures
"""
import pathlib
import random
import sys
import zlib

out = pathlib.Path(sys.argv[1])
rng = random.Random(1950)
words = [bytes(rng.choice(b"abcdefghijklmnopqrstuvwxyz") for _ in range(rng.randint(2, 9))) for _ in range(300)]
text = b" ".join(rng.choice(words) for _ in range(2500))
noise = bytes(rng.getrandbits(8) for _ in range(1500))
runs = b"".join(bytes([rng.getrandbits(8)]) * rng.randint(1, 400) for _ in range(40))
far = noise + bytes(33000) + noise  # a repeat beyond the window
inputs = {"text": text, "noise": noise, "runs": runs, "far": far, "one": b"x", "empty": b""}

configs = {
    "l1": dict(level=1),
    "l6": dict(level=6),
    "l9": dict(level=9),
    "rle": dict(level=6, strategy=zlib.Z_RLE),
    "huff": dict(level=6, strategy=zlib.Z_HUFFMAN_ONLY),
    "fixed": dict(level=6, strategy=zlib.Z_FIXED),
    "store": dict(level=0),
    "win9": dict(level=6, wbits=9),
    "mem1": dict(level=9, memLevel=1),
}
for name, data in inputs.items():
    for config, options in configs.items():
        if config == "store" and len(data) > 8000:
            continue
        compressor = zlib.compressobj(**options)
        stream = compressor.compress(data[: len(data) // 2])
        # A sync flush mid-stream leaves an empty stored block behind.
        stream += compressor.flush(zlib.Z_SYNC_FLUSH)
        stream += compressor.compress(data[len(data) // 2 :])
        stream += compressor.flush()
        (out / f"zlib-{name}-{config}.zz").write_bytes(stream)
for name in ("text", "runs"):
    raw = zlib.compressobj(level=6, wbits=-15)
    (out / f"zlib-{name}-raw.deflate").write_bytes(raw.compress(inputs[name]) + raw.flush())
    gz = zlib.compressobj(level=6, wbits=31)
    (out / f"zlib-{name}.gz").write_bytes(gz.compress(inputs[name]) + gz.flush())
