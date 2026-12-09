# -*- coding: utf-8 -*-

"""Type stubs of the extension module (see the ``blazing_xz`` package for documentation)."""

from typing import Any

__version__: str

def decompress(
    data: Any,
    *,
    threads: int = 1,
    memlimit: int | None = None,
    lzip_trailing_data: bool = False,
) -> bytes: ...
def decompress_file(
    src: str,
    dst: str,
    *,
    threads: int = 1,
    memlimit: int | None = None,
    lzip_trailing_data: bool = False,
) -> int: ...
def detect_format_of(data: Any) -> str | None: ...
def info_path(path: str) -> dict[str, Any]: ...
def info_data(data: Any) -> dict[str, Any]: ...

class _Decoder:
    @staticmethod
    def from_path(
        path: str,
        *,
        threads: int = 1,
        memlimit: int | None = None,
        lzip_trailing_data: bool = False,
    ) -> _Decoder: ...
    @staticmethod
    def from_file(
        file: Any,
        *,
        threads: int = 1,
        memlimit: int | None = None,
        lzip_trailing_data: bool = False,
    ) -> _Decoder: ...
    def readinto(self, buf: Any) -> int: ...
    def readall(self) -> bytes: ...
    def skip(self, n: int) -> int: ...
    def close(self) -> None: ...
    @property
    def closed(self) -> bool: ...
