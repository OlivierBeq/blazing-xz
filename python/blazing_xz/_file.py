# -*- coding: utf-8 -*-

"""File objects over compressed data: ``open`` and ``BlazingXZFile``."""

import io
import os
from typing import Any

from ._core import _Decoder

__all__ = ["BlazingXZFile", "open"]

#: Size of the buffer of ``BlazingXZFile``: each refill is one call into the decoder.
DEFAULT_BUFFER_SIZE = 1 << 20

_PATH_TYPES = (str, bytes, os.PathLike)


class _DecompressReader(io.RawIOBase):
    """Raw stream of decompressed bytes; seeking forward skips, backward restarts."""

    def __init__(self, source: Any, options: dict[str, Any]) -> None:
        super().__init__()
        self._options = options
        if isinstance(source, _PATH_TYPES):
            self._path: str | None = os.fsdecode(os.fspath(source))
            self._file = None
            self._start = 0
        elif hasattr(source, "read"):
            self._path = None
            self._file = source
            # Where the compressed data starts, to restart from when seeking backward.
            try:
                self._start = source.tell() if source.seekable() else None
            except (AttributeError, OSError):
                self._start = None
        else:
            raise TypeError("filename must be a str, bytes, os.PathLike or binary file object")
        self._decoder = self._new_decoder()
        self._pos = 0
        self._size = -1

    def _new_decoder(self) -> _Decoder:
        if self._path is not None:
            return _Decoder.from_path(self._path, **self._options)
        return _Decoder.from_file(self._file, **self._options)

    @property
    def name(self) -> str:
        """Path of the file, or the name of the file object (``AttributeError`` if it has none)."""
        if self._path is not None:
            return self._path
        return self._file.name

    def readable(self) -> bool:
        """Return True: the stream is readable."""
        return True

    def seekable(self) -> bool:
        """Return True if the compressed data can be read again from its start."""
        return self._path is not None or self._start is not None

    def readinto(self, b: Any) -> int:
        """Read decompressed bytes into ``b``; 0 at the end."""
        n = self._decoder.readinto(b)
        self._pos += n
        if n == 0 and len(memoryview(b)) > 0:
            self._size = self._pos
        return n

    def readall(self) -> bytes:
        """Read the rest of the data in one call into the decoder."""
        data = self._decoder.readall()
        self._pos += len(data)
        self._size = self._pos
        return data

    def tell(self) -> int:
        """Position in the decompressed data."""
        return self._pos

    def seek(self, offset: int, whence: int = io.SEEK_SET) -> int:
        """Move in the decompressed data (decompressing up to the target)."""
        if whence == io.SEEK_CUR:
            offset = self._pos + offset
        elif whence == io.SEEK_END:
            if self._size < 0:
                self._skip(-1)
            offset = self._size + offset
        # io.BufferedReader has checked `whence` and `seekable()`.
        offset = max(offset, 0)
        if offset < self._pos:
            self._rewind()
        self._skip(offset - self._pos)
        return self._pos

    def _skip(self, n: int) -> None:
        """Discard ``n`` bytes of output (all of it if negative)."""
        want = n if n >= 0 else 1 << 62
        done = self._decoder.skip(want)
        self._pos += done
        if done < want:
            self._size = self._pos

    def _rewind(self) -> None:
        self._decoder.close()
        if self._file is not None:
            self._file.seek(self._start)
        self._decoder = self._new_decoder()
        self._pos = 0

    def close(self) -> None:
        """Stop the decoder. A file object given by the caller is left open."""
        # The decoder is missing if __init__ failed (close() still runs at deletion).
        decoder = getattr(self, "_decoder", None)
        if decoder is not None and not self.closed:
            decoder.close()
        super().close()


class BlazingXZFile(io.BufferedReader):
    """A read-only binary file object over ``.xz``, ``.lzma`` or ``.lz`` data.

    ``filename`` is a path (``str``, ``bytes`` or ``os.PathLike``) or a binary file object
    open for reading. The format is detected from the first bytes; concatenated streams
    and members are decoded in order. Decoding runs on threads of its own, ahead of the
    reads, with the GIL released.

    Args:
        filename: path or binary file object holding the compressed data.
        mode: ``"r"`` or ``"rb"`` (blazing_xz only decompresses).
        threads: decoding threads for ``.xz`` data. Only files with several blocks or
            streams (as written by ``xz -T``) are decoded in parallel; 0 means one per CPU.
        memlimit: largest dictionary allocation allowed, in bytes (each thread has its own);
            ``None`` for no limit.
        lzip_trailing_data: accept bytes after the last member of a ``.lz`` file.
        buffer_size: size of the read buffer.

    A file object given by the caller is read from the decoder's threads and is not
    closed by ``close()``; it should not be used meanwhile. Seeking is supported (as in the
    ``lzma`` module, by decompressing up to the target, from the start when moving back).
    """

    def __init__(
        self,
        filename: Any,
        mode: str = "r",
        *,
        threads: int = 1,
        memlimit: int | None = None,
        lzip_trailing_data: bool = False,
        buffer_size: int = DEFAULT_BUFFER_SIZE,
    ) -> None:
        if mode not in ("r", "rb"):
            raise ValueError(f"invalid mode: {mode!r} (blazing_xz only reads)")
        options = {"threads": threads, "memlimit": memlimit, "lzip_trailing_data": lzip_trailing_data}
        super().__init__(_DecompressReader(filename, options), buffer_size)

    @property
    def mode(self) -> str:
        """Always ``"rb"``."""
        return "rb"


def open(  # noqa: A001 - mirrors lzma.open / gzip.open
    filename: Any,
    mode: str = "rb",
    *,
    threads: int = 1,
    memlimit: int | None = None,
    lzip_trailing_data: bool = False,
    encoding: str | None = None,
    errors: str | None = None,
    newline: str | None = None,
) -> BlazingXZFile | io.TextIOWrapper:
    """Open compressed data for reading, in binary (``"rb"``, default) or text (``"rt"``) mode.

    ``filename`` is a path or a binary file object. ``encoding``, ``errors`` and ``newline``
    apply to text mode only. See ``BlazingXZFile`` for the other arguments.
    """
    if "t" in mode:
        if "b" in mode:
            raise ValueError(f"invalid mode: {mode!r}")
    else:
        for name, value in (("encoding", encoding), ("errors", errors), ("newline", newline)):
            if value is not None:
                raise ValueError(f"argument {name!r} not supported in binary mode")
    binary_mode = mode.replace("t", "")
    if binary_mode not in ("r", "rb"):
        raise ValueError(f"invalid mode: {mode!r} (blazing_xz only reads)")
    f = BlazingXZFile(filename, "rb", threads=threads, memlimit=memlimit, lzip_trailing_data=lzip_trailing_data)
    if "t" in mode:
        return io.TextIOWrapper(f, io.text_encoding(encoding), errors, newline)
    return f
