//! The decoding half of upstream's `test_compress.sh`: the three files of
//! `create_compress_files.c`, encoded with each of its settings (here by `xz-native`), must
//! come back unchanged under a small memory limit. Also `test_exact_size` of
//! `test_bcj_exact_size.c`.
//!
//! Upstream decodes with a limit of 5 MiB. This crate counts 8 MiB of working room next to
//! the dictionary, so the limit here is the dictionary plus that.

use std::io::{Cursor, Read};

use blazing_xz::pipe::{decompress_src, ReadSrc};
use blazing_xz::{Reader, ReaderOptions};
use xz_native::{BcjKind, Check, EncoderOptions, Filter, LzmaOptions, Mode};

/// "abc\n" 12345 times.
fn abc() -> Vec<u8> {
    b"abc\n".repeat(12345)
}

/// Bytes that do not compress, the same on every system.
fn random() -> Vec<u8> {
    let mut n = 5u32;
    let mut out = Vec::with_capacity(4 * 123_456);
    for _ in 0..123_456 {
        n = n.wrapping_mul(101_771).wrapping_add(71_777);
        out.extend_from_slice(&n.to_le_bytes());
    }
    out
}

/// A paragraph of words, then the same words in pseudo-random order.
fn text() -> Vec<u8> {
    const WORDS: &[&str] = &[
        "Lorem", "ipsum", "dolor", "sit", "amet,", "consectetur", "adipisicing", "elit,", "sed", "do", "eiusmod", "tempor", "incididunt",
        "ut", "labore", "et", "dolore", "magna", "aliqua.", "Ut", "enim", "ad", "minim", "veniam,", "quis", "nostrud", "exercitation",
        "ullamco", "laboris", "nisi", "ut", "aliquip", "ex", "ea", "commodo", "consequat.", "Duis", "aute", "irure", "dolor", "in",
        "reprehenderit", "in", "voluptate", "velit", "esse", "cillum", "dolore", "eu", "fugiat", "nulla", "pariatur.", "Excepteur",
        "sint", "occaecat", "cupidatat", "non", "proident,", "sunt", "in", "culpa", "qui", "officia", "deserunt", "mollit", "anim",
        "id", "est", "laborum.",
    ];
    let mut out = Vec::new();
    let line = |out: &mut Vec<u8>, w: usize, word: &str| {
        out.extend_from_slice(word.as_bytes());
        out.push(b' ');
        if w % 7 == 6 {
            out.push(b'\n');
        }
    };
    for (w, word) in WORDS.iter().enumerate() {
        line(&mut out, w, word);
    }
    let mut n = 29u32;
    for _ in 0..500 {
        out.extend_from_slice(b"\n\n");
        for w in 0..WORDS.len() {
            n = n.wrapping_mul(101_771).wrapping_add(71_777);
            line(&mut out, w, WORDS[n as usize % WORDS.len()]);
        }
    }
    out
}

struct OneByte<R>(R);

impl<R: Read> Read for OneByte<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(1);
        self.0.read(&mut buf[..n])
    }
}

fn check_decode(what: &str, xz: &[u8], data: &[u8], memlimit: u64) {
    for threads in [1, 4] {
        let opts = ReaderOptions { threads, memlimit_bytes: memlimit, ..ReaderOptions::default() };
        let mut out = Vec::new();
        Reader::new(Cursor::new(xz.to_vec()), opts).read_to_end(&mut out).unwrap_or_else(|e| panic!("{what}, {threads} threads: {e}"));
        assert!(out == data, "{what}, {threads} threads: output differs");
    }
}

const ROOM: u64 = 8 << 20;

#[test]
fn files_of_test_compress_sh() {
    let files = [("abc", abc()), ("random", random()), ("text", text())];
    assert_eq!(files[0].1.len(), 49_380);
    assert_eq!(files[1].1.len(), 493_824);

    // xz -1 to -4.
    for preset in 1..=4u32 {
        let opts = EncoderOptions::preset(preset).expect("preset");
        let dict = opts.lzma.dict_size as u64;
        for (name, data) in &files {
            let xz = xz_native::compress_with_options(data, &opts).expect("encode");
            check_decode(&format!("{name} -{preset}"), &xz, data, dict + ROOM);
        }
    }

    // --delta=dist=N and each BCJ filter, before --lzma2=dict=64KiB,nice=32,mode=fast.
    let lzma = LzmaOptions::preset(1).expect("preset").dict_size(64 << 10).nice_len(32).mode(Mode::Fast);
    let mut chains: Vec<(String, Filter)> = [1u16, 4, 256].iter().map(|&d| (format!("delta {d}"), Filter::delta(d).expect("delta"))).collect();
    for kind in [
        BcjKind::X86,
        BcjKind::PowerPc,
        BcjKind::Ia64,
        BcjKind::Arm,
        BcjKind::ArmThumb,
        BcjKind::Arm64,
        BcjKind::Sparc,
        BcjKind::RiscV,
    ] {
        chains.push((format!("{kind:?}"), Filter::bcj(kind)));
    }
    assert_eq!(chains.len(), 11);
    for (chain, filter) in &chains {
        for (name, data) in &files {
            // In one block, and in several so that the filter starts anew in the middle.
            for block_size in [0u64, 100_000] {
                let opts = EncoderOptions::default().lzma(lzma).check(Check::Crc64).filters(vec![*filter]).block_size(block_size);
                let xz = xz_native::compress_with_options(data, &opts).expect("encode");
                let layout = blazing_xz::read_layout(&xz[..]).expect("layout");
                assert!(layout.blocks.iter().all(|b| b.pre_filters.len() == 1 && b.dict_size == 64 << 10), "{chain}");
                check_decode(&format!("{name} {chain} block size {block_size}"), &xz, data, (64 << 10) + ROOM);
            }
        }
    }
}

/// `test_exact_size`: a BCJ filter holds back the bytes of a possibly unfinished instruction;
/// at the end of the block they must come out, with input and output a byte at a time.
#[test]
fn bcj_output_ends_exactly() {
    let data = b"0123456789ABCDE\0";
    let opts = EncoderOptions::preset(0).expect("preset").check(Check::Crc32).filters(vec![Filter::bcj(BcjKind::PowerPc)]);
    let xz = xz_native::compress_with_options(data, &opts).expect("encode");

    let mut out = Vec::new();
    let mut src = ReadSrc::new(OneByte(Cursor::new(&xz)), 0);
    decompress_src(&mut src, u64::MAX, &mut |b| {
        out.extend_from_slice(b);
        Ok(())
    })
    .expect("decode");
    assert_eq!(out, data);

    let mut reader = Reader::new(OneByte(Cursor::new(xz.clone())), ReaderOptions::default());
    let (mut out, mut byte) = (Vec::new(), [0u8; 1]);
    while reader.read(&mut byte).expect("read") == 1 {
        out.push(byte[0]);
    }
    assert_eq!(out, data);

    // Every length around the instruction size, so that the held-back tail takes every size.
    for len in 0..=24 {
        let data: Vec<u8> = (0..len as u8).map(|i| 0x48 ^ i).collect();
        let xz = xz_native::compress_with_options(&data, &opts).expect("encode");
        let mut out = Vec::new();
        Reader::new(OneByte(Cursor::new(xz)), ReaderOptions::default()).read_to_end(&mut out).expect("decode");
        assert_eq!(out, data, "length {len}");
    }
}
