# Contributing to blazing-xz

Bug reports, test files that decode wrongly, and pull requests are welcome.

## Setting up

You need Rust 1.89 or newer and Python 3.11 or newer.

```bash
git clone https://github.com/OlivierBeq/blazing-xz
cd blazing-xz
python -m venv .venv && . .venv/bin/activate
pip install maturin pytest tox
maturin develop --release
```

## Before opening a pull request

```bash
cargo clippy --release --all-targets    # no warnings
cargo test --release                    # Rust tests
pytest                                  # Python tests
tox -e ruff                             # Python lint
tox -e pyroma                           # packaging metadata
```

- A change to the decode loop (`src/lzma.rs`, `src/shadow.rs`, `src/block.rs`) must not make
  it slower: measure it as described in [docs/development.md](docs/development.md#benchmarks)
  and record the result in [docs/strategies.md](docs/strategies.md), under
  [what worked](docs/strategies.md#what-worked) or [what did not](docs/strategies.md#what-did-not-work). Ideas that did not work are worth recording too.
- New behaviour needs a test. A file that decodes wrongly makes the best bug report: attach
  it, or a way to produce it.
- `unsafe` code needs a `SAFETY:` comment saying why it is sound.

See [docs/development.md](docs/development.md) for how the code is organised.
