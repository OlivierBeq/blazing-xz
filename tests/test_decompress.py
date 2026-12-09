# -*- coding: utf-8 -*-

"""``blazing_xz.decompress``: bytes in, bytes out."""

import array
import hashlib
import lzma
import mmap
import threading
from pathlib import Path

import pytest

import blazing_xz
from tests.conftest import CORPUS, HELLO, make_text


@pytest.mark.parametrize("check", [lzma.CHECK_NONE, lzma.CHECK_CRC32, lzma.CHECK_CRC64, lzma.CHECK_SHA256])
def test_checks(text, check):
    assert blazing_xz.decompress(lzma.compress(text, check=check)) == text


@pytest.mark.parametrize(
    "filters",
    [
        [{"id": lzma.FILTER_DELTA, "dist": 4}, {"id": lzma.FILTER_LZMA2, "preset": 6}],
        [{"id": lzma.FILTER_X86}, {"id": lzma.FILTER_LZMA2, "preset": 1}],
        [{"id": lzma.FILTER_ARMTHUMB}, {"id": lzma.FILTER_LZMA2, "preset": 1}],
    ],
)
def test_filters(text, filters):
    assert blazing_xz.decompress(lzma.compress(text, filters=filters)) == text


def test_lzma_alone(text):
    # The standard module writes .lzma with the size unknown and an end marker.
    data = lzma.compress(text, format=lzma.FORMAT_ALONE)
    assert blazing_xz.decompress(data) == text


@pytest.mark.parametrize("threads", [1, 2, 4, 0])
def test_streams_and_threads(multi_stream, threads):
    data, expected = multi_stream
    assert blazing_xz.decompress(data, threads=threads) == expected


def test_bytes_like_inputs(xz_data, text, tmp_path: Path):
    assert blazing_xz.decompress(bytearray(xz_data)) == text
    assert blazing_xz.decompress(memoryview(xz_data)) == text
    assert blazing_xz.decompress(array.array("B", xz_data)) == text
    padded = b"\0\0\0" + xz_data + b"\0\0"
    assert blazing_xz.decompress(memoryview(padded)[3:-2]) == text
    path = tmp_path / "data.xz"
    path.write_bytes(xz_data)
    with path.open("rb") as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as m:
        assert blazing_xz.decompress(m) == text


def test_bad_argument_types(xz_data):
    with pytest.raises(TypeError):
        blazing_xz.decompress("not bytes")
    with pytest.raises(ValueError, match="contiguous"):
        blazing_xz.decompress(memoryview(xz_data)[::2])
    with pytest.raises((OverflowError, TypeError)):
        blazing_xz.decompress(xz_data, threads=-1)


def test_corrupt_and_truncated(xz_data):
    bad = bytearray(xz_data)
    bad[len(bad) // 2] ^= 0x40
    with pytest.raises(blazing_xz.CorruptError):
        blazing_xz.decompress(bad)
    with pytest.raises(blazing_xz.TruncatedError):
        blazing_xz.decompress(xz_data[: len(xz_data) // 2])
    # As the standard module does for cut data.
    with pytest.raises(EOFError):
        blazing_xz.decompress(xz_data[:-1])
    with pytest.raises(blazing_xz.CorruptError):
        blazing_xz.decompress(b"this is not compressed data")
    with pytest.raises(blazing_xz.BlazingXZError):
        blazing_xz.decompress(b"")


def test_memlimit(text):
    data = lzma.compress(text, preset=9)  # 64 MiB dictionary
    with pytest.raises(blazing_xz.MemoryLimitError):
        blazing_xz.decompress(data, memlimit=1 << 20)
    with pytest.raises(blazing_xz.MemoryLimitError):
        blazing_xz.decompress(data, memlimit=1 << 20, threads=4)
    assert blazing_xz.decompress(data, memlimit=1 << 30) == text


def test_declared_size_is_checked():
    """The output goes straight into a bytes object of the declared size; a wrong size fails."""
    text = make_text(100_000)
    alone = bytearray(lzma.compress(text, format=lzma.FORMAT_ALONE))
    for size in (len(text) - 1, len(text) + 1, 1 << 37):
        alone[5:13] = size.to_bytes(8, "little")
        with pytest.raises(blazing_xz.BlazingXZError):
            blazing_xz.decompress(alone)
    alone[5:13] = len(text).to_bytes(8, "little")
    assert blazing_xz.decompress(alone) == text


# Older liblzma builds lack the ARM64 filter.
EXPECTED_SHA256 = {
    "good-1-arm64-lzma2-1.xz": "022bfaefea07d1647ac4ffdebd3a3e511202664207a3cd67f5af5b32e87ef524",
    "good-1-arm64-lzma2-2.xz": "022bfaefea07d1647ac4ffdebd3a3e511202664207a3cd67f5af5b32e87ef524",
}


def test_corpus_good():
    for path in sorted(CORPUS.glob("good-*")):
        data = path.read_bytes()
        if path.name in ("good-1-v0-trailing-1.lz", "good-1-v1-trailing-1.lz", "good-1-v1-trailing-2.lz"):
            with pytest.raises(blazing_xz.CorruptError):
                blazing_xz.decompress(data)
            assert blazing_xz.decompress(data, lzip_trailing_data=True) == HELLO
        elif path.suffix == ".lz" or path.name == "good-known_size-with_eopm.lzma":
            # liblzma before 5.4 rejects a .lzma file with both a known size and an end marker.
            assert blazing_xz.decompress(data) == HELLO, path.name
        elif path.name.startswith("good-0"):
            # Streams without blocks (the standard module refuses the padded one).
            assert blazing_xz.decompress(data) == b"", path.name
        elif path.name in EXPECTED_SHA256:
            digest = hashlib.sha256(blazing_xz.decompress(data)).hexdigest()
            assert digest == EXPECTED_SHA256[path.name], path.name
        else:
            assert blazing_xz.decompress(data) == lzma.decompress(data), path.name


def test_corpus_bad_and_unsupported():
    for path in sorted(CORPUS.glob("bad-*")):
        with pytest.raises(blazing_xz.BlazingXZError):
            blazing_xz.decompress(path.read_bytes())
    for path in sorted(CORPUS.glob("unsupported-*")):
        data = path.read_bytes()
        if path.name == "unsupported-check.xz":
            # Decoded with the check not verified, as `xz -dcqQ` does.
            assert blazing_xz.decompress(data) == HELLO
        else:
            with pytest.raises(blazing_xz.UnsupportedError):
                blazing_xz.decompress(data)
    with pytest.raises(blazing_xz.TruncatedError):
        blazing_xz.decompress((CORPUS / "bad-unknown_size-without_eopm.lzma").read_bytes())


def test_concurrent_calls(text):
    """Several Python threads decode at once (each call releases the GIL)."""
    inputs = [lzma.compress(make_text(1 << 20, seed=i)) for i in range(8)]
    results: dict[int, bytes] = {}

    def work(i: int) -> None:
        results[i] = blazing_xz.decompress(inputs[i])

    threads = [threading.Thread(target=work, args=(i,)) for i in range(len(inputs))]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    for i in range(len(inputs)):
        assert results[i] == make_text(1 << 20, seed=i)
