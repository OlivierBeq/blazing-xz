# -*- coding: utf-8 -*-

import tomllib
from pathlib import Path

import blazing_xz


def test_version():
    assert isinstance(blazing_xz.__version__, str)
    cargo = tomllib.loads((Path(__file__).parents[1] / "Cargo.toml").read_text(encoding="utf-8"))
    assert blazing_xz.__version__ == cargo["workspace"]["package"]["version"]


def test_public_names():
    for name in blazing_xz.__all__:
        assert hasattr(blazing_xz, name), name


def test_error_hierarchy():
    for cls in (
        blazing_xz.CorruptError,
        blazing_xz.TruncatedError,
        blazing_xz.UnsupportedError,
        blazing_xz.MemoryLimitError,
    ):
        assert issubclass(cls, blazing_xz.BlazingXZError)
    assert issubclass(blazing_xz.TruncatedError, EOFError)
