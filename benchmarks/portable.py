#!/usr/bin/env python3
"""Compare the decoding speed of two or more builds of the code, on any machine.

    python benchmarks/portable.py BASE HEAD [MORE ...] [--passes N] [--rounds N]
        [--work FOLDER] [--corpus FOLDER] [--wrap COMMAND]

Each build is a git ref (branch, tag or commit) or a folder holding the sources, optionally
followed by a colon and Cargo features; the first one is the baseline:

    python benchmarks/portable.py main my-branch           two commits
    python benchmarks/portable.py ../before .              two source folders
    python benchmarks/portable.py . .:split-range          one source, without and with a feature
    python benchmarks/portable.py v0.1.0 . .:split-range,arith-update

It builds the `track` example of each, writes the corpus of `corpus.py` if needed, and
prints a Markdown table, with a copy of the baseline to show the noise. Needs Rust and git.
"""
import argparse
import io
import math
import os
import platform
import shlex
import shutil
import subprocess
import sys
import tarfile
import zlib

import corpus

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXE = ".exe" if os.name == "nt" else ""


def output(cmd):
    """Run a command and return what it prints."""
    return subprocess.run(cmd, check=True, capture_output=True, text=True).stdout.strip()


def cpu_model():
    """Return the processor's name, from wherever the system keeps it."""
    try:
        if sys.platform == "win32":
            import winreg

            with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
                return winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
        if sys.platform == "darwin":
            return output(["sysctl", "-n", "machdep.cpu.brand_string"])
        with open("/proc/cpuinfo") as f:
            fields = dict(line.split(":", 1) for line in f if ":" in line)
        fields = {key.strip(): value.strip() for key, value in fields.items()}
        if "model name" in fields:
            return fields["model name"]
        # Arm kernels give numbers only; `lscpu` knows the names.
        for line in output(["lscpu"]).splitlines():
            if line.startswith("Model name:"):
                return line.split(":", 1)[1].strip()
        return f"implementer {fields['CPU implementer']}, part {fields['CPU part']}"
    except (OSError, KeyError, subprocess.CalledProcessError):
        return platform.processor() or "unknown"


def sources(version, work):
    """Return the name, source folder and own target folder of a git ref or source folder."""
    if os.path.isfile(os.path.join(version, "Cargo.toml")):
        folder = os.path.abspath(version)
        name = os.path.basename(folder)
        return name, folder, os.path.join(work, f"target-{name}-{zlib.crc32(folder.encode()):08x}")
    # A branch that exists only on the remote, as in a fresh clone, is found as origin/NAME.
    for ref in (version, "origin/" + version):
        found = subprocess.run(["git", "-C", REPO, "rev-parse", "--verify", "--quiet", ref + "^{commit}"],
                               capture_output=True, text=True)
        if found.returncode == 0:
            break
    else:
        sys.exit(f"{version}: neither a source folder nor a git ref")
    commit = found.stdout.strip()
    folder = os.path.join(work, "src-" + commit[:12])
    if not os.path.isdir(folder):
        files = subprocess.run(["git", "-C", REPO, "archive", "--format=tar", commit], check=True, capture_output=True)
        with tarfile.open(fileobj=io.BytesIO(files.stdout)) as tar:
            tar.extractall(folder, filter="data")
    return f"{version} ({commit[:9]})", folder, os.path.join(work, "target-" + commit[:12])


def split(spec):
    """Split SOURCE[:FEATURES] in two. A colon that belongs to a Windows path is left alone."""
    if ":" in spec and not os.path.isdir(spec):
        version, features = spec.rsplit(":", 1)
        return version or REPO, features
    return spec, ""


def build(folder, target, features, wrap):
    """Build the `track` example of the sources in `folder` and return the program's path."""
    cmd = ["cargo", "build", "--release", "--locked", "--example", "track"]
    if features:
        cmd += ["--features", features]
    subprocess.run(wrap + cmd, check=True, cwd=folder, env=dict(os.environ, CARGO_TARGET_DIR=target), stdout=sys.stderr)
    return os.path.join(target, "release", "examples", "track" + EXE)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("builds", nargs="+", metavar="BUILD", help="SOURCE[:FEATURES], the baseline first")
    ap.add_argument("--passes", type=int, default=3, help="repeats of the whole interleaved set (default 3)")
    ap.add_argument("--rounds", type=int, default=3, help="decodes per process, the best is kept (default 3)")
    ap.add_argument("--work", default=os.path.join(REPO, "target", "bench"), help="folder for sources, builds, corpus")
    ap.add_argument("--corpus", help="folder of the corpus (default: WORK/corpus)")
    ap.add_argument("--wrap", default="", help='command put before every build and timing, for example "taskset -c 2"')
    args = ap.parse_args()
    wrap = shlex.split(args.wrap)
    work = os.path.abspath(args.work)
    corpus_dir = os.path.abspath(args.corpus or os.path.join(work, "corpus"))
    os.makedirs(os.path.join(work, "bin"), exist_ok=True)

    # One program per build, copied out of its target folder, then a copy of the baseline.
    names, programs = [], []
    for spec in args.builds:
        version, features = split(spec)
        name, folder, target = sources(version, work)
        names.append(name + (" +" + features if features else ""))
        programs.append(os.path.join(work, "bin", f"track-{len(programs)}{EXE}"))
        shutil.copy2(build(folder, target, features, wrap), programs[-1])
    names.insert(1, names[0] + ", copy")
    programs.insert(1, os.path.join(work, "bin", "track-0-copy" + EXE))
    shutil.copy2(programs[0], programs[1])

    files = []
    for name in corpus.NAMES:
        make = [sys.executable, corpus.__file__, "--out", corpus_dir, name]
        subprocess.run(wrap + make, check=True, stdout=sys.stderr)
        files.append(os.path.join(corpus_dir, name + ".xz"))

    # Column 0 is `xz-native`, timed by the baseline's `--ref` mode; then one column per program.
    columns = [(programs[0], ["--ref"])] + [(program, []) for program in programs]
    best = [[math.inf] * len(columns) for _ in files]
    for n in range(args.passes):
        for row, path in zip(best, files, strict=True):
            for c, (program, extra) in enumerate(columns):
                row[c] = min(row[c], float(output(wrap + [program, path, "1000000", str(args.rounds)] + extra)))
            print(f"pass {n + 1}, {os.path.basename(path)}: " + " ".join(f"{t:.3f}" for t in row), file=sys.stderr)

    # Per program: speed relative to the baseline and seconds per file, then the geometric mean.
    titles = ["xz-native", names[0] + " (baseline)", names[1] + " (noise)"] + names[2:]
    print(f"### Decoding speed on {cpu_model()}\n")
    print(f"{platform.system()} {platform.release()}, {platform.machine()}, {os.cpu_count()} processors, "
          f"{output(['rustc', '--version'])}. Best of {args.passes} passes of {args.rounds} decodes.\n")
    print("| Build | " + " | ".join(f"`{name}`" for name in corpus.NAMES) + " | mean |")
    print("|---|" + "---:|" * (len(files) + 1))
    for c, title in enumerate(titles):
        speeds = [row[1] / row[c] for row in best]
        cells = [f"{speed:.3f} ({row[c]:.3f} s)" for speed, row in zip(speeds, best, strict=True)]
        mean = math.exp(sum(math.log(speed) for speed in speeds) / len(speeds))
        print(f"| {title} | " + " | ".join(cells) + f" | {mean:.3f} |")
    print("\nSpeeds are relative to the baseline; above 1 is faster. The row of the baseline's copy shows the\n"
          "noise of this run: a difference from 1 smaller than the copy's means nothing.")


if __name__ == "__main__":
    main()
