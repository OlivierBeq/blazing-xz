#!/usr/bin/env python3
"""Compare several builds of the `track` example on the same files.

Each build is one copy of `target/release/examples/track`, saved under a name of your
choice after building the version it represents. Every build decodes the first MIB of each
file ROUNDS times in one process and reports its best time; the builds are interleaved and
the whole set is repeated PASSES times, each starting with another build, keeping the best.

    cargo build --release --example track
    cp target/release/examples/track builds/01-my-change
    benchmarks/compare.py --builds builds/ FILE.xz:96 OTHER.xz:320

The first row is `xz-native` (its streaming reader with a 4 MiB buffer), timed by the first
build's `--ref` mode. The last columns give each build's speed relative to the first build.

After the table: the noise (spread between copies of one build; keep a copy in the folder),
with speeds within it or within 1% marked `~`; the median and mean round above the best;
the clock frequency; and the instructions per output byte, where they can be measured.
"""
import argparse
import glob
import hashlib
import os
import statistics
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
# Round times, instructions per byte of the fastest round, lowest and highest GHz.
rounds = {}
instructions = {}
ghz = {}


def run(tag, cmd, name):
    done = subprocess.run(cmd + ["--stats"], capture_output=True, text=True, check=True)
    seconds = float(done.stdout.split()[0])
    best[(tag, name)] = min(best.get((tag, name), 1e9), seconds)
    # A build without `--stats` prints no such line.
    times = [seconds]
    for line in done.stderr.splitlines():
        if line.startswith("rounds "):
            fields = line.split(" | ")
            times = [float(t) for t in fields[0].split()[1:]]
            for field in fields[1:]:
                if field.startswith("instructions ") and seconds <= best[(tag, name)]:
                    instructions[(tag, name)] = float(field.split("(")[1].split()[0])
                if field.startswith("GHz "):
                    low, high = float(field.split()[1]), float(field.split()[3])
                    seen = ghz.get((tag, name), (low, high))
                    ghz[(tag, name)] = (min(low, seen[0]), max(high, seen[1]))
    rounds.setdefault((tag, name), []).extend(times)


def digest(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


for p in range(args.passes):
    # Rotate the first build: the first run after a pause is often the fastest.
    turn = p % len(builds)
    for name, path, mib in files:
        run("xz-native", [builds[0], path, str(mib), str(args.rounds), "--ref"], name)
        for b in builds[turn:] + builds[:turn]:
            run(os.path.basename(b), [b, path, str(mib), str(args.rounds)], name)

# Builds with the same bytes: whatever separates their best times is noise.
same = {}
for b in builds:
    same.setdefault(digest(b), []).append(os.path.basename(b))
copies = [group for group in same.values() if len(group) > 1]
noise = {}
for n, _, _ in files:
    spreads = [max(best[(t, n)] for t in g) / min(best[(t, n)] for t in g) - 1 for g in copies]
    noise[n] = max(spreads) if spreads else None

tags = ["xz-native"] + [os.path.basename(b) for b in builds]
for n, path, mib in files:
    print(f"file {n}: {os.path.basename(path)}, first {mib} MiB")
print(f"{'build (MiB/s)':<32}" + "".join(f"{'file ' + n:>12}" for n, _, _ in files) + "   relative to " + tags[1])
for t in tags:
    row = f"{t:<32}" + "".join(f"{mib / best[(t, n)]:>12.1f}" for n, _, mib in files)
    cells = []
    for n, _, _ in files:
        ratio = best[(tags[1], n)] / best[(t, n)]
        within = abs(ratio - 1) <= max(noise[n] or 0, 0.01)
        cells.append(f"{ratio:.3f}{'~' if within and t != tags[1] else ' '}")
    print(row + "   " + " ".join(cells))

print()
if copies:
    print("noise (best times of builds with the same bytes: " + "; ".join(" = ".join(g) for g in copies) + "):")
    print("   " + "   ".join(f"file {n} {100 * noise[n]:.1f}%" for n, _, _ in files))
else:
    print("noise: not measured. Add a copy of one build to the folder: the distance between")
    print("   the two is what this run cannot tell apart.")
print("a `~` marks a relative speed within the noise, or within 1%: no difference.")
if any(len(v) > args.passes for v in rounds.values()):
    print("median and mean round above the best one (median of the builds):")
    cells = []
    for n, _, _ in files:
        median = [statistics.median(rounds[(t, n)]) / best[(t, n)] - 1 for t in tags[1:]]
        mean = [statistics.fmean(rounds[(t, n)]) / best[(t, n)] - 1 for t in tags[1:]]
        cells.append(f"file {n} +{100 * statistics.median(median):.1f}% +{100 * statistics.median(mean):.1f}%")
    print("   " + "   ".join(cells))
if ghz:
    print("clock frequency after the rounds, GHz (lowest to highest):")
    for t in tags[1:]:
        cells = [f"{ghz[(t, n)][0]:.2f}-{ghz[(t, n)][1]:.2f}" if (t, n) in ghz else "-" for n, _, _ in files]
        print(f"   {t:<29}" + "".join(f"{c:>12}" for c in cells))
if instructions:
    print("instructions per output byte:")
    for t in tags[1:]:
        cells = [f"{instructions[(t, n)]:.2f}" if (t, n) in instructions else "-" for n, _, _ in files]
        print(f"   {t:<29}" + "".join(f"{c:>12}" for c in cells))
