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
