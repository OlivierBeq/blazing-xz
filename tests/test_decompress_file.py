# -*- coding: utf-8 -*-

"""``blazing_xz.decompress_file``: file to file."""

from pathlib import Path

import pytest

import blazing_xz
from tests.conftest import CORPUS, HELLO


def test_file_to_file(xz_file: Path, text, tmp_path: Path):
    dst = tmp_path / "out"
    assert blazing_xz.decompress_file(xz_file, dst) == len(text)
    assert dst.read_bytes() == text
    dst.write_bytes(b"old content, longer than nothing")
    assert blazing_xz.decompress_file(str(xz_file), str(dst), threads=4) == len(text)
    assert dst.read_bytes() == text


def test_other_formats(tmp_path: Path):
    for name in ("good-1-v1.lz", "good-known_size-with_eopm.lzma"):
        dst = tmp_path / name
        assert blazing_xz.decompress_file(CORPUS / name, dst) == len(HELLO)
        assert dst.read_bytes() == HELLO
    dst = tmp_path / "trailing"
    with pytest.raises(blazing_xz.CorruptError):
        blazing_xz.decompress_file(CORPUS / "good-1-v1-trailing-1.lz", dst)
    assert blazing_xz.decompress_file(CORPUS / "good-1-v1-trailing-1.lz", dst, lzip_trailing_data=True) == len(HELLO)


def test_failure_removes_the_output(xz_data, tmp_path: Path):
    bad = bytearray(xz_data)
    bad[len(bad) // 2] ^= 0x40
    src, dst = tmp_path / "bad.xz", tmp_path / "out"
    src.write_bytes(bad)
    with pytest.raises(blazing_xz.CorruptError):
        blazing_xz.decompress_file(src, dst)
    assert not dst.exists()
    src.write_bytes(xz_data[:-1])
    with pytest.raises(blazing_xz.TruncatedError):
        blazing_xz.decompress_file(src, dst)
    assert not dst.exists()


def test_path_errors(xz_file: Path, tmp_path: Path):
    with pytest.raises(FileNotFoundError) as e:
        blazing_xz.decompress_file(tmp_path / "missing.xz", tmp_path / "out")
    assert e.value.filename == str(tmp_path / "missing.xz")
    with pytest.raises(FileNotFoundError):
        blazing_xz.decompress_file(xz_file, tmp_path / "no-such-dir" / "out")
    with pytest.raises(ValueError, match="same file"):
        blazing_xz.decompress_file(xz_file, xz_file)
    assert xz_file.stat().st_size > 0
