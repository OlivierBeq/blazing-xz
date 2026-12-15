#!/usr/bin/env python3
"""Write the synthetic benchmark corpus: a few .xz files, each standing for one kind of data.

    python benchmarks/corpus.py [--out FOLDER] [NAME ...]

Files come from fixed seeds and the standard library only; existing ones are kept. The
encoder needs about 700 MB of memory.
"""
import argparse
import hashlib
import lzma
import math
import os
import random
import sys
import time

MIB = 1 << 20
UPPER = "ABCDEFGHIJKLMNOPQRSTUVWXYZ"
LOWER = "abcdefghijklmnopqrstuvwxyz"
DIGITS = "0123456789"
PRINTABLE = "".join(chr(c) for c in range(33, 127))


def pick(rng, seq):
    """Return one element of `seq`, with `random()` only, which is reproducible."""
    return seq[int(rng.random() * len(seq))]


def between(rng, lo, hi):
    """Return an integer from lo to hi, both included."""
    return lo + int(rng.random() * (hi - lo + 1))


def word(rng, lo, hi, alphabet):
    """Return a random string of lo to hi characters."""
    return "".join([pick(rng, alphabet) for _ in range(between(rng, lo, hi))])


def choose(rng, shares):
    """Return one kind from (share, kind) pairs whose shares add up to 1."""
    u = rng.random()
    for share, kind in shares:
        if u < share:
            return kind
        u -= share
    return shares[-1][1]


def csv_floats(rng):
    """Yield lines of 2,000 random numbers with seven decimals."""
    for _ in range(5200):
        yield ",".join([f"{rng.uniform(-1, 1):.7f}" for _ in range(2000)]) + "\n"


def numeric_vectors(rng):
    """Yield the rows of a table of numeric vectors, digits and separators only."""
    r = rng.random
    for i in range(7000):
        yield f"V{i:07d}\t" + "\t".join([f"{(r() + r() - 1) * 0.3:.8f}" for _ in range(1024)]) + "\n"


def text_table(rng):
    """Yield the rows of a table of text fields, most repeating a value from far back."""
    code = UPPER + DIGITS
    vocab = [word(rng, 2, 9, LOWER) for _ in range(4000)]

    def phrase(lo, hi):
        size = between(rng, lo, hi)
        text = pick(rng, vocab)
        while len(text) < size:
            text += " " + pick(rng, vocab)
        return text[:size]

    # Lists of values: (fields, shortest, longest, values in the list).
    plan = [(4, 10, 16, 16000), (3, 22, 60, 12000), (1, 80, 200, 8000), (2, 12, 30, 600)]
    lists = [[word(rng, lo, hi, code) if hi < 20 else phrase(lo, hi) for _ in range(size)]
             for count, lo, hi, size in plan for _ in range(count)]
    pairs = [[(word(rng, 8, 14, code), phrase(8, 24)) for _ in range(12000)] for _ in range(5)]
    texts = [phrase(250, 1500) for _ in range(2000)]
    kinds = ["A", "B", "C", "D", "=", "<", ">", "N"]
    sticky = [phrase(15, 40), phrase(15, 40)]
    text, left = "", 0
    for i in range(280000):
        for k in range(2):
            if rng.random() < 0.15:
                sticky[k] = phrase(15, 40)
        if left:
            left -= 1
        elif rng.random() < 0.06:
            text, left = pick(rng, texts), 2
        else:
            text = ""
        fields = [f"{i:08d}"] + [pick(rng, values) for values in lists]
        for values in pairs:
            first, second = pick(rng, values)
            fields += [first, pick(rng, code), second]
        fields += sticky + [pick(rng, kinds), pick(rng, kinds), "", text]
        fields += [f"{rng.random() * 10:.2f}" for _ in range(3)]
        yield "\t".join(fields) + "\n"


# What follows what in a row of the high-ratio table, as (share, kind) pairs:
#   full    273 bytes, the longest match length, of an earlier row not used just before
#   short   18 to 272 bytes of such a row
#   back    a few bytes of the row used before the current one
#   change  one changed character
#   same    after a change: the same row goes on
HR_NEXT = {
    "full": ((0.50, "full"), (0.15, "short"), (0.31, "back"), (0.04, "change")),
    "short": ((0.50, "change"), (0.13, "full"), (0.20, "short"), (0.17, "back")),
    "back": ((0.83, "change"), (0.11, "full"), (0.06, "short")),
    "change": ((0.45, "same"), (0.38, "full"), (0.13, "short"), (0.04, "back")),
    "start": ((0.70, "full"), (0.30, "short")),
}
HR_SEED = 128  # rows of random fields at the start: everything after is copied from them
HR_KEEP = 4000  # rows to copy from, about 16 MiB
HR_RUN = 0.012  # share of pieces that are a run of one short field


def rows_back(rng):
    """Return how many rows back a piece is copied from: mostly 1 MiB or more, some nearer."""
    u = rng.random()
    if u < 0.14:
        return between(rng, 1, 15)
    if u < 0.28:
        return between(rng, 16, 255)
    return between(rng, 256, HR_KEEP)


def high_ratio(rng):
    """Yield the rows of a table made of pieces of earlier rows, mostly 1 MiB or more back."""
    alphabet = DIGITS + UPPER + LOWER
    after = {c: alphabet[(i + 1) % len(alphabet)] for i, c in enumerate(alphabet)}
    after["\t"] = "\t"
    width = 4096  # 512 fields of 7 characters and a tab
    rows = []
    for i in range(250000):
        if i < HR_SEED:
            body = clean = "".join([word(rng, 7, 7, alphabet) + "\t" for _ in range(width // 8)])
        else:
            parts = []  # the row as written
            kept = []  # the row as later rows copy it: without the runs, which would pile up
            pos = 0
            source = older = None
            kind = "start"
            while pos < width:
                if rng.random() < HR_RUN:
                    parts.append((word(rng, 3, 3, alphabet) + "\t") * between(rng, 30, 65))
                    continue
                kind = choose(rng, HR_NEXT[kind if source is not None else "start"])
                if kind == "change":
                    parts.append(after[source[pos]])
                    kept.append(parts[-1])
                    pos += 1
                    continue
                if kind in ("full", "short"):
                    back = rows_back(rng)
                    source, older = rows[(i - 1 - (back - 1) % min(i, HR_KEEP)) % HR_KEEP], source
                    size = 273 if kind == "full" else between(rng, 18, 272)
                else:
                    if kind == "back" and older is not None:
                        source, older = older, source
                    kind = "back"
                    u = rng.random()
                    size = 2 + int(190 * u * u * u)
                parts.append(source[pos:pos + size])
                kept.append(parts[-1])
                pos += size
            body, clean = "".join(parts), "".join(kept)[:width]
        if i < HR_KEEP:
            rows.append(clean)
        else:
            rows[i % HR_KEEP] = clean
        yield word(rng, 8, 16, PRINTABLE) + "\t" + body + "\n"


def sd_records(rng):
    """Yield text records in the layout of SD files."""
    elements = "CCCCCCCCCCCCCCNNNOOO"
    steps = [(1.5, 0.0), (1.299, 0.75), (0.75, 1.299), (0.0, 1.5), (-0.75, 1.299), (-1.299, 0.75),
             (-1.5, 0.0), (-1.299, -0.75), (-0.75, -1.299), (0.0, -1.5), (0.75, -1.299), (1.299, -0.75)]
    vocab = [word(rng, 3, 9, LOWER) for _ in range(3000)]
    for i in range(75000):
        atoms = between(rng, 12, 38)
        # A random direction and scale, without sine or cosine to stay reproducible.
        u, v = 1 - 2 * rng.random(), 1 - 2 * rng.random()
        norm = math.sqrt(u * u + v * v + 1e-9) / (0.8 + 0.4 * rng.random())
        u, v = u / norm, v / norm
        x, y = 10 * rng.random() - 5, 10 * rng.random() - 5
        xy = []
        lines = []
        bonds = []
        for a in range(atoms):
            if a:
                parent = max(0, a - between(rng, 1, 3))
                dx, dy = pick(rng, steps)
                x, y = xy[parent][0] + dx * u - dy * v, xy[parent][1] + dx * v + dy * u
                bonds.append(f"{parent + 1:3d}{a + 1:3d}{1 if rng.random() < 0.7 else 2:3d}  0\n")
            xy.append((x, y))
            extra = between(rng, 1, 3) if rng.random() < 0.25 else 0
            lines.append(f"{x:10.4f}{y:10.4f}    0.0000 {pick(rng, elements):<3} 0  0  0{extra:3d}\n")
        for _ in range(between(rng, 0, 3)):
            a = between(rng, 1, atoms - 5)
            bonds.append(f"{a:3d}{a + between(rng, 3, 5):3d}  1  0\n")
        out = [f"SYN{i:09d}\n  synthetic 2D\n\n{atoms:3d}{len(bonds):3d}  0  0  0  0  0  0  0  0999 V2000\n"]
        out += lines + bonds
        out.append(f"M  END\n> <ID>\nSYN{i:09d}\n\n> <KEY>\n{word(rng, 24, 24, UPPER)}\n\n")
        out.append(f"> <CODE>\n{word(rng, 10, 16, UPPER + DIGITS)}\n\n> <INDEX>\n{between(rng, 0, 99999999)}\n\n")
        out.append(f"> <MASS>\n{atoms * 13 + rng.random() * 40:.4f}\n\n> <SCORE>\n{rng.random() * 10 - 5:.4f}\n\n")
        out.append(f"> <SOURCE>\n{pick(rng, vocab[:50])} {pick(rng, vocab[:200])}\n\n")
        out.append("> <NOTE>\n" + " ".join([pick(rng, vocab) for _ in range(between(rng, 4, 10))]) + "\n\n$$$$\n")
        yield "".join(out)


# Name, generator, seed, LZMA2 options and start of the content's SHA-256 of each file.
FAR = {"id": lzma.FILTER_LZMA2, "preset": 6, "dict_size": 64 * MIB}
FAST = dict(FAR, mode=lzma.MODE_FAST, mf=lzma.MF_HC4, depth=128, nice_len=273)
FILES = [
    ("csv-synth", csv_floats, 1, {"id": lzma.FILTER_LZMA2, "preset": 6, "dict_size": MIB}, "9e566e0161cabc28"),
    ("text-synth", text_table, 2, FAR, "bb74e585791bf86e"),
    ("vec-synth", numeric_vectors, 3, FAR, "babc2b4c73cf56cc"),
    ("hr-synth", high_ratio, 4, FAST, "35d859a79b408f7e"),
    ("sdf-synth", sd_records, 5, FAR, "f281b281846af0f7"),
]
NAMES = [name for name, *_ in FILES]


def write(path, pieces, options):
    """Compress the pieces into one .xz block with a CRC64 and return the sizes and a digest."""
    comp = lzma.LZMACompressor(format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC64, filters=[options])
    digest = hashlib.sha256()
    size = 0
    buffer = []
    buffered = 0
    with open(path + ".part", "wb") as out:
        def flush():
            nonlocal size, buffered
            data = "".join(buffer).encode("ascii")
            buffer.clear()
            buffered = 0
            size += len(data)
            digest.update(data)
            out.write(comp.compress(data))

        for piece in pieces:
            buffer.append(piece)
            buffered += len(piece)
            if buffered >= MIB:
                flush()
        flush()
        out.write(comp.flush())
    os.replace(path + ".part", path)
    return size, os.path.getsize(path), digest.hexdigest()[:16]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", default="corpus", help="folder to write to (default: corpus)")
    ap.add_argument("names", nargs="*", metavar="NAME", help="files to write (default: all)")
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    for name, generator, seed, options, expected in FILES:
        path = os.path.join(args.out, name + ".xz")
        if (args.names and name not in args.names) or os.path.exists(path):
            continue
        start = time.time()
        size, packed, digest = write(path, generator(random.Random(seed)), options)
        print(f"{name}: {size / MIB:.0f} MiB -> {packed / MIB:.1f} MiB in {time.time() - start:.0f} s", file=sys.stderr)
        if digest != expected:
            print(f"{name}: content {digest} is not the expected {expected}; do not compare with other machines",
                  file=sys.stderr)


if __name__ == "__main__":
    main()
