//! Decoding straight into the destination (`src/direct.rs`) against the streaming decoder:
//! the same bytes or the same error for every file.

use blazing_xz::check::{crc32, crc64_update};
use blazing_xz::direct::Direct;
use blazing_xz::par::{decompress_parallel, ParOptions};
use blazing_xz::scan::{parse_header, ChunkKind};
use blazing_xz::{decompress_slice, decompress_to_vec, read_layout, Error, Options};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use xz_native::{Check, EncoderOptions};

/// The output, or the error as text.
type Outcome = Result<Vec<u8>, String>;

fn text(r: blazing_xz::Result<Vec<u8>>) -> Outcome {
    r.map_err(|e| e.to_string())
}

/// What the streaming decoder makes of `xz` on one thread.
fn streamed(xz: &[u8], memlimit: u64) -> Outcome {
    let mut out = Vec::new();
    text(decompress_slice(xz, &mut out, Options { memlimit_bytes: memlimit, ..Options::default() }).map(|_| out))
}

#[track_caller]
fn same(name: &str, way: &str, got: &Outcome, want: &Outcome) {
    match (got, want) {
        (Ok(a), Ok(b)) => assert!(a == b, "{name}: {way}: the output differs ({} bytes for {})", a.len(), b.len()),
        (Err(a), Err(b)) => assert_eq!(a, b, "{name}: {way}: another error"),
        (Ok(_), Err(e)) => panic!("{name}: {way}: output where the streaming decoder fails with: {e}"),
        (Err(e), Ok(_)) => panic!("{name}: {way}: fails where the streaming decoder does not: {e}"),
    }
}

/// `xz` through both entries of the direct path, checked against the streaming decoder.
#[track_caller]
fn every_way(name: &str, xz: &[u8], memlimit: u64) -> Outcome {
    let want = streamed(xz, memlimit);
    let opts = Options { memlimit_bytes: memlimit, ..Options::default() };
    same(name, "decompress_to_vec", &text(decompress_to_vec(xz, opts)), &want);
    if let Some(d) = Direct::new(xz) {
        // A destination that holds other bytes.
        let mut out = vec![0xA5u8; d.size()];
        let r = d.decode(&mut out, memlimit, &mut |_| Ok(()));
        same(name, "decode", &text(r.map(|()| out)), &want);
    }
    want
}

#[track_caller]
fn round_trip(name: &str, xz: &[u8], data: &[u8]) {
    assert!(Direct::new(xz).is_some(), "{name}: not decoded in place");
    match every_way(name, xz, u64::MAX) {
        Ok(out) => assert!(out == data, "{name}: the streaming decoder's output differs from the data"),
        Err(e) => panic!("{name}: {e}"),
    }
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

/// Random bytes, then copies of earlier parts from near and from over 1 MiB back.
fn far_matches(rng: &mut StdRng, start: usize, copies: usize) -> Vec<u8> {
    let mut data = vec![0u8; start];
    rng.fill(&mut data[..]);
    for i in 0..copies {
        let far = rng.random_range(0..3) != 0;
        let back = if far { rng.random_range((1 << 20).min(data.len() - 1)..data.len()) } else { rng.random_range(1..4000) };
        let len = if i % 50 == 0 { rng.random_range(2..600) } else { rng.random_range(2..24) };
        let from = data.len() - back;
        for k in 0..len {
            data.push(data[from + k]);
        }
        for _ in 0..[0, 0, 1, 1, 2, 5][rng.random_range(0..6)] {
            data.push(rng.random());
        }
    }
    data
}

/// A table that compresses more than 50:1, nearly all long matches and runs.
fn high_ratio(rng: &mut StdRng, bytes: usize) -> Vec<u8> {
    let mut rows: Vec<Vec<u8>> = Vec::new();
    let mut data = Vec::new();
    while data.len() < bytes {
        let mut row = Vec::new();
        if !rows.is_empty() && rng.random_range(0..4) != 0 {
            row = rows[rng.random_range(0..rows.len())].clone();
            for _ in 0..rng.random_range(0..3) {
                let i = rng.random_range(0..row.len() - 1);
                row[i] = b'0' + rng.random_range(0..10);
            }
        } else {
            for _ in 0..rng.random_range(20..60) {
                if rng.random_range(0..3) == 0 {
                    let field = [b"0\t".as_slice(), b"1.5\t", b"NA\t", b"\t"][rng.random_range(0..4)];
                    for _ in 0..rng.random_range(10..400) {
                        row.extend_from_slice(field);
                    }
                } else {
                    row.extend_from_slice(format!("{}\t", rng.random_range(0..1_000_000u32)).as_bytes());
                }
            }
            row.push(b'\n');
        }
        data.extend_from_slice(&row);
        if rows.len() < 4000 {
            rows.push(row);
        }
    }
    data
}

fn vli(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// The LZMA2 chunks (without end marker) and dictionary size of a one-block `.xz` file.
fn chunks_of(xz: &[u8]) -> (Vec<u8>, u32) {
    let layout = read_layout(xz).expect("layout");
    if layout.blocks.is_empty() {
        return (Vec::new(), 0);
    }
    assert_eq!(layout.blocks.len(), 1);
    let b = &layout.blocks[0];
    let (s, e) = (b.payload_off as usize, (b.payload_off + b.payload_len) as usize);
    (xz[s..e - 1].to_vec(), b.dict_size)
}

/// The smallest dictionary size code for `dict` bytes.
fn dict_code(dict: u32) -> u8 {
    (0..=40u8).find(|&b| (2 | (b as u32 & 1)) << (b as u32 / 2 + 11) >= dict).unwrap()
}

/// One block: dictionary size code, LZMA2 payload and claimed output.
struct RawBlock {
    dict_code: u8,
    chunks: Vec<u8>,
    data: Vec<u8>,
    /// Added to the output size that the index gives for the block.
    index_lie: i64,
}

/// A stream from its blocks. `check`: 0 none, 1 CRC32, 4 CRC64, 10 SHA-256.
fn raw_stream(blocks: &[RawBlock], check: u8) -> Vec<u8> {
    let mut xz = vec![0xFD, b'7', b'z', b'X', b'Z', 0, 0, check];
    xz.extend_from_slice(&crc32(&[0, check]).to_le_bytes());
    let mut records = Vec::new();
    for b in blocks {
        let mut header = vec![2, 0, 0x21, 1, b.dict_code, 0, 0, 0];
        header.extend_from_slice(&crc32(&header).to_le_bytes());
        let stored: Vec<u8> = match check {
            0 => Vec::new(),
            1 => crc32(&b.data).to_le_bytes().to_vec(),
            4 => crc64_update(0, &b.data).to_le_bytes().to_vec(),
            10 => {
                let mut sha = xz_native::Sha256::new();
                sha.update(&b.data);
                sha.finalize().to_vec()
            }
            _ => panic!("check {check}"),
        };
        xz.extend_from_slice(&header);
        xz.extend_from_slice(&b.chunks);
        xz.push(0);
        let payload = b.chunks.len() + 1;
        xz.resize(xz.len() + (4 - payload % 4) % 4, 0);
        xz.extend_from_slice(&stored);
        records.push(((header.len() + payload + stored.len()) as u64, (b.data.len() as i64 + b.index_lie) as u64));
    }
    xz.extend_from_slice(&index_and_footer(&records, check));
    xz
}

fn index_and_footer(records: &[(u64, u64)], check: u8) -> Vec<u8> {
    let mut index = vec![0];
    vli(records.len() as u64, &mut index);
    for &(unpadded, uncompressed) in records {
        vli(unpadded, &mut index);
        vli(uncompressed, &mut index);
    }
    index.resize(index.len().div_ceil(4) * 4, 0);
    index.extend_from_slice(&crc32(&index).to_le_bytes());
    let mut tail = ((index.len() / 4 - 1) as u32).to_le_bytes().to_vec();
    tail.extend_from_slice(&[0, check]);
    let mut out = index;
    out.extend_from_slice(&crc32(&tail).to_le_bytes());
    out.extend_from_slice(&tail);
    out.extend_from_slice(b"YZ");
    out
}

/// One stream of blocks, each a list of parts compressed on their own.
fn stream(blocks: &[Vec<&[u8]>], preset: u32, check: u8) -> Vec<u8> {
    let raw: Vec<RawBlock> = blocks
        .iter()
        .map(|parts| {
            let mut chunks = Vec::new();
            let mut dict = 0u32;
            for part in parts {
                let (c, d) = chunks_of(&xz_native::compress(part, preset).expect("encode"));
                chunks.extend_from_slice(&c);
                dict = dict.max(d);
            }
            RawBlock { dict_code: dict_code(dict), chunks, data: parts.concat(), index_lie: 0 }
        })
        .collect();
    raw_stream(&raw, check)
}

/// Generated data of several shapes and sizes.
#[test]
fn round_trips() {
    let mut rng = StdRng::seed_from_u64(7);
    let mut random = vec![0u8; 300_000];
    rng.fill(&mut random[..]);
    let words: Vec<u8> = (0..400_000).map(|i| b"the quick brown fox jumps "[(i * 7 + i / 13) % 26]).collect();
    let mut mixed = float_csv(&mut rng, 500, 40);
    mixed.extend_from_slice(&random);
    mixed.extend_from_slice(&words);
    let corpus: Vec<(&str, Vec<u8>, &[u32])> = vec![
        ("empty", Vec::new(), &[0, 6]),
        ("zeros", vec![0u8; 5_000_000], &[0, 6, 9]),
        ("words", words, &[0, 1, 6, 9]),
        ("random", random, &[0, 6]),
        ("float csv", float_csv(&mut rng, 6000, 60), &[0, 3, 6, 9]),
        ("mixed", mixed, &[1, 6]),
        // Larger than the dictionary of presets 0 and 3, smaller than that of 6 and 9.
        ("far matches", far_matches(&mut rng, 3 << 20, 60_000), &[0, 3, 6, 9]),
        ("high ratio", high_ratio(&mut rng, 12 << 20), &[1, 6]),
    ];
    for (name, data, presets) in &corpus {
        for &preset in *presets {
            let xz = xz_native::compress(data, preset).expect("encode");
            round_trip(&format!("{name}, preset {preset}"), &xz, data);
        }
    }
    // Outputs far smaller than a chunk, and around the sizes where something changes.
    let base = float_csv(&mut rng, 2500, 8);
    for len in [1usize, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 100, 4095, 4096, 4097, 65_535, 65_536, 65_537, 100_000] {
        let xz = xz_native::compress(&base[..len], 6).expect("encode");
        round_trip(&format!("{len} bytes"), &xz, &base[..len]);
    }
    // Short runs of one byte, at the start and end of the destination.
    for len in 2..80usize {
        let data = vec![b'a'; len];
        round_trip(&format!("run of {len}"), &xz_native::compress(&data, 6).expect("encode"), &data);
        let mut data = b"xyz".to_vec();
        data.extend(std::iter::repeat_n(b"ab", len).flatten());
        round_trip(&format!("pairs {len}"), &xz_native::compress(&data, 6).expect("encode"), &data);
    }
}

/// Several blocks, with every kind of check.
#[test]
fn blocks_with_every_check() {
    let mut rng = StdRng::seed_from_u64(19);
    let mut data = float_csv(&mut rng, 9000, 30);
    data.extend_from_slice(&far_matches(&mut rng, 1 << 20, 20_000));
    data.extend_from_slice(&high_ratio(&mut rng, 5 << 20));
    for check in [Check::None, Check::Crc32, Check::Crc64, Check::Sha256] {
        for (preset, block_size) in [(0u32, 100_000u64), (1, 1 << 20), (6, 3_000_000)] {
            let opts = EncoderOptions::preset(preset).expect("preset").check(check).block_size(block_size);
            let xz = xz_native::compress_with_options(&data, &opts).expect("encode");
            let blocks = read_layout(&xz[..]).expect("layout").blocks.len();
            assert!(blocks as u64 >= data.len() as u64 / block_size, "{blocks} blocks");
            round_trip(&format!("{check:?}, preset {preset}, {blocks} blocks"), &xz, &data);
        }
    }
}

fn parts(seed: u64) -> Vec<Vec<u8>> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut v = Vec::new();
    for i in 0..9usize {
        let n = [0usize, 1, 70_000, 300_000, 2_200_000, 5_000_000][rng.random_range(0..6)] + i;
        let part: Vec<u8> = match i % 3 {
            // Incompressible: stored chunks, the first of which resets the dictionary (0x01).
            0 => (0..n).map(|_| rng.random()).collect(),
            1 => (0..n).map(|j| b"0123456789,.-e\n"[(j * 7 + j / 11 + i) % 15]).collect(),
            _ => (0..n).map(|j| if j % 97 < 60 { (j % 251) as u8 } else { rng.random_range(b'a'..b'h') }).collect(),
        };
        v.push(part);
    }
    v
}

/// Dictionary resets inside a block, empty blocks, and several streams with padding.
#[test]
fn resets_blocks_and_streams() {
    for (seed, check) in [(0u64, 4u8), (1, 1), (2, 10), (3, 0)] {
        let p = parts(seed);
        let want: Vec<u8> = p.concat();
        let refs: Vec<&[u8]> = p.iter().map(|x| &x[..]).collect();
        // One block holding every part.
        let one_block = stream(std::slice::from_ref(&refs), 1, check);
        round_trip(&format!("seed {seed}: one block"), &one_block, &want);
        // The parts over blocks (one empty) and two streams with different checks.
        let mut spread = stream(&[refs[..2].to_vec(), Vec::new(), refs[2..3].to_vec()], 6, check);
        spread.extend_from_slice(&[0; 8]);
        spread.extend_from_slice(&stream(&[refs[3..].to_vec(), Vec::new()], 0, [4, 10, 1, 4][seed as usize]));
        spread.extend_from_slice(&[0; 4]);
        assert!(xz_native::decompress(&spread).expect("the oracle accepts the file") == want);
        round_trip(&format!("seed {seed}: blocks and streams"), &spread, &want);
    }
    // A block without chunks has a check too, of no bytes; a wrong one must be refused.
    let p = parts(5);
    let refs: Vec<&[u8]> = p.iter().map(|x| &x[..]).collect();
    for check in [1u8, 4, 10] {
        let xz = stream(&[refs[..4].to_vec(), Vec::new(), refs[4..].to_vec()], 1, check);
        round_trip(&format!("check {check}: a block without chunks"), &xz, &p.concat());
        let layout = read_layout(&xz[..]).expect("layout");
        assert_eq!((layout.blocks.len(), layout.blocks[1].uncompressed), (3, 0));
        let mut bad = xz.clone();
        bad[layout.blocks[1].check_off as usize] ^= 0x10;
        assert!(Direct::new(&bad).is_some());
        let r = every_way(&format!("check {check}: wrong check of a block without chunks"), &bad, u64::MAX);
        assert_eq!(r, Err(Error::Corrupt("block check mismatch").to_string()));
    }
    // Streams without blocks, alone and between others.
    let empty = xz_native::compress(b"", 6).expect("encode");
    let some = xz_native::compress(b"some bytes", 6).expect("encode");
    round_trip("no block", &empty, b"");
    round_trip("no block, twice", &[&empty[..], &empty].concat(), b"");
    round_trip("no block between", &[&some[..], &empty, &[0; 4], &some].concat(), b"some bytessome bytes");
}

/// Damaged files: the same error or output as the streaming decoder.
#[test]
fn damage_gives_the_same_error() {
    let mut rng = StdRng::seed_from_u64(11);
    let mut data = float_csv(&mut rng, 800, 30);
    data.extend_from_slice(&high_ratio(&mut rng, 3 << 20));
    let single = xz_native::compress(&data, 6).expect("encode");
    let opts = EncoderOptions::preset(1).expect("preset").check(Check::Sha256).block_size(400_000);
    let blocks = xz_native::compress_with_options(&data, &opts).expect("encode");
    let p = parts(11);
    let refs: Vec<&[u8]> = p.iter().map(|x| &x[..]).collect();
    let resets = stream(&[refs[..5].to_vec(), refs[5..].to_vec()], 1, 4);
    let far = far_matches(&mut rng, 2 << 20, 20_000);
    let pending = xz_native::compress(&far, 6).expect("encode");
    for (name, xz, want, flips) in [("single", &single, &data, 150), ("blocks", &blocks, &data, 100), ("resets", &resets, &p.concat(), 40), ("pending", &pending, &far, 60)] {
        let mut in_place = 0;
        for case in 0..flips {
            let mut bad = xz.clone();
            // Half of the flips near the checks, index and footer; the others anywhere.
            let at = if case % 2 == 0 { rng.random_range(0..bad.len()) } else { bad.len() - 1 - rng.random_range(0..200.min(bad.len())) };
            bad[at] ^= 1 << rng.random_range(0..8);
            in_place += Direct::new(&bad).is_some() as usize;
            if let Ok(out) = every_way(&format!("{name}, bit flipped in byte {at}"), &bad, u64::MAX) {
                assert!(out == *want, "{name}: a flipped bit in byte {at} gave other output without an error");
            }
        }
        // Flips in the compressed data, which leave the container valid.
        assert!(in_place >= flips / 4, "{name}: only {in_place} of {flips} damaged files were decoded in place");
        for cut in [0, 5, 12, 40, xz.len() / 2, xz.len() - 13, xz.len() - 1] {
            assert!(every_way(&format!("{name}, cut at {cut}"), &xz[..cut], u64::MAX).is_err(), "{name}: cut at {cut}");
        }
    }
    // Every bit of the stored check of a small file, and of the bytes after it.
    let small = xz_native::compress(&data[..3000], 6).expect("encode");
    for bit in (small.len() - 44) * 8..small.len() * 8 {
        let mut bad = small.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        assert!(every_way(&format!("small, bit {bit}"), &bad, u64::MAX).is_err(), "bit {bit}");
    }
}

/// Wrong sizes in the index or a chunk header, with every checksum made right.
#[test]
fn sizes_that_lie() {
    let mut rng = StdRng::seed_from_u64(3);
    let data = float_csv(&mut rng, 3000, 12);
    let half = data.len() / 2;
    let blocks = || -> Vec<RawBlock> {
        [&data[..half], &data[half..]]
            .iter()
            .map(|part| {
                let (chunks, dict) = chunks_of(&xz_native::compress(part, 6).expect("encode"));
                RawBlock { dict_code: dict_code(dict), chunks, data: part.to_vec(), index_lie: 0 }
            })
            .collect()
    };
    round_trip("no lie", &raw_stream(&blocks(), 4), &data);
    // The index gives another size for a block than its chunks do.
    for lie in [[1, 0], [-1, 0], [0, 1], [0, -1], [100_000_000_000, 0], [0, -1000], [5, -5]] {
        let mut raw = blocks();
        (raw[0].index_lie, raw[1].index_lie) = (lie[0], lie[1]);
        let xz = raw_stream(&raw, 4);
        assert!(Direct::new(&xz).is_none(), "a lying index must not size the destination");
        let r = every_way(&format!("index off by {lie:?}"), &xz, u64::MAX);
        assert_eq!(r, Err(Error::Corrupt("index record differs from the block it describes").to_string()));
    }
    // A chunk header gives another size than its data decodes to; the index agrees with it.
    for (which, lie) in [(0usize, 1i64), (0, -1), (1, 1), (1, -1), (1, 70_000), (0, -2000)] {
        let mut raw = blocks();
        let b = &mut raw[which];
        // The first chunk of the block.
        let h = parse_header(&b.chunks).expect("header").expect("chunk");
        assert_eq!(h.kind, ChunkKind::LzmaDictReset);
        assert!(h.unpacked > 4000, "a first chunk of {} bytes", h.unpacked);
        let unpacked = (h.unpacked as i64 + lie) as u32 - 1;
        assert!(unpacked < 1 << 21);
        b.chunks[0] = (b.chunks[0] & 0xE0) | (unpacked >> 16) as u8;
        b.chunks[1] = (unpacked >> 8) as u8;
        b.chunks[2] = unpacked as u8;
        b.data.resize((b.data.len() as i64 + lie) as usize, b'?');
        let xz = raw_stream(&raw, 4);
        let d = Direct::new(&xz).expect("the container is consistent");
        assert_eq!(d.size() as i64, data.len() as i64 + lie);
        let r = every_way(&format!("chunk of block {which} off by {lie}"), &xz, u64::MAX);
        assert!(r.is_err(), "chunk of block {which} off by {lie}");
    }
}

/// A match must not reach before the start of its block, nor beyond the dictionary size.
#[test]
fn matches_stay_inside_block_and_dictionary() {
    let mut rng = StdRng::seed_from_u64(29);
    // Stored random bytes, then an LZMA chunk of matches into them.
    let mut data = vec![0u8; 150_000];
    rng.fill(&mut data[..]);
    data.extend_from_within(..60_000);
    let (chunks, dict) = chunks_of(&xz_native::compress(&data, 6).expect("encode"));
    let mut headers = Vec::new();
    let mut off = 0;
    while off < chunks.len() {
        let h = parse_header(&chunks[off..]).expect("header").expect("chunk");
        headers.push((off, h));
        off += h.header_len as usize + h.packed as usize;
    }
    // Where the LZMA chunks begin, and what the stored ones before them hold.
    let first_lzma = headers.iter().position(|(_, h)| h.kind.is_lzma()).expect("an LZMA chunk");
    assert!(first_lzma > 0, "the random part should be stored");
    let (cut, h) = headers[first_lzma];
    assert_eq!(h.kind, ChunkKind::LzmaPropsReset, "the first LZMA chunk after stored ones sets the properties");
    let stored: usize = headers[..first_lzma].iter().map(|(_, h)| h.unpacked as usize).sum();
    assert!(stored >= 100_000 && stored < data.len());

    // As encoded: fine.
    let whole = RawBlock { dict_code: dict_code(dict), chunks: chunks.clone(), data: data.clone(), index_lie: 0 };
    round_trip("as encoded", &raw_stream(&[whole], 4), &data);

    // The LZMA chunks as a block of their own (control 0xE0 instead of 0xC0), with the
    // check of the right bytes: its matches reach before the block.
    let mut tail = chunks[cut..].to_vec();
    tail[0] |= 0x20;
    let two = [
        RawBlock { dict_code: dict_code(dict), chunks: chunks[..cut].to_vec(), data: data[..stored].to_vec(), index_lie: 0 },
        RawBlock { dict_code: dict_code(dict), chunks: tail, data: data[stored..].to_vec(), index_lie: 0 },
    ];
    let xz = raw_stream(&two, 4);
    assert!(Direct::new(&xz).is_some());
    let r = every_way("matches before the block", &xz, u64::MAX);
    assert_eq!(r, Err(Error::Corrupt("match distance beyond the dictionary").to_string()));

    // The same as two parts of one block, the second after a dictionary reset.
    let mut joined = chunks.clone();
    joined[cut] |= 0x20;
    let one = RawBlock { dict_code: dict_code(dict), chunks: joined, data: data.clone(), index_lie: 0 };
    let xz = raw_stream(&[one], 4);
    assert!(Direct::new(&xz).is_some());
    let r = every_way("matches before the dictionary reset", &xz, u64::MAX);
    assert_eq!(r, Err(Error::Corrupt("match distance beyond the dictionary").to_string()));

    // The whole block with a dictionary of 4 KiB in its header: the matches reach further.
    let small = RawBlock { dict_code: 0, chunks, data: data.clone(), index_lie: 0 };
    let xz = raw_stream(&[small], 4);
    assert!(Direct::new(&xz).is_some());
    let r = every_way("matches beyond the dictionary size", &xz, u64::MAX);
    assert_eq!(r, Err(Error::Corrupt("match distance beyond the dictionary").to_string()));
}

/// What the direct path leaves to the streaming decoders.
#[test]
fn other_input_goes_through_the_streaming_decoder() {
    let mut rng = StdRng::seed_from_u64(31);
    let data = float_csv(&mut rng, 2000, 10);
    let opts = EncoderOptions::preset(1).expect("preset").filters(vec![xz_native::Filter::delta(4).expect("distance")]).block_size(50_000);
    let filtered = xz_native::compress_with_options(&data, &opts).expect("encode");
    assert!(Direct::new(&filtered).is_none(), "a filtered block cannot be decoded in place");
    assert_eq!(every_way("delta filter", &filtered, u64::MAX), Ok(data.clone()));
    let lzma = xz_native::compress_lzma(&data, 6).expect("encode");
    assert!(Direct::new(&lzma).is_none());
    assert_eq!(text(decompress_to_vec(&lzma, Options::default())), Ok(data.clone()));
    for junk in [&b""[..], b"\xFD7zXZ", b"not a compressed file at all", &[0u8; 64]] {
        assert!(Direct::new(junk).is_none());
        assert!(every_way("junk", junk, u64::MAX).is_err());
    }
}

/// The memory limit refuses a file as the streaming decoder does.
#[test]
fn memory_limit() {
    let mut rng = StdRng::seed_from_u64(37);
    let data = float_csv(&mut rng, 3000, 10);
    let xz = xz_native::compress(&data, 6).expect("encode");
    for limit in [0u64, 1 << 20, (16 << 20) - 1] {
        let r = every_way(&format!("limit {limit}"), &xz, limit);
        assert_eq!(r, Err(Error::MemLimit { needed: 16 << 20, limit }.to_string()));
    }
    assert_eq!(every_way("limit 16 MiB", &xz, 16 << 20), Ok(data));
}

/// Progress calls, a progress call that stops the decode, and a destination of a wrong size.
#[test]
fn progress_and_misuse() {
    let mut rng = StdRng::seed_from_u64(41);
    let data = float_csv(&mut rng, 40_000, 20);
    let opts = EncoderOptions::preset(1).expect("preset").block_size(500_000);
    let xz = xz_native::compress_with_options(&data, &opts).expect("encode");
    let d = Direct::new(&xz).expect("in place");
    assert_eq!(d.size(), data.len());
    let mut out = vec![0u8; d.size()];
    let mut seen = Vec::new();
    d.decode(&mut out, u64::MAX, &mut |done| {
        seen.push(done);
        Ok(())
    })
    .expect("decode");
    assert!(out == data);
    assert!(seen.len() > 5, "{} calls", seen.len());
    assert!(seen.is_sorted() && *seen.last().expect("a call") == data.len() as u64);

    let mut calls = 0;
    let r = d.decode(&mut out, u64::MAX, &mut |_| {
        calls += 1;
        if calls == 2 { Err(std::io::Error::other("enough")) } else { Ok(()) }
    });
    assert!(matches!(r, Err(Error::Io(e)) if e.to_string() == "enough"));
    assert_eq!(calls, 2);
    for len in [0, data.len() - 1, data.len() + 1] {
        let mut out = vec![0u8; len];
        assert!(matches!(d.decode(&mut out, u64::MAX, &mut |_| Ok(())), Err(Error::Io(_))));
    }
}

/// The parts are counted as the parallel decoder counts its tasks.
#[test]
fn parts_are_the_tasks_of_the_parallel_decoder() {
    let tasks = |xz: &[u8], min_task_out: u64| {
        let par = ParOptions { threads: 2, min_task_out, ..ParOptions::default() };
        decompress_parallel(xz, par, &mut |_| Ok(())).expect("parallel").tasks as usize
    };
    let mut files = vec![xz_native::compress(b"", 6).expect("encode"), xz_native::compress(&vec![b'q'; 9 << 20], 1).expect("encode")];
    for seed in 0..3 {
        let p = parts(seed);
        let refs: Vec<&[u8]> = p.iter().map(|x| &x[..]).collect();
        files.push(stream(std::slice::from_ref(&refs), 1, 4));
        let mut spread = stream(&[refs[..2].to_vec(), Vec::new(), refs[2..3].to_vec()], 6, 1);
        spread.extend_from_slice(&stream(&[refs[3..].to_vec(), Vec::new()], 0, 10));
        files.push(spread);
    }
    let mut counts = Vec::new();
    for xz in &files {
        let d = Direct::new(xz).expect("in place");
        for min_task_out in [0, 100_000, 3 << 20, u64::MAX] {
            assert_eq!(d.parts(min_task_out), tasks(xz, min_task_out), "minimum {min_task_out}");
            counts.push(d.parts(min_task_out));
        }
    }
    assert_eq!(counts[..8], [0, 0, 0, 0, 1, 1, 1, 1]);
    assert!(counts.iter().any(|&n| n > 5));
}

/// Every sample file of the XZ Utils test suite: the same outcome as the streaming decoder.
#[test]
fn upstream_sample_files() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/xz-files");
    let (mut files, mut in_place, mut failed_in_place) = (0, 0, 0);
    for entry in std::fs::read_dir(dir).expect("sample files") {
        let path = entry.expect("entry").path();
        let name = path.file_name().expect("name").to_string_lossy().into_owned();
        if !(name.ends_with(".xz") || name.ends_with(".lzma") || name.ends_with(".lz")) {
            continue;
        }
        let file = std::fs::read(&path).expect("read");
        files += 1;
        let r = every_way(&name, &file, u64::MAX);
        if Direct::new(&file).is_some() {
            in_place += 1;
            failed_in_place += r.is_err() as usize;
        }
    }
    assert!(files >= 90, "{files} sample files");
    // Good files without filters, and bad files whose container is whole.
    assert!(in_place >= 20 && failed_in_place >= 5, "{in_place} in place, {failed_in_place} of them bad");
}
