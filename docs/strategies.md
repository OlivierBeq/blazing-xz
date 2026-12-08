# Optimisation strategies

Every idea tried to make the decoder faster, on one core and on several, sorted into what
worked and what did not. The test files are described in
[benchmarks.md](benchmarks.md#test-files), and the way changes are timed in
[benchmarks.md](benchmarks.md#method).

<a id="contents"></a>

## Contents

- [How to read this page](#reading)
- [Part 1: What worked](#what-worked)
  - [Range coder and bit trees](#worked-range-coder)
  - [Literals](#worked-literals)
  - [Direct distance bits](#worked-direct-bits)
  - [Matches and the window](#worked-matches)
  - [Input and output](#worked-input-output)
  - [Several cores](#worked-several-cores)
  - [Formats, checks and filters](#worked-formats)
  - [Build settings](#worked-build)
- [What limits speed now](#limits)
  - [Measurements behind the decisions](#measurements)

<a id="reading"></a>

## How to read this page

- **Ratios** are speeds against the same code without the change; above 1 is faster. Three
  ratios in a row are for `csv-388M` / `tsv-57M` / `tsv-210M`.
- **Percentages** are time; negative is faster.
- **Noise level.** Two timings of the same build differ by up to about 1% on this machine.
  A change that gains less than that is listed under [what did not work](#what-did-not-work),
  even if it looked slightly faster.
- **The slice** is the first 6,000 chunks of `tsv-3.4G` (about 9 s of decoding), used to time
  ideas for that file before a full run.
- **Micro-benchmark** means a small loop that runs one piece of the decoder on recorded data.
  For a tree step it reports cycles per bit on predictable / irregular input.
- **Exact** means the output was checked to be identical (length and CRC64).
- **Ports 0 and 6** are the two execution ports of this processor core that run shifts,
  conditional moves, flag-to-register operations and branches. The range coder keeps them busy,
  so any extra work on them slows every bit.
- **Far** means 1 MiB or more back in the window, usually outside the caches.

<a id="what-worked"></a>

## Part 1: What worked

Everything here is in the code. A few rows gain less than the noise level on their own; they
are kept because they are part of a group measured together, make the code simpler, or make
another gain on this list possible, and their row says which.

<a id="worked-range-coder"></a>

### Range coder and bit trees

| Strategy | Effect |
|---|---|
| Last output byte kept in a register | 0.99 / 1.01 / 1.00; kept for the code it simplifies |
| Bit-tree nodes addressed through a pointer | 1.01 / 1.02 / 1.00 |
| Length trees decoded with a branch per bit; the other trees with a select | 1.01 / 1.00 / 1.02. A select on every length tree costs `csv-388M` 7% |
| A few length-tree levels by select, chosen level by level and per coder from a model of which branches mispredict (see [branches](#failed-branches)): the three levels of the match-length middle tree, levels 1 and 2 of the rep-length low tree | slice -0.6 to -1.8%; full `tsv-3.4G` -1.3%; `csv-388M` unchanged |
| Counter update read from an 8 KB table, `NEXT[2p + bit]`, in the select-based tree steps and the matched literal, instead of two shifts and a select | 1.03 / 1.03 / 1.02. The shifts and selects competed with the range coder for ports 0 and 6. Equal to the arithmetic for every counter value (unit test) |

<a id="worked-literals"></a>

### Literals

| Strategy | Effect |
|---|---|
| Matched literal: both candidate counters of the next bit computed with one AND and one ADD | 1.02 / 1.01 / 1.01 |
| Next literal's coder and root counter loaded halfway through the current literal | 1.04 / 1.03 / 1.07 together with the three rows below it |
| First two bits of a plain literal decoded with a branch | under 1% alone |
| Last byte and match byte read with one load at the match source | under 1% alone |
| A copy of the decode loop specialised for the common settings `lc=3, lp=0, pb=2` | under 1% alone |
| Matched literal with its per-bit constants read from a table indexed by the match byte (256 rows of 24 `u16`: the offset of the next counters for a decoded 0 and for a decoded 1, and the "this match bit is 0" mask) instead of derived by shifts. It came from an observation: the compiled matched-literal step spent about 12 operations per bit on ports 0 and 6 | full `tsv-3.4G` 1.007 (ranges apart), the other files within noise |

<a id="worked-direct-bits"></a>

### Direct distance bits

Long distances end with up to 26 bits that are not modelled. The reference decoders take them
one bit at a time (87.6 cycles per call on `tsv-3.4G`). Video decoders read a run of such
"bypass" bits with one division (FFmpeg's HEVC decoder, libde265); there it is exact because
the range is constant, while LZMA truncates the range at each halving, which the correction
below handles.

| Strategy | Effect |
|---|---|
| All direct bits at once with one 64-bit division | 1.02 / 1.02 / 1.05 |
| Bit loop for 4 or fewer direct bits, division above. `csv-388M` decodes 8.75 direct bits on average, so a limit of 8 made that branch a coin flip | `csv-388M` 1.016; TSV files unchanged |
| The division started at once on the raw coder state (`code` and `range` as they are): a 64-by-32-bit `div r32` in `asm!` on x86-64, set up from the leading zeros and `n` only, the truncation terms selected afterwards from fixed quotient bits, the estimate accepted when the rest is in range, else one more is tried, else the bit loop. The normalisation before the first align bit is folded in. Portable Rust (64-bit `/`, mask arithmetic) on other targets | 28 cycles per call instead of 45. 1.06 / 1.02 / 1.03, `tsv-3.4G` 1.016. The portable form alone, on x86-64: 1.03 / 1.00 / 1.01. A unit test compares both forms over n = 1 to 26 and 400,000 states |

<a id="worked-matches"></a>

### Matches and the window

| Strategy | Effect |
|---|---|
| Match source prefetched as soon as the distance is known except for its low 4 bits | 1.00 / 1.04 / 1.07. Without it: 0.86 on the TSV files |
| Matches from 1 MiB or more back copied late (deferred): when the bytes are needed, or after the next match is decoded | 1.04 / 1.08 on the TSV files |
| Window slid by moving memory pages instead of copying 64 MiB: the window is mapped aligned to 2 MiB and the slide rotates its 2 MiB units with `mremap(MREMAP_FIXED, MREMAP_DONTUNMAP)`, so the bytes stay in the caches. Linux on x86-64 and AArch64 (kernel 5.7 or later); elsewhere, for windows under 16 MiB, or when the kernel refuses, a `Vec` and the copy | a slide takes 0.06 ms instead of 7.5 ms (copy plus cold caches). 1.02 / 1.01 on `tsv-57M` / `tsv-210M`, `tsv-3.4G` 1.016; `csv-388M` unchanged (its window is too small to use it). Twice the address space, same resident memory |
| Two-tier window: a 4-bit shadow of the output (15 common byte values plus an escape code) for sources 1 MiB or more back. Far copies and the two bytes after them read the shadow, which stays in cache more often; a source containing an escape code falls back to the byte window (0.3% of far reads), so no escape list is needed. Created for dictionaries of 32 MiB or more when at most 1 byte in 64 is outside the code (1 in 2,048 without AVX2), reviewed every 16 MiB of output and dropped if more than 1 far match in 16 falls back | `tsv-3.4G` 1.02, `tsv-210M` 1.09 against bytes only; never used on `csv-388M` or `tsv-57M`. Pack with AVX2, expansion with SSSE3, each with a portable form |
| Shadow kept as a ring that never slides | equal speed; removes the shadow's own slide |
| Window lines more than 1 MiB back evicted from the caches after each chunk with `clflushopt` (possible only because the shadow is serving every far read) | slice -0.8 to -1.4% |

<a id="worked-input-output"></a>

### Input and output

| Strategy | Effect |
|---|---|
| Compressed chunks decoded in place instead of copied to a padded buffer | 1.02 / 1.01 / 1.02 |
| Container parsed while reading, with no pass over the file first | 1.10 / 1.03 / 1.09 from a slow filesystem |
| File read ahead on a second thread (`decompress_file`) | 1.35 / 1.27 / 1.32 from a slow filesystem; no gain from a local disk with a warm cache |
| `Reader` runs the decoder on its own thread, handing over buffers of about 1 MiB; the spent buffers come back for reuse | 0.5 to 3% behind the push interface, 1.09 / 1.19 / 1.48 against `xz-native` |
| `Reader` takes ownership of the buffers of a streamed parallel task instead of copying them, and gives a spent one back | 1 to 2% behind one thread, where a copy cost 23% |
| A non-generic entry point, so the hot loop is always compiled with this crate's settings | no change for callers built at `opt-level 3`; protects callers built lower |

<a id="worked-several-cores"></a>

### Several cores

| Strategy | Effect |
|---|---|
| Streams and blocks decoded concurrently (`par::decompress_parallel`) | about as fast as `xz-native` at the same thread count, and faster on 4 MiB dictionaries |
| Segments between dictionary resets inside one block decoded concurrently. Memory is about (threads + 3) times the segment size | `reset-19G`: 2.1 / 3.9 / 7.1 / 10.5 / 12.7 times one thread at 2 / 4 / 8 / 16 / 32 threads; 4.3 times at 16 threads from a slow filesystem |
| Work order bounded by permits counted per task, not by queue entries | a 41-block file: 0.58 / 0.35 / 0.25 s at 4 / 8 / 16 threads, where counting entries stalled at 1.07 s |

<a id="worked-formats"></a>

### Formats, checks and filters

| Strategy | Effect |
|---|---|
| `.lzma` and `.lz` on the same hot loop, through a type parameter that compiles their extra checks only into the LZMA1 copy | the `.xz` loops keep the same instructions; legacy files 1.12 / 1.02 / 1.22 against `xz-native` |
| CRC64, CRC32 and SHA-256 from `xz-native`'s implementation, which uses the CPU's special instructions (including the SHA extensions). In the parallel decoder SHA-256 is computed by the in-order consumer, since it cannot be combined from pieces | a portable table CRC on the decode thread would cost 6 to 11% on `tsv-57M` |
| Delta and BCJ filters as a chain after LZMA2, in 64 KiB pieces | 2 to 15 GiB/s per filter |

<a id="worked-build"></a>

### Build settings

| Strategy | Effect |
|---|---|
| Fat LTO, one codegen unit, `opt-level 3` | the best of every setting tried |
| Hot loop kept out of line (`#[inline(never)]`) | 1.4% on `csv-388M` |

<a id="limits"></a>

## What limits speed now

- **The bit chain.** Each modelled bit is a shift, a multiply, a compare and a select that
  depend on the bit before: 6 cycles at best. On `csv-388M` it measures about 12 cycles per
  bit, the rest being mispredicted branches. Range decoding and model updates are 96% of that
  file's time.
- **Far matches.** On the TSV files most matches reach 1 to 64 MiB back, outside the caches
  (about 100 ns per load). Far matches wait one after the other, because the literal between
  them needs two bytes from the far source. With every window access free, `tsv-57M` would
  run at 1.35 and `tsv-210M` at 1.50.
- **No way around the wait.** The two bytes cannot be guessed well enough (30 to 44%), the
  next far address cannot be predicted (0 to 11%), and the processor runs only about one
  symbol ahead of a pending load.
- **Several cores.** A chunk inherits 2,000 to 10,500 bits of model from the chunks before it,
  so several cores help only at stream, block or dictionary-reset boundaries.
- **Everything else.** Work outside the bit decoder is 1.2% / 4.2% / 1.6% of the decode
  thread's time.

<a id="measurements"></a>

### Measurements behind the decisions

| Measurement | Finding |
|---|---|
| Where the decoder stands against assembly-class decoders | liblzma's x86-64 assembly decoder takes 1.10 / 1.20 / 1.28 times as long, its plain C 1.37 / 1.64 / 1.76, 7-Zip's C 1.37 / 1.40 / 1.40. 7-Zip's hand-written x64 assembly decoder, a possible single-core reference, could not be built here |
| A chunk of `tsv-3.4G` | 64 KiB compressed, about 275 KiB out, 1.465 ms: 460,000 modelled bits, 41,000 symbols, 14,100 far matches, 11,700 direct-bit divisions. About 17 cycles per modelled bit, against 6 for the chain |
| Sampling profile of the first 3 GiB of `tsv-3.4G` | 18.9% of samples on the store of the far copy (the wait for the source), 6.0% in the direct-bit division, 6.0% in normalisation |
| Memory bound: the same chunks decoded again at once, sources still in cache | time 0.76 for `tsv-3.4G`, 0.77 for `tsv-210M`, 0.89 for `tsv-57M`, 0.94 for `csv-388M` (that 6% is the trained branch predictor) |
| Bound: no window access at all (context bytes replayed from a recording) | 1.04 / 1.35 / 1.50 |
| Bound for a smaller window (far accesses sent to a phantom window of 1/2, 1/4, 1/8 the size) | `tsv-210M` 1.11 / 1.26 / 1.37. Such text has about 3.5 bits of entropy per byte, so 4 bits per byte is the practical end |
| Random load latency against buffer size | 2 / 8 / 16 / 32 / 64 / 128 MiB: 8 / 16 / 19 / 35 / 71 / 85 ns on a quiet machine. The shared 36 MiB cache leaves one core 8 to 16 MiB |
| Structure of the far matches of `tsv-3.4G` (source-address statistics) | 74% new distances, 26% reps; distances spread evenly over 1 to 64 MiB. 18.5% of new sources are in the same column as the output but in a different row each time. After a far match: a literal 65%, another far match 28% |
| How predictable the two bytes after a far match are | the bits that matter carry 3.5 to 5.2 bits of entropy. Best predictor: a constant, right 30 to 44% of the time; last value 22 to 36%; a 256 KiB table 30 to 43% |
| Speculation depth and projected gain per accuracy (micro-benchmark and replay of real traces) | the core runs only about 100 cycles past a far load of 400 to 480 cycles. A free right guess gives 1.07 / 1.09 on the TSV files; with far copies also free, 1.32 / 1.59 |
| Bound: next far source prefetched one / two / four matches ahead (oracle) | `tsv-57M` 1.09 / 1.11 / 1.11, `tsv-210M` 1.26 / 1.35 / 1.37 |
| What a window slide by copying costs | 5.2 ms for the copy and about 95 us more for each of the next 24 chunks: 7.5 ms per slide, 1.85% of the slice |
| The compiled select-form step, operation by operation | 21 operations per bit, 6 of them on ports 0 and 6. The binding chain on paper is the child-counter path: 13 cycles per two bits |
| Latency of the pieces in isolation | multiply 3 cycles, plus shift 4, plus subtract 5, plus select 6; the real range chain 6.3 to 6.4; the compiler's form 7.4 to 7.6 |
| What bounds a tree step (probes) | +2 cycles on `range` gives 0.89; extra work off the chain 0.97 to 0.98; extra stores and loads nothing |
| What a normalisation costs in a select-form step | about 20 cycles each: nearly every normalisation there is mispredicted |
| Cost of one misprediction (an added unpredictable branch per match) | about 5 ns (27 cycles) late, 4 ns early. Modelled mispredictions are about 30% of a chunk |
| Cost of the one-division direct-bit decode | 44.7 cycles per call, against 87.6 for the bit loop of 7-Zip and xz: 10 of set-up, 17.6 for the division, 13 after it |
| Multi-block files against `xz-native` at equal thread counts | 1.00 to 1.09 times `xz-native`'s speed at 1 / 4 / 8 threads, on low-preset files with 4 MiB dictionaries |
| Which test files take the shadow | of the 12 files above 90 MB: `tsv-210M`, `tsv-435M`, `tsv-2.2G`, `tsv-100M`, `tsv-121M`, `tsv-1.5G`, `tsv-3.2G`, `tsv-3.4G`; not the other four |
| The shadow against a 4-bit packed-window design | full `tsv-210M`: shadow 4.34 to 4.46 s, packed window 4.40 to 4.43 s, bytes 4.78 to 4.83 s; `tsv-435M` 3% faster with the shadow |
| The shadow with its vector routines switched off (portable pack and expansion, as without AVX2) | `tsv-210M` 5% better than bytes; `tsv-3.4G` a loss, hence the stricter rule without AVX2 |
| Factorial of six loop switches around the production loop, on sampled chunks | nearly additive (interactions at most 0.35%); each switch gains under 1.3% and some lose on `csv-388M` |
| Regression of chunk time on per-chunk event counts | no result: every chunk closes on the 64 KiB limit, so the counts vary by 1 to 5% and the fit explains 7% |
| Is the decode thread on a slow core? | no: all virtual CPUs tried run at performance-core speed (about 5.4 GHz) |
| Hardware counters | not available: `perf_event_open` fails for every hardware event under WSL2 |
| Timing instrument: several builds in one process, interleaved segment by segment on chunks restored from snapshots | spread 0.09% instead of 0.7%. Traps: the same code decoding the same data twice is 1.8% faster the second time, and variants that compile to identical code show a false gain |
