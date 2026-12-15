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
- [Part 2: What did not work](#what-did-not-work)
  - [Range coder and bit trees](#failed-range-coder)
  - [Literals](#failed-literals)
  - [Direct distance bits](#failed-direct-bits)
  - [Matches, prefetching and the window](#failed-matches)
  - [Guessing the bytes after a far match](#failed-context-bytes)
  - [Branches and loop variants](#failed-branches)
  - [Input, output and checks](#failed-input-output)
  - [Build settings](#failed-build)
  - [Helper threads around one decode](#failed-helper-threads)
  - [Several cores on one chain of chunks](#failed-one-chain)
  - [Ideas from research on parallel and speculative decoding](#failed-research)
  - [Outside the project's scope](#failed-out-of-scope)
- [What limits speed now](#limits)
  - [Measurements behind the decisions](#measurements)
  - [Built, not timed: other processors](#built-not-timed)
  - [Not tried yet](#open-leads)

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
- **`csv-synth`** is a generated CSV of random numbers that stands in for `csv-388M` in some
  rows (see [benchmarks.md](benchmarks.md#test-files)); those rows name it.
- **High-ratio files** are `tsv-100M`, `tsv-121M` and `tsv-716M`, which compress 50:1 to 65:1.
  `tsv-716M` is always timed whole: its first 2 GiB compress 18:1 and are full of far matches,
  the rest is not, and changes that gain on the start can lose on the whole file.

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
| The distance-slot coder of a match made a constant on the mid and high length paths (`min(len - 2, 3)` is 3 for every length of 10 or more), so that the address of the slot tree's root counter does not wait for the last length bit, which the mid tree decodes by select | `tsv-57M` 1.023 and `tsv-210M` 1.015 (means of 8 passes); nothing beyond 1% on `csv-synth`, the high-ratio files or SD text. On the [synthetic files](benchmarks.md#other-processors): text table 1.02 to 1.03, numeric vectors 1.015 to 1.04 |

<a id="worked-literals"></a>

### Literals

| Strategy | Effect |
|---|---|
| Matched literal: both candidate counters of the next bit computed with one AND and one ADD | 1.02 / 1.01 / 1.01 |
| Next literal's coder and root counter loaded halfway through the current literal | 1.04 / 1.03 / 1.07 together with the three rows below it |
| First two bits of a plain literal decoded with a branch | under 1% alone |
| Last byte and match byte read with one load at the match source | under 1% alone |
| A copy of the decode loop specialised for the common settings `lc=3, lp=0, pb=2` | under 1% alone |
| Matched literal with its per-bit constants (the offset of the next counters for a decoded 0 and for a decoded 1, and the "this match bit is 0" mask) read from a table of 256 rows of 24 `u16` indexed by the match byte, instead of derived by shifts, which cost about 12 operations per bit on ports 0 and 6 | full `tsv-3.4G` 1.007 (ranges apart), the other files within noise |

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
| The division started at once on the raw coder state: a 64-by-32-bit `div r32` in `asm!` on x86-64, set up from the leading zeros and `n` only; the truncation terms are selected afterwards from fixed quotient bits, and an estimate whose rest is out of range is followed by one more try, then the bit loop. The normalisation before the first align bit is folded in. Portable Rust on other targets | 28 cycles per call instead of 45. 1.06 / 1.02 / 1.03, `tsv-3.4G` 1.016. The portable form alone, on x86-64: 1.03 / 1.00 / 1.01. A unit test compares both forms over n = 1 to 26 and 400,000 states |

<a id="worked-matches"></a>

### Matches and the window

| Strategy | Effect |
|---|---|
| Match source prefetched as soon as the distance is known except for its low 4 bits | 1.00 / 1.04 / 1.07. Without it: 0.86 on the TSV files |
| Matches from 1 MiB or more back copied late (deferred): when the bytes are needed, or after the next match is decoded | 1.04 / 1.08 on the TSV files |
| Window slid by moving memory pages instead of copying 64 MiB: the window is mapped aligned to 2 MiB and its 2 MiB units are rotated with `mremap(MREMAP_FIXED, MREMAP_DONTUNMAP)`, so the bytes stay in the caches. Linux on x86-64 and AArch64 (kernel 5.7 or later); elsewhere, under 16 MiB or when the kernel refuses, a `Vec` and the copy | a slide takes 0.06 ms instead of 7.5 ms (copy plus cold caches). 1.02 / 1.01 on `tsv-57M` / `tsv-210M`, `tsv-3.4G` 1.016; `csv-388M` unchanged (its window is too small to use it). Twice the address space, same resident memory |
| Two-tier window: a 4-bit shadow of the output (15 common byte values plus an escape code) serves far copies (1 MiB or more back) and the two bytes after them, and stays in cache more often; a source with an escape code reads the byte window instead (0.3% of far reads), so no escape list is needed. Created for dictionaries of 32 MiB or more when at most 1 byte in 64 is outside the code (1 in 2,048 without a vector pack and expansion), reviewed every 16 MiB of output, dropped if more than 1 far match in 16 falls back | `tsv-3.4G` 1.02, `tsv-210M` 1.09 against bytes only; never used on `csv-388M` or `tsv-57M`. Pack with AVX2 and expansion with SSSE3 on x86-64, NEON on AArch64 ([not timed](#built-not-timed)), a portable form elsewhere |
| Shadow kept as a ring that never slides | equal speed; removes the shadow's own slide |
| Window lines more than 1 MiB back evicted from the caches after each chunk with `clflushopt` (possible only because the shadow is serving every far read) | slice -0.8 to -1.4% |
| The shadow asks for huge pages, as the window does | nothing on this machine, which gives huge pages to every mapping. With the request refused, as on systems that give them on request only: `tsv-210M` about 5% slower, `tsv-435M` 2.5 to 4%. The byte window without huge pages: `tsv-57M` 0.92 |
| A match that overlaps its own output from fewer than 8 bytes back (a run of one short field) written as a repeated pattern: the last `dist` bytes spread over a 64-bit word once, then stored in steps of the largest multiple of `dist` that fits a word, instead of a byte loop that reads every byte back from a store just made | `tsv-100M` / `tsv-121M` 1.015 to 1.025 (1.1 to 1.6% of their output is such runs, mostly at distance 2, 190 bytes long on average); nothing elsewhere |
| Matches of 64 bytes or more from at least 32 bytes back copied in 32-byte steps, in a routine out of line, so that shorter matches keep their inline 8-byte loop | whole `tsv-716M` 1.04 to 1.05 (half of its match bytes are in matches of the longest length, 273). With the row above and the check in pieces ([input and output](#worked-input-output)): `tsv-100M` 1.06, `tsv-121M` 1.06, whole `tsv-716M` 1.10; `csv-synth` / `tsv-57M` / `tsv-210M` within noise (`csv-synth` 1.005 over ten passes) |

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
| Integrity check of a chunk above 384 KiB of output computed in pieces of 256 KiB while it is decoded (the loop stops between two symbols and hands the finished bytes to the check), in a copy of the loop of its own; the consumer still gets a chunk only once it has decoded without error. A high-ratio chunk holds 2 MiB, the size of the core's second-level cache, so a check after the decode fetches most of it from further away | about 1.03 on each high-ratio file: the check of 3 GiB of `tsv-100M` takes 0.042 s instead of 0.096 s. Piece sizes from 64 to 512 KiB are equal |
| A decoder starts with a 64 KiB window on the heap and moves to the real window when the output outgrows it. Mapping the real window and writing its first byte costs about 36 us, because the system clears a whole 2 MiB page | a decode of 1 KiB of output takes 10 us instead of 48, 9 KiB 62 instead of 100; equal from 100 KiB on |
| The sequential decoder keeps the decoder of a block (its window) for the next block with the same dictionary size, as the parallel decoder does | files written in blocks of 64 KiB: 1.07 to 1.17; 256 KiB: 1.02 to 1.05; 1 MiB or more: nothing |
| For a caller that keeps the whole output of an `.xz` file in memory (`decompress_to_vec`, the Python `decompress`), the output buffer is the window: the file's layout (block headers, chunk headers, index; nothing decoded) gives the output size and the place of every block, and each block is decoded into its own part of the buffer, where matches copy from earlier bytes, nothing slides and the check runs over the buffer. This removes the copy out of the window, which writes each byte a second time ([what keeping the output costs](#measurements)). A damaged container, a filtered block and the legacy formats go through the streaming decoder, so that errors are the same | against the streaming decoder writing into a buffer of the final size, in one binary, on the [synthetic files](benchmarks.md#other-processors): `csv-synth` 1.01, text table 1.05, numeric vectors 1.04, SD text 1.04, high-ratio table 1.11; on real files: `tsv-57M` 1.04, `tsv-210M` 1.01, `tsv-435M` 1.05, `sdf-457M` 1.04, the first 3 GiB of `tsv-100M` 1.08 and of `tsv-121M` 1.09. Keeping the output then costs about what discarding it costs, except on high-ratio tables (1.11 to 1.15 times the time), where what remains is the system clearing the buffer's new memory. The Python layer also decodes this way when several threads are allowed but the file is a single part: 1.02 to 1.09 against the parallel decoder with its one task |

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
| Delta and BCJ filters as a chain after LZMA2, in 64 KiB pieces | 4 to 16 GiB/s per filter |
| x86, ARM-Thumb and RISC-V filters in two stages, as a JSON parser finds its structural characters (simdjson): vector compares (SSE2, NEON) mark, 64 bytes at a time, the bytes an instruction of interest can start with; their positions go to a list with no branch on the data (four written per block, the list advanced by the bit count), and the conversions visit the list. An x86 opcode byte more than five bytes after the one before is converted or kept by a select. A second copy for processors with POPCNT and BMI1, chosen once per chain | filter speed on real code 4.0 to 7.4 GiB/s (x86), 2.7 to 8.1 (Thumb), 2.6 to 6.1 (RISC-V). A whole decode of programs with the x86 filter: 1.03 to 1.05 (the filter was 4.4% of it). Same bytes as the byte loops (unit tests against them, `xz-native` and liblzma). The NEON forms pass the tests under emulation and are not timed |
| Delta filter for distances below 16 as a running sum inside 16-byte vectors: shift-and-add steps of `dist`, `2 dist`, `4 dist` bytes by byte shuffles, plus the last `dist` output bytes of the block before repeated over the vector (SSSE3 found at run time, NEON) | 4.0 / 5.9 / 6.1 / 10.0 / 3.6 GiB/s become 10.6 / 11.2 / 11.3 / 11.8 / 11.6 for distances 1 / 2 / 3 / 4 / 8. A whole decode gains 0 to 1.4%: inside the noise, the filter being under 3% of it; kept for files that decode fast |

<a id="worked-build"></a>

### Build settings

| Strategy | Effect |
|---|---|
| Fat LTO, one codegen unit, `opt-level 3` | the best of every setting tried |
| Hot loop kept out of line (`#[inline(never)]`) | 1.4% on `csv-388M` |

<a id="what-did-not-work"></a>

## Part 2: What did not work

Each row was built and timed, or measured well enough to rule it out. "Noise" means the effect
was below the [noise level](#reading). "Not built" means a measurement or an argument showed
the gain could not be worth it. Several rows come from techniques of other adaptive binary
arithmetic decoders (video codecs, papers and their code).

<a id="failed-range-coder"></a>

### Range coder and bit trees

| Strategy | Effect |
|---|---|
| Branch-free range normalisation, in five forms: a select of two pre-shifted ranges, a select before the multiply folded into the multiplier, both products (normalised and not) selected after the multiplies, and two hand-written `asm!` forms | 0.88 to 0.98. The normalisation branch is taken once every 7.6 bits, but removing it adds a select to the chain (the compiler turns a select of shifted ranges into a variable shift) and four operations per bit on ports 0 and 6, which cost more than the mispredictions |
| Table or count-leading-zeros renormalisation (CABAC `norm_shift`, dav1d) | also branch-free normalisation: the same loss |
| Normalisation decided before the multiply ends, from per-counter thresholds | micro-benchmark 17.5 cycles per bit against 10.8 |
| Normalisation's rare path out of line (`cold_path()`, as profile-guided optimisation lays it out, or a stub in assembly per site) | noise |
| Normalisation by select only at the sites where it mispredicts most (align bits, `is_match`, `is_rep`) | noise, although those tests mispredict 10 to 14% of the time |
| Branch-free normalisation with the shift count selected alongside the range: comparing `bound` with `2^24` and `range - 2^24`, both ready before the multiply ends, tells whether each next range needs normalising, so the count (11, or 3) is selected by the bit and the shifts of `range` and `code` leave the chain | micro-benchmark 0.76 to 0.87 of the current step; with masks in place of selects 0.78 to 0.89. Seven cycles on paper, but the bare recurrence measures 9.0 against 6.7: ten operations on ports 0 and 6 instead of six. No six-cycle form was found: after `bound` the 1-arm needs a subtraction, a shift and two selects |
| The same step with its avoidable costs removed (constants in registers so that every select is register to register, input advanced without reading a high-byte register), in the align tree, the align and reverse trees, or those and the distance-slot tree | micro-benchmark 0.87 to 0.97 of the current step on irregular input (0.3 to 0.4 cycle per bit behind in the align tree, 1.2 in literals). In the decoder: `csv-synth` 0.968 to 0.976 with the baseline copy at 0.996; the other files within the spread of the run. Literal trees not built |
| Checking those failed steps for slow shifts (see [measurements](#measurements)) | none of them has the pattern: every shift input there is the output of a select, an exclusive-or or a zero-extension, which clear it. The extra two cycles shrink when one of the competing selects is removed: port contention, as measured |
| First three bits of every symbol without branching on its kind | 0.93 / 0.96 / 0.88 |
| Branch instead of select per bit on literal, distance-slot or low distance trees | 0.89 to 1.00 |
| Select instead of branch on every length-tree level, on the model's greedy set of 14 levels, or with match low level 2 added | slice up to 1.03, but `csv-388M` 0.99 to 1.00: the processor predicts some of those levels better than the model does |
| Both child counters in one 32-bit load; grandchild counters preloaded | 0.98 to 0.99 |
| One formula for the counter update of both bit values | no effect |
| Shorter tree step (25 to 22 instructions per bit) | noise: instruction count is not the limit |
| Slot-tree roots preloaded during the length tree | `csv-388M` 0.88 |
| Counter-update table also in the branchy steps and single-bit decodes | noise |
| Select-form tree step in `asm!`: children loaded one step ahead with the borrow of the compare as index (`sbb`), `code` updated by mask; 19 operations per bit instead of 21 | micro-benchmark 3 to 8% faster; on the files slice -0.7 to +0.7%, `csv-388M` -0.5 to +0.9%: noise |
| The same step ordered for the scheduler (the next shift issued right after the flag consumers); inline normalisation in that order; reverse-tree bits collected by a 32-entry table | micro-benchmark up to 8% faster; files noise |
| Update-table load not waiting on the mask (both entries loaded early, or the load issued one cycle later) | 2.3 cycles less per step in a steady loop; files noise |
| Matched-literal step in `asm!` in the same style | not built: needs all general registers and about 40 operations per step |
| Mid-pointer and per-state interleaved counter layout, 32-bit counters, per-state code copies | not built |
| Two bits per step: three bounds, three compares, a two-level select (as in multi-bin CABAC hardware, Sze and Chandrakasan) | micro-benchmark 14.7 cycles per bit against 10.8 |
| Both next multiplies started before the compare ends (carry-select, as in FFmpeg's x86 CABAC) | micro-benchmark 14.3 cycles per bit against 10.8; the critical path stays 6 cycles |
| A one-operation exact 1-arm; a carry-save chain; both arms' multiplies hoisted above a bit branch | ruled out on paper: the chain does not get shorter, or the compiler sinks the hoisted values |
| A run of predicted bits validated by one comparison | the data have no runs: a counter's guess is wrong for 24 to 27% of bits; 0.0 to 0.2% of bits lie in runs of 8 or more |
| 64-bit window of upcoming input instead of a byte load per normalisation (FFmpeg's CABAC, VP9's `BD_VALUE`, AV1's `dif`), or a 64-bit lazy state | noise (13.30 against 13.35 cycles per bit): it removes a load, not one of the operations on the busy ports |
| AV1's inverted `dif` | one cycle more per bit: the step then needs `range - bound` before the compare |
| Bit trees as in 7-Zip's and xz's assembly (`sbb` symbol, preloaded next counter) | already what the select form does; liblzma's assembly decoder is slower than this one (see [measurements](#measurements)) |
| Rarely used state (reps, pending match) kept in memory; `sbb` node index; `code` update by mask | 0.99 to 1.00, or identical code |
| `mulx` instead of shift and multiply; a register layout with fewer port 0 and 6 operations | one cycle more per bit; every shift and flag-to-register operation uses those ports, so five per bit is the floor |
| Guaranteed tail calls (`become`) for a threaded decoder | not available in stable Rust |

<a id="failed-literals"></a>

### Literals

| Strategy | Effect |
|---|---|
| Matched literal that branches out at the first mismatch (as `xz-native` does) | 0.98 / 0.99 / 0.98 against the kept form |
| Matched literal with four candidate counters a step ahead | 0.93 / 0.96 / 0.95 |
| Matched literal with its first bits decoded by branch | 0.95 to 0.99 |
| Next literal's root counter loaded inside a matched literal | 0.98 / 0.98 / 0.98 |
| Branch on a literal bit when its counter is nearly certain (first 4 bits; also on all 8 bits, on slot bits, or only for an unbroken run from the root) | 1.00 / 1.01 / 1.02, but 5 to 7% slower on a binary file |
| Three leading literal bits by branch | `csv-388M` 0.985 |
| The four leading bits of a matched literal decoded without the multiply when all their counters are stuck at 31 or 2017 (how often: [measurements](#measurements)): the bit is the one the counter expects and the bound a shift and a subtraction, 3 or 4 cycles per step in a micro-benchmark against 6. Tried at every matched literal, only while a hit counter stays high, or in a second copy of the loop chosen per chunk from the hit rate of the last chunk it decoded (7 in 8 or more; one chunk in 16 as a probe) | Always or behind the hit counter: `csv-synth` 1.03 to 1.06 and `tsv-210M` 1.01 to 1.04, but `tsv-57M` 0.94 to 0.99, `sdf-457M` 0.97, whole `tsv-716M` 0.97. Second copy of the loop: `csv-synth` 1.04 to 1.05, and on the real files, against the same code without it, `tsv-2.2G` 1.018, `tsv-121M` 1.014, `tsv-210M` 1.010, `tsv-57M` 0.987, `tsv-750M` 0.991, `sdf-457M` 0.992, `sdf-520M` 0.994, five others within 0.4% and the two largest not faster; the sum over the files differs by 0.3%: noise. The test costs wherever it fails: what it gains on tables of digits it loses on text |

<a id="failed-direct-bits"></a>

### Direct distance bits

| Strategy | Effect |
|---|---|
| Two divisions instead of one | 0.99 / 1.02 / 1.02, below the one-division form |
| A division whose operands need nothing computed from `range` | `csv-388M` 1.01 to 1.02, not timed on the TSV files; the early `div r32` form goes further |
| The `div` instruction in `asm!` on the one-division path, removing the compiler's hidden short-division branch | `csv-388M` -0.6 to -1.4%, slice +1.4 to +3.3% alone (the register allocation of the whole loop changes); the early division removes the same branch |
| `div r32` alone in the existing one-division structure | 43.4 against 44.7 cycles per call |
| Truncation computed beside the division by 8 select steps, or the exact code after the first bits by four 2-bit steps | 36 and 42 cycles per call, against 28 |
| The early division as an out-of-line function | `csv-388M` 0.9% behind the inline form |
| The early division without the folded normalisation | 0.3% behind: noise |
| Bit loop up to 8, 12 or 16 bits, or always the loop | 0.94 to 1.01 |
| 64-bit state with fixed steps of one or two bits | `csv-388M` 0.94 to 0.99 |
| Out-of-line length decoder or division path | 0.92 to 0.99 |
| Reciprocal multiply, Newton step, floating-point division | 44 cycles against 18 for `div`: the divisor is used only once |
| Plain quotient `code / (range >> n)` without a correction; single-precision or `rcpss` estimate | not exact for LZMA |
| Shorter dividend to speed the division | 17.5 to 17.8 cycles for 8 to 32 quotient bits: no gain |
| Loop limit 0 or 2 instead of 4 | noise |
| All align-tree outcomes computed during the division | at most 0.5%; not built |

<a id="failed-matches"></a>

### Matches, prefetching and the window

| Strategy | Effect |
|---|---|
| Deferring every match, or every match from 64 KiB or 256 KiB back | `csv-388M` 0.89 to 0.98; TSV files noise (from 256 KiB on full files: 0.99 / 1.01 / 1.00) |
| Deferred copy inlined at its call sites | `csv-388M` 0.94 to 0.98 |
| Two pending matches instead of one | noise |
| Up to 8 far matches pending without a shadow (also 2, 4, 16, 32), every line of a source prefetched when it is queued, and the literal after a far match reading its two bytes at the source without ending the wait | on top of the copy routines and the check in pieces: `tsv-121M` 1.025, `tsv-100M` 1.00, whole `tsv-716M` 0.98; `csv-synth` / `tsv-57M` / `tsv-210M` noise. Without the prefetch: nothing. Not worth its rules about which bytes are still pending |
| A table of old literals keyed by output position, to give the two bytes after a far match without reading the far source | not built. Measured on six files: the source of a far match ends at an old literal for 4 to 29% of the literals that wait (5 to 38% at any old symbol start), whatever the distance; a table of at most 8 MiB answers 4 to 20% of them |
| Long copy with AVX2, or from 16 or 32 bytes of length | noise |
| Shadow forced on a high-ratio file | `tsv-100M` 0.86 to 0.88: the automatic rule creates it and drops it at the first review, rightly |
| Copies in 16-byte or 32-byte steps | noise, or 0.91 on `tsv-210M` |
| Pending-copy test removed (16 bytes copied either way) | 0.96 to 0.97 on the slice: an inline far load costs more than the 2,600 mispredictions per chunk it removes |
| Prefetch variants: rep1 to rep3 sources (as soon as `is_rep` is known), the line after a source, on deferral, 16 or 48 bytes after a far source's end (for the rep that continues it), three lines, cache hints T1 / T2 / NTA, plain loads | 0.96 to 1.02. The two prefetches in place cover both bytes needed after a far match 99% of the time |
| Predicting the next far source (adjacent lines, sequential, stride, stream tables by distance or by region, Markov successor, same column of recent rows, the last 4,096 distances) | 0 to 12% of new far sources are on a predicted line; 97% of their lines were not touched in the last 16,384 far matches |
| Software cache of hot window regions, or keyed by source address | only 2% of far sources reuse a line within 1,000 far matches; at most 14 to 16% with an unbounded table |
| Window slack doubled to nine-fold (fewer slides), or 8 MiB instead of 64 MiB with page-moving slides | noise (8 MiB would save 56 MiB of memory) |
| Huge pages requested explicitly: window mapped at a 2 MiB boundary with `MADV_HUGEPAGE`; `MAP_HUGETLB`, 1 GiB pages, a double-mapped ring buffer | noise: the kernel already backs the window with huge pages (turning them off costs 7%). The others need root or lose huge pages |
| Ring buffer instead of the window slide; 6-bit codes for `tsv-57M` | not built: page-moving slides cost nothing; 48 MiB instead of 64 does not pay for the packing |
| Whole window stored as 4-bit codes (15 most frequent byte values plus an escape), with a second copy of the decode loop and an escape list | `tsv-210M` 1.09, but on `tsv-3.4G` 0.98 to 1.00 (1 byte in 448 is an escape), even with a block index on the escape list (first escape per 1,024 positions). The shadow (the only alternative to plain bytes in the code) matches it on `tsv-210M`, is 3% faster on `tsv-435M`, and needs one loop |
| Byte window plus a packed shadow for the two context bytes only; 4-bit window plus a 2-bit shadow | cache simulation: the shadow is in cache less often than the window it shadows, because the two streams evict each other |
| A shadow that slides with the window; short reps still read from the byte window | +6.5% time; equal once short reps read the shadow too. The ring and the eviction make the difference |
| Shadow distance 512 KiB, 256 KiB, 2 MiB or 4 MiB instead of 1 MiB | 512 KiB equal; the others slower |
| Non-temporal stores for the pack; table expansion instead of `pshufb` | no gain |
| Shadow forced on `tsv-57M` | 0.76: the automatic rule never creates it there |
| Matched-literal table in a 4-bit packed decode loop | not needed: far reads go through the shadow and the byte loop, which has the table |
| Consumed input evicted from the caches after each chunk (`clflush`), so dead lines do not displace the window; also with the shadow when the input is one array in memory | noise |
| Idle cores keeping slices of the window in their private caches ("L2 farm") | `tsv-210M` 0.62 with 12 helpers, 0.9 to 1.0 with 4 |
| The check of written output folded in steps of 512 bytes inside the decode loop, at the literal that waits for a far match or at every match end, to use the wait | `tsv-100M` 0.94 to 0.96, `tsv-57M` 0.99, `sdf-457M` 0.99. Without any check at all the gain would be 1.017 / 1.011 on `tsv-100M` / `tsv-57M`, and inside the loop the check costs 4.9% of `tsv-100M` against 1.8% standing alone |
| Output position prefetched for writing, 256 bytes or 4 KiB ahead | noise |
| A 5-bit shadow (31 byte values) for files the 4-bit one does not suit | not built: the whole source of a far match is within the 31 most frequent values for 60% of far matches on `tsv-57M` and 90% on `sdf-457M`, and the shadow's rule needs 94% |
| Prefetch of a far source from the raw quotient of the direct-bit division, before its correction | already so in the compiled code: the address is taken four operations after the division, and the correction is a predicted branch |

<a id="failed-context-bytes"></a>

### Guessing the bytes after a far match

The literal after a far match needs two bytes from the far source, and waits for them. If that
wait vanished, the TSV files would run at 1.35 / 1.50. The two bytes can be guessed right only
30 to 44% of the time, and the processor runs only about one symbol past a pending far load.

| Strategy | Effect |
|---|---|
| Literal decoded on a guess, checked by a branch | 0.98 / 0.91 / 0.91 with a full-byte guess |
| Whole literal decoded on a guess and undone when wrong | 0.94 / 1.00 on the TSV files with the best guess |
| Guess only the context bits a literal actually uses | 21 to 44% right (3.5 to 5.2 bits of entropy) |
| Only the first 4 literal steps decoded on a guess of the class and the top 4 match-byte bits before the source arrives (right 77 to 97% of the time), only after new-distance far matches, switched off in chunks where it misses | 1.004 to 1.04; noise on the full `tsv-3.4G` |
| Deferral from 256 KiB or 64 KiB together with that guess | 64 KiB: `tsv-210M` 1.08 in one code layout, `csv-388M` 0.98 |
| Guess with a software checkpoint and an undo log | 0.38 to 0.91: an undo costs 130 to 570 ns, a right guess saves 44 ns |
| Last-value or sticky guess instead of a constant | right less often than the constant |
| Scout: read-only decode ahead on a guess, only to prefetch the next far source | 0.42 to 0.93 |
| The two bytes loaded early as an ordinary load; the two bytes read before the far copy, or the copy made after the literal | 0.90 to 0.93 for the load: it blocks the processor's reorder window, a prefetch does not. The other two: 1.00 to 1.02, code layout |
| Starting anything before the two bytes arrive | ruled out: every later bit starts from the `range` and `code` those bytes choose |
| SIMD decode of a literal under 8 likely contexts during the memory wait | not built: vector lanes are about 3 times slower per bit and hide at most one literal per wait |

<a id="failed-branches"></a>

### Branches and loop variants

Without hardware counters, mispredictions were counted with a software model of a branch
predictor (TAGE) over the recorded branch outcomes, and replacements were tried for the worst
sites that are not bit decisions. Per chunk of `tsv-3.4G`:

| Branch sites | Mispredictions | Rate |
|---|---|---|
| match length bits (choice, choice 2, trees) | 16,927 | 26.4% |
| `is_match` | 15,063 | 36.7% |
| `is_rep`, rep length and rep kind bits | 14,295 | 20 to 31% |
| normalisation tests, all sites | 34,064 | 7.4% |
| far copy: exit of the 8-byte loop | 4,744 | 15.4% |
| `pend_len != 0`, `dist >= DEFER_MIN_DIST`, near copy | 5,983 | 8 to 12% |
| reverse tree and direct loop branches, `slot < 4`, `slot < 14`, `n <= DIRECT_LOOP_MAX` | 1,480 | 3.6% |
| division checks (`rem < e`, the compiler's short-division test, fallbacks) | 134 | 0.4% |
| all sites | 92,755 | 9.7% |

So 50% of mispredictions are bit decisions and 37% are normalisation tests; the rest is 3 to 4%
of the time.

| Strategy | Effect |
|---|---|
| Best joint configuration of a 128-cell factorial of loop switches on sampled chunks, the best four built into the repository's decode loop | sampled chunks 1 to 3% faster, but on full files 1.01 / 1.01 on two TSV files, `tsv-3.4G` 1.004, `csv-388M` 0.965 |
| Choosing a loop variant per file at run time: two variants in one build, a trial on 64 alternating chunks keeps the faster | noise (0.997 to 1.005) |
| Rep kind: `is_rep0` and the following bit by select, then one 4-way jump table | 0.99 to 1.00: most rep-kind mispredictions are on `is_rep0_long`, which a merge cannot remove |
| Slot classes by one jump-table dispatch (reverse trees and direct loop unrolled per bit count) | 0.99 |
| Deferral decided from the slot (`slot >= 40`) so the branch resolves sooner | noise: an early misprediction costs 80% of a late one |
| Far copy with one unconditional 16-byte copy first | under 1% |
| `is_match` decoded at the end of each symbol kind | 0.99 to 1.00 |
| A new near-copy routine; anything for `n <= DIRECT_LOOP_MAX` or the division checks | not built: bounded by the table at 1,043, 199 and 134 mispredictions per chunk |
| The next multiply of both successors computed before the branch on `is_match` (the first literal bit, and `is_rep`), written in `asm!` so that the compiler cannot sink them: after a misprediction the next bit's bound is ready | micro-benchmark 1.00 to 1.05; `csv-synth` 1.014, `tsv-57M` 1.002, `tsv-210M` 1.014, with an identical baseline copy at 0.995, 1.001, 1.013: noise. With the bound of the normalised range precomputed too, or extended to the successors of `is_rep`: 0.96 to 0.99 |
| The loop's constants timed on SD-format text and on high-ratio tables: no direct-bit loop, the high length trees by select (match, rep or both), 0, 1, 3 or 4 literal bits by branch, deferral from 64 KiB or not at all | no value gains 2% on a class of files without losing on another. Four literal bits by branch: `sdf-457M` 1.02, `tsv-57M` 0.97. Match high tree by select: whole `tsv-716M` 0.93 to 0.96. No direct-bit loop: whole `tsv-716M` 0.97 |
| Branch or select chosen at run time, per length-tree bit, from how undecided its counter is (all length trees, or the high trees only) | `csv-synth` 0.98, `tsv-57M` 0.99, `tsv-210M` 1.00, `tsv-100M` 1.01: noise. A second form of a tree step also makes the compiler stop unrolling the trees, so every level shares one branch address |
| Low length tree's last level by select with both slot-tree roots preloaded, on top of the constant slot coder | `csv-synth` noise, 1% behind on the tables |
| `rep movsb` for the far copy, which has no loop exit to mispredict | `csv-synth` 0.995, `tsv-57M` 0.999, `tsv-210M` 0.996, `tsv-100M` 0.994: noise |
| One copy of the `is_match`, `is_rep` and length-choice branches per LZMA state, so that each state has its own branch address | not built. On recorded outcomes the best fixed guess per site and state is wrong 0 to 3 points less often than the model predictor (`is_match`: 30.9% against 33.8% on `tsv-57M`, 30.4 against 30.3 on `sdf-457M`): 0.2 to 0.6% of the time at best |
| `is_rep` and the bit after it by select, then one dispatch (one misprediction per match instead of two) | not built: saves at most 0.5 to 1.1% on `tsv-100M` and costs 0.9 to 1.9% in selects |
| The step after `is_match` decoded by select before the branch on `is_match`, so that a misprediction costs one step less | not built: at most 2 cycles per symbol, and it turns two bits decoded by a well-predicted branch into selects, which lost wherever it was measured |

<a id="failed-input-output"></a>

### Input, output and checks

| Strategy | Effect |
|---|---|
| Zero-copy hand-off of output (the consumer reads in the window) | noise, and unsafe as built: the consumer discarded the bytes, so there was no copy to save. For a caller that keeps them, see the [decode into the caller's buffer](#worked-input-output) |
| A destination that is not initialised (the storage of a new Python `bytes` object) given to the decoder as initialised bytes by setting it to zero one chunk ahead of the decoder | 1 to 4% behind the decode into memory that the system hands out zeroed and untouched (high-ratio table 3.8%): the fill writes every byte once more. The Python layer allocates its object zeroed instead (`bytes(n)`) |
| The decode into the caller's buffer on several threads: each run between dictionary resets decoded by its thread straight into its part of the buffer | against the parallel decoder whose calling thread copies into the buffer, on the synthetic files written in blocks of 24 MiB (SD text: 1 MiB). 2 threads: CSV 1.01, text 1.00, numeric vectors 1.02, but high-ratio table 0.97 and SD text 0.965. 4 threads: 1.015, 1.017, 1.056, 0.977, 0.969. 8 threads: 1.02 to 1.06 on all five. With few threads the idle calling thread takes the first write of new memory off the decoding threads; with many, the one copying thread holds them back |
| Portable table CRC64 on the decode thread (slicing-by-8 or 16) | 0.89 to 0.94 on `tsv-57M` |
| Hand-off buffers of 64 KiB | 0.84 on `tsv-57M` |
| Removing the remaining bounds checks; `#[cold]` error paths | noise |
| Pre-faulting or reusing the window | at most 0.5%; not built |
| A separate simple LZMA1 decoder, or delegating legacy formats to `xz-native` | not built: either would be at or below `xz-native`'s speed |
| x86 filter with a loop over the set bits of each 32-byte block | filter 1.21 on real code where the list form gives 1.85: the loop ends unpredictably, with 0 to 4 opcode bytes per block |
| Four-byte-word filters (ARM, ARM64, PowerPC, SPARC) written with vector instructions | not built: the compiler already makes SSE2 code of them (4 words per step), 4.6 to 10 GiB/s |
| Start-up of a decode of a file of megabytes | nothing to gain: 0.1 ms whatever the dictionary; a 6 MiB file takes 45 ms, proportional to its size |
| Near copies written to avoid a load over a fresh, narrower store | not built: copies from 8 to 63 bytes back are 0 to 2.6% of copied bytes |

<a id="failed-build"></a>

### Build settings

| Strategy | Effect |
|---|---|
| No LTO, thin LTO, 16 codegen units, `opt-level` 2 or `s` | equal or up to 12% slower |
| `panic = "abort"`, inlining thresholds, code alignment | noise |
| Build for the native CPU | 0.97 / 0.96 / 0.98. The range coder steps come out the same; AVX adds a wide copy loop and a `vzeroupper` before every call, and the processor's tuning model turns on run-time loop unrolling (15% more instructions) |
| One processor feature at a time (`bmi1`, `bmi2`, `lzcnt`, `movbe`, `popcnt`, `avx2`), or the `x86-64-v2` / `v3` levels | 0.96 to 1.02 on `csv-synth` / `tsv-57M` / `tsv-210M`, none above noise on all three; `avx2` alone `csv-synth` 0.98, `tsv-57M` 1.00, `tsv-210M` 0.96 |
| Profile-guided optimisation | `csv-388M` 0.94 to 0.97; TSV files noise. It does not turn selects into branches: it moves about 70 of the 82 normalisation blocks out of line and nearly doubles the stack references. With block placement switched off it is back at the baseline, no faster |
| Post-link layout with BOLT (profile from an instrumented run): block order, function order, hot and cold splitting | 0.98 to 1.01: the layout profile-guided optimisation chooses |
| Hidden code-generation options of LLVM (`-C llvm-args`): tail duplication, block placement, loop and branch alignment, instruction schedulers, machine sinking and combining, loop strength reduction | noise (seven builds with identical hot code spread by 1.4 to 1.9%). Many others leave the hot function byte-identical: the conversion of selects to branches and its thresholds, select optimisation, jump-table limits, shrink wrapping |
| Every select forced into a branch; early if-conversion; the `pbqp` or `basic` register allocator | on `csv-synth` / `tsv-57M` / `tsv-210M`: 0.75 / 0.79 / 0.84; 0.96 / 0.98 / 0.99; 0.95 / 0.98 / 0.97 |
| Function start address as a variable (20 layouts: linker shuffles, alignment flags) | spread 0.2 to 0.45%; no stable way to pin it |

<a id="failed-helper-threads"></a>

### Helper threads around one decode

| Strategy | Effect |
|---|---|
| Far-match copies (1 MiB back or more) on a second thread, range decoding on the first | 1.00 / 1.05 / 1.03 for twice the CPU time; far copies are only 5 to 6% of the time |
| Same with hand-over thresholds of 64 KiB or 256 KiB, records published in batches, or a lagging back thread | 0.94 to 1.01 |
| A third thread for prefetching, CRC or the window move, with or without the copy pipeline | 0.96 to 1.00 |
| Decode thread never touches the window and finds the context bytes by following match records | not built: 5 to 32 far hops per byte, each a cache miss |
| Consumer of the output on its own thread | 1.05 to 1.27 only with a consumer doing heavy per-byte work |
| A helper core performs the far load and hands back the two bytes | the round trip between cores (82 to 105 ns) is as slow as the load |
| Two cores leapfrog one chunk symbol by symbol, or a helper computes both continuations of a bit | 41 to 57 ns between cores against 37 ns per symbol |
| Decoding thread pinned to the fastest virtual CPU | noise; the hypervisor decides placement |

Busy helper cores also slow the decoding core on this machine: by 15% with 4 spinning cores and
by 50 to 60% with 12.

<a id="failed-one-chain"></a>

### Several cores on one chain of chunks

Most large files are one block with one dictionary reset at the start, followed by tens of
thousands of chunks that each continue the model of the one before. To decode a chunk ahead of
time, a core needs its starting model: about 14,000 counters, of which a chunk reads several
hundred. Every approach below needs that model, and nothing cheaper than the full decode
produces it.

| Strategy | Effect |
|---|---|
| Starting model predicted from the model 1 to 31 chunks before, verified on the counters the chunk reads | 0 of 235,638 chunks accepted on 13 files; 57 to 84% of the counters read are wrong. A synthetic file of one repeated line is accepted every time |
| Better per-counter predictors (mode, Markov, periodicity, best of several) | 21 to 43% of read counters right; 0 chunks accepted |
| Only predicting counters that are untouched or saturated | the counters every chunk reads first change hundreds of times per chunk |
| Speculating only on chunks with a small or fully predictable read set | no such chunk: every chunk reads at least 343 counters |
| The in-order decoder publishes its model shortly before the end of the chunk | 11 to 17 read counters already wrong one symbol before the end |
| Decoding only the tail of the chunk before (a counter forgets its start after 149 to 721 updates) | the range coder state inside a chunk is unknown; 0 of 15 million symbols after a derail matched |
| Warm-up: rebuild the model from the true bits of the last 256 chunks | 1.8 to 3.6% of read counters still wrong |
| Enumerating entry states, or searching them (a tree search fixing counters one at a time as they are first read, ranked guesses, many cores on different entry-model hypotheses, intervals of counters with a fork on ambiguous decisions) | 2,000 to 10,500 unknown bits per chunk; one wrong counter derails the decode within 1 to 2 compressed bytes |
| Decoding with guessed counters and "injecting" the true state later | the output stays right for 3 bytes on average after one counter off by one |
| Decoding from an approximate model and pruning wrong candidates early | a derailed decode is detected only after hundreds of symbols |
| Identify the entry model from the chunk's own redundancy (end condition, sizes, encoder invariants) | a few hundred bits of checks against 2,000 to 6,200 unknown |
| Decoding the chunk backwards | needs exactly what is unknown |
| A "track-only" pass that follows the model without producing output, or a first pass that collects the states | needs the output bytes, so it is the full decode |
| Self-synchronisation of a wrongly started decode | 0 of 2,160 trials resynchronised: the adaptive model learns the wrong data |
| Natural quasi-restarts inside a chain (uncompressed chunks, chunks reading few inherited counters) | 0 uncompressed chunks in 246 files; every chunk reads 355 or more counters |
| State-reset chunks decoded ahead with deferred copies (two-stage) | no file has state-reset chunks; even with the true model, a worker gets a median 0 to 233 bytes before it needs an unknown window byte |
| Context prediction with rollback on top of two-stage decoding | not built |
| Predict the next chunk's content, re-encode it with liblzma and compare compressed bytes | a chunk carries about 491,000 bits found nowhere else |
| Hypothesise the symbol sequence and verify it in parallel | no source of hypotheses, and the check is itself a serial multiply chain |
| Split the chain inside a chunk (disjoint literal coders, direct bits) | every bit updates the one (range, code) pair; at best 4 cycles per bit against 6 |

<a id="failed-research"></a>

### Ideas from research on parallel and speculative decoding

| Strategy | Effect |
|---|---|
| Encoder-side entry points (HEVC wavefront, tiles, entropy slices; Recoil and interleaved rANS; `xz -T` blocks; 7-Zip's LZMA2 threading, which splits only at control bytes `0x01` and `0xE0` or above) | need cooperation from the encoder; a chain of chunks has none |
| Self-synchronising start anywhere (tANS, Huffman on GPU, deflate) | the range decoder amplifies an error: output survives about `log2(2048/D)` compressed bits after a counter off by `D` |
| GPU LZ decoders (Gompresso, multians) | same requirements as the two rows above |
| Two-stage decoding with window markers (pugz, rapidgzip) | those formats have no inherited model; LZMA has |
| Data-parallel state machines, many hypotheses over all cores | 3,071 to 9,344 unknown bits per chunk; 32 cores cover 5 bits |
| Bin-level speculation across cores (multi-bin CABAC hardware) | a hand-off between cores costs hundreds of cycles against a 6-cycle chain |
| Thread-level speculation with value prediction; a "distilled" fast master thread | the value to predict is the model; nothing cheaper than the decode computes it |
| Search over entry models in order of plausibility under a learned prior (guessing and sequential decoding, Arikan) | the true entry state has a surprisal of 2,712 to 8,986 bits per chunk |
| Text statistics and encoder regularities as decoding metrics (joint source-channel decoding, Grangetto, Cosman and Olmo) | a chunk does determine its model, but its head brings about 100 unknown bits per compressed byte against 0.1 to 3.7 bits of evidence |
| That search built, with all counters given except the first k read | found for k = 1 always, k = 2 in half the chunks, k = 3 almost never; a chunk reads 404 to 1,506 counters |
| Parareal iteration, coupling from the past (a wrong decode as coarse propagator) | a decode from a stale model is further from the truth than no decode; converges one chunk per sweep |
| Cryptanalysis of adaptive arithmetic coding (Cleary, Irvine and Rinsma-Melchert) | every attack needs known plaintext or repeated resets |
| Observers, soft or marginalised decoding | the decode diverges within 0 to 2 compressed bytes |
| Lattice or algebraic attack on the counters | the only equations need a known bit path |
| Interleaving independent lookups (AMAC, coroutines), pointer jumping, lazy materialisation | need independent work; here the far address is known only about 35 cycles before the bytes are needed |
| Literature on adaptive binary arithmetic decoding: vector and bit-parallel arithmetic decoding, range coders of learned-compression codecs, the decoders of VVC, AV1 and AV2, the MQ coder | nothing that breaks the chain on one core while staying exact for an existing format: interleaved rANS, static-model tables, hardware, or the selects and normalisations of the rows above |
| The assembly decoders of 7-Zip (x64 and arm64) and the range decoder of XZ Utils; patents on decoders of several bits per cycle | nothing beyond the rows above: normalisation by branch, trees by select with the next counter preloaded, symbol kinds by branch, direct bits one at a time |
| Other releases and decoders: the current 7-Zip, LZMA SDK and XZ Utils, the Rust ports, Fast LZMA2, lzip, LZHAM, patents on LZMA hardware | their decode steps are those of the row above. The hardware decoders of several bits per cycle enumerate every outcome with parallel sub-decoders (the "two bits per step" row) |
| Work from computer architecture on hiding cache misses and unpredictable branches in software (runahead, control-flow decoupling, predication, telling the predictor something through return or indirect branches), newer instructions (GFNI, ADX, BMI2, `movdir64b`), superoptimisers | every miss-hiding scheme needs an address known early or independent work; a hint to the predictor needs a branch that is itself predicted; no instruction does the work of a shift, a select or a flag reader off ports 0 and 6, and no x86 processor multiplies integers in under 3 cycles |
| The techniques of a gigabyte-per-second JSON parser (simdjson) and the writings of its main author on performance: two-stage parsing, set bits to positions without a branch per bit, nibble-table classification, padding, run-time dispatch, memory-level parallelism, division, page sizes, benchmarking | none applies to the bit decoder: a first stage needs bytes that can be classified without what came before, and here every bit depends on the last. What did apply is in Part 1: the vector filter scans, huge pages for buffers that do not get them by default, and a stricter timing method (see [benchmarks.md](benchmarks.md#method)) |
| Sequences decoded ahead only to prefetch their sources (zstd's long-offset mode), or entropy decoding separated from match copying (two-phase decoders) | their sequences are decoded without any output byte; an LZMA literal needs two (see [context bytes](#failed-context-bytes)) |
| Two independent blocks decoded in one thread, their steps interleaved, to use the execution width the bit chain leaves idle | micro-benchmark bound per pair of bits: 1.36 to 1.47 with the real normalisation branches, 1.63 if they never mispredicted. On multi-block files (the synthetic files recompressed in blocks of 1, 24 and 192 MiB), with a symbol decoder of one symbol per call: alternate symbols through one shared copy of the code 0.91 to 0.98 of one block after the other (0.94 to 1.005 of the same code on one stream); every 2 or 4 symbols, or one inlined copy per stream, 0.80 to 0.93; the two streams' literals paired bit by bit 0.82 to 0.93. A misprediction in one stream discards the other's symbol fetched after it, about two per symbol: with both streams on the same block, so that the second cannot mispredict, 1.18 to 1.21. Two live streams cost 3.5% in the caches, a second copy of the symbol code 5%. Not built in the decoder: only an interleave at every bit, both range coders in registers, could gain, and its bound on real symbol mixes is 1.16 to 1.24 before any overhead |

<a id="failed-out-of-scope"></a>

### Outside the project's scope

| Strategy | Why not |
|---|---|
| A sidecar file with the exact coder states, recorded by one decode | the files are decoded once, so the sidecar has no use |
| Re-encoding the files with multi-threaded `xz` (many blocks) | the decoder must handle files as they are |
| Decoding several files at once | the goal is several cores on one file |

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
  next far address cannot be predicted (0 to 12%), and the processor runs only about one
  symbol ahead of a pending load.
- **Keeping the output.** A caller that copies the output out of the window writes each byte
  twice, the second time to memory outside the caches. The decode into the caller's buffer
  removes that for files held in memory (see [input and output](#worked-input-output)); on
  high-ratio tables what remains is the system clearing the new memory.
- **Stuck counters.** A third of modelled bits are decoded at a counter stuck at 31 or 2017.
  A step without the multiply for them gains on tables of digits but loses on text (see
  [literals](#failed-literals)).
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
| A chunk of a high-ratio file (`tsv-100M`) | 2 MiB out for 38 KiB in; 83 output bytes per symbol; 60% of matches have the longest length, 273; 72% of copied bytes come from 1 MiB or more back |
| Where the time goes on a high-ratio file (`tsv-100M`, first 3 GiB) | decode loop 94%, CRC64 5.5%, window slides 0.2%, shadow and hand-off under 0.1%. Decoding each chunk again at once takes 0.93 to 0.94, so all memory waits are 6 to 7%. About 80% is the range decoder, at about 14 cycles per modelled bit: such files are bound by the range decoder too |
| Eight classes of files side by side (float CSV, text tables, numeric tables, SD-format text, high-ratio tables) | all use `lc=3, lp=0, pb=2`, one block, one dictionary reset. 2.7 to 3.3 ns per modelled bit everywhere (2.2 on `csv-synth`); modelled bits, far reads and output bytes explain each file's time within 6%, so no class has a hot path of its own. Work per output byte is 1 to 2% of the time on ordinary files, 8 to 11% on high-ratio files |
| CRC64 speed by where the data are | 73 GiB/s from the two nearest caches, 57 from the third, 23 from memory (the implementation folds with 256-bit carry-less multiplies) |
| How often a normalisation falls in a select-form tree | every 18.4 bits in plain literals, 10.4 to 10.8 in slot and reverse trees, 8.0 in the align tree. In literal trees the mispredicted ones cost about 0.75 cycles per bit |
| What follows a far match (six files) | a literal 41 to 74% of the time, a short rep under 0.02%, another match otherwise; half or more of the literals that wait follow a match from 16 to 64 MiB back |
| How much work hides in a far wait | a chain of register operations inserted after the two bytes are requested costs +1% at 48 cycles, +7 to 9% at 200 and +47 to 77% at 800: about half of 200 cycles is hidden. The same 200 cycles at a match end without a far wait cost 17%. Only light work bound by latency hides, and only behind a real miss |
| Counters stuck at an end of their range (31 or 2017, where an update leaves them unchanged) | a third of all modelled bits are decoded at such a counter and have the value it expects: `csv-synth` 36%, `tsv-210M` 31%, `tsv-100M` 32%, `tsv-57M` 16%. The first four bits of a literal nearly always, on text of digits. A step without the multiply for them: see [literals](#failed-literals) |
| `is_match` guessed from its own counter against the model predictor | wrong 27 to 31% of the time against 30 to 38%; on `tsv-100M` 11% against 16%. The counter is as good or better at nearly every site |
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
| Slow shifts on this processor family | a shift (also `shlx`, `bzhi`, rotates) takes 3 cycles instead of 1 when its value or count was last written by a 64-bit load of a small constant, an add or subtract of a constant, an increment, or `lea` with a constant; a 64-bit register copy passes the state on, a 32-bit operation or a select clears it. Put in front of the shift of a decode step it costs 2 cycles per bit (8.4 against 6.3). Selects on "above" or "below or equal" take 2 cycles from the flags. The decode loop has neither on the range, code or counter chains; its one case is a mask of the direct-bit division, built while the division runs (rewriting it: noise). Hand-written assembly must use 32-bit forms for counts and constants |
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
| Hardware counters | not available under WSL2 on this processor: the hypervisor reports no counters to the guest on Intel processors with two kinds of cores, whatever the guest kernel, and has no setting for it (the lead: [not tried yet](#open-leads)) |
| Timing instrument: several builds in one process, interleaved segment by segment on chunks restored from snapshots | spread 0.09% instead of 0.7%. Traps: the same code decoding the same data twice is 1.8% faster the second time, and variants that compile to identical code show a false gain |
| What keeping the output costs | the standard timings discard the output. Copied into one buffer per decode, as a caller that keeps the result does, a text table takes 6% longer and a high-ratio table 27%: every byte is written twice, the second time to fresh memory. With that buffer on 4 KiB pages (a system that gives huge pages on request only) another 2 to 18%. For files held in memory the copy is gone: see the [decode into the caller's buffer](#worked-input-output) |
| Clock frequency from one decode to the next | 5.02 to 5.49 GHz on this machine (measured with a loop of one cycle per turn): one more reason to compare interleaved runs only |
| How well processors learn a repeated test | published measurements: 5,000 (Intel), 10,000 (Apple) to 30,000 (AMD Zen 5) random branch outcomes are learned perfectly when the same sequence is replayed, which is why gains of a micro-benchmark that replays recorded data shrink or vanish on files |

<a id="built-not-timed"></a>

### Built, not timed: other processors

These are in the code and pass the test suite under emulation, but there was no machine of the
kind they target to time them on. The CI benchmark workflow (`.github/workflows/bench.yml`) and
`benchmarks/portable.py` can time them on hosted runners (see
[benchmarks.md](benchmarks.md#other-processors)).

| Strategy | What is known |
|---|---|
| On AArch64, `range >> 11` carried next to the range (feature `split-range`): a step starts with its multiply, the 1-arm is one multiply-subtract (`msub`: `range - (range >> 11) * p`) and the next step's shifts run beside the compare. 5 cycles instead of 6 on Apple cores, 4 instead of 5 where a multiply takes 2 | the two forms agree on 4.5 million random steps. No use on x86-64, which has no integer multiply-subtract |
| Counter update computed instead of read from the 8 KB table (feature `arith-update`), for processors with a 32 KiB first-level cache or more ports for shifts and selects | the table won on this processor because of ports 0 and 6; the tables and the model together are about 36 KiB |
| Prefetch of match sources on AArch64 (`prfm pldl1keep` through `asm!`) and on 32-bit x86 with SSE, where the portable code compiles the prefetch to nothing | the prefetch gains 1.00 / 1.04 / 1.07 on x86-64 ([matches](#worked-matches)) |
| The shadow's pack and expansion written with NEON on AArch64, as with vector instructions on x86-64 | same bytes as the portable form; on x86-64 the vector forms decide whether the shadow pays ([measurements](#measurements)) |

<a id="open-leads"></a>

### Not tried yet

| Idea | Why it is still open |
|---|---|
| The failed branch-free steps timed on processors with more ports for selects and shifts | they lost here to contention on two ports. Three or more ports per kind of operation: Intel from Lion Cove, AMD Zen 5, Apple cores, Arm Neoverse V2. AMD Zen 3 and 4 run shifts and selects on separate pairs of ports, so a select still has two |
| Hardware counters (mispredictions per site, machine clears, the micro-operation cache) recorded from the Windows host, with its performance recorder from an elevated prompt and a Windows build of the benchmark | unavailable under WSL2 here ([measurements](#measurements)). The misprediction model used instead records every branch outcome, while this processor family keeps a history of taken branches only, so its per-site numbers may be off |
| The output buffer's pages cleared on another thread before the decoder writes them | on a high-ratio table, 0.24 s of 1.89 s is the system clearing pages for a caller that keeps the output |
| Constants that depend on cache sizes (the window and shadow thresholds, tuned on this processor's caches) timed on other processors | a core's share of the caches differs elsewhere, so the best thresholds may too |
