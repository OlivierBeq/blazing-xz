#!/usr/bin/env python3
"""Compare several builds of the `track` example on the same files.

Each build is one copy of `target/release/examples/track`, saved under a name of your
choice after building the version it represents. Every build decodes the first MIB of each
file ROUNDS times in one process and reports its best time; the builds are interleaved and
the whole set is repeated PASSES times, keeping the best. On a noisy machine this is stable
to about half a percent, where single runs differ by ten.

    cargo build --release --example track
    cp target/release/examples/track builds/01-my-change
    benchmarks/compare.py --builds builds/ FILE.xz:96 OTHER.xz:320

The first row is `xz-native` (its streaming reader with a 4 MiB buffer), timed by the first
build's `--ref` mode. The last columns give each build's speed relative to the first build.
"""
import argparse
import glob
import os
import subprocess

ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
ap.add_argument("--builds", required=True, help="directory of saved `track` binaries")
ap.add_argument("--rounds", type=int, default=6, help="decodes per process (best is kept)")
ap.add_argument("--passes", type=int, default=3, help="repeats of the whole interleaved set")
ap.add_argument("files", nargs="+", help="FILE.xz:MIB, the file and how much output to decode")
args = ap.parse_args()

# Each file is keyed by its position: file names can share a long prefix.
files = [(str(i), f.rsplit(":", 1)[0], int(f.rsplit(":", 1)[1])) for i, f in enumerate(args.files, 1)]
builds = sorted(glob.glob(os.path.join(args.builds, "*")))
best = {}


def run(tag, cmd, name):
    seconds = float(subprocess.run(cmd, capture_output=True, text=True, check=True).stdout)
    best[(tag, name)] = min(best.get((tag, name), 1e9), seconds)


for _ in range(args.passes):
    for name, path, mib in files:
        run("xz-native", [builds[0], path, str(mib), str(args.rounds), "--ref"], name)
        for b in builds:
            run(os.path.basename(b), [b, path, str(mib), str(args.rounds)], name)

tags = ["xz-native"] + [os.path.basename(b) for b in builds]
for n, path, mib in files:
    print(f"file {n}: {os.path.basename(path)}, first {mib} MiB")
print(f"{'build (MiB/s)':<32}" + "".join(f"{'file ' + n:>12}" for n, _, _ in files) + "   relative to " + tags[1])
for t in tags:
    row = f"{t:<32}" + "".join(f"{mib / best[(t, n)]:>12.1f}" for n, _, mib in files)
    print(row + "   " + " ".join(f"{best[(tags[1], n)] / best[(t, n)]:.3f}" for n, _, _ in files))
