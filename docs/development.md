# Development

How the repository is organised, and how to build, test, benchmark and release it.

- [Repository layout](#layout)
- [How the decoder works](#how-it-works)
- [Building](#building)
- [Tests](#tests)
- [Benchmarks](#benchmarks)
- [Release builds of the library](#release-builds)
- [Publishing a release](#publishing)
  - [Set-up, once](#first-release)
  - [Each release](#each-release)

<a id="layout"></a>

## Repository layout

| Path | Contents |
|---|---|
| `src/` | the Rust library |
| `bindings/` | the Python extension module `blazing_xz._core` (a Cargo workspace member, built with PyO3) |
| `python/blazing_xz/` | the Python package around the extension: public functions, `open`, exceptions, type stubs |
| `tests/*.rs` | Rust integration tests |
| `tests/test_*.py` | Python tests |
| `tests/xz-files/` | the sample files of the XZ Utils test suite (0BSD, see `ORIGIN` and `README` there) |
| `examples/` | benchmark programs (see [Benchmarks](#benchmarks)) |
| `benchmarks/compare.py` | interleaved comparison of saved builds |
| `benchmarks/corpus.py` | writes the synthetic test files (see [Other processors](benchmarks.md#other-processors)) |
| `benchmarks/portable.py` | builds several versions or feature sets, times them on the synthetic files and prints one table, on any machine |
| `docs/` | this documentation, the [optimisation strategies](strategies.md) and the [performance measurements](benchmarks.md) |
| `.cargo/config.toml` | release build aliases, one output folder per target |
| `.github/workflows/` | `ci.yml` (lint and tests on every push), `macos.yml` (the same tests on macOS), `release.yml` (wheels and publication) and `bench.yml` (timings on several kinds of processor, run by hand) |

Modules of the library:

| Module | Role |
|---|---|
| `lib.rs` | public API: `decompress`, `decompress_slice`, `decompress_file`, `decompress_to_vec`, re-exports |
| `reader.rs` | `Reader` (`Read`/`BufRead`), format detection, the decode and read-ahead threads |
| `pipe.rs` | streaming decode of `.xz`: the container is parsed while it is read |
| `par.rs` | parallel decode of `.xz` at stream, block and dictionary-reset boundaries |
| `direct.rs` | decode of an `.xz` file in memory straight into one buffer of its final size, which serves as the window (`decompress_to_vec`, the Python `decompress`) |
| `container.rs` | `.xz` stream header and footer, block headers, index, `read_layout` |
| `scan.rs` | LZMA2 chunk headers |
| `block.rs` | the decoder of one block's chunk chain, on a flat sliding window |
| `lzma.rs` | the LZMA decode loop, shared by LZMA2 chunks and LZMA1 streams |
| `shadow.rs` | a 4-bit shadow of the window for far match sources (compiled as `lzma::shadow`) |
| `winbuf.rs` | the window's memory: mapped, sliding by moving pages where the system allows it |
| `lzma1.rs` | `.lzma` and `.lz` |
| `filter.rs` | delta and BCJ filters |
| `check.rs` | CRC32, CRC64 and SHA-256 |
| `input.rs` | positioned reads (`ReadAt`, `FileInput`) |
| `error.rs` | `Error` |

<a id="how-it-works"></a>

## How the decoder works

- **Parsing without decoding.** An `.xz` block is a chain of LZMA2 chunks, each with up to
  2 MiB of output. Every chunk header gives the chunk's sizes, so the file's structure is
  known before anything is decoded.
- **A flat window.** Each chunk is decoded (`lzma::decode_chunk_in`) into one large buffer.
  The bytes before the write position are the history, so a match copy never wraps around.
  When the buffer is full, its last dictionary-size bytes move back to the front; on Linux
  this moves memory pages instead of copying bytes.
- **No window when the whole output is kept.** A caller that wants the output of a file in
  one buffer gets it decoded straight into that buffer (`direct`): the file states its size,
  each block's part of the buffer is that block's window, and no chunk is copied.
- **Parallel where the file allows it.** Parts of a file that share no history are decoded at
  the same time by `par`: streams, blocks (as written by `xz -T0`), and the pieces between
  dictionary resets inside a block. A block without dictionary resets can only be decoded
  in order.
- **Measured tuning.** The decode loop is tuned for x86-64 and has a portable version for
  other processors. Every tuning choice was measured: [strategies.md](strategies.md) lists
  [what worked](strategies.md#what-worked) and [what did not](strategies.md#what-did-not-work), and [benchmarks.md](benchmarks.md) gives the speeds.

<a id="building"></a>

## Building

Requirements: Rust 1.89 or newer; for the Python package, Python 3.11 or newer and
[maturin](https://www.maturin.rs).

```bash
cargo build --release                  # the library and the examples
pip install .                          # build and install the Python package
maturin develop --release              # or: build into the active virtual environment
```

Commands run with `cargo` in the repository root act on the library; the bindings are built
by maturin (configured in `pyproject.toml`), or checked with `cargo clippy -p blazing-xz-python`.
Always build in release mode for anything but debugging: the decode loop is many times slower
without optimisations.

<a id="tests"></a>

## Tests

```bash
cargo test --release                   # Rust: unit and integration tests
pytest                                 # Python: tests/test_*.py, against the installed package
tox                                    # ruff, pyroma and the Python tests in fresh environments
```

What the Rust tests cover:

- every decoding path (`decompress`, `decompress_slice`, `decompress_to_vec`, `Reader`, `par`
  with 1 and 4 threads, input fed one byte at a time) on the 99 sample files of the XZ Utils test suite
  (`upstream_files.rs`): good files must decode to the expected bytes, bad files must fail
  with the expected kind of error, and all paths must agree;
- the decoder cases of the XZ Utils unit tests: variable-length integers, stream flags,
  block headers, index, checks, memory limits, `.lzma` and `.lz` decoders, BCJ exact sizes,
  and the decoding half of `test_compress.sh` (`upstream_*.rs`, unit tests in `src/`);
- round trips against `xz-native` for every preset, filter and check, multi-stream and
  multi-block files, random corruption and truncation (which must give an error, never wrong
  output), and the window and shadow modes (`roundtrip.rs`, `filter.rs`, `legacy.rs`,
  `parallel.rs`, `reader.rs`, `shadow.rs`);
- the decode straight into the destination against the streaming decoder: the same bytes for
  every valid file and the same error for every damaged one, with sizes that lie and matches
  that reach out of their block (`direct.rs`, `direct_shadow.rs`).

The tests also run on 32-bit x86 (`cargo test --release --target i686-unknown-linux-musl`) and,
in the release workflow, on ARM64 and on big-endian IBM Z under emulation.

<a id="benchmarks"></a>

## Benchmarks

Single runs can differ by 10%. To compare two builds of the decoder to about 1%, save a copy
of `examples/track` from each build, and let `benchmarks/compare.py` run them in turns,
keeping the best of several rounds:

```bash
cargo build --release --example track
mkdir -p builds && cp target/release/examples/track builds/01-before
# ... change the decoder, rebuild ...
cp target/release/examples/track builds/02-after
benchmarks/compare.py --builds builds/ data.csv.xz:48 other.tsv.xz:160   # FILE:MiB of output to decode
```

Other programs in `examples/`:

| Command | Measures |
|---|---|
| `cargo run --release --example bench -- FILE.xz` | the sequential decoder against `xz-native`, streaming and one-shot |
| `cargo run --release --example e2e -- FILE MODE ROUNDS` | file on disk to last byte; `MODE` is `stream`, `thread`, `reader[:THREADS]`, `native` or `auto[:THREADS]` |
| `cargo run --release --example filterbench -- [CODE_FILE]` | the delta and BCJ filters, on `CODE_FILE` as program-like data (default `/usr/bin/python3`) |

Every change to the decode loop is measured this way before it is kept. Record the result in
[strategies.md](strategies.md), under [what worked](strategies.md#what-worked) or
[what did not](strategies.md#what-did-not-work).

<a id="release-builds"></a>

## Release builds of the library

Each alias names its target, so its output lands in `target/<target>/release/` and builds made
on different systems from the same checkout (for example Windows and WSL) cannot overwrite
each other:

| Command | Runs on | Output folder |
|---|---|---|
| `cargo release-linux` | Linux | both Linux folders below |
| `cargo release-linux-x64` | Linux | `target/x86_64-unknown-linux-gnu/release/` |
| `cargo release-linux-x86` | Linux | `target/i686-unknown-linux-musl/release/` |
| `cargo release-windows-x64` | Windows | `target/x86_64-pc-windows-msvc/release/` |
| `cargo release-windows-x86` | Windows | `target/i686-pc-windows-msvc/release/` |
| `cargo release-macos-arm64` | macOS | `target/aarch64-apple-darwin/release/` |
| `cargo release-macos-x64` | macOS | `target/x86_64-apple-darwin/release/` |

A target is installed once with `rustup target add <target>`. The 32-bit Linux build is linked
statically against musl with the linker that ships with Rust, so it needs no 32-bit C
toolchain and runs on any x86 Linux. It decodes 40 to 45% slower than the 64-bit build, and a
dictionary that does not fit in a 32-bit address space is refused with `Error::MemLimit`.

Python wheels for one platform are built with
`maturin build --release --target <target> --out target/wheels/<target>`.

<a id="publishing"></a>

## Publishing a release

Three workflows run on GitHub:

- `.github/workflows/ci.yml`, on every push to `main` or `dev` and every pull request:
  ruff, pyroma, clippy and the Rust tests on Linux and Windows, a build with the oldest
  supported Rust (1.89), a check of the crates.io package, and the Python tests with Python
  3.11 to 3.13 on both systems.
- `.github/workflows/macos.yml`, on the same events: clippy, the Rust tests and the Python
  tests (Python 3.13) on macOS, in one job. It is separate because GitHub's macOS runners can
  be unavailable for a while, which would otherwise fail the main workflow.
- `.github/workflows/release.yml`, when a GitHub release is published (or by hand, to test
  everything without publishing).

The release workflow:

1. checks that `Cargo.toml` and `Cargo.lock` carry the version in
   `python/blazing_xz/__init__.py` and, for a published release, that the release tag is `v`
   followed by it;
2. builds the wheels: Linux with glibc 2.17+ (x86-64, x86, ARM64, ARMv7, POWER, IBM Z) and
   musl 1.2+ (x86-64, ARM64), macOS 11+ on Apple Silicon and 10.12+ on Intel, Windows (x64,
   x86, ARM64). Each wheel serves CPython 3.11 and later. It also builds the source package;
3. checks that every platform gets exactly one wheel with the expected tag;
4. installs each wheel with pip from the full set of files, as pip would from PyPI, without
   falling back to compiling, and runs the Python tests on its platform (natively, or under
   QEMU), including the oldest glibc with Python 3.11. It also installs and tests the source
   package;
5. runs the Rust tests on Linux (x86-64 and ARM64), macOS, Windows and big-endian IBM Z, and
   checks the crates.io package;
6. publishes to PyPI and to crates.io, attaches the wheels and the source package to the
   GitHub release, and finally installs the new version from PyPI on each kind of machine.

Publishing starts only when every build and test has passed. Without a matching wheel
(free-threaded CPython, PyPy, other processors or systems), `pip install blazing-xz` compiles
the source package and needs Rust.

<a id="first-release"></a>

### Set-up, once

1. **GitHub.** Create the repository, push `main`, and check that the CI workflow passes.
   Under Settings > Environments, create two environments, `pypi` and `crates-io`; adding
   yourself as a required reviewer makes every publication wait for your approval.
2. **PyPI.** Under Your account > Publishing, add a pending trusted publisher: project
   `blazing-xz`, owner `OlivierBeq`, repository `blazing-xz`, workflow `release.yml`,
   environment `pypi`. No token is needed; the first release creates the project.
3. **crates.io.** Trusted publishing can only be set up for a crate that exists, so the first
   version is published by hand: log in to crates.io with GitHub, create an API token with
   the `publish-new` scope, then run `cargo login` and `cargo publish --locked` from a clean
   checkout of the release commit. Then, on the crate's Settings page, add a trusted
   publisher: repository `OlivierBeq/blazing-xz`, workflow `release.yml`, environment
   `crates-io`. Delete the API token afterwards. The workflow skips a version that is already
   on crates.io, so the GitHub release of this first version publishes only to PyPI.

<a id="each-release"></a>

### Each release

1. Set `__version__` in `python/blazing_xz/__init__.py`, the one place the version is
   written. Run `python scripts/sync_version.py`: it copies it into `Cargo.toml`
   (`[workspace.package] version`, which both crates and the Python package use) and runs
   `cargo update --workspace` so `Cargo.lock` follows. Commit and push, and wait for the CI
   workflow to pass: it fails if the three files disagree.
2. Optionally, run the release workflow by hand (Actions > Release > Run workflow): it checks
   the version, builds and tests everything without publishing.
3. On GitHub, draft a new release: create a tag `vX.Y.Z` equal to the version on the release
   commit, write or generate the notes, and publish. Mark it as a pre-release for versions
   such as `0.2.0-rc.1`; PyPI shows those as `0.2.0rc1`.
4. Approve the `pypi` and `crates-io` deployments if the environments require it. A version
   cannot be replaced on PyPI or crates.io: if a publication step fails, fix the cause and
   use "Re-run failed jobs" (files already uploaded are skipped); if the code itself must
   change, release a new version.
