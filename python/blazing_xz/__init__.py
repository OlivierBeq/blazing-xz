# -*- coding: utf-8 -*-

"""Fast decompression of ``.xz``, ``.lzma`` and ``.lz`` data, in pure Rust.

Example:
    >>> import blazing_xz
    >>> data = blazing_xz.decompress(compressed_bytes)              # doctest: +SKIP
    >>> with blazing_xz.open("table.tsv.xz", "rt") as f:            # doctest: +SKIP
    ...     for line in f:
    ...         ...
    >>> blazing_xz.decompress_file("big.xz", "big")                  # doctest: +SKIP

The format is detected from the first bytes. Decoding releases the GIL.
"""

import os
from dataclasses import dataclass
from typing import Any

from ._core import decompress as _decompress
from ._core import decompress_file as _decompress_file
from ._core import detect_format_of as _detect_format
from ._core import info_data as _info_data
from ._core import info_path as _info_path
from ._errors import BlazingXZError, CorruptError, MemoryLimitError, TruncatedError, UnsupportedError
from ._file import BlazingXZFile, open  # noqa: A004 - mirrors lzma.open / gzip.open

# The one place the version is written: scripts/sync_version.py copies it into Cargo.toml,
# which gives it to the Rust crates and, through maturin, to the Python package.
__version__ = "0.1.0"

__all__ = [
    "BlazingXZError",
    "BlazingXZFile",
    "CorruptError",
    "Info",
    "MemoryLimitError",
    "TruncatedError",
    "UnsupportedError",
    "__version__",
    "decompress",
    "decompress_file",
    "detect_format",
    "info",
    "open",
]


def decompress(
    data: Any,
    *,
    threads: int = 1,
    memlimit: int | None = None,
    lzip_trailing_data: bool = False,
) -> bytes:
    """Decompress a bytes-like object holding ``.xz``, ``.lzma`` or ``.lz`` data.

    Concatenated ``.xz`` streams and ``.lz`` members are all decoded, and every check
    (CRC32, CRC64, SHA-256) is verified. ``data`` may be ``bytes``, ``bytearray``,
    ``memoryview``, ``mmap`` or any contiguous buffer; it must not be modified during
    the call, which releases the GIL.

    Args:
        data: the compressed data.
        threads: decoding threads for ``.xz`` data with several blocks or streams; 0 means
            one per CPU.
        memlimit: largest dictionary allocation allowed, in bytes; ``None`` for no limit.
        lzip_trailing_data: accept bytes after the last member of ``.lz`` data.

    Raises:
        CorruptError, TruncatedError, UnsupportedError, MemoryLimitError: bad data or limit.
    """
    return _decompress(data, threads=threads, memlimit=memlimit, lzip_trailing_data=lzip_trailing_data)


def decompress_file(
    src: str | bytes | os.PathLike,
    dst: str | bytes | os.PathLike,
    *,
    threads: int = 1,
    memlimit: int | None = None,
    lzip_trailing_data: bool = False,
) -> int:
    """Decompress the file ``src`` into the file ``dst`` and return the number of bytes written.

    Nothing passes through Python: the file is read ahead on one thread, decoded on another
    (or on ``threads`` for ``.xz`` data with several blocks), and written on the calling
    thread, with the GIL released. ``dst`` is created or replaced; if decoding fails it is
    removed. See ``decompress`` for the other arguments.
    """
    return _decompress_file(
        os.fsdecode(os.fspath(src)),
        os.fsdecode(os.fspath(dst)),
        threads=threads,
        memlimit=memlimit,
        lzip_trailing_data=lzip_trailing_data,
    )


def detect_format(data: Any) -> str | None:
    """Return ``"xz"``, ``"lzma"`` or ``"lzip"`` from the first 13 bytes of ``data``, else None."""
    return _detect_format(data)


@dataclass(frozen=True)
class Info:
    """What a compressed file declares, read without decoding it.

    Attributes:
        format: ``"xz"``, ``"lzma"`` or ``"lzip"``.
        compressed_size: size of the compressed data, in bytes.
        uncompressed_size: size of the decompressed data, in bytes, if declared (``.lzma``
            files may omit it; ``.lz`` files followed by other data do not show it).
        streams: ``.xz`` streams, ``.lz`` members (1 for ``.lzma``).
        blocks: ``.xz`` blocks (None for other formats). Several blocks or streams can be
            decoded in parallel (``threads``).
        check: ``"none"``, ``"crc32"``, ``"crc64"``, ``"sha256"``, ``"mixed"`` or
            ``"unknown-N-bytes"``; None for an ``.xz`` file without blocks.
        dict_size: largest dictionary, in bytes; about the memory one decoding thread needs.
    """

    format: str
    compressed_size: int
    uncompressed_size: int | None
    streams: int | None
    blocks: int | None
    check: str | None
    dict_size: int | None


def info(source: Any) -> Info:
    """Read the headers, index or trailers of compressed data without decoding it.

    ``source`` is a path (``str``, ``bytes`` path or ``os.PathLike``) or, if it is not one
    of those, a bytes-like object holding the data. For ``bytes`` holding data use
    ``info(memoryview(data))``: plain ``bytes`` is taken as a path.

    Raises:
        CorruptError, TruncatedError: the headers or index are not valid.
    """
    if isinstance(source, (str, bytes, os.PathLike)):
        fields = _info_path(os.fsdecode(os.fspath(source)))
    else:
        fields = _info_data(source)
    return Info(**fields)
