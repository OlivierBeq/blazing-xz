# Python API

```python
import blazing_xz
```

Everything below is importable from `blazing_xz`. The format of the input (`.xz`, `.lzma` or
`.lz`) is detected from its first bytes, so the same calls work for all three.

- [Decompress bytes: `decompress`](#decompress)
- [Decompress a file to a file: `decompress_file`](#decompress-file)
- [Read as a file object: `open` and `BlazingXZFile`](#open)
- [Inspect a file without decoding it: `info` and `detect_format`](#info)
- [Common arguments](#arguments)
- [Errors](#errors)
- [Threads, the GIL and Ctrl+C](#threads)
- [Coming from the `lzma` module](#from-lzma)

<a id="decompress"></a>

## Decompress bytes: `decompress`

```python
blazing_xz.decompress(data, *, threads=1, memlimit=None, lzip_trailing_data=False) -> bytes
```

`data` is any contiguous bytes-like object: `bytes`, `bytearray`, `memoryview`, `mmap`... It
is read in place, without a copy, so it must not be modified during the call.

```python
with open("table.tsv.xz", "rb") as f:
    text = blazing_xz.decompress(f.read()).decode("utf-8")
```

Every `.xz` stream and every `.lz` member of the input is decoded, and every integrity check
(CRC32, CRC64, SHA-256) is verified.

An `.xz` file states the size of its output, so the `bytes` object is allocated once, at that
size, and on one thread the data are decoded straight into it: no chunk is decoded elsewhere
and copied.

<a id="decompress-file"></a>

## Decompress a file to a file: `decompress_file`

```python
blazing_xz.decompress_file(src, dst, *, threads=1, memlimit=None, lzip_trailing_data=False) -> int
```

Decompresses the file `src` into the file `dst` and returns the number of bytes written. `src`
and `dst` are paths (`str`, `bytes` or `os.PathLike`). The data never passes through Python:
the input is read ahead on one thread, decoded on another, and written on the calling thread.
`dst` is created or replaced; if decoding fails, it is removed.

```python
n = blazing_xz.decompress_file("big.tsv.xz", "big.tsv")
```

<a id="open"></a>

## Read as a file object: `open` and `BlazingXZFile`

```python
blazing_xz.open(filename, mode="rb", *, threads=1, memlimit=None, lzip_trailing_data=False,
                encoding=None, errors=None, newline=None)
```

`filename` is a path or a binary file object opened for reading. `mode` is `"rb"` (default,
returns a `BlazingXZFile`) or `"rt"` (returns an `io.TextIOWrapper` over one; `encoding`,
`errors` and `newline` apply to this mode only). Writing is not supported.

```python
with blazing_xz.open("table.tsv.xz", "rt", encoding="utf-8") as f:
    header = next(f)
    for line in f:
        ...

with blazing_xz.open("table.tsv.xz") as f:          # binary
    while chunk := f.read(1 << 20):
        ...

import pandas as pd
df = pd.read_csv(blazing_xz.open("table.tsv.xz"), sep="\t")
```

`BlazingXZFile(filename, mode="r", *, threads=1, memlimit=None, lzip_trailing_data=False,
buffer_size=1 MiB)` is an `io.BufferedReader`: `read`, `read1`, `readinto`, `readline`,
`readlines`, iteration, `peek`, `tell` and `seek` all work. Seeking forward decodes and
discards up to the target; seeking backward decodes again from the start, which is only
possible when the source is a path or a seekable file object. Seeking past the end stops at
the end, as `lzma.LZMAFile` does.

When `filename` is a file object, it is read from a decoding thread (the GIL is taken for each
read), so it should not be used elsewhere meanwhile, and it is not closed when the
`BlazingXZFile` is closed.

<a id="info"></a>

## Inspect a file without decoding it: `info` and `detect_format`

```python
blazing_xz.info(source) -> blazing_xz.Info
```

Reads only the headers, the index (`.xz`) or the member trailers (`.lz`). `source` is a path
(`str`, `bytes` or `os.PathLike`) or a buffer holding the data. Plain `bytes` is taken as a
path, so wrap data held in `bytes` as `info(memoryview(data))`.

```python
>>> blazing_xz.info("table.tsv.xz")
Info(format='xz', compressed_size=5313796, uncompressed_size=45426413, streams=1,
     blocks=1, check='crc64', dict_size=8388608)
```

| Field | Meaning |
|---|---|
| `format` | `"xz"`, `"lzma"` or `"lzip"` |
| `compressed_size` | size of the compressed data, in bytes |
| `uncompressed_size` | size of the decompressed data, if the file declares it (`.lzma` files may not), else `None` |
| `streams` | `.xz` streams or `.lz` members (1 for `.lzma`) |
| `blocks` | `.xz` blocks; `None` for the other formats |
| `check` | `"none"`, `"crc32"`, `"crc64"`, `"sha256"`, `"mixed"` or `"unknown-N-bytes"`; `None` for an `.xz` file without blocks |
| `dict_size` | largest dictionary, in bytes: about the memory one decoding thread needs |

Several streams or blocks mean the file can be decoded in parallel (see `threads` below).

```python
blazing_xz.detect_format(data) -> str | None
```

Returns `"xz"`, `"lzma"` or `"lzip"` from the first 13 bytes of `data`, or `None` if they are
none of these.

<a id="arguments"></a>

## Common arguments

| Argument | Default | Meaning |
|---|---|---|
| `threads` | `1` | Decoding threads for `.xz` input. More than one helps only when the file has independent parts: several streams or blocks (what `xz -T0` writes), or dictionary resets inside a block. `0` means one per CPU. `.lzma` and `.lz` are always decoded on one thread. |
| `memlimit` | `None` | Largest dictionary allocation allowed, in bytes, per decoding thread. Input needing more raises `MemoryLimitError`. `None` means no limit. |
| `lzip_trailing_data` | `False` | Accept bytes after the last member of `.lz` data, as the `lzip` and `xz` tools do. Off by default, as in liblzma, because a damaged member header would otherwise end the data silently. |

<a id="errors"></a>

## Errors

| Exception | Raised when |
|---|---|
| `BlazingXZError` | base class of the four below |
| `CorruptError` | the data is not valid `.xz`, `.lzma` or `.lz`, or an integrity check failed |
| `TruncatedError` | the data ends before the compressed stream does; also an `EOFError`, as raised by the `lzma` module |
| `UnsupportedError` | the data is valid but uses something this version cannot decode (for example an unknown filter) |
| `MemoryLimitError` | a dictionary needs more memory than `memlimit` allows |

I/O errors are raised as `OSError` (`FileNotFoundError`, `PermissionError`...), with the file
name attached.

No output is ever returned for data that fails its checks: `decompress` raises, and
`decompress_file` removes its partial output. A file object returned by `open` hands out the
decompressed bytes as they come, so the bytes read before an error was found have already
been returned, as with `lzma.open`.

<a id="threads"></a>

## Threads, the GIL and Ctrl+C

The GIL is released while decoding, so other Python threads keep running, and several files
can be decompressed at once from a thread pool:

```python
from concurrent.futures import ThreadPoolExecutor

with ThreadPoolExecutor() as pool:
    sizes = list(pool.map(lambda p: blazing_xz.decompress_file(p, p.removesuffix(".xz")), paths))
```

A long `decompress` or `decompress_file` call can be interrupted with Ctrl+C
(`KeyboardInterrupt`); `decompress_file` then removes its partial output.

<a id="from-lzma"></a>

## Coming from the `lzma` module

| `lzma` | `blazing_xz` |
|---|---|
| `lzma.decompress(data)` | `blazing_xz.decompress(data)` |
| `lzma.open(path, "rt", encoding=...)` | `blazing_xz.open(path, "rt", encoding=...)` |
| `lzma.LZMAFile(path)` | `blazing_xz.BlazingXZFile(path)` |
| `lzma.LZMAError` | `blazing_xz.BlazingXZError` (and its subclasses) |
| `EOFError` on truncated input | `blazing_xz.TruncatedError`, a subclass of `EOFError` |

Differences:

- only decompression is provided;
- `.lz` (lzip) input is also accepted;
- the `format`, `filters` and `memlimit` arguments of `lzma` are replaced by automatic format
  detection and `memlimit` in bytes per thread;
- raw LZMA streams (`lzma.FORMAT_RAW`) are not supported.
