# Rust API

The crate is named `blazing-xz` (imported as `blazing_xz`) and is published on
[crates.io](https://crates.io/crates/blazing-xz), with its reference documentation on
[docs.rs](https://docs.rs/blazing-xz):

```bash
cargo add blazing-xz
```

It needs Rust 1.89 or newer and has one dependency, [`xz-native`](https://crates.io/crates/xz-native)
(pure Rust, used for its checksums). Build with `--release`: the decoder is several times
slower without optimisations.

- [Read: `Reader`](#reader)
- [Write to any `Write`, or keep the output: `decompress`, `decompress_slice`, `decompress_file`, `decompress_to_vec`](#push)
- [Decode in parallel: `par`](#parallel)
- [Inspect a file: `read_layout` and `detect_format`](#inspect)
- [Errors](#errors)
- [Supported formats](#formats)
- [What is public](#public-api)

<a id="reader"></a>

## Read: `Reader`

`Reader` implements `std::io::Read` and `std::io::BufRead` over `.xz`, `.lzma` and `.lz` data;
the format is detected from the first bytes.

```rust
use std::io::{BufRead, Read};
use blazing_xz::{Reader, ReaderOptions};

fn main() -> std::io::Result<()> {
    // From a path...
    let reader = Reader::open("table.tsv.xz", ReaderOptions::default())?;
    for line in reader.lines() {
        let line = line?;
        // ...
    }

    // ...or from anything that implements `Read + Send + 'static`.
    let file = std::fs::File::open("table.tsv.xz")?;
    let mut reader = Reader::new(file, ReaderOptions { threads: 4, ..Default::default() });
    let mut text = String::new();
    reader.read_to_string(&mut text)?;
    Ok(())
}
```

Decoding runs on a thread of its own, ahead of the reads, and the input is read ahead on
another; the calling thread only copies (or, through `BufRead`, only looks at) the output.
`Reader::compressed_bytes_read()` returns an `Arc<AtomicU64>` counting the compressed bytes
read so far, which another thread can poll to show progress.

`ReaderOptions`:

| Field | Default | Meaning |
|---|---|---|
| `threads` | `1` | Decoding threads for `.xz` input. More than one helps only when the file has independent parts: several streams or blocks (what `xz -T0` writes), or dictionary resets inside a block. `0` means one per CPU. `.lzma` and `.lz` are always decoded on one thread. |
| `memlimit_bytes` | `u64::MAX` | Largest window allocation allowed, in bytes, per decoding thread. |
| `lzip_trailing_data` | `false` | Accept bytes after the last member of `.lz` data, as the `lzip` and `xz` tools do. Off by default, as in liblzma: a damaged member header would otherwise end the data silently. |

Errors are returned as `std::io::Error` with kind `UnexpectedEof` (truncated input),
`InvalidData` (corrupt or unrecognised data, or a failed check), `OutOfMemory` (dictionary
above `memlimit_bytes`) or `Unsupported`. The bytes decoded before an error was found are
returned by the reads before it.

<a id="push"></a>

## Write to any `Write`, or keep the output: `decompress`, `decompress_slice`, `decompress_file`, `decompress_to_vec`

The same decoders, on the calling thread (plus one read-ahead thread for
`decompress_file`), writing to any `std::io::Write`. Each returns the number of bytes written.

```rust
use blazing_xz::{decompress_file, decompress_slice, Options};

fn main() -> blazing_xz::Result<()> {
    // Data in memory: chunks are decoded where they lie.
    let compressed = std::fs::read("table.tsv.xz")?;
    let mut out = Vec::new();
    decompress_slice(&compressed, &mut out, Options::default())?;

    // File to file.
    let mut dst = std::io::BufWriter::new(std::fs::File::create("table.tsv")?);
    decompress_file("table.tsv.xz", &mut dst, Options::default())?;
    Ok(())
}
```

`decompress(input, out, opts)` takes any `input: &impl ReadAt` (positioned reads; implemented
for `[u8]` and for `FileInput`, a file opened with `FileInput::open`).

`Options` has `memlimit_bytes` and `lzip_trailing_data`, as in `ReaderOptions`. These functions
are always sequential; for several threads, use `Reader` or `par`.

To keep the whole output in memory, use `decompress_to_vec` rather than a `Vec` as the
`Write`:

```rust
let compressed = std::fs::read("table.tsv.xz")?;
let table: Vec<u8> = blazing_xz::decompress_to_vec(&compressed, blazing_xz::Options::default())?;
```

An `.xz` file states the size of its output, so the vector is allocated once and the file is
decoded straight into it: the vector serves as the decoder's window, and no byte is written
twice. Against `decompress_slice` into a vector, that is 1.01 to 1.05 times as fast on most
files and 1.08 to 1.11 on tables that compress 40:1 or more (see
[benchmarks.md](benchmarks.md#keeping-the-output)). Files with a damaged container or with a
delta or BCJ filter, and `.lzma` and `.lz` input, are decoded as by `decompress_slice`; the
result and the errors are the same either way, and on error no output is returned. The
function uses one thread.

<a id="parallel"></a>

## Decode in parallel: `par`

`par::decompress_parallel` is the parallel decoder behind `ReaderOptions::threads`, for `.xz`
input. It cuts the input at stream, block and dictionary-reset boundaries, decodes up to
`threads` parts at once, and calls the consumer on the calling thread with the output in file
order.

```rust
use blazing_xz::par::{decompress_parallel, ParOptions};

fn main() -> blazing_xz::Result<()> {
    let file = std::fs::File::open("table.tsv.xz")?;
    let opts = ParOptions { threads: 8, ..Default::default() };
    let mut total = 0u64;
    let stats = decompress_parallel(file, opts, &mut |bytes: &[u8]| {
        total += bytes.len() as u64;
        Ok(())
    })?;
    println!("{} bytes in {} tasks", stats.bytes, stats.tasks);
    Ok(())
}
```

`ParOptions` also sets `memlimit_bytes` (per worker), `queue_bytes` (decoded bytes a worker
may hold before it waits for the consumer) and `min_task_out` (smallest part worth handing to
another thread). Memory use is about `(threads + 3)` windows plus the queues.

<a id="inspect"></a>

## Inspect a file: `read_layout` and `detect_format`

```rust
use blazing_xz::{detect_format, read_layout, FileInput, Format};

fn main() -> blazing_xz::Result<()> {
    let file = FileInput::open("table.tsv.xz")?;
    let layout = read_layout(&file)?; // `.xz` only: headers and index, nothing decoded
    println!("{} streams, {} blocks, {} bytes", layout.streams, layout.blocks.len(), layout.uncompressed_size());
    for block in &layout.blocks {
        println!("dictionary {} bytes, check {:?}, {} chunks", block.dict_size, block.check, block.chunks);
    }

    let head = std::fs::read("table.tsv.xz")?;
    assert_eq!(detect_format(&head[..13]), Some(Format::Xz));
    Ok(())
}
```

<a id="errors"></a>

## Errors

Functions return `blazing_xz::Result<T>`, whose error is `blazing_xz::Error`:

| Variant | Meaning |
|---|---|
| `Io(std::io::Error)` | reading the input or writing the output failed |
| `Truncated` | the input ends before the compressed data does |
| `Corrupt(&'static str)` | the data is not valid, or an integrity check failed; the string says what was wrong |
| `Unsupported(&'static str)` | valid data using something this version cannot decode |
| `MemLimit { needed, limit }` | a window needs more memory than allowed |

`Error` converts to `std::io::Error` (with the kinds listed under `Reader`) and from it.

<a id="formats"></a>

## Supported formats

- `.xz`: any number of streams and blocks, stream padding; LZMA2 with the delta filter and the
  BCJ filters (x86, PowerPC, IA-64, ARM, ARM-Thumb, ARM64, SPARC, RISC-V); checks None, CRC32,
  CRC64 and SHA-256, all verified.
- `.lzma` (LZMA_Alone), with or without a declared size and end marker.
- `.lz` (lzip), every member, versions 0 and 1, CRC32 and sizes verified.

The decoder is tested against the 99 sample files of the XZ Utils test suite and the decoder
cases of its unit tests (see [development.md](development.md#tests)).

Not supported: compression, raw LZMA streams without a container, preset dictionaries.

<a id="public-api"></a>

## What is public

The items documented here, re-exported at the crate root, and the `par` module are the public
API. The crate also exposes its internal modules (`block`, `lzma`, `scan`, `pipe`...) for its
own tests and benchmarks; they are hidden from the documentation and may change at any time.
