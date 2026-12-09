# -*- coding: utf-8 -*-

import tomllib
from pathlib import Path

import blazing_xz
from blazing_xz import _core


def test_version():
    assert isinstance(blazing_xz.__version__, str)
    # The extension module is built with the version of Cargo.toml, copied from __init__.py.
    assert _core.__version__ == blazing_xz.__version__
    cargo = tomllib.loads((Path(__file__).parents[1] / "Cargo.toml").read_text(encoding="utf-8"))
    assert cargo["workspace"]["package"]["version"] == blazing_xz.__version__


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
