<div align="center">

  # ⚡ blazing-xz

  [![crates.io](https://img.shields.io/crates/v/blazing-xz.svg)](https://crates.io/crates/blazing-xz)
  [![docs.rs](https://img.shields.io/docsrs/blazing-xz)](https://docs.rs/blazing-xz)
  [![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
  [![Tests](https://github.com/OlivierBeq/blazing-xz/actions/workflows/ci.yml/badge.svg)](https://github.com/OlivierBeq/blazing-xz/actions/workflows/ci.yml)
  [![Rust 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](https://www.rust-lang.org)
</div>

A fast decompressor for **`.xz`**, **`.lzma`** and **`.lz`** data, written in pure Rust. On
one core it decodes 1.15 to 1.55 times as fast as `xz-native`; with several cores, it decodes
the independent parts of a file in parallel.

## ✨ Features

- 🚀 **Fast on one core**: 1.15 to 1.55 times the speed of `xz-native` (a pure-Rust XZ
  library) on large real-world files.
- 🧵 **Parallel where the file allows it**: streams, blocks (as written by `xz -T0`) and
  segments between dictionary resets are decoded on several threads, with exact output.
- 🗂️ **Three formats, detected automatically**: `.xz` (every filter and check), legacy
  `.lzma`, and lzip `.lz`.
- 🛡️ **Safe on bad input**: every check (CRC32, CRC64, SHA-256) is verified, corrupt or
  truncated input is an error, never wrong output; tested on the 99 sample files of the XZ
  Utils test suite.

## 📦 Installation

```bash
cargo add blazing-xz
```

## 🛠️ Requirements

- Rust 1.89+

## 💡 Usage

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
<summary><strong>Pushing the output to a writer</strong></summary>

```rust
use blazing_xz::{decompress_file, decompress_slice, Options};

let mut out = Vec::new();
decompress_slice(&std::fs::read("table.tsv.xz")?, &mut out, Options::default())?;

let mut dst = std::io::BufWriter::new(std::fs::File::create("table.tsv")?);
decompress_file("table.tsv.xz", &mut dst, Options::default())?;
```
</details>

## 📊 Performance

On one thread, against `xz-native`: 1.15× to 1.55× on four files from 57 MB to
3.4 GB compressed. With several threads, a 19 GB single-block file with 285 dictionary resets
decodes 3.9×, 7.1× and 10.5× faster on 4, 8 and 16 threads than on one, and files with many
blocks decode as fast as with `xz-native` on the same number of threads.

All measurements, and every optimisation tried to get there, are in
[docs/benchmarks.md](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/benchmarks.md) and [docs/strategies.md](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/strategies.md).

## 📚 Documentation

- [Rust API](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/rust.md): `Reader`, the push functions, parallel decoding, errors
- [Optimisation strategies](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/strategies.md) and [measurements](https://github.com/OlivierBeq/blazing-xz/blob/main/docs/benchmarks.md)

## 🙏 Acknowledgements

- The test suite uses the sample files and test cases of [XZ Utils](https://github.com/tukaani-project/xz)
  (0BSD; see [tests/xz-files](https://github.com/OlivierBeq/blazing-xz/tree/main/tests/xz-files)).
- Checksums come from [`xz-native`](https://crates.io/crates/xz-native), which is also the
  reference the decoder is tested and measured against.

## 📄 License

This project is licensed under the [MIT License](https://github.com/OlivierBeq/blazing-xz/blob/main/LICENSE).
