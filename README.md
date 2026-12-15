<div align="center">

  # ⚡ blazing-xz

  [![PyPI version](https://img.shields.io/pypi/v/blazing-xz.svg)](https://pypi.org/project/blazing-xz/)
  [![Supported Python versions](https://img.shields.io/pypi/pyversions/blazing-xz.svg)](https://pypi.org/project/blazing-xz/)
  [![crates.io](https://img.shields.io/crates/v/blazing-xz.svg)](https://crates.io/crates/blazing-xz)
  [![docs.rs](https://img.shields.io/docsrs/blazing-xz)](https://docs.rs/blazing-xz)
  [![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
  [![Tests](https://github.com/OlivierBeq/blazing-xz/actions/workflows/ci.yml/badge.svg)](https://github.com/OlivierBeq/blazing-xz/actions/workflows/ci.yml)
  [![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](https://www.rust-lang.org)
  [![Ruff](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/astral-sh/ruff/main/assets/badge/v2.json)](https://github.com/astral-sh/ruff)
</div>

A fast decompressor for **`.xz`**, **`.lzma`** and **`.lz`** data, written in pure Rust, for
Python and Rust. On one core it decodes about 1.7 times as fast as Python's `lzma` module;
with several cores, it decodes the independent parts of a file in parallel.

## ✨ Features

- 🚀 **Fast on one core**: 1.15 to 1.55 times the speed of `xz-native` (a pure-Rust XZ
  library), and about 1.7 times Python's `lzma` module, on large real-world files.
- 🧵 **Parallel where the file allows it**: streams, blocks (as written by `xz -T0`) and
  segments between dictionary resets are decoded on several threads, with exact output.
- 🐍 **The API of Python's `lzma`**: `decompress`, `open` (binary and text), file objects with
  `seek`, the same `EOFError` on truncated data; the GIL is released while decoding.
- 🗂️ **Three formats, detected automatically**: `.xz` (every filter and check), legacy
  `.lzma`, and lzip `.lz`.
- 🛡️ **Safe on bad input**: every check (CRC32, CRC64, SHA-256) is verified, corrupt or
  truncated input is an error, never wrong output; tested on the 99 sample files of the XZ
  Utils test suite.
- 📦 **No C anywhere**: precompiled wheels for Linux, macOS and Windows on x86 and ARM, no
  system library needed.

## 📦 Installation

```bash
pip install blazing-xz
```

Wheels are provided for CPython 3.11 and later on Linux (x86-64, x86, ARM64, ARMv7, POWER,
IBM Z; glibc and musl), macOS (Apple Silicon and Intel) and Windows (x64, x86, ARM64).

<details>
<summary><strong>⚠️ <code>pip</code> tries to compile the package</strong></summary>

When no wheel matches your platform (for example free-threaded Python 3.13t/3.14t, PyPy, or
a CPU or system not listed above), pip builds `blazing-xz` from source, which needs a Rust
toolchain (1.89 or newer). Install it from [rustup.rs](https://rustup.rs), then run
`pip install blazing-xz` again.
</details>

For Rust:

```bash
cargo add blazing-xz
```

## 🛠️ Requirements

- Python 3.11+ (no other Python dependency), or
- Rust 1.89+ for the Rust library or to build from source.

## 💡 Usage

### Python

```python
import blazing_xz

# Bytes to bytes (any bytes-like object, read without a copy).
data = blazing_xz.decompress(compressed)

# File to file: nothing passes through Python.
blazing_xz.decompress_file("table.tsv.xz", "table.tsv")

# As a file object, in text or binary mode, from a path or a file object.
with blazing_xz.open("table.tsv.xz", "rt", encoding="utf-8") as f:
    for line in f:
        ...

# What a file declares, without decoding it.
blazing_xz.info("table.tsv.xz")
# Info(format='xz', compressed_size=..., uncompressed_size=..., streams=1, blocks=1, check='crc64', dict_size=...)
```

Every function takes `threads` (decoding threads for `.xz` files with several blocks or
streams; `0` for one per CPU) and `memlimit` (largest dictionary allowed, in bytes). Errors
are `blazing_xz.CorruptError`, `TruncatedError` (also an `EOFError`), `UnsupportedError` and
`MemoryLimitError`, all subclasses of `BlazingXZError`.

### Rust

```rust
use std::io::BufRead;
use blazing_xz::{Reader, ReaderOptions};

let reader = Reader::open("table.tsv.xz", ReaderOptions { threads: 4, ..Default::default() })?;
for line in reader.lines() {
    let line = line?;
    // ...
}
```

<details>
<summary><strong>The whole output in memory, or pushed to a writer</strong></summary>

```rust
use blazing_xz::{decompress_file, decompress_to_vec, Options};

let table: Vec<u8> = decompress_to_vec(&std::fs::read("table.tsv.xz")?, Options::default())?;

let mut dst = std::io::BufWriter::new(std::fs::File::create("table.tsv")?);
decompress_file("table.tsv.xz", &mut dst, Options::default())?;
```
</details>

### Using several threads

More threads help only when a file has independent parts. `blazing_xz.info(path).blocks`
(or `streams`) tells: files written by `xz -T0` have many blocks, while a file written by
plain `xz` has a single block and is decoded on one thread whatever `threads` says. Inside a
single block, the decoder also starts new threads at dictionary resets, which some
compressors write.

## 📊 Performance

One thread, Intel Core i9-13950HX, two large tab-separated text files (single-block `.xz`,
64 MiB dictionary) on a local disk:

| File (compressed → decompressed) | Python `lzma` | `blazing_xz.decompress` | Speed-up |
|---|---:|---:|---:|
| `tsv-57M` (57 MB → 513 MB) | 2.26 s | 1.36 s | 1.66× |
| `tsv-210M` (210 MB → 563 MB) | 8.26 s | 4.88 s | 1.69× |

Against `xz-native`, from Rust, on one thread: 1.15× to 1.55× on four files from 57 MB to
3.4 GB compressed. With several threads, a 19 GB single-block file with 285 dictionary resets
decodes 3.9×, 7.1× and 10.5× faster on 4, 8 and 16 threads than on one, and files with many
blocks decode as fast as with `xz-native` on the same number of threads.

All measurements, and every optimisation tried to get there, are in
[docs/benchmarks.md](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/benchmarks.md) and [docs/strategies.md](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/strategies.md).

## 📚 Documentation

- [Python API](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/python.md): every function and argument, errors, threads, migrating from `lzma`
- [Rust API](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/rust.md): `Reader`, the push functions, parallel decoding, errors
- [Development](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/development.md): building, tests, benchmarks, release builds, publishing
- [Optimisation strategies](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/strategies.md) and [measurements](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/benchmarks.md)

## 🙏 Acknowledgements

- The test suite uses the sample files and test cases of [XZ Utils](https://github.com/tukaani-project/xz)
  (0BSD; see [tests/xz-files](https://github.com/OlivierBeq/blazing-xz/tree/main/tests/xz-files)).
- Checksums come from [`xz-native`](https://crates.io/crates/xz-native), which is also the
  reference the decoder is tested and measured against.

## 📄 License

This project is licensed under the [MIT License](https://github.com/OlivierBeq/blazing-xz/blob/main/LICENSE).
