# -*- coding: utf-8 -*-

"""Exceptions raised by blazing_xz."""

__all__ = ["BlazingXZError", "CorruptError", "MemoryLimitError", "TruncatedError", "UnsupportedError"]


class BlazingXZError(Exception):
    """Base class of the errors of the compressed data (I/O errors are ``OSError``)."""


class CorruptError(BlazingXZError):
    """The input is not valid ``.xz``, ``.lzma`` or ``.lz`` data, or a check failed."""


class TruncatedError(BlazingXZError, EOFError):
    """The input ended before the compressed data was complete.

    Also an ``EOFError``, the exception the standard ``lzma`` module raises in this case.
    """


class UnsupportedError(BlazingXZError):
    """Valid data that this version cannot decode (for instance an unknown filter)."""


class MemoryLimitError(BlazingXZError):
    """A dictionary needs more memory than the ``memlimit`` given."""
