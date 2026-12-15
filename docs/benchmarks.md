# Performance

How fast blazing-xz decodes, against `xz-native` (a pure-Rust XZ library) and Python's
standard `lzma` module. All figures come from one machine, an Intel Core i9-13950HX laptop
running Linux under WSL2, so the ratios matter more than the absolute times. How the decoder
reached this speed is described in [strategies.md](strategies.md).

- [Summary](#summary)
- [Test files](#test-files)
- [Method](#method)
  - [Measuring a change to about 1%](#measuring-a-change)
  - [Commands](#commands)
  - [Other processors](#other-processors)
- [One thread](#one-thread)
  - [Against xz-native](#one-thread-against-xz-native)
  - [All test files](#all-test-files)
- [Keeping the output](#keeping-the-output)
- [Python](#python)
- [Several threads](#several-threads)
  - [Files with many blocks](#files-with-many-blocks)
  - [A block with dictionary resets](#a-block-with-dictionary-resets)
  - [A single block without resets](#a-single-block-without-resets)
- [Legacy formats](#legacy-formats)
- [32-bit x86](#32-bit-x86)
- [Where the time goes](#where-the-time-goes)

<a id="summary"></a>

## Summary

| Comparison | Result |
|---|---|
| One thread, against `xz-native` | 1.15× to 1.55× faster |
| Python, against the `lzma` module | about 1.7× faster |
| Whole output kept in memory: decoded straight into the buffer, against copied into it chunk by chunk | 1.01× to 1.11× faster |
| Files with many blocks (`xz -T0`), 4 and 8 threads | as fast as `xz-native` with the same threads, or up to 8% faster |
| One block with 285 dictionary resets, 4 / 8 / 16 threads | 3.9× / 7.1× / 10.5× the speed of one thread |
| `.lzma` and `.lz` files, against `xz-native` | 1.02× to 1.22× faster |
| 32-bit x86 build, against the 64-bit build | 40 to 45% slower |

<a id="test-files"></a>

## Test files

The measurements use real-world files that are not distributed with the repository, so the
absolute numbers cannot be reproduced exactly; the [method](#method) and tools work on any
file. Each file is named by its kind and compressed size. Unless the table says otherwise, a
file is one `.xz` stream holding one block, its dictionary is 64 MiB, and it never resets the
decoder's state or dictionary.

| Label | Kind | Compressed | Decompressed |
|---|---|---:|---:|
| `csv-388M` | CSV of random floating-point numbers; 1 MiB dictionary, almost no match farther back than 1 MiB | 388 MB | — |
| `csv-synth` | generated CSV of random numbers with seven decimals, 2,000 per line, compressed as `xz --lzma2=preset=6,dict=1MiB` does (`benchmarks/corpus.py` writes it); stands in for `csv-388M` | 39 MB | 109 MB |
| `tsv-2M` | tab-separated text table | 2 MB | 6 MB |
| `tsv-57M` | tab-separated text table | 57 MB | 513 MB |
| `tsv-100M` | tab-separated text table | 100 MB | 5,595 MB |
| `tsv-121M` | tab-separated text table | 121 MB | 6,167 MB |
| `tsv-210M` | tab-separated table of numeric vectors | 210 MB | 563 MB |
| `tsv-435M` | tab-separated table of numeric vectors | 435 MB | 1,494 MB |
| `sdf-457M` | text records (SD format) | 457 MB | 2,947 MB |
| `sdf-520M` | text records (SD format) | 520 MB | 3,420 MB |
| `tsv-716M` | tab-separated text table | 716 MB | 46,736 MB |
| `tsv-750M` | tab-separated text table | 750 MB | 39,043 MB |
| `tsv-1.5G` | tab-separated numeric table | 1,549 MB | 5,509 MB |
| `tsv-2.2G` | tab-separated numeric table | 2,179 MB | 6,556 MB |
| `tsv-3.2G` | tab-separated numeric table | 3,167 MB | 12,588 MB |
| `tsv-3.4G` | tab-separated numeric table, the largest file | 3,443 MB | 15,403 MB |
| `tsv-A`, `tsv-B` | tab-separated text tables | — | — |
| `reset-19G` | one block with 285 dictionary resets (at most 64 MiB between two resets) | — | 19,108 MB |

<a id="method"></a>

## Method

Single runs of the same program differ by up to 10% on this machine. Two habits make the
numbers trustworthy:

- compare builds in the same run, interleaved, never against a number from another day;
- keep the best of several decodes, which removes most of the noise.

The output is counted and discarded unless stated, and every integrity check is verified.
`xz-native` is timed through its streaming reader with a 4 MiB buffer.

<a id="measuring-a-change"></a>

### Measuring a change to about 1%

1. Build the `track` example from each variant of the code and keep each binary under its own
   name. `track` decodes the first part of a file several times in one process and prints the
   best time.
2. Run `benchmarks/compare.py` on the folder of binaries. It runs every build on every file,
   6 decodes per process, and repeats the whole set several times in turn, each time
   starting with another build, keeping the best.
3. Add an identical copy of the baseline binary. `compare.py` finds the builds that have the
   same bytes and prints how far apart their best times are: the noise of that run, about 1%
   on a quiet machine, up to 4% with other jobs running. A relative speed inside that noise,
   or within 1%, is marked `~`: it is no difference.
4. Read the lines under the table before trusting it:
   - how far the median and the mean decode were above the best one. Disturbances only add
     time, so the times of one build pile up just above a floor and trail off far above it;
     the best time is that floor, and a large gap means a busy machine (add passes);
   - the clock frequency after the decodes, measured with a loop of one cycle per turn: a
     laptop that heats up runs later builds slower;
   - the instructions per output byte, where the system counts them (Linux with hardware
     counters; most virtual machines have none). The count is the same in every run. Two
     builds that differ in time but not in instructions differ by where their code was
     placed, not by what it does.

`track FILE.xz MIB ROUNDS --stats` prints these figures for one build: every decode's time,
the share of the time spent on a processor, the forced switches and page faults of the best
decode, the frequency, and the instruction and cycle counts if there are any.

A change that can be switched while the program runs (an environment variable read outside
the decode loop) is best compared inside one binary: two builds of the same decode loop can
differ by up to 2% only because the loop landed at another address.

`track` drops the output, as a caller that streams it elsewhere does. What a caller pays who
keeps the whole output in memory is timed by `track FILE.xz MIB ROUNDS --out=MODE`, which
decodes the whole file (or, of a file whose output is above `MIB`, the leading chunks that
fit) into memory allocated anew in every round: `keep` (the streaming
decoder writing into a buffer of the final size), `grow` (into a vector that grows) or
`direct` (`decompress_to_vec`); `--threads=N` selects the parallel decoders. The modes are in
one binary, so they are compared by running that binary in turns (see
[Keeping the output](#keeping-the-output)).

<a id="commands"></a>

### Commands

```bash
cargo build --release --example track
mkdir -p builds && cp target/release/examples/track builds/01-baseline
cp builds/01-baseline builds/02-baseline-copy                           # noise control
# change the decoder, rebuild, then:
cp target/release/examples/track builds/03-change
benchmarks/compare.py --builds builds/ FILE.xz:48 OTHER.xz:160          # FILE:MiB of output to decode
```

From the file on disk to the last byte (best of 3 runs). `MODE` is `stream` (`decompress`),
`thread` (`decompress_file`, with a read-ahead thread), `reader[:THREADS]` (`Reader`),
`native` (`xz-native`) or `auto[:THREADS]` (`xz-native`, any format, with threads):

```bash
cargo run --release --example e2e -- FILE.xz thread 3
```

The sequential decoder against `xz-native`, data in memory:

```bash
cargo run --release --example bench -- FILE.xz
```

<a id="other-processors"></a>

### Other processors

The test files above cannot be shared. To time a change on another machine, or on several
kinds of processor at once, three tools work with generated files only:

- `benchmarks/corpus.py` writes five `.xz` files from fixed seeds, with Python's `lzma`
  module. Each one was shaped, by counting what the decoder does on it, to stand for one
  kind of file above:

  | File | Stands for | Content | Compressed | Decompressed |
  |---|---|---|---:|---:|
  | `csv-synth` | `csv-388M` | random numbers with seven decimals, 1 MiB dictionary: literals and short matches | 39 MB | 109 MB |
  | `text-synth` | `tsv-57M` | table of text fields that repeat values from 1 to 64 MiB back, 8:1 | 25 MB | 210 MB |
  | `vec-synth` | `tsv-210M`, `tsv-435M` | table of numeric vectors, 3:1: short matches from far back and digits only, so the decoder keeps its 4-bit shadow | 28 MB | 83 MB |
  | `hr-synth` | `tsv-100M`, `tsv-121M` | table that repeats itself, 44:1: half of the matches have the longest length, 273; chunks of 2 MiB | 24 MB | 1,048 MB |
  | `sdf-synth` | `sdf-457M`, `sdf-520M` | text records in the layout of SD files, 7:1 | 19 MB | 134 MB |

  The files copy nothing: only their statistics follow the real files (ratio, share of
  literals, match lengths, share of matches from 1 MiB or more back). Writing them takes
  about six minutes on the machine of this page, and about 700 MB of memory, which the
  encoder needs for a 64 MiB dictionary. The content is the same on every machine (the
  script checks a digest of it); the compressed bytes can differ with the version of the
  `lzma` module's library, so compare builds on one machine, not times between machines.
- `benchmarks/portable.py BASE HEAD ...` builds the `track` example of each version (a git
  ref or a source folder, with Cargo features after a colon if wanted), writes the corpus if
  it is missing, runs the interleaved comparison with a second copy of the baseline, and
  prints a Markdown table: processor, system, Rust version, the seconds of each build on
  each file, and the speeds relative to the baseline. It needs Rust and Python only, and
  runs on Linux, macOS and Windows.
- `.github/workflows/bench.yml` runs that script on GitHub's hosted runners (x86-64 and
  AArch64 Linux, Apple silicon and Intel macOS, Windows) and puts each table in the run's
  summary. Start it by hand, or push a branch named `bench/...`. By default it times the
  commit against itself built with each optional form of the decode loop (the features
  `split-range` and `arith-update`, and both); a base ref can be given as the baseline.

```bash
python benchmarks/portable.py main my-branch            # two git refs
python benchmarks/portable.py --passes 5 ../before .    # two source folders
python benchmarks/portable.py . .:split-range           # one source, without and with a feature
```

The hosted runners are shared virtual machines: read their tables with the column of the
baseline's copy in mind, and trust only a difference that is clearly larger than it and
shows on several kinds of processor.

What the synthetic files do not reproduce: `hr-synth` is made of random letters and digits,
where the real high-ratio tables hold a few byte values, so its literals cost more and the
decoder never tries the shadow on it; its far matches reach 16 MiB back, not 64. No file
stands for `tsv-716M`, whose matches are long but near. A gain or a loss on the real files
is still the reference where they are at hand.

<a id="one-thread"></a>

## One thread

<a id="one-thread-against-xz-native"></a>

### Against xz-native

Whole files on a local disk, one decoding thread, best of several interleaved runs, seconds.
"Push" is `decompress_file`, "Reader" is `Reader` with `threads: 1`.

| File | Push | Reader | `xz-native` | Push speed-up | Reader speed-up |
|---|---:|---:|---:|---:|---:|
| `csv-388M` | 7.29 | 7.36 | 8.37 | 1.15× | 1.14× |
| `tsv-57M` | 1.23 | 1.28 | 1.57 | 1.28× | 1.23× |
| `tsv-210M` | 4.38 | 4.45 | 6.81 | 1.55× | 1.53× |
| `tsv-3.4G` | 83.9 | 86.5 | 112.6 | 1.34× | 1.30× |

The gain is largest on the files whose matches reach far back (`tsv-210M`, `tsv-3.4G`) and
smallest on `csv-388M`, which has almost no far matches (see
[Where the time goes](#where-the-time-goes)).

<a id="all-test-files"></a>

### All test files

Each file decoded once per column, in rotating order, after warming the page cache. The files
are read through a slow filesystem (a Windows drive seen from WSL2), which is why reading on
the decoding thread ("One thread") is slower than with a read-ahead thread. Single cells vary
by several percent either way; the totals are what count. Seconds.

| File | Read-ahead thread (`decompress_file`) | One thread (`decompress`) | `Reader` | `xz-native` |
|---|---:|---:|---:|---:|
| `tsv-2M` | 0.05 | 0.06 | 0.05 | 0.07 |
| `tsv-57M` | 1.82 | 2.07 | 1.62 | 3.23 |
| `tsv-100M` | 5.06 | 4.64 | 4.52 | 6.59 |
| `tsv-121M` | 4.81 | 5.63 | 5.14 | 6.80 |
| `tsv-210M` | 6.28 | 8.01 | 6.45 | 10.36 |
| `tsv-435M` | 11.43 | 15.31 | 11.81 | 19.72 |
| `sdf-457M` | 17.04 | 18.79 | 16.07 | 23.28 |
| `sdf-520M` | 16.24 | 20.83 | 17.54 | 25.00 |
| `tsv-716M` | 25.48 | 30.63 | 28.62 | 31.25 |
| `tsv-750M` | 25.34 | 30.49 | 27.77 | 31.37 |
| `tsv-1.5G` | 51.32 | 63.65 | 52.73 | 77.87 |
| `tsv-2.2G` | 51.39 | 69.32 | 63.06 | 120.08 |
| `tsv-3.2G` | 82.83 | 127.96 | 100.81 | 152.66 |
| `tsv-3.4G` | 92.97 | 142.50 | 92.14 | 139.78 |
| **Total, 14 files** | **392.1** | **539.9** | **428.3** | **648.1** |

On a slow filesystem, the read-ahead thread decodes the 14 files 1.65× faster than
`xz-native`. On a local disk, the read-ahead thread brings no measurable gain.

<a id="keeping-the-output"></a>

## Keeping the output

The figures above are for output that is passed on. A caller that keeps the whole output in
one buffer (a `Vec`, a Python `bytes` object) also pays for that buffer: the system clears
its memory as it is first written, and until `decompress_to_vec` every chunk was decoded in
the decoder's window and then copied into it. `decompress_to_vec` and the Python `decompress`
decode an `.xz` file straight into the buffer (see
[strategies.md](strategies.md#worked-input-output)), which removes the copy.

One thread, one binary run in turns, seconds: the synthetic files (see
[Other processors](#other-processors); best of 12 decodes) and six real files (best of 6
decodes, or of 9 for the two high-ratio tables, of which only the first 3 GiB of output fit
in memory). "Copied" is `decompress_slice` into a buffer of the final size (the better of two
runs of it, which differ by up to 1.2%), "direct" is `decompress_to_vec`, "discarded" is the
standard timing.

| File | Copied | Direct | Discarded | Direct against copied |
|---|---:|---:|---:|---:|
| `csv-synth` | 0.825 | 0.818 | 0.803 | 1.01× |
| `text-synth` | 0.517 | 0.493 | 0.488 | 1.05× |
| `vec-synth` | 0.541 | 0.521 | 0.529 | 1.04× |
| `hr-synth` | 0.656 | 0.593 | 0.534 | 1.11× |
| `sdf-synth` | 0.480 | 0.463 | 0.463 | 1.04× |
| `tsv-57M` | 1.300 | 1.252 | | 1.04× |
| `tsv-210M` | 4.451 | 4.391 | | 1.01× |
| `tsv-435M` | 8.724 | 8.337 | | 1.05× |
| `sdf-457M` | 13.20 | 12.69 | | 1.04× |
| `tsv-100M`, first 3 GiB | 2.040 | 1.885 | 1.641 | 1.08× |
| `tsv-121M`, first 3 GiB | 2.070 | 1.896 | 1.646 | 1.09× |

Decoded straight into the buffer, most files cost what they cost when the output is dropped.
The exception is the tables that compress 40:1 or more: their output is produced at almost
2 GB/s, and the time the system takes to clear the new memory of the buffer then shows (11
to 15% of the decode).

A caller that allows several threads gets the same decode when the file has a single part
(one block without dictionary resets, which is what `xz` writes by default): against the
parallel decoder with its one task, 1.02 to 1.09 times as fast on the same files. Files with
several parts go to the parallel decoder, whose calling thread copies the parts into the
buffer while the others decode. Decoding each part straight into the buffer was tried and is
not kept: see [strategies.md](strategies.md#failed-input-output).

<a id="python"></a>

## Python

One thread, local disk, page cache warm, median of 3 runs, seconds.

| Call | `tsv-57M` (57 MB → 513 MB) | `tsv-210M` (210 MB → 563 MB) |
|---|---:|---:|
| `lzma.decompress(data)` (standard library) | 2.26 | 8.26 |
| `blazing_xz.decompress(data)` | 1.36 | 4.88 |
| `blazing_xz.decompress_file(src, dst)`, output written to disk | 1.40 | 5.59 |
| `blazing_xz.open(path)`, reads of 1 MiB | 1.32 | 5.62 |
| `blazing_xz.open(path)`, line by line | 1.33 | 5.31 |
| Rust, same decoder, output discarded (for reference) | 1.35 | 4.81 |

`blazing_xz.decompress` is 1.66× and 1.69× as fast as `lzma.decompress`, and within 1.5% of
the Rust decoder: the Python layer adds almost nothing.

<a id="several-threads"></a>

## Several threads

Parts of an `.xz` file that share no history are decoded at the same time: streams, blocks,
and the spans between two dictionary resets. The output is identical to a sequential decode.

<a id="files-with-many-blocks"></a>

### Files with many blocks

The contents of `tsv-57M` and `tsv-210M` compressed again with `xz -T0 -3`, which writes many
blocks (41 for `tsv-57M`). Best of 3 interleaved runs, seconds.

| File | `Reader`, 1 thread | `xz-native`, 1 thread | `Reader`, 4 threads | `xz-native`, 4 threads | `Reader`, 8 threads | `xz-native`, 8 threads |
|---|---:|---:|---:|---:|---:|---:|
| `tsv-57M`, many blocks | 2.035 | 2.034 | 0.553 | 0.564 | 0.330 | 0.331 |
| `tsv-210M`, many blocks | 4.942 | 5.382 | 1.355 | 1.462 | 0.754 | 0.802 |

<a id="a-block-with-dictionary-resets"></a>

### A block with dictionary resets

`reset-19G` is a single block with 285 dictionary resets. One decode per run, local disk, page
cache warm. `xz-native` takes 12.07 s on one thread and does not split a block.

| Decoding threads | Seconds | Speed-up |
|---:|---:|---:|
| 1 | 12.27 | 1.0× |
| 2 | 5.96 | 2.1× |
| 4 | 3.15 | 3.9× |
| 8 | 1.72 | 7.1× |
| 16 | 1.17 | 10.5× |
| 32 | 0.95 to 0.99 | 12.7× |

Memory use is about (threads + 3) × 64 MiB.

<a id="a-single-block-without-resets"></a>

### A single block without resets

Most files written by plain `xz` are one block without resets: one sequential chain, which
more threads cannot split. Through the parallel decoder they take as long as on one thread
(`csv-388M` 8.29 s against 8.18 s, `tsv-210M` 5.58 s against 5.55 s).

<a id="legacy-formats"></a>

## Legacy formats

The first 256 MiB of three files, recompressed as `.lz` and `.lzma` (preset 6). Best of 3
interleaved runs, seconds.

| File | `Reader` | `decompress` | `xz-native` |
|---|---:|---:|---:|
| `csv-388M`, `.lz` / `.lzma` | 1.890 / 1.873 | 1.866 / 1.861 | 2.117 / 2.108 |
| `tsv-57M`, `.lz` / `.lzma` | 0.883 / 0.851 | 0.871 / 0.829 | 0.901 / 0.866 |
| `tsv-210M`, `.lz` / `.lzma` | 2.340 / 2.338 | 2.313 / 2.311 | 2.847 / 2.838 |

<a id="32-bit-x86"></a>

## 32-bit x86

The 32-bit build (`cargo release-linux-x86`, see
[development.md](development.md#release-builds)) decodes 40 to 45% slower than
the 64-bit build: it has no vector routines, no page-moving window and half as many registers.

<a id="where-the-time-goes"></a>

## Where the time goes

- **Each modelled bit waits for the one before.** Decoding a bit takes a shift, a multiply, a
  compare and a select, about 6 cycles, and the next bit needs the result. Anything added to
  that chain makes the decoder slower.
- **A well-predicted branch beats a select; a mispredicted one costs far more.** Branches pay
  off only where the outcome is regular, such as match lengths.
- **On large text files, memory is the largest cost.** Most matches reach 1 to 64 MiB back,
  outside the CPU caches. In sampling profiles, 38 to 49% of the time was spent copying matches,
  waiting for their source. The literal after a match needs the copied bytes, so the decoder
  cannot run ahead of the wait.
- **Files without far matches gain least.** `csv-388M` has almost no match farther back than
  1 MiB, so it does not benefit from the memory work, and its speed-up is the smallest.
- **High-ratio files are bound by the range decoder too.** At 50:1 to 65:1 a symbol produces
  about 85 bytes, yet about 80% of the time is still range decoding; the integrity check is
  about 5% and copying a few percent.
