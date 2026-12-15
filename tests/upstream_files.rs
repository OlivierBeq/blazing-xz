//! The sample files of XZ Utils (`tests/xz-files`, copied from upstream's `tests/files`; see
//! `ORIGIN` and `README` there) through every decoding path of this crate.
//!
//! Adapted from upstream's `test_files.sh` (good files decode, bad and unsupported ones
//! fail), `decode_byte_by_byte.c` (the same with input and output one byte at a time),
//! `test_stream_buffer_decode.c`, `test_memlimit.c`, `test_alone_decoder.c`, the file cases of
//! `test_lzip_decoder.c`, `test_lzma_get_check` of `test_check.c` and `test_empty_block` of
//! `test_bcj_exact_size.c`. Upstream only looks at the exit status; here the output of good
//! files is also compared with pinned sizes and CRC32s (taken from `xz -dc`) and with
//! `xz-native`, and the kind of error of every bad file is pinned.

use std::io::{Cursor, Read};
use std::path::PathBuf;

use blazing_xz::check::{crc32, CheckKind};
use blazing_xz::par::{decompress_parallel, ParOptions};
use blazing_xz::pipe::{decompress_src, ReadSrc};
use blazing_xz::{decompress, decompress_slice, read_layout, Error, Options, Reader, ReaderOptions};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/xz-files")
}

fn load(name: &str) -> Vec<u8> {
    std::fs::read(dir().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Yields one byte per call.
struct OneByte<R>(R);

impl<R: Read> Read for OneByte<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(1);
        self.0.read(&mut buf[..n])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// liblzma's `LZMA_DATA_ERROR` and `LZMA_FORMAT_ERROR`.
    Corrupt,
    /// liblzma's `LZMA_BUF_ERROR` at the end of the input.
    Truncated,
    /// liblzma's `LZMA_OPTIONS_ERROR`.
    Unsupported,
    /// liblzma's `LZMA_MEMLIMIT_ERROR`.
    Memory,
}
use Class::{Corrupt, Memory, Truncated, Unsupported};

fn class_of_kind(kind: std::io::ErrorKind) -> Class {
    match kind {
        std::io::ErrorKind::InvalidData => Corrupt,
        std::io::ErrorKind::UnexpectedEof => Truncated,
        std::io::ErrorKind::Unsupported => Unsupported,
        std::io::ErrorKind::OutOfMemory => Memory,
        other => panic!("unexpected error kind {other:?}"),
    }
}

fn class(e: Error) -> Class {
    class_of_kind(std::io::Error::from(e).kind())
}

/// What a path delivered, and how it ended.
type Outcome = (Vec<u8>, Result<(), Class>);

#[derive(Clone, Copy)]
struct Settings {
    memlimit: u64,
    lzip_trailing_data: bool,
}

const DEFAULT: Settings = Settings { memlimit: u64::MAX, lzip_trailing_data: false };

/// The file through every path, named. The `.xz`-only paths are left out for other formats.
fn outcomes(file: &[u8], s: Settings) -> Vec<(&'static str, Outcome)> {
    let opts = Options { memlimit_bytes: s.memlimit, lzip_trailing_data: s.lzip_trailing_data };
    let mut all = Vec::new();

    let mut out = Vec::new();
    let r = decompress_slice(file, &mut out, opts).map(drop).map_err(class);
    all.push(("decompress_slice", (out, r)));

    let mut out = Vec::new();
    let r = decompress(file, &mut out, opts).map(drop).map_err(class);
    all.push(("decompress", (out, r)));

    // The whole output at once: nothing is delivered when the decode fails.
    let whole = |r: blazing_xz::Result<Vec<u8>>| match r {
        Ok(out) => (out, Ok(())),
        Err(e) => (Vec::new(), Err(class(e))),
    };
    all.push(("decompress_to_vec", whole(blazing_xz::decompress_to_vec(file, opts))));

    if blazing_xz::lzma1::detect(file).is_none() {
        // As `decode_byte_by_byte`: the input arrives one byte at a time.
        let mut out = Vec::new();
        let mut src = ReadSrc::new(OneByte(Cursor::new(file)), 0);
        let r = decompress_src(&mut src, s.memlimit, &mut |b| {
            out.extend_from_slice(b);
            Ok(())
        });
        all.push(("decompress_src by byte", (out, r.map(drop).map_err(class))));

        for (name, threads) in [("parallel 1", 1), ("parallel 4", 4)] {
            let mut out = Vec::new();
            let par = ParOptions { threads, memlimit_bytes: s.memlimit, min_task_out: 0, ..ParOptions::default() };
            let r = decompress_parallel(OneByte(Cursor::new(file)), par, &mut |b| {
                out.extend_from_slice(b);
                Ok(())
            });
            all.push((name, (out, r.map(drop).map_err(class))));
        }
    }

    for (name, threads) in [("Reader 1", 1), ("Reader 4", 4)] {
        let ro = ReaderOptions { threads, memlimit_bytes: s.memlimit, lzip_trailing_data: s.lzip_trailing_data };
        let mut reader = Reader::new(OneByte(Cursor::new(file.to_vec())), ro);
        let mut out = Vec::new();
        let mut byte = [0u8; 1];
        let r = loop {
            match reader.read(&mut byte) {
                Ok(0) => break Ok(()),
                Ok(_) => out.push(byte[0]),
                Err(e) => break Err(class_of_kind(e.kind())),
            }
        };
        all.push((name, (out, r)));
    }
    all
}

/// The output of a file that every path must decode, the same on all of them.
fn decode_everywhere(name: &str, file: &[u8], s: Settings) -> Vec<u8> {
    let all = outcomes(file, s);
    for (path, (out, r)) in &all {
        assert_eq!(*r, Ok(()), "{name}: {path}");
        assert!(*out == all[0].1 .0, "{name}: {path} gives different bytes");
    }
    all.into_iter().next().expect("paths").1 .0
}

/// Every path must fail with `want`. Returns the bytes `decompress_slice` delivered before
/// the error (a `Reader` holds back up to a buffer of them, the parallel decoder a task).
fn fail_everywhere(name: &str, file: &[u8], s: Settings, want: Class) -> Vec<u8> {
    let all = outcomes(file, s);
    for (path, (out, r)) in &all {
        assert_eq!(*r, Err(want), "{name}: {path}");
        assert!(all[0].1 .0.starts_with(out), "{name}: {path} delivered bytes that decompress_slice did not");
    }
    all.into_iter().next().expect("paths").1 .0
}

const HELLO: &[u8] = b"Hello\nWorld!\n";

/// `(file, output length, CRC32 of the output)`, from `xz -dc` (XZ Utils 5.4.5).
const GOOD: &[(&str, usize, u32)] = &[
    ("good-0-empty.xz", 0, 0x00000000),
    ("good-0cat-empty.xz", 0, 0x00000000),
    ("good-0catpad-empty.xz", 0, 0x00000000),
    ("good-0pad-empty.xz", 0, 0x00000000),
    ("good-1-3delta-lzma2.xz", 457, 0xDB4847FB),
    ("good-1-arm64-lzma2-1.xz", 8576, 0xD4E17CA0),
    ("good-1-arm64-lzma2-2.xz", 8576, 0xD4E17CA0),
    ("good-1-block_header-1.xz", 13, 0x15A2A343),
    ("good-1-block_header-2.xz", 13, 0x15A2A343),
    ("good-1-block_header-3.xz", 13, 0x15A2A343),
    ("good-1-check-crc32.xz", 13, 0x15A2A343),
    ("good-1-check-crc64.xz", 13, 0x15A2A343),
    ("good-1-check-none.xz", 13, 0x15A2A343),
    ("good-1-check-sha256.xz", 13, 0x15A2A343),
    ("good-1-delta-lzma2.tiff.xz", 929138, 0xF7C66EB5),
    ("good-1-empty-bcj-lzma2.xz", 0, 0x00000000),
    ("good-1-lzma2-1.xz", 457, 0xDB4847FB),
    ("good-1-lzma2-2.xz", 457, 0xDB4847FB),
    ("good-1-lzma2-3.xz", 457, 0xDB4847FB),
    ("good-1-lzma2-4.xz", 457, 0xDB4847FB),
    ("good-1-lzma2-5.xz", 0, 0x00000000),
    ("good-1-v0.lz", 13, 0x15A2A343),
    ("good-1-v1.lz", 13, 0x15A2A343),
    ("good-2-lzma2.xz", 13, 0x15A2A343),
    ("good-2-v0-v1.lz", 13, 0x15A2A343),
    ("good-2-v1-v0.lz", 13, 0x15A2A343),
    ("good-2-v1-v1.lz", 13, 0x15A2A343),
    ("good-known_size-with_eopm.lzma", 13, 0x15A2A343),
    ("good-known_size-without_eopm.lzma", 13, 0x15A2A343),
    ("good-unknown_size-with_eopm.lzma", 13, 0x15A2A343),
];

/// Good for the `xz` tool, which ignores what follows the last lzip member; an error here
/// unless `lzip_trailing_data` is set (liblzma's own auto decoder refuses them as well).
const GOOD_WITH_TRAILING_DATA: &[&str] = &["good-1-v0-trailing-1.lz", "good-1-v1-trailing-1.lz", "good-1-v1-trailing-2.lz"];

/// Files whose headers ask for something the format does not define.
const UNSUPPORTED: &[&str] = &[
    "unsupported-1-v234.lz",
    // Non-zero header padding, where a later format version could put a field.
    "unsupported-block_header.xz",
    "unsupported-filter_flags-1.xz",
    "unsupported-filter_flags-2.xz",
    "unsupported-filter_flags-3.xz",
];

/// A reserved check type: decoded without verifying the check, as `xz -dcqQ` does.
const UNSUPPORTED_CHECK: &str = "unsupported-check.xz";

/// `(file, kind of error)`. liblzma's `LZMA_OPTIONS_ERROR` is `Unsupported` here only where
/// noted; the other files are `LZMA_DATA_ERROR`, `LZMA_FORMAT_ERROR` or `LZMA_BUF_ERROR`.
const BAD: &[(&str, Class)] = &[
    ("bad-0-backward_size.xz", Corrupt),
    ("bad-0-empty-truncated.xz", Truncated),
    ("bad-0-footer_magic.xz", Corrupt),
    ("bad-0-header_magic.xz", Corrupt),
    ("bad-0-index-1.xz", Corrupt),
    ("bad-0-nonempty_index.xz", Corrupt),
    ("bad-0cat-alone.xz", Corrupt),
    ("bad-0cat-header_magic.xz", Corrupt),
    ("bad-0catpad-empty.xz", Corrupt),
    ("bad-0pad-empty.xz", Corrupt),
    ("bad-1-block_header-1.xz", Corrupt),
    ("bad-1-block_header-2.xz", Corrupt),
    ("bad-1-block_header-3.xz", Corrupt),
    ("bad-1-block_header-4.xz", Corrupt),
    ("bad-1-block_header-5.xz", Corrupt),
    ("bad-1-block_header-6.xz", Corrupt),
    ("bad-1-check-crc32-2.xz", Corrupt),
    ("bad-1-check-crc32.xz", Corrupt),
    ("bad-1-check-crc64.xz", Corrupt),
    ("bad-1-check-sha256.xz", Corrupt),
    ("bad-1-index-huge-uncomp.xz", Corrupt),
    ("bad-1-lzma2-1.xz", Corrupt),
    ("bad-1-lzma2-10.xz", Truncated),
    ("bad-1-lzma2-11.xz", Corrupt),
    ("bad-1-lzma2-2.xz", Corrupt),
    ("bad-1-lzma2-3.xz", Corrupt),
    ("bad-1-lzma2-4.xz", Corrupt),
    ("bad-1-lzma2-5.xz", Corrupt),
    ("bad-1-lzma2-6.xz", Corrupt),
    ("bad-1-lzma2-7.xz", Corrupt),
    ("bad-1-lzma2-8.xz", Corrupt),
    ("bad-1-lzma2-9.xz", Truncated),
    ("bad-1-powerpc-1.xz", Corrupt),
    ("bad-1-stream_flags-1.xz", Corrupt),
    ("bad-1-stream_flags-2.xz", Corrupt),
    ("bad-1-stream_flags-3.xz", Corrupt),
    ("bad-1-v0-uncomp-size.lz", Corrupt),
    ("bad-1-v1-crc32.lz", Corrupt),
    ("bad-1-v1-dict-1.lz", Corrupt),
    ("bad-1-v1-dict-2.lz", Corrupt),
    ("bad-1-v1-magic-1.lz", Corrupt),
    ("bad-1-v1-magic-2.lz", Corrupt),
    ("bad-1-v1-member-size.lz", Corrupt),
    ("bad-1-v1-trailing-magic.lz", Truncated),
    ("bad-1-v1-uncomp-size.lz", Corrupt),
    ("bad-1-vli-1.xz", Corrupt),
    ("bad-1-vli-2.xz", Corrupt),
    ("bad-2-compressed_data_padding.xz", Corrupt),
    ("bad-2-index-1.xz", Corrupt),
    ("bad-2-index-2.xz", Corrupt),
    ("bad-2-index-3.xz", Corrupt),
    ("bad-2-index-4.xz", Corrupt),
    ("bad-2-index-5.xz", Corrupt),
    ("bad-3-index-uncomp-overflow.xz", Corrupt),
    ("bad-too_big_size-with_eopm.lzma", Corrupt),
    ("bad-too_small_size-without_eopm-1.lzma", Corrupt),
    ("bad-too_small_size-without_eopm-2.lzma", Corrupt),
    ("bad-too_small_size-without_eopm-3.lzma", Corrupt),
    ("bad-unknown_size-without_eopm.lzma", Truncated),
];

#[test]
fn every_sample_file_is_classified() {
    let mut names: Vec<String> = std::fs::read_dir(dir())
        .expect("tests/xz-files")
        .map(|e| e.expect("entry").file_name().into_string().expect("name"))
        .filter(|n| n != "README" && n != "ORIGIN")
        .collect();
    names.sort();
    let mut known: Vec<String> = GOOD
        .iter()
        .map(|g| g.0)
        .chain(GOOD_WITH_TRAILING_DATA.iter().copied())
        .chain(UNSUPPORTED.iter().copied())
        .chain([UNSUPPORTED_CHECK])
        .chain(BAD.iter().map(|b| b.0))
        .map(String::from)
        .collect();
    known.sort();
    assert_eq!(names, known);
    // The tables agree with the names upstream gave the files.
    assert!(GOOD.iter().all(|g| g.0.starts_with("good-")));
    assert!(BAD.iter().all(|b| b.0.starts_with("bad-")));
}

#[test]
fn good_files_decode_on_every_path() {
    for &(name, len, crc) in GOOD {
        let file = load(name);
        let out = decode_everywhere(name, &file, DEFAULT);
        assert_eq!(out.len(), len, "{name}");
        assert_eq!(crc32(&out), crc, "{name}");
        if len == 13 {
            assert_eq!(out, HELLO, "{name}");
        }
        let mut native = Vec::new();
        xz_native::AutoReader::new(Cursor::new(&file)).read_to_end(&mut native).unwrap_or_else(|e| panic!("{name}: xz-native: {e}"));
        assert!(native == out, "{name}: differs from xz-native");
        if name.ends_with(".xz") {
            let layout = read_layout(&file[..]).unwrap_or_else(|e| panic!("{name}: layout: {e}"));
            assert_eq!(layout.uncompressed_size(), len as u64, "{name}");
        }
    }
}

#[test]
fn bad_files_fail_on_every_path() {
    for &(name, want) in BAD {
        let file = load(name);
        fail_everywhere(name, &file, DEFAULT, want);
        // Neither does the other decoder accept them.
        let mut native = Vec::new();
        assert!(xz_native::AutoReader::new(Cursor::new(&file)).read_to_end(&mut native).is_err(), "{name}: xz-native accepts it");
        // The walk over the container reads no payload and verifies no check, so it cannot
        // refuse every bad file; it must refuse those whose container is wrong.
        let container = ["index", "stream_flags", "backward_size", "magic", "block_header", "vli", "padding", "pad-", "cat"];
        if name.ends_with(".xz") && container.iter().any(|c| name.contains(c)) {
            assert!(read_layout(&file[..]).is_err(), "{name}: read_layout accepts it");
        }
    }
}

#[test]
fn unsupported_files_fail_as_unsupported() {
    for &name in UNSUPPORTED {
        fail_everywhere(name, &load(name), DEFAULT, Unsupported);
    }
}

/// `test_lzma_get_check` and the `unsupported-check.xz` cases of `test_files.sh`.
#[test]
fn check_types_are_reported_and_a_reserved_one_is_skipped() {
    for (name, kind) in [
        ("good-1-check-none.xz", CheckKind::None),
        ("good-1-check-crc32.xz", CheckKind::Crc32),
        ("good-1-check-crc64.xz", CheckKind::Crc64),
        ("good-1-check-sha256.xz", CheckKind::Sha256),
    ] {
        let layout = read_layout(&load(name)[..]).expect("layout");
        assert_eq!(layout.blocks.len(), 1, "{name}");
        assert_eq!(layout.blocks[0].check, kind, "{name}");
    }
    let file = load(UNSUPPORTED_CHECK);
    assert_eq!(decode_everywhere(UNSUPPORTED_CHECK, &file, DEFAULT), HELLO);
    let layout = read_layout(&file[..]).expect("layout");
    assert!(matches!(layout.blocks[0].check, CheckKind::Unknown(_)), "{:?}", layout.blocks[0].check);
}

/// `test_v0_trailing` and `test_v1_trailing`, and the reason the three files are "good" in
/// `test_files.sh`.
#[test]
fn data_after_the_last_lzip_member() {
    let allow = Settings { lzip_trailing_data: true, ..DEFAULT };
    for &name in GOOD_WITH_TRAILING_DATA {
        let file = load(name);
        // By default an error, after the member itself was delivered.
        assert_eq!(fail_everywhere(name, &file, DEFAULT, Corrupt), HELLO, "{name}");
        assert_eq!(decode_everywhere(name, &file, allow), HELLO, "{name}");
    }
    // The option changes nothing for files without such data, nor does it excuse a member
    // that starts with the whole magic and then ends.
    for &(name, ..) in GOOD.iter().filter(|g| g.0.ends_with(".lz")) {
        assert_eq!(decode_everywhere(name, &load(name), allow), HELLO, "{name}");
    }
    for &(name, want) in BAD.iter().filter(|b| b.0.ends_with(".lz")) {
        fail_everywhere(name, &load(name), allow, want);
    }
    fail_everywhere("unsupported-1-v234.lz", &load("unsupported-1-v234.lz"), allow, Unsupported);
}

/// `test_memlimit.c`, `test_invalid_memlimit` of `test_lzip_decoder.c` and
/// `test_reuse_after_failure` of `test_alone_decoder.c`. Upstream's limit that is too low,
/// 1234 bytes, is too low here as well. Its limits that are high enough (1 and 2 MiB) are
/// not, because this crate counts working room next to the dictionary: 8 MiB for `.xz`,
/// 1 MiB for the legacy formats.
#[test]
fn memory_limit() {
    for (name, enough) in
        [("good-1-check-crc32.xz", 9u64 << 20), ("good-unknown_size-with_eopm.lzma", 2 << 20), ("good-1-v1.lz", 2 << 20)]
    {
        let file = load(name);
        for low in [1u64, 100, 1234] {
            let out = fail_everywhere(name, &file, Settings { memlimit: low, ..DEFAULT }, Memory);
            assert!(out.is_empty(), "{name}: output under a limit of {low}");
        }
        assert_eq!(decode_everywhere(name, &file, Settings { memlimit: enough, ..DEFAULT }), HELLO, "{name}");
    }
    // The `.lzma` file with its dictionary size changed from 4 KiB to 8 MiB: refused under
    // 1 MiB, and the unchanged file decodes afterwards.
    let good = load("good-unknown_size-with_eopm.lzma");
    let mut big = good.clone();
    assert_eq!(big[1..5], [0x00, 0x10, 0x00, 0x00]);
    big[2] = 0x00;
    big[3] = 0x80;
    fail_everywhere("8 MiB dictionary", &big, Settings { memlimit: 1 << 20, ..DEFAULT }, Memory);
    assert_eq!(decode_everywhere("8 MiB dictionary, no limit", &big, DEFAULT), HELLO);
    assert_eq!(decode_everywhere("4 KiB dictionary", &good, Settings { memlimit: 2 << 20, ..DEFAULT }), HELLO);
}

/// `test_stream_buffer_decode.c`: the file whole, and one byte short.
#[test]
fn a_file_one_byte_short_is_truncated() {
    let file = load("good-1-check-crc32.xz");
    assert_eq!(decode_everywhere("whole", &file, DEFAULT), HELLO);
    fail_everywhere("one byte short", &file[..file.len() - 1], DEFAULT, Truncated);
}
