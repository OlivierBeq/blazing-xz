//! Stream header and footer cases adapted from upstream's `test_stream_flags.c`
//! (`test_lzma_stream_header_decode`, `test_lzma_stream_footer_decode`,
//! `test_lzma_stream_flags_compare`), on whole files built here: this crate has no separate
//! stream-flags function, so each case goes through every way a file is read.

use std::io::{Cursor, Read};

use blazing_xz::check::{crc32, crc64_update, CheckKind};
use blazing_xz::par::{decompress_parallel, ParOptions};
use blazing_xz::{decompress_slice, read_layout, Error, Options, Reader, ReaderOptions};

const DATA: &[u8] = b"Hello\nWorld!\n";

fn seal(v: &mut Vec<u8>, from: usize) {
    let crc = crc32(&v[from..]);
    v.extend_from_slice(&crc.to_le_bytes());
}

/// A stream with the given flags in header and footer, and one block of [`DATA`] (stored in
/// an uncompressed LZMA2 chunk) with `check` after it, or no block.
fn stream(flags: [u8; 2], block_check: Option<&[u8]>) -> Vec<u8> {
    let mut f = vec![0xFD, b'7', b'z', b'X', b'Z', 0x00, flags[0], flags[1]];
    seal(&mut f, 6);
    let mut index = vec![0x00];
    if let Some(check) = block_check {
        let at = f.len();
        f.extend_from_slice(&[0x02, 0x00, 0x21, 0x01, 0x00, 0x00, 0x00, 0x00]);
        seal(&mut f, at);
        let payload_at = f.len();
        f.extend_from_slice(&[0x01, 0x00, DATA.len() as u8 - 1]);
        f.extend_from_slice(DATA);
        f.push(0x00);
        let payload = f.len() - payload_at;
        while (f.len() - payload_at) % 4 != 0 {
            f.push(0);
        }
        f.extend_from_slice(check);
        index.extend_from_slice(&[0x01, (12 + payload + check.len()) as u8, DATA.len() as u8]);
    } else {
        index.push(0x00);
    }
    while index.len() % 4 != 0 {
        index.push(0);
    }
    seal(&mut index, 0);
    f.extend_from_slice(&index);
    let mut tail = ((index.len() / 4 - 1) as u32).to_le_bytes().to_vec();
    tail.extend_from_slice(&flags);
    let crc = crc32(&tail);
    f.extend_from_slice(&crc.to_le_bytes());
    f.extend_from_slice(&tail);
    f.extend_from_slice(b"YZ");
    f
}

/// Recomputes the CRC32 of the stream header (`header`) or footer of a single-stream file.
fn fix(f: &mut [u8], header: bool) {
    let n = f.len();
    if header {
        let crc = crc32(&f[6..8]);
        f[8..12].copy_from_slice(&crc.to_le_bytes());
    } else {
        let crc = crc32(&f[n - 8..n - 2]);
        f[n - 12..n - 8].copy_from_slice(&crc.to_le_bytes());
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Class {
    Corrupt,
    Unsupported,
}

fn class(kind: std::io::ErrorKind) -> Class {
    match kind {
        std::io::ErrorKind::InvalidData => Class::Corrupt,
        std::io::ErrorKind::Unsupported => Class::Unsupported,
        other => panic!("unexpected error kind {other:?}"),
    }
}

/// The output on every path, which must all agree, or the error they all give.
fn decode(what: &str, file: &[u8]) -> Result<Vec<u8>, Class> {
    decode_paths(what, file, true)
}

/// As [`decode`]; without `layout`, the walk over the container (which reads no payload and
/// verifies no check) is left out.
fn decode_paths(what: &str, file: &[u8], layout: bool) -> Result<Vec<u8>, Class> {
    let of = |e: Error| class(std::io::Error::from(e).kind());
    let mut results: Vec<(&str, Result<Vec<u8>, Class>)> = Vec::new();
    let mut out = Vec::new();
    results.push(("decompress_slice", decompress_slice(file, &mut out, Options::default()).map(|_| out).map_err(of)));
    let mut out = Vec::new();
    let par = ParOptions { threads: 4, min_task_out: 0, ..ParOptions::default() };
    let r = decompress_parallel(Cursor::new(file), par, &mut |b| {
        out.extend_from_slice(b);
        Ok(())
    });
    results.push(("parallel", r.map(|_| out).map_err(of)));
    for threads in [1, 4] {
        let mut out = Vec::new();
        let r = Reader::new(Cursor::new(file.to_vec()), ReaderOptions { threads, ..ReaderOptions::default() }).read_to_end(&mut out);
        results.push(("Reader", r.map(|_| out).map_err(|e| class(e.kind()))));
    }
    if layout {
        results.push(("read_layout", read_layout(file).map(|_| results[0].1.clone().unwrap_or_default()).map_err(of)));
    }
    for (path, r) in &results {
        assert_eq!(*r, results[0].1, "{what}: {path} differs from decompress_slice");
    }
    results.into_iter().next().expect("paths").1
}

fn sha256(data: &[u8]) -> Vec<u8> {
    let mut h = xz_native::Sha256::new();
    h.update(data);
    h.finalize().to_vec()
}

/// Every check ID is a valid stream flag. Those the format has not defined yet have a known
/// size, so the file can be decoded without verifying the check (as `xz -dcqQ` does).
#[test]
fn every_check_id() {
    let sizes = [0, 4, 4, 4, 8, 8, 8, 16, 16, 16, 32, 32, 32, 64, 64, 64];
    for id in 0..16u8 {
        let size = sizes[id as usize];
        assert_eq!(decode("no block", &stream([0, id], None)), Ok(vec![]), "check ID {id}");

        let (check, defined) = match id {
            0 => (vec![], true),
            1 => (crc32(DATA).to_le_bytes().to_vec(), true),
            4 => (crc64_update(0, DATA).to_le_bytes().to_vec(), true),
            10 => (sha256(DATA), true),
            _ => (vec![0xA5; size], false),
        };
        assert_eq!(check.len(), size);
        let file = stream([0, id], Some(&check));
        assert_eq!(decode("one block", &file), Ok(DATA.to_vec()), "check ID {id}");
        let layout = read_layout(&file[..]).expect("layout");
        let kind = layout.blocks[0].check;
        assert_eq!(kind, CheckKind::from_id(id));
        assert_eq!(kind.size(), size);
        assert_eq!(matches!(kind, CheckKind::Unknown(_)), !defined, "check ID {id}");

        // A defined check is verified; one byte off is an error.
        if defined && size > 0 {
            let mut wrong = check.clone();
            wrong[size - 1] ^= 0x80;
            assert_eq!(decode_paths("wrong check", &stream([0, id], Some(&wrong)), false), Err(Class::Corrupt), "check ID {id}");
        }
    }
}

#[test]
fn stream_header_errors() {
    let good = stream([0, 1], Some(&crc32(DATA).to_le_bytes()));
    assert_eq!(decode("good", &good), Ok(DATA.to_vec()));

    // Any change to the magic bytes (upstream flips a bit of the first).
    for at in 0..6 {
        let mut f = good.clone();
        f[at] ^= 1;
        assert_eq!(decode("magic", &f), Err(Class::Corrupt), "magic byte {at}");
    }
    // Reserved flags, with a CRC32 that matches them, in header and footer alike: a later
    // version of the format.
    for flags in [[1, 1], [0x80, 1], [0, 0xF1], [0, 0x11], [0, 0x81]] {
        assert_eq!(decode("reserved flags", &stream(flags, Some(&crc32(DATA).to_le_bytes()))), Err(Class::Unsupported), "{flags:?}");
        assert_eq!(decode("reserved flags", &stream(flags, None)), Err(Class::Unsupported), "{flags:?}");
    }
    // The same without correcting the CRC32, and the CRC32 itself changed.
    let mut f = good.clone();
    f[6] = 1;
    assert_eq!(decode("flags without CRC", &f), Err(Class::Corrupt));
    for at in 8..12 {
        let mut f = good.clone();
        f[at] ^= 1;
        assert_eq!(decode("header CRC", &f), Err(Class::Corrupt), "byte {at}");
    }
}

#[test]
fn stream_footer_errors() {
    for block in [false, true] {
        let check = crc32(DATA).to_le_bytes();
        let good = stream([0, 1], block.then_some(&check[..]));
        let n = good.len();
        assert!(decode("good", &good).is_ok());

        // The magic bytes (upstream flips a bit of the last).
        for at in [n - 2, n - 1] {
            let mut f = good.clone();
            f[at] ^= 1;
            assert_eq!(decode("footer magic", &f), Err(Class::Corrupt));
        }
        // The CRC32, and the fields it covers without correcting it.
        for at in n - 12..n - 2 {
            let mut f = good.clone();
            f[at] ^= 1;
            assert_eq!(decode("footer field", &f), Err(Class::Corrupt), "byte {at}");
        }
        // Flags that differ from the header's, with a matching CRC32: another check type, and
        // reserved bits (which the header of this file does not have).
        for (at, value) in [(n - 3, 4), (n - 3, 0), (n - 3, 0xF1), (n - 4, 1)] {
            let mut f = good.clone();
            f[at] = value;
            fix(&mut f, false);
            assert_eq!(decode("footer flags", &f), Err(Class::Corrupt), "byte {at} = {value}");
        }
        // A backward size that is not the size of the index: one unit more, one less (which
        // wraps for the smallest index), and the largest.
        let stored = u32::from_le_bytes(good[n - 8..n - 4].try_into().expect("4 bytes"));
        for other in [stored + 1, stored.wrapping_sub(1), u32::MAX] {
            let mut f = good.clone();
            f[n - 8..n - 4].copy_from_slice(&other.to_le_bytes());
            fix(&mut f, false);
            assert_eq!(decode("backward size", &f), Err(Class::Corrupt), "backward size {other}");
        }
    }
}
