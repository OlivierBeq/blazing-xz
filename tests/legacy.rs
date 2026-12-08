//! Differential tests of the legacy formats (`.lzma`, `.lz`): the output, and the kind of
//! error, must equal `xz-native`'s `AutoReader` for files made with `xz-native`'s encoder
//! (lzip members are assembled by hand around a raw LZMA1 stream).
//!
//! A debug build runs the same tests on smaller data.

use std::io::{BufReader, Read};

use blazing_xz::lzma1::{decompress_legacy, detect, Legacy};
use blazing_xz::pipe::{ReadSrc, SliceSrc, Src};
use blazing_xz::Error;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use xz_native::{compress_lzma_with_options, compress_raw, LzmaOptions, RawMethod, RawOptions};

/// Unoptimised builds decode (and encode) some 50 times slower.
const DEBUG: bool = cfg!(debug_assertions);
/// Scales a data size for the build.
fn scaled(n: usize) -> usize {
    if DEBUG {
        n / 8
    } else {
        n
    }
}

/// How a decode failed, in terms both decoders have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Truncated,
    Bad,
    MemLimit,
}

fn class(e: &Error) -> Class {
    match e {
        Error::Truncated => Class::Truncated,
        Error::MemLimit { .. } => Class::MemLimit,
        Error::Corrupt(_) | Error::Unsupported(_) => Class::Bad,
        Error::Io(e) => panic!("unexpected I/O error {e}"),
    }
}

/// A source that hands out as little as it may: `max(n, k)` bytes per `fill(n)`.
struct Drip<'a> {
    data: &'a [u8],
    k: usize,
}

impl Src for Drip<'_> {
    fn fill(&mut self, n: usize) -> blazing_xz::Result<&[u8]> {
        Ok(&self.data[..self.data.len().min(n.max(self.k))])
    }
    fn consume(&mut self, n: usize) {
        self.data = &self.data[n..];
    }
}

/// A reader that returns between 1 and `max` bytes per call.
struct Stutter<'a> {
    data: &'a [u8],
    max: usize,
    seed: u32,
}

impl Read for Stutter<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let n = (1 + (self.seed >> 8) as usize % self.max).min(buf.len()).min(self.data.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

fn run<S: Src>(src: &mut S, kind: Legacy, memlimit: u64) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    let n = decompress_legacy(src, kind, memlimit, &mut |piece| {
        assert!(!piece.is_empty() && piece.len() <= 1 << 20, "piece of {} bytes", piece.len());
        out.extend_from_slice(piece);
        Ok(())
    })?;
    assert_eq!(n, out.len() as u64, "returned size");
    Ok(out)
}

/// Our decoder on a slice.
fn ours(input: &[u8], kind: Legacy) -> Result<Vec<u8>, Class> {
    run(&mut SliceSrc(input), kind, u64::MAX).map_err(|e| class(&e))
}

/// Our decoder through every input path, which must all agree: the slice in place, a source
/// that gives the fewest bytes allowed, one that gives a little more, and `ReadSrc` over a
/// reader that returns a few bytes at a time.
fn ours_all(input: &[u8], kind: Legacy) -> Result<Vec<u8>, Class> {
    let want = ours(input, kind);
    for k in [1, 4161, 5000] {
        let got = run(&mut Drip { data: input, k }, kind, u64::MAX).map_err(|e| class(&e));
        assert!(got == want, "drip {k}: {:?} against {:?} from the slice", got.as_ref().map(Vec::len), want.as_ref().map(Vec::len));
    }
    for max in [1, 700, 70_000] {
        if max == 1 && input.len() > 300_000 {
            continue;
        }
        let mut src = ReadSrc::new(Stutter { data: input, max, seed: 5 }, 1);
        let got = run(&mut src, kind, u64::MAX).map_err(|e| class(&e));
        assert!(got == want, "reader {max}: {:?} against {:?} from the slice", got.as_ref().map(Vec::len), want.as_ref().map(Vec::len));
    }
    want
}

/// `xz-native`'s `AutoReader` (which detects the format) over a small `BufReader`.
fn oracle(input: &[u8]) -> Result<Vec<u8>, Class> {
    let mut out = Vec::new();
    let mut r = xz_native::AutoReader::new(BufReader::with_capacity(3001, input));
    match r.read_to_end(&mut out) {
        Ok(_) => Ok(out),
        Err(e) => Err(match e.kind() {
            std::io::ErrorKind::UnexpectedEof => Class::Truncated,
            std::io::ErrorKind::OutOfMemory => Class::MemLimit,
            _ => Class::Bad,
        }),
    }
}

fn kind_of(input: &[u8]) -> Legacy {
    if input.starts_with(b"LZIP") {
        Legacy::Lzip
    } else {
        Legacy::Alone
    }
}

/// Both decoders must give `data`, ours through every input path.
fn assert_decodes(input: &[u8], data: &[u8], what: &str) {
    let kind = kind_of(input);
    assert_eq!(detect(input), Some(kind), "{what}: detect");
    assert!(oracle(input).as_ref().map(|v| &v[..]) == Ok(data), "{what}: oracle");
    assert!(ours_all(input, kind).as_ref().map(|v| &v[..]) == Ok(data), "{what}: output differs");
}

fn check_stream<S: Src>(src: &mut S, kind: Legacy, data: &[u8], what: &str, path: &str) {
    let mut at = 0usize;
    let n = decompress_legacy(src, kind, u64::MAX, &mut |piece| {
        assert!(piece.len() <= 1 << 20);
        assert!(data.get(at..at + piece.len()) == Some(piece), "{what}, {path}: output differs in the piece at {at}");
        at += piece.len();
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{what}, {path}: {e}"));
    assert_eq!((n, at), (data.len() as u64, data.len()), "{what}, {path}: size");
}

/// As [`assert_decodes`] for large data: nothing is collected, each piece is compared as it
/// comes, from the slice and from a reader.
fn assert_decodes_streaming(input: &[u8], data: &[u8], what: &str) {
    let kind = kind_of(input);
    check_stream(&mut SliceSrc(input), kind, data, what, "slice");
    check_stream(&mut ReadSrc::new(Stutter { data: input, max: 200_000, seed: 9 }, 1), kind, data, what, "reader");
    let mut r = xz_native::AutoReader::new(BufReader::with_capacity(1 << 20, input));
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0;
    loop {
        let n = r.read(&mut buf).expect("oracle");
        if n == 0 {
            break;
        }
        assert!(data[at..at + n] == buf[..n], "{what}: oracle differs at {at}");
        at += n;
    }
    assert_eq!(at, data.len(), "{what}: oracle size");
}

/// `.lzma` with an unknown size and the end marker, as `xz --format=lzma` writes it.
fn alone(data: &[u8], opts: &LzmaOptions) -> Vec<u8> {
    compress_lzma_with_options(data, opts).expect("encode .lzma")
}

/// `.lzma` with the size in its header, with or without an end marker after the data.
fn alone_sized(data: &[u8], opts: &LzmaOptions, size: u64, marker: bool) -> Vec<u8> {
    if marker {
        let mut v = alone(data, opts);
        v[5..13].copy_from_slice(&size.to_le_bytes());
        return v;
    }
    let raw = RawOptions::preset(RawMethod::lzma1_ext(None, false), 0).unwrap().lzma(*opts);
    let mut v = opts.lzma1_properties().unwrap().to_vec();
    v.extend_from_slice(&size.to_le_bytes());
    v.extend_from_slice(&compress_raw(data, &raw).expect("encode raw LZMA1"));
    v
}

/// The lzip code of the smallest power of two that holds `dict`.
fn dict_code(dict: u32) -> u8 {
    dict.next_power_of_two().trailing_zeros().max(12) as u8
}

/// One lzip member around a raw LZMA1 stream with an end marker.
fn lz_member(data: &[u8], opts: &LzmaOptions, version: u8, code: u8) -> Vec<u8> {
    assert_eq!((opts.lc, opts.lp, opts.pb), (3, 0, 2));
    let raw = RawOptions::preset(RawMethod::Lzma1, 0).unwrap().lzma(*opts);
    let mut v = b"LZIP".to_vec();
    v.extend_from_slice(&[version, code]);
    v.extend_from_slice(&compress_raw(data, &raw).expect("encode raw LZMA1"));
    v.extend_from_slice(&xz_native::crc32(data, 0).to_le_bytes());
    v.extend_from_slice(&(data.len() as u64).to_le_bytes());
    if version != 0 {
        let size = v.len() as u64 + 8;
        v.extend_from_slice(&size.to_le_bytes());
    }
    v
}

fn lz(data: &[u8], opts: &LzmaOptions) -> Vec<u8> {
    lz_member(data, opts, 1, dict_code(opts.dict_size))
}

fn preset(p: u32) -> LzmaOptions {
    LzmaOptions::preset(p).unwrap()
}

fn float_csv(rng: &mut StdRng, rows: usize, cols: usize) -> Vec<u8> {
    let mut base: Vec<f64> = (0..cols).map(|_| rng.random_range(-100.0..100.0)).collect();
    let mut s = String::new();
    for r in 0..rows {
        s.push_str(&format!("s{}", r % 50));
        for v in base.iter_mut() {
            *v += rng.random_range(-0.5..0.5);
            s.push_str(&format!(",{v:.4}"));
        }
        s.push('\n');
    }
    s.into_bytes()
}

fn random(rng: &mut StdRng, n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    rng.fill(&mut v[..]);
    v
}

fn text(n: usize) -> Vec<u8> {
    (0..n).map(|i| b"the quick brown fox jumps "[(i * 7 + i / 13) % 26]).collect()
}

/// Random data in which most bytes are copies from up to `max_back` bytes back, so that a
/// decoder needs its whole dictionary.
fn far(rng: &mut StdRng, len: usize, max_back: usize) -> Vec<u8> {
    let mut data = random(rng, 3000.min(len));
    while data.len() < len {
        if rng.random_range(0..8) == 0 {
            for _ in 0..rng.random_range(1..40) {
                data.push(rng.random());
            }
        }
        let back = match rng.random_range(0..4) {
            0 => rng.random_range(1..300),
            1 => max_back - rng.random_range(0..max_back / 64 + 1),
            _ => rng.random_range(1..=max_back),
        }
        .min(data.len());
        let longest = if rng.random_range(0..10) == 0 { 5000 } else { 400 };
        let n = rng.random_range(2..longest);
        let from = data.len() - back;
        if back >= n {
            data.extend_from_within(from..from + n);
        } else {
            for k in 0..n {
                data.push(data[from + k]);
            }
        }
    }
    data.truncate(len);
    data
}

fn corpus() -> Vec<(&'static str, Vec<u8>)> {
    let mut rng = StdRng::seed_from_u64(7);
    let rnd = random(&mut rng, scaled(300_000));
    let mut mixed = float_csv(&mut rng, scaled(500), 40);
    mixed.extend_from_slice(&rnd[..rnd.len() / 3]);
    mixed.extend_from_slice(&text(scaled(200_000)));
    mixed.extend_from_slice(&far(&mut rng, scaled(400_000), 100_000));
    vec![
        ("mixed", mixed),
        ("empty", Vec::new()),
        ("one byte", vec![b'x']),
        ("zeros", vec![0u8; scaled(3_000_000)]),
        ("text", text(scaled(400_000))),
        ("random", rnd),
        ("float csv", float_csv(&mut rng, scaled(6000), 60)),
    ]
}

#[test]
fn presets_0_to_9() {
    for (i, (name, data)) in corpus().iter().enumerate() {
        for p in 0..=9 {
            // The encoders of the high presets take hundreds of MiB each: two inputs do.
            if p >= 7 && i >= 2 {
                continue;
            }
            let o = preset(p);
            let n = data.len() as u64;
            assert_decodes(&alone(data, &o), data, &format!("{name}, preset {p}, .lzma"));
            assert_decodes(&alone_sized(data, &o, n, true), data, &format!("{name}, preset {p}, .lzma with size and marker"));
            assert_decodes(&alone_sized(data, &o, n, false), data, &format!("{name}, preset {p}, .lzma with size"));
            assert_decodes(&lz(data, &o), data, &format!("{name}, preset {p}, .lz"));
            assert_decodes(&lz_member(data, &o, 0, dict_code(o.dict_size)), data, &format!("{name}, preset {p}, .lz version 0"));
        }
    }
}

#[test]
fn lc_lp_pb_variants() {
    let mut rng = StdRng::seed_from_u64(3);
    let mut data = float_csv(&mut rng, scaled(400), 20);
    data.extend_from_slice(&far(&mut rng, scaled(150_000), 50_000));
    data.extend_from_slice(&text(scaled(40_000)));
    for lc in 0..=4 {
        for lp in 0..=4 - lc {
            for pb in 0..=4 {
                let o = preset(if (lc + pb) % 2 == 0 { 1 } else { 5 }).lc(lc).lp(lp).pb(pb).dict_size(1 << 16);
                let what = format!("lc {lc} lp {lp} pb {pb}");
                assert_decodes(&alone(&data, &o), &data, &what);
                assert_decodes(&alone_sized(&data, &o, data.len() as u64, false), &data, &what);
            }
        }
    }
}

/// The rules for a size in the header: the stream may end there, or have an end marker
/// right there; a marker earlier, or data that goes on, is an error.
#[test]
fn known_size_rules() {
    let mut rng = StdRng::seed_from_u64(5);
    let data = float_csv(&mut rng, 300, 12);
    let n = data.len() as u64;
    let o = preset(6);
    for marker in [true, false] {
        for (size, want) in [
            (n, Ok(&data[..])),
            (n - 1, Err(Class::Bad)),
            (n / 2, Err(Class::Bad)),
            (0, Err(Class::Bad)),
            (n + 1, Err(if marker { Class::Bad } else { Class::Truncated })),
            (1 << 37, Err(if marker { Class::Bad } else { Class::Truncated })),
        ] {
            let f = alone_sized(&data, &o, size, marker);
            let what = format!("size {size} of {n}, marker {marker}");
            assert_eq!(oracle(&f).as_ref().map(|v| &v[..]).map_err(|e| *e), want, "{what}: oracle");
            assert_eq!(ours_all(&f, Legacy::Alone).as_ref().map(|v| &v[..]).map_err(|e| *e), want, "{what}");
        }
    }
    // No data at all, with and without a marker, and with a size that is not there.
    for (size, marker, want) in [(0, true, Ok(&[][..])), (0, false, Ok(&[][..])), (3, false, Err(Class::Truncated)), (3, true, Err(Class::Bad))] {
        let f = alone_sized(&[], &o, size, marker);
        assert_eq!(oracle(&f).as_ref().map(|v| &v[..]).map_err(|e| *e), want, "empty, size {size}, marker {marker}: oracle");
        assert_eq!(ours_all(&f, Legacy::Alone).as_ref().map(|v| &v[..]).map_err(|e| *e), want, "empty, size {size}, marker {marker}");
    }
    // A match that runs past the size: the size is cut inside a run of equal bytes.
    let zeros = vec![0u8; 5000];
    for marker in [true, false] {
        for size in [1u64, 2, 300, 4999] {
            let f = alone_sized(&zeros, &o, size, marker);
            let want = oracle(&f);
            assert!(want.is_err(), "size {size} of 5000 zeros: oracle");
            assert_eq!(ours_all(&f, Legacy::Alone), want, "size {size} of 5000 zeros, marker {marker}");
        }
    }
    // Bytes after the end are an error, whatever they are.
    for tail in [&b"\0"[..], b"x", b"LZIP", &[0; 5000]] {
        for f in [alone(&data, &o), alone_sized(&data, &o, n, true), alone_sized(&data, &o, n, false)] {
            let mut f = f;
            f.extend_from_slice(tail);
            assert_eq!(oracle(&f), Err(Class::Bad), "trailing {} bytes: oracle", tail.len());
            assert_eq!(ours_all(&f, Legacy::Alone), Err(Class::Bad), "trailing {} bytes", tail.len());
        }
    }
}

/// Dictionaries from 4 KiB to 64 MiB, with data whose matches reach the whole dictionary
/// and that is long enough for the window to slide several times.
#[test]
fn dictionary_sizes_slide_the_window() {
    let mut rng = StdRng::seed_from_u64(31);
    let sizes: &[(u32, usize)] = if DEBUG {
        &[(1 << 12, 3 << 20), (1 << 16, 3 << 20), (1 << 20, 7 << 20)]
    } else {
        &[(1 << 12, 6 << 20), (1 << 16, 6 << 20), (3 << 18, 8 << 20), (1 << 20, 10 << 20), (1 << 24, 100 << 20), (1 << 26, 330 << 20)]
    };
    for &(dict, len) in sizes {
        let data = far(&mut rng, len, dict as usize);
        let o = preset(1).dict_size(dict);
        assert_decodes_streaming(&alone(&data, &o), &data, &format!("dictionary {dict}, .lzma"));
        if dict <= 1 << 24 {
            assert_decodes_streaming(&alone_sized(&data, &o, len as u64, false), &data, &format!("dictionary {dict}, .lzma with size"));
            assert_decodes_streaming(&lz(&data, &o), &data, &format!("dictionary {dict}, .lz"));
        }
    }
    // An lzip dictionary size that is not a power of two: 2^16 less 3/16 of it.
    let dict = (1 << 16) - (3 << 12);
    let data = far(&mut rng, scaled(4 << 20), dict as usize);
    let m = lz_member(&data, &preset(2).dict_size(dict), 1, (3 << 5) | 16);
    assert_decodes_streaming(&m, &data, "lzip dictionary 53248");
    // The same data needs every byte of that dictionary: one step less (2^16 less 4/16) fails.
    let mut small = m.clone();
    small[5] = (4 << 5) | 16;
    assert_eq!(oracle(&small), Err(Class::Bad));
    assert_eq!(ours(&small, Legacy::Lzip), Err(Class::Bad));
}

/// Nothing, one byte, long runs (matches of the longest length, cut by the end of every
/// output piece and by the end of the window) and data that does not compress.
#[test]
fn tiny_repetitive_and_incompressible() {
    let mut rng = StdRng::seed_from_u64(41);
    let mut cases: Vec<(String, Vec<u8>)> = vec![("empty".into(), Vec::new()), ("one byte".into(), vec![0xA5]), ("two bytes".into(), vec![1, 1])];
    for period in [1usize, 2, 3, 7, 272, 273, 274, 4096, 65_537] {
        let unit = random(&mut rng, period);
        let n = scaled(5 << 20) + period;
        cases.push((format!("period {period}"), unit.iter().cycle().take(n).copied().collect()));
    }
    cases.push(("random".into(), random(&mut rng, scaled(5 << 20) + 17)));
    for (name, data) in &cases {
        for o in [preset(0), preset(6).dict_size(1 << 12), preset(6)] {
            assert_decodes(&alone(data, &o), data, &format!("{name}, .lzma"));
            assert_decodes(&alone_sized(data, &o, data.len() as u64, false), data, &format!("{name}, .lzma with size"));
            assert_decodes(&lz(data, &o), data, &format!("{name}, .lz"));
        }
    }
}

#[test]
fn lzip_members_and_what_follows_them() {
    let mut rng = StdRng::seed_from_u64(43);
    let a = float_csv(&mut rng, 200, 10);
    let b = text(70_000);
    let c = far(&mut rng, scaled(3 << 20), 1 << 20);
    let mut file = lz_member(&a, &preset(6), 1, 23);
    file.extend_from_slice(&lz_member(&b, &preset(0).dict_size(4096), 0, 12));
    file.extend_from_slice(&lz_member(&[], &preset(3), 1, 12));
    file.extend_from_slice(&lz_member(&c, &preset(4).dict_size(1 << 20), 1, 20));
    file.extend_from_slice(&lz_member(&a, &preset(9), 0, 26));
    let all = [&a[..], &b, &c, &a].concat();
    assert_decodes(&file, &all, "five members");

    // After the last member: the end, or the end inside a magic. Anything else is an error,
    // and a whole magic starts a member.
    for (tail, want) in [
        (&b"L"[..], Ok(())),
        (b"LZ", Ok(())),
        (b"LZI", Ok(())),
        (b"LZIP", Err(Class::Truncated)),
        (b"LZIP\x01", Err(Class::Truncated)),
        (b"LZIP\x01\x0C\0", Err(Class::Truncated)),
        (b"LZIP\x02\x0C\0\0\0\0\0", Err(Class::Bad)),
        (b"LZIP\x01\x0B\0\0\0\0\0", Err(Class::Bad)),
        (b"x", Err(Class::Bad)),
        (b"\0", Err(Class::Bad)),
        (b"LZx", Err(Class::Bad)),
        (b"LZIx", Err(Class::Bad)),
        (b"\0\0\0\0\0\0\0\0", Err(Class::Bad)),
        (b"\xFD7zXZ\0", Err(Class::Bad)),
    ] {
        let mut f = file.clone();
        f.extend_from_slice(tail);
        let want = want.map(|()| all.clone());
        assert!(oracle(&f) == want, "tail {tail:?}: oracle");
        assert!(ours_all(&f, Legacy::Lzip) == want, "tail {tail:?}");
    }

    // Headers.
    let m = lz_member(&a, &preset(6), 1, 23);
    for (at, byte, ok) in [(0, b'M', false), (3, b'p', false), (4, 2, false), (4, 255, false), (5, 0x0B, false), (5, 0x2C, false), (5, 0x1E, false), (5, 0x17, true), (5, 0x18, true), (5, 0xF8, true)] {
        let mut f = m.clone();
        f[at] = byte;
        let want = if ok { Ok(a.clone()) } else { Err(Class::Bad) };
        assert!(oracle(&f) == want, "byte {at} = {byte:#x}: oracle {:?}", oracle(&f).map(|v| v.len()));
        assert!(ours_all(&f, Legacy::Lzip) == want, "byte {at} = {byte:#x}");
    }
    assert_eq!(ours(b"", Legacy::Lzip), Err(Class::Truncated));
    assert_eq!(ours(b"LZ", Legacy::Lzip), Err(Class::Truncated));
    assert_eq!(ours(b"junk", Legacy::Lzip), Err(Class::Bad));
    assert_eq!(oracle(b"LZ"), Err(Class::Truncated));
}

#[test]
fn wrong_lzip_trailer() {
    let mut rng = StdRng::seed_from_u64(47);
    let data = float_csv(&mut rng, 300, 10);
    for version in [0u8, 1] {
        let m = lz_member(&data, &preset(6), version, 23);
        let t = m.len() - if version == 0 { 12 } else { 20 };
        for (field, at, len) in [("CRC32", t, 4), ("data size", t + 4, 8), ("member size", t + 12, 8)] {
            if at >= m.len() {
                continue;
            }
            for k in 0..len {
                for delta in [1u8, 0x80] {
                    let mut f = m.clone();
                    f[at + k] = f[at + k].wrapping_add(delta);
                    assert_eq!(oracle(&f), Err(Class::Bad), "version {version}, {field} byte {k}: oracle");
                    let e = run(&mut SliceSrc(&f), Legacy::Lzip, u64::MAX).expect_err("wrong trailer accepted");
                    assert!(matches!(e, Error::Corrupt(msg) if msg.contains(field)), "version {version}, {field} byte {k}: {e}");
                    assert_eq!(ours_all(&f, Legacy::Lzip), Err(Class::Bad));
                }
            }
        }
        // A second member after a wrong first one is not reached; a wrong second one fails.
        let mut two = m.clone();
        two.extend_from_slice(&m);
        assert!(ours_all(&two, Legacy::Lzip) == Ok([&data[..], &data].concat()));
        let last = two.len() - 1;
        two[last - if version == 0 { 9 } else { 17 }] ^= 4;
        assert_eq!(ours_all(&two, Legacy::Lzip), Err(Class::Bad));
        assert_eq!(oracle(&two), Err(Class::Bad));
    }
}

/// Every prefix of a file is either an error of the same kind as the oracle's, or (for a
/// cut between lzip members) the same output.
#[test]
fn truncation_at_many_offsets() {
    let mut rng = StdRng::seed_from_u64(53);
    let small = float_csv(&mut rng, 60, 8);
    let o = preset(6);
    let mut members = lz_member(&small, &o, 1, 23);
    members.extend_from_slice(&lz_member(b"second", &o, 0, 12));
    members.extend_from_slice(&lz_member(&small[..500], &o, 1, 16));
    let files = [alone(&small, &o), alone_sized(&small, &o, small.len() as u64, true), alone_sized(&small, &o, small.len() as u64, false), members];
    for (i, f) in files.iter().enumerate() {
        let kind = kind_of(f);
        for cut in 0..f.len() {
            let want = oracle(&f[..cut]);
            if kind == Legacy::Alone || cut == 0 {
                assert_eq!(want, Err(Class::Truncated), "file {i} cut at {cut}: oracle");
            }
            let got = if cut % 16 == 0 { ours_all(&f[..cut], kind) } else { ours(&f[..cut], kind) };
            assert!(got == want, "file {i} cut at {cut} of {}: {:?}, oracle {:?}", f.len(), got.map(|v| v.len()), want.map(|v| v.len()));
        }
    }
    // Larger files, so that the cut falls in any piece of input.
    let mut big = float_csv(&mut rng, scaled(4000), 40);
    big.extend_from_slice(&random(&mut rng, scaled(200_000)));
    big.extend_from_slice(&far(&mut rng, scaled(2 << 20), 1 << 20));
    let n = big.len() as u64;
    for f in [alone(&big, &o), alone_sized(&big, &o, n, false), lz(&big, &o), lz(&big, &preset(1))] {
        let kind = kind_of(&f);
        let mut cuts: Vec<usize> = (0..120).map(|_| rng.random_range(0..f.len())).collect();
        cuts.extend(f.len() - 80..f.len());
        cuts.extend(0..40);
        for cut in cuts {
            assert_eq!(oracle(&f[..cut]), Err(Class::Truncated), "cut at {cut} of {}: oracle", f.len());
            let got = if cut % 8 == 0 { ours_all(&f[..cut], kind) } else { ours(&f[..cut], kind) };
            assert_eq!(got.map(|v| v.len()), Err(Class::Truncated), "cut at {cut} of {}", f.len());
        }
    }
}

/// A flipped bit is an error or, in `.lz`, at most the right output (a few header bits do
/// not matter). `.lzma` has no check, so there the requirement is the oracle's verdict:
/// the same error class, or the same (possibly wrong) output. Never a panic.
#[test]
fn bit_flips() {
    let mut rng = StdRng::seed_from_u64(59);
    let mut data = float_csv(&mut rng, scaled(1500), 30);
    data.extend_from_slice(&far(&mut rng, scaled(600_000), 200_000));
    data.extend_from_slice(&random(&mut rng, 5000));
    let n = data.len() as u64;
    let files = [
        lz(&data, &preset(6)),
        lz_member(&data, &preset(1).dict_size(1 << 18), 0, 18),
        alone(&data, &preset(6)),
        alone_sized(&data, &preset(4), n, true),
        alone_sized(&data, &preset(6).lc(0).lp(2).pb(1), n, false),
        alone(&data, &preset(0).lc(4).pb(0)),
    ];
    let (mut errors, mut same, mut silent) = (0, 0, 0);
    for (i, f) in files.iter().enumerate() {
        let kind = kind_of(f);
        // Every bit of the header and of the end, and random bits in between.
        let mut bits: Vec<usize> = (0..13 * 8).chain((f.len() - 24) * 8..f.len() * 8).collect();
        bits.extend((0..if DEBUG { 150 } else { 500 }).map(|_| rng.random_range(0..f.len() * 8)));
        bits.extend((0..100).map(|_| rng.random_range(13 * 8..600 * 8)));
        for bit in bits {
            let mut bad = f.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            let got = ours(&bad, kind);
            if bit % 16 == 0 {
                // Also when the input comes in small pieces.
                let dripped = run(&mut Drip { data: &bad, k: 1 }, kind, u64::MAX).map_err(|e| class(&e));
                assert!(dripped == got, "file {i} bit {bit}: input paths disagree");
            }
            match &got {
                Err(_) => errors += 1,
                Ok(out) if *out == data => same += 1,
                Ok(_) => {
                    assert!(kind == Legacy::Alone, "file {i} bit {bit}: wrong output from .lz without an error");
                    silent += 1;
                }
            }
            if detect(&bad) != Some(kind) {
                // Not a header the auto decoder takes for this format: nothing to compare.
                continue;
            }
            let want = oracle(&bad);
            assert!(got == want, "file {i} bit {bit}: {:?}, oracle {:?}", got.map(|v| v.len()), want.map(|v| v.len()));
        }
    }
    assert!(errors > 1000, "{errors} errors, {same} unchanged, {silent} wrong outputs (in .lzma)");
}

#[test]
fn memory_limit() {
    let data = text(100_000);
    let limit_of = |f: &[u8], kind, limit| run(&mut SliceSrc(f), kind, limit);
    // A 64 MiB dictionary needs 128 MiB: the dictionary and as much room again.
    let f = alone(&data, &preset(9));
    match limit_of(&f, Legacy::Alone, 100 << 20) {
        Err(Error::MemLimit { needed, limit }) => assert_eq!((needed, limit), (128 << 20, 100 << 20)),
        r => panic!("{:?}", r.map(|v| v.len())),
    }
    assert!(limit_of(&f, Legacy::Alone, 128 << 20).unwrap() == data);
    // With the size in the header, no more than the size is needed.
    let f = alone_sized(&data, &preset(9), data.len() as u64, false);
    assert!(limit_of(&f, Legacy::Alone, 2 << 20).unwrap() == data);
    assert!(matches!(limit_of(&f, Legacy::Alone, 1 << 20), Err(Error::MemLimit { .. })));
    assert!(matches!(limit_of(&f, Legacy::Alone, 0), Err(Error::MemLimit { .. })));
    // The largest dictionary of each format is refused before anything is allocated.
    let mut huge = alone(&data, &preset(0));
    huge[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
    match limit_of(&huge, Legacy::Alone, 1 << 30) {
        Err(Error::MemLimit { needed, limit }) => assert_eq!((needed, limit), ((1 << 32) + (64 << 20), 1 << 30)),
        r => panic!("{:?}", r.map(|v| v.len())),
    }
    // Without a limit it decodes, and only what the data needs is allocated. Where pointers
    // have 32 bits, such a dictionary does not fit in the address space and is refused.
    if usize::BITS >= 64 {
        assert!(limit_of(&huge, Legacy::Alone, u64::MAX).unwrap() == data);
    } else {
        let limit = usize::MAX as u64;
        assert!(matches!(limit_of(&huge, Legacy::Alone, u64::MAX), Err(Error::MemLimit { limit: l, .. }) if l == limit));
    }
    let mut m = lz_member(&data, &preset(0), 1, 29);
    assert!(matches!(limit_of(&m, Legacy::Lzip, 512 << 20), Err(Error::MemLimit { needed, .. }) if needed == (512 << 20) + (64 << 20)));
    assert!(limit_of(&m, Legacy::Lzip, 576 << 20).unwrap() == data);
    // Each member is checked: a small one passes, the large one after it does not.
    m = lz_member(&data, &preset(0), 1, 18);
    m.extend_from_slice(&lz_member(&data, &preset(0), 1, 25));
    assert!(matches!(limit_of(&m, Legacy::Lzip, 8 << 20), Err(Error::MemLimit { .. })));
    assert!(limit_of(&m, Legacy::Lzip, 64 << 20).unwrap().len() == 2 * data.len());
}

#[test]
fn detection() {
    let data = text(1000);
    assert_eq!(detect(&alone(&data, &preset(6))), Some(Legacy::Alone));
    assert_eq!(detect(&alone_sized(&data, &preset(0).lc(0).lp(4).pb(4), 1000, false)), Some(Legacy::Alone));
    assert_eq!(detect(&lz(&data, &preset(6))), Some(Legacy::Lzip));
    assert_eq!(detect(b"LZIP"), Some(Legacy::Lzip));
    assert_eq!(detect(b"LZI"), None);
    assert_eq!(detect(&xz_native::compress(&data, 6).unwrap()), None);
    assert_eq!(detect(b""), None);
    let good = alone(&data, &preset(6));
    assert_eq!(detect(&good[..12]), None);
    assert_eq!(detect(&good[..13]), Some(Legacy::Alone));
    let with = |at: usize, bytes: &[u8]| {
        let mut h = good[..13].to_vec();
        h[at..at + bytes.len()].copy_from_slice(bytes);
        detect(&h)
    };
    // Properties: at most 224, and lc + lp at most 4.
    assert_eq!(with(0, &[4 * 45 + 4 * 9]), Some(Legacy::Alone));
    assert_eq!(with(0, &[4 * 45 + 4]), Some(Legacy::Alone));
    assert_eq!(with(0, &[224]), None);
    assert_eq!(with(0, &[225]), None);
    assert_eq!(with(0, &[9 * 4 + 1]), None);
    assert_eq!(with(0, &[9 + 4]), None);
    // Dictionary: 2^n, 2^n + 2^(n-1), or all ones.
    for (dict, ok) in [(0u32, true), (1, true), (2, true), (3, true), (4096, true), (6144, true), (5000, false), (7 << 20, false), (3 << 30, true), (u32::MAX, true), (u32::MAX - 1, false)] {
        assert_eq!(with(1, &dict.to_le_bytes()).is_some(), ok, "dictionary {dict}");
    }
    // Size: unknown, or below 256 GiB.
    for (size, ok) in [(0u64, true), ((1 << 38) - 1, true), (1 << 38, false), (u64::MAX - 1, false), (u64::MAX, true)] {
        assert_eq!(with(5, &size.to_le_bytes()).is_some(), ok, "size {size}");
    }
    // The oracle agrees: a header `detect` refuses is a format error, one it accepts is
    // read past (and then the input is found to end).
    for dict in [5000u32, 6144] {
        let mut h = good[..13].to_vec();
        h[1..5].copy_from_slice(&dict.to_le_bytes());
        assert_eq!(oracle(&h), Err(if detect(&h).is_some() { Class::Truncated } else { Class::Bad }), "dictionary {dict}");
    }
}

/// Files not made by `xz-native`: a `.lzma` file written by liblzma 5.x (through Python's
/// `lzma` module), and an lzip member assembled from a raw LZMA1 stream of the same encoder.
#[test]
fn files_from_liblzma() {
    let data = b"hello hello hello, legacy formats\n".repeat(3);
    let stream: [u8; 38] = [
        0, 52, 25, 73, 238, 141, 233, 79, 126, 71, 121, 154, 21, 108, 88, 100, 87, 147, 123, 146, 198, 117, 232, 171, 32, 209, 193, 211, 199, 185, 136, 73,
        255, 255, 253, 49, 96, 0,
    ];
    let mut f = vec![93, 0, 0, 128, 0, 255, 255, 255, 255, 255, 255, 255, 255];
    f.extend_from_slice(&stream);
    assert_decodes(&f, &data, "liblzma .lzma");
    let mut m = b"LZIP\x01\x10".to_vec();
    m.extend_from_slice(&stream);
    m.extend_from_slice(&[50, 147, 132, 213, 102, 0, 0, 0, 0, 0, 0, 0, 64, 0, 0, 0, 0, 0, 0, 0]);
    assert_decodes(&m, &data, "liblzma stream as .lz");
}
