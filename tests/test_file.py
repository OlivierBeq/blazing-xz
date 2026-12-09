# -*- coding: utf-8 -*-

"""``blazing_xz.open`` and ``BlazingXZFile``."""

import gc
import io
import lzma
from pathlib import Path

import pytest

import blazing_xz


def test_read_paths(xz_file: Path, text):
    for name in (xz_file, str(xz_file), bytes(xz_file)):
        with blazing_xz.open(name) as f:
            assert f.read() == text
    with blazing_xz.BlazingXZFile(xz_file) as f:
        assert f.read() == text


def test_attributes(xz_file: Path):
    with blazing_xz.open(xz_file) as f:
        assert f.name == str(xz_file)
        assert f.mode == "rb"
        assert f.readable() and f.seekable() and not f.writable()
        assert not f.closed
    assert f.closed
    with pytest.raises(ValueError):
        f.read()


def test_reads_of_every_kind(xz_file: Path, text):
    with blazing_xz.open(xz_file) as f:
        assert f.read(10) == text[:10]
        assert f.peek(5)[:5] == text[10:15]
        assert f.read1(5) == text[10:15]
        buf = bytearray(1000)
        assert f.readinto(buf) == 1000 and bytes(buf) == text[15:1015]
        assert f.readline() == text[1015 : text.index(b"\n", 1015) + 1]
        pos = f.tell()
        assert f.read(3 << 20) == text[pos:]
        assert f.read() == b""
        assert f.read(5) == b""


def test_iteration_and_text_mode(xz_file: Path, text):
    with blazing_xz.open(xz_file) as f:
        assert list(f) == text.splitlines(keepends=True)
    with blazing_xz.open(xz_file, "rt", encoding="ascii") as f:
        assert isinstance(f, io.TextIOWrapper)
        assert f.read() == text.decode("ascii")
    with blazing_xz.open(xz_file, "rt", encoding="ascii", newline="") as f:
        assert f.readline() == text[: text.index(b"\n") + 1].decode("ascii")


def test_seek(xz_file: Path, text):
    with blazing_xz.open(xz_file) as f:
        assert f.seek(2_000_000) == 2_000_000
        assert f.read(10) == text[2_000_000:2_000_010]
        assert f.seek(100) == 100  # backward: decoded again from the start
        assert f.read(10) == text[100:110]
        assert f.seek(-10, io.SEEK_END) == len(text) - 10
        assert f.read() == text[-10:]
        assert f.seek(5, io.SEEK_CUR) == len(text)  # stops at the end, as lzma.LZMAFile does
        assert f.read() == b""
        assert f.seek(1_000_000) == 1_000_000
        assert f.seek(-20, io.SEEK_CUR) == 999_980
        assert f.read(20) == text[999_980:1_000_000]


def test_file_objects(xz_data, text, xz_file: Path):
    src = io.BytesIO(b"prefix" + xz_data)
    src.seek(6)
    with blazing_xz.open(src) as f:
        assert f.read(2_000_000) == text[:2_000_000]  # past the read buffer
        f.seek(5)  # back to the start of the compressed data, not of the file object
        assert f.read() == text[5:]
        with pytest.raises(AttributeError):
            f.name  # noqa: B018 - BytesIO has no name
    assert not src.closed  # the caller's file object is left open
    with xz_file.open("rb") as raw, blazing_xz.open(raw) as f:
        assert f.name == raw.name
        assert f.read(10) == text[:10]


def test_duck_typed_file_object(xz_data, text):
    """An object with only a read() method: decoded, not seekable."""

    class Reader:
        def __init__(self) -> None:
            self._f = io.BytesIO(xz_data)

        def read(self, n: int) -> bytes:
            return self._f.read(n)

    with blazing_xz.open(Reader()) as f:
        assert not f.seekable()
        assert f.read() == text


def test_unseekable_file_object(xz_data, text):
    class Pipe(io.RawIOBase):
        def __init__(self, data: bytes) -> None:
            self._f = io.BytesIO(data)

        def readable(self) -> bool:
            return True

        def readinto(self, b) -> int:
            return self._f.readinto(b)

    with blazing_xz.open(Pipe(xz_data)) as f:
        assert not f.seekable()  # as lzma.LZMAFile over such a file object
        with pytest.raises(io.UnsupportedOperation):
            f.seek(20)
        assert f.read() == text


def test_file_object_exception_propagates(xz_data):
    class BoomError(Exception):
        pass

    class Failing(io.RawIOBase):
        def __init__(self) -> None:
            self._f = io.BytesIO(xz_data)

        def readable(self) -> bool:
            return True

        def read(self, n: int = -1) -> bytes:
            if self._f.tell() > 100_000:
                raise BoomError("disk on fire")
            return self._f.read(min(n, 50_000))

    with blazing_xz.open(Failing()) as f, pytest.raises(BoomError, match="disk on fire"):
        f.read()


def test_threads(multi_stream, tmp_path: Path):
    data, expected = multi_stream
    path = tmp_path / "multi.xz"
    path.write_bytes(data)
    for threads in (1, 3, 0):
        with blazing_xz.open(path, threads=threads) as f:
            assert f.read() == expected
        with blazing_xz.open(io.BytesIO(data), threads=threads) as f:
            assert f.read() == expected


def test_errors(tmp_path: Path, xz_data):
    with pytest.raises(FileNotFoundError) as e:
        blazing_xz.open(tmp_path / "missing.xz")
    assert e.value.filename == str(tmp_path / "missing.xz")
    bad = bytearray(xz_data)
    bad[len(bad) // 2] ^= 0x40
    with blazing_xz.open(io.BytesIO(bad)) as f, pytest.raises(blazing_xz.CorruptError):
        f.read()
    with blazing_xz.open(io.BytesIO(xz_data[:-50])) as f, pytest.raises(blazing_xz.TruncatedError):
        f.read()
    with blazing_xz.open(io.BytesIO(lzma.compress(b"x" * 1000, preset=9)), memlimit=1 << 20) as f:
        with pytest.raises(blazing_xz.MemoryLimitError):
            f.read()


def test_failed_open_leaves_nothing_behind(tmp_path: Path):
    """A reader whose construction failed is still closed at deletion: without an error."""
    import sys

    seen = []
    old_hook, sys.unraisablehook = sys.unraisablehook, seen.append
    try:
        for _ in range(3):
            with pytest.raises(FileNotFoundError):
                blazing_xz.open(tmp_path / "missing.xz")
            with pytest.raises(TypeError):
                blazing_xz.open(3.5)
        gc.collect()
    finally:
        sys.unraisablehook = old_hook
    assert seen == []


def test_bad_arguments(xz_file: Path):
    for mode in ("w", "wb", "a", "rbt", "x"):
        with pytest.raises(ValueError):
            blazing_xz.open(xz_file, mode)
    with pytest.raises(ValueError):
        blazing_xz.open(xz_file, "rb", encoding="utf-8")
    with pytest.raises(TypeError):
        blazing_xz.open(42)
    with pytest.raises(ValueError):
        blazing_xz.BlazingXZFile(xz_file, "w")


def test_abandoned_readers_do_not_hang(xz_data, multi_stream):
    """Readers dropped half-way, without close(), with input from Python file objects whose
    reads need the GIL: their threads must stop."""
    data, _ = multi_stream
    for _ in range(20):
        f = blazing_xz.open(io.BytesIO(xz_data))
        f.read(1000)
        g = blazing_xz.open(io.BytesIO(data), threads=4)
        g.read(1000)
        del f, g
        gc.collect()
    f = blazing_xz.open(io.BytesIO(xz_data))
    f.read(10)
    f.close()
    f.close()
