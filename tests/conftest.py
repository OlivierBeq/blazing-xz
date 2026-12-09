# -*- coding: utf-8 -*-

"""Shared test data for the Python tests (the Rust tests are the ``*.rs`` files next to these)."""

import lzma
import random
from pathlib import Path

import pytest

#: The upstream XZ Utils sample files (see tests/xz-files/README).
CORPUS = Path(__file__).parent / "xz-files"

#: What every "good" sample file of the corpus decodes to, except the empty ones and the
#: delta and BCJ files (checked against the standard ``lzma`` module instead).
HELLO = b"Hello\nWorld!\n"


def make_text(n: int, seed: int = 1) -> bytes:
    """Repetitive, table-like text of ``n`` bytes: compresses like real data, decodes in a blink."""
    rng = random.Random(seed)
    words = [b"alpha", b"beta", b"gamma", b"delta", b"0.125", b"42", b"-7.5e-3", b"NA"]
    out = bytearray()
    row = 0
    while len(out) < n:
        out += b"\t".join([b"row%d" % row, *(rng.choice(words) for _ in range(12))]) + b"\n"
        row += 1
    return bytes(out[:n])


@pytest.fixture(scope="session")
def text() -> bytes:
    """About 3 MiB of text (larger than one hand-over of the decoder, 1 MiB)."""
    return make_text(3 << 20)


@pytest.fixture(scope="session")
def xz_data(text: bytes) -> bytes:
    """``text`` as one .xz stream with a CRC64 check."""
    return lzma.compress(text, check=lzma.CHECK_CRC64)


@pytest.fixture(scope="session")
def multi_stream(text: bytes) -> tuple[bytes, bytes]:
    """Six .xz streams of different checks, concatenated: (compressed, expected output)."""
    checks = [lzma.CHECK_NONE, lzma.CHECK_CRC32, lzma.CHECK_CRC64, lzma.CHECK_SHA256]
    checks += [lzma.CHECK_CRC64, lzma.CHECK_CRC32]
    parts = [text[i * 500_000 : (i + 1) * 500_000] for i in range(len(checks))]
    data = b"".join(lzma.compress(p, check=c) for p, c in zip(parts, checks, strict=True))
    return data, b"".join(parts)


@pytest.fixture
def xz_file(tmp_path: Path, xz_data: bytes) -> Path:
    """``xz_data`` written to a file."""
    p = tmp_path / "data.xz"
    p.write_bytes(xz_data)
    return p
