# -*- coding: utf-8 -*-

"""``blazing_xz.info`` and ``blazing_xz.detect_format``."""

import lzma
from pathlib import Path

import pytest

import blazing_xz
from tests.conftest import CORPUS


def test_xz(xz_file: Path, xz_data, text):
    i = blazing_xz.info(xz_file)
    assert i == blazing_xz.Info(
        format="xz",
        compressed_size=len(xz_data),
        uncompressed_size=len(text),
        streams=1,
        blocks=1,
        check="crc64",
        dict_size=8 << 20,
    )
    assert blazing_xz.info(str(xz_file)) == i
    assert blazing_xz.info(memoryview(xz_data)) == i
    assert blazing_xz.info(bytearray(xz_data)) == i


def test_multi_stream(multi_stream):
    data, expected = multi_stream
    i = blazing_xz.info(memoryview(data))
    assert (i.streams, i.blocks, i.uncompressed_size, i.check) == (6, 6, len(expected), "mixed")


def test_legacy_formats():
    i = blazing_xz.info(CORPUS / "good-unknown_size-with_eopm.lzma")
    assert (i.format, i.uncompressed_size, i.streams, i.blocks, i.check) == ("lzma", None, 1, None, "none")
    assert blazing_xz.info(CORPUS / "good-known_size-with_eopm.lzma").uncompressed_size == 13
    i = blazing_xz.info(CORPUS / "good-2-v1-v1.lz")
    assert (i.format, i.uncompressed_size, i.streams, i.check) == ("lzip", 13, 2, "crc32")
    assert i.dict_size is not None and i.dict_size >= 4096
    # Data after the last member hides the sizes.
    assert blazing_xz.info(CORPUS / "good-1-v1-trailing-1.lz").uncompressed_size is None


def test_errors(tmp_path: Path):
    with pytest.raises(blazing_xz.CorruptError):
        blazing_xz.info(memoryview(b"definitely not compressed"))
    with pytest.raises(blazing_xz.BlazingXZError):
        blazing_xz.info(CORPUS / "bad-0-footer_magic.xz")
    with pytest.raises(FileNotFoundError):
        blazing_xz.info(tmp_path / "missing.xz")


def test_detect_format():
    assert blazing_xz.detect_format(lzma.compress(b"x")) == "xz"
    assert blazing_xz.detect_format(lzma.compress(b"x", format=lzma.FORMAT_ALONE)) == "lzma"
    assert blazing_xz.detect_format((CORPUS / "good-1-v1.lz").read_bytes()) == "lzip"
    assert blazing_xz.detect_format(b"plain text, long enough") is None
