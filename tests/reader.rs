//! `Reader` against `xz-native` and the original bytes: every thread setting, every way of
//! reading, block checks including SHA-256, multi-block and multi-stream files, and errors.

use std::io::{BufRead, Read};

use blazing_xz::{Reader, ReaderOptions};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use xz_native::{Check, EncoderOptions};

/// Numeric text with repeats near and far, and a stretch of incompressible bytes.
fn sample(n: usize, seed: u64) -> Vec<u8> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut v = Vec::with_capacity(n + 64);
    while v.len() < n {
        match rng.random_range(0..10) {
            0 if v.len() > 4096 => {
                let back = rng.random_range(1..v.len().min(3 << 20));
                let len = rng.random_range(4..200);
                for _ in 0..len {
                    v.push(v[v.len() - back]);
                }
            }
            1 => {
                let len = rng.random_range(1..3000);
                v.extend((0..len).map(|_| rng.random::<u8>()));
            }
            _ => v.extend_from_slice(format!("{},{:.4}\n", rng.random_range(0..100000), rng.random::<f32>()).as_bytes()),
        }
    }
    v.truncate(n);
    v
}

fn xz(data: &[u8], f: impl FnOnce(EncoderOptions) -> EncoderOptions) -> Vec<u8> {
    xz_native::compress_with_options(data, &f(EncoderOptions::preset(1).unwrap())).unwrap()
}

fn opts(threads: usize) -> ReaderOptions {
    ReaderOptions { threads, ..ReaderOptions::default() }
}

fn read_all(file: &[u8], threads: usize) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    Reader::new(std::io::Cursor::new(file.to_vec()), opts(threads)).read_to_end(&mut out)?;
    Ok(out)
}

#[test]
fn every_thread_setting_and_way_of_reading_gives_the_same_bytes() {
    let data = sample(9 << 20, 1);
    let files = [
        ("one block", xz(&data, |o| o)),
        ("crc32", xz(&data, |o| o.check(Check::Crc32))),
        ("no check", xz(&data, |o| o.check(Check::None))),
        ("sha256", xz(&data, |o| o.check(Check::Sha256))),
        ("blocks of 1 MiB", xz(&data, |o| o.block_size(1 << 20))),
        ("multithreaded encoder", xz(&data, |o| o.block_size(1 << 20).threads(3))),
        ("multithreaded, sha256", xz(&data, |o| o.block_size(700_000).threads(2).check(Check::Sha256))),
        ("two streams and padding", {
            let mut f = xz(&data[..3 << 20], |o| o);
            f.extend_from_slice(&[0; 8]);
            f.extend_from_slice(&xz(&data[3 << 20..], |o| o.block_size(2 << 20).check(Check::Sha256)));
            f.extend_from_slice(&[0; 4]);
            f
        }),
        ("empty", xz(&[], |o| o)),
    ];
    let mut rng = StdRng::seed_from_u64(7);
    for (name, file) in &files {
        let want: &[u8] = if *name == "empty" { &[] } else { &data };
        assert_eq!(xz_native::decompress(file).unwrap(), want, "{name}: xz-native disagrees with the input");
        for threads in [1, 2, 5, 0] {
            assert!(read_all(file, threads).unwrap() == want, "{name}, {threads} threads, read_to_end");

            // Reads of random sizes, including empty ones.
            let mut r = Reader::new(std::io::Cursor::new(file.clone()), opts(threads));
            let mut got = Vec::new();
            let mut buf = vec![0u8; 300_000];
            loop {
                let want_n = if rng.random_range(0..20) == 0 { 0 } else { rng.random_range(1..buf.len()) };
                let n = r.read(&mut buf[..want_n]).unwrap();
                got.extend_from_slice(&buf[..n]);
                if n == 0 && want_n != 0 {
                    break;
                }
            }
            assert!(got == want, "{name}, {threads} threads, random reads");
            assert_eq!(r.read(&mut buf).unwrap(), 0, "{name}: read after the end");

            // Through `BufRead`, consuming part of what is offered.
            let mut r = Reader::new(std::io::Cursor::new(file.clone()), opts(threads));
            let mut got = Vec::new();
            loop {
                let b = r.fill_buf().unwrap();
                if b.is_empty() {
                    break;
                }
                let n = rng.random_range(1..=b.len());
                got.extend_from_slice(&b[..n]);
                r.consume(n);
            }
            assert!(got == want, "{name}, {threads} threads, BufRead");
        }
    }
}

#[test]
fn open_counts_the_compressed_bytes() {
    let data = sample(3 << 20, 2);
    let file = xz(&data, |o| o.block_size(1 << 20));
    let path = std::env::temp_dir().join(format!("bxz-reader-test-{}.xz", std::process::id()));
    std::fs::write(&path, &file).unwrap();
    for threads in [1, 3] {
        let mut r = Reader::open(&path, opts(threads)).unwrap();
        let count = r.compressed_bytes_read();
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert!(out == data);
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), file.len() as u64);
    }
    std::fs::remove_file(&path).unwrap();
    assert!(Reader::open(&path, opts(1)).is_err(), "a missing file fails at open");
}

#[test]
fn dropping_a_reader_early_stops_its_threads() {
    let data = sample(24 << 20, 3);
    let file = xz(&data, |o| o.block_size(2 << 20));
    for threads in [1, 4] {
        for take in [0usize, 1, 100_000, 5 << 20] {
            let mut r = Reader::new(std::io::Cursor::new(file.clone()), opts(threads));
            let mut buf = vec![0u8; take];
            r.read_exact(&mut buf).unwrap();
            assert!(buf == data[..take]);
            drop(r); // must return: joins the decode thread
        }
    }
}

#[test]
fn bad_input_is_an_error_of_the_right_kind() {
    use std::io::ErrorKind::*;
    let data = sample(2 << 20, 4);
    let kind = |file: &[u8], threads: usize| read_all(file, threads).map(|v| v.len()).map_err(|e| e.kind());
    for threads in [1, 3] {
        assert_eq!(kind(&[], threads), Err(UnexpectedEof), "empty file");
        assert_eq!(kind(&[0xFD, b'7', b'z'], threads), Err(UnexpectedEof), "three bytes of magic");
        assert_eq!(kind(b"this is not a compressed file at all", threads), Err(InvalidData), "garbage");

        for check in [Check::Crc32, Check::Crc64, Check::Sha256] {
            let good = xz(&data, |o| o.check(check).block_size(1 << 20));
            assert_eq!(kind(&good, threads), Ok(data.len()));
            assert_eq!(kind(&good[..good.len() / 2], threads), Err(UnexpectedEof), "{check:?}: truncated");
            assert_eq!(kind(&good[..good.len() - 3], threads), Err(UnexpectedEof), "{check:?}: truncated footer");

            // A flipped bit in a stored check value: the data decode, the check must not pass.
            // The last block's check ends where the index begins; find it from the footer.
            let backward = u32::from_le_bytes(good[good.len() - 8..good.len() - 4].try_into().unwrap());
            let index_start = good.len() - 12 - (backward as usize + 1) * 4;
            let mut bad = good.clone();
            bad[index_start - 1] ^= 0x40;
            assert_eq!(kind(&bad, threads), Err(InvalidData), "{check:?}: wrong stored check");

            // A flipped bit in the payload.
            let mut bad = good.clone();
            bad[good.len() / 3] ^= 0x04;
            assert_eq!(kind(&bad, threads), Err(InvalidData), "{check:?}: flipped payload bit");
        }

        // A dictionary over the limit.
        let big = xz(&data[..1000], |mut o| {
            o.lzma.dict_size = 256 << 20;
            o
        });
        let mut out = Vec::new();
        let limited = ReaderOptions { threads, memlimit_bytes: 64 << 20, ..ReaderOptions::default() };
        let err = Reader::new(std::io::Cursor::new(big), limited).read_to_end(&mut out).unwrap_err();
        assert_eq!(err.kind(), OutOfMemory);
    }
}

#[test]
fn an_error_comes_after_the_bytes_before_it() {
    // Three blocks, the last one damaged: the first two arrive intact, then the error, and
    // after the error `read` reports the end.
    let data = sample(3 << 20, 5);
    let good = xz(&data, |o| o.block_size(1 << 20));
    let mut bad = good.clone();
    let at = good.len() * 5 / 6;
    bad[at] ^= 0x10;
    for threads in [1, 4] {
        let mut r = Reader::new(std::io::Cursor::new(bad.clone()), opts(threads));
        let mut got = Vec::new();
        let err = r.read_to_end(&mut got).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(got.len() >= 2 << 20, "{threads} threads: only {} bytes before the error", got.len());
        assert!(got == data[..got.len()], "{threads} threads: bytes before the error differ");
        assert_eq!(r.read(&mut [0u8; 16]).unwrap(), 0);
    }
}

#[test]
fn filtered_files_decode_like_plain_ones() {
    use xz_native::{BcjKind, Filter};
    // Machine code, so that the x86 filter has something to convert, then numeric text.
    let mut data = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    data.truncate(3 << 20);
    data.extend_from_slice(&sample(3 << 20, 6));
    let x86 = || Filter::bcj_with_start_offset(BcjKind::X86, 0).unwrap();
    let arm64 = || Filter::bcj_with_start_offset(BcjKind::Arm64, 0x1000).unwrap();
    let chains: [(&str, Vec<Filter>); 5] = [
        ("delta 1", vec![Filter::delta(1).unwrap()]),
        ("delta 200", vec![Filter::delta(200).unwrap()]),
        ("x86", vec![x86()]),
        ("x86 then delta", vec![x86(), Filter::delta(4).unwrap()]),
        ("delta, arm64, x86", vec![Filter::delta(2).unwrap(), arm64(), x86()]),
    ];
    for (name, chain) in &chains {
        for (check, block_size, enc_threads) in
            [(Check::Crc64, 0u64, 1usize), (Check::Sha256, 1 << 20, 1), (Check::Crc32, 900_000, 3), (Check::None, 0, 1)]
        {
            let file = xz(&data, |o| o.filters(chain.clone()).check(check).block_size(block_size).threads(enc_threads));
            assert!(xz_native::decompress(&file).unwrap() == data, "{name}: xz-native disagrees with the input");
            for threads in [1, 4] {
                let got = read_all(&file, threads).unwrap();
                assert!(got == data, "{name}, {check:?}, blocks of {block_size}, {threads} threads");
            }
            // The check is of the filtered output: a wrong stored value must be noticed.
            if check != Check::None {
                let backward = u32::from_le_bytes(file[file.len() - 8..file.len() - 4].try_into().unwrap());
                let index_start = file.len() - 12 - (backward as usize + 1) * 4;
                let mut bad = file.clone();
                bad[index_start - 1] ^= 1;
                for threads in [1, 4] {
                    let err = read_all(&bad, threads).unwrap_err();
                    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{name}, {check:?}, {threads} threads");
                }
            }
        }
    }
    // The slice and file entry points go through the same pipeline.
    let file = xz(&data, |o| o.filters(vec![x86(), Filter::delta(1).unwrap()]));
    let mut out = Vec::new();
    blazing_xz::decompress_slice(&file, &mut out, blazing_xz::Options::default()).unwrap();
    assert!(out == data);
}

#[test]
fn legacy_formats_are_detected_and_decoded() {
    use blazing_xz::reader::{detect_format, Format};
    let data = sample(5 << 20, 8);
    // `.lzma` from the xz-native encoder.
    let mut lzma = Vec::new();
    {
        use std::io::Write;
        let mut w = xz_native::LzmaWriter::new(&mut lzma, 3).unwrap();
        w.write_all(&data).unwrap();
        w.finish().unwrap();
    }
    assert_eq!(detect_format(&lzma), Some(Format::Lzma));
    assert_eq!(detect_format(&xz(&data[..10], |o| o)), Some(Format::Xz));
    assert_eq!(detect_format(b"LZIP\x01\x0c and more"), Some(Format::Lzip));
    assert_eq!(detect_format(b"plain text, not compressed"), None);
    for threads in [1, 4] {
        assert!(read_all(&lzma, threads).unwrap() == data, ".lzma, {threads} threads");
        let err = read_all(&lzma[..lzma.len() / 2], threads).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof, "truncated .lzma");
    }
    assert!(xz_native::decompress_auto(&lzma).unwrap() == data);
}
