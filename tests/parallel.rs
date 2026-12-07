//! The parallel decoder against the sequential one and `xz-native`, on files with several
//! restart points: dictionary resets inside one block (what 7-Zip's multithreaded LZMA2
//! encoder writes into a single `.xz` block), several blocks, several streams.

use blazing_xz::check::{crc32, crc64_update};
use blazing_xz::par::{decompress_parallel, ParOptions, ParStats};
use blazing_xz::{read_layout, Options};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

fn vli(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// The LZMA2 chunks of a `.xz` file of at most one block, without the end marker, and its
/// dictionary size.
fn chunks_of(xz: &[u8]) -> (Vec<u8>, u32) {
    let layout = read_layout(xz).expect("layout");
    if layout.blocks.is_empty() {
        return (Vec::new(), 0); // empty input: a stream without blocks
    }
    assert_eq!(layout.blocks.len(), 1);
    let b = &layout.blocks[0];
    let (s, e) = (b.payload_off as usize, (b.payload_off + b.payload_len) as usize);
    assert_eq!(xz[e - 1], 0);
    (xz[s..e - 1].to_vec(), b.dict_size)
}

/// One stream with CRC64 checks. Each block is a list of parts; every part is compressed
/// on its own and their chunks are concatenated, so each part starts with a dictionary
/// reset inside the block.
fn stream(blocks: &[Vec<&[u8]>], preset: u32) -> Vec<u8> {
    let mut xz = vec![0xFD, b'7', b'z', b'X', b'Z', 0, 0, 4];
    xz.extend_from_slice(&crc32(&[0, 4]).to_le_bytes());
    let mut records = Vec::new();
    for parts in blocks {
        let mut payload = Vec::new();
        let mut dict = 0u32;
        let (mut crc, mut size) = (0u64, 0u64);
        for part in parts {
            let (chunks, d) = chunks_of(&xz_native::compress(part, preset).expect("encode"));
            payload.extend_from_slice(&chunks);
            dict = dict.max(d);
            crc = crc64_update(crc, part);
            size += part.len() as u64;
        }
        payload.push(0);
        let dict_byte = (0..=40u8).find(|&b| (2 | (b as u32 & 1)) << (b as u32 / 2 + 11) >= dict).unwrap();
        let mut header = vec![2, 0, 0x21, 1, dict_byte, 0, 0, 0];
        header.extend_from_slice(&crc32(&header).to_le_bytes());
        xz.extend_from_slice(&header);
        xz.extend_from_slice(&payload);
        xz.resize(xz.len() + (4 - payload.len() % 4) % 4, 0);
        xz.extend_from_slice(&crc.to_le_bytes());
        records.push((header.len() as u64 + payload.len() as u64 + 8, size));
    }
    let mut index = vec![0];
    vli(records.len() as u64, &mut index);
    for (unpadded, uncompressed) in records {
        vli(unpadded, &mut index);
        vli(uncompressed, &mut index);
    }
    index.resize(index.len().div_ceil(4) * 4, 0);
    index.extend_from_slice(&crc32(&index).to_le_bytes());
    xz.extend_from_slice(&index);
    let mut tail = ((index.len() / 4 - 1) as u32).to_le_bytes().to_vec();
    tail.extend_from_slice(&[0, 4]);
    xz.extend_from_slice(&crc32(&tail).to_le_bytes());
    xz.extend_from_slice(&tail);
    xz.extend_from_slice(b"YZ");
    xz
}

fn par(xz: &[u8], opts: ParOptions) -> blazing_xz::Result<(Vec<u8>, ParStats)> {
    let mut out = Vec::new();
    let st = decompress_parallel(std::io::Cursor::new(xz), opts, &mut |b| {
        out.extend_from_slice(b);
        Ok(())
    })?;
    Ok((out, st))
}

fn opts(threads: usize) -> ParOptions {
    ParOptions { threads, min_task_out: 0, ..ParOptions::default() }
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

#[test]
fn resets_inside_a_block_blocks_and_streams() {
    for seed in 0..4u64 {
        let p = parts(seed);
        let want: Vec<u8> = p.concat();
        let refs: Vec<&[u8]> = p.iter().map(|x| &x[..]).collect();
        // One block holding every part; then the same parts spread over blocks and streams.
        let one_block = stream(std::slice::from_ref(&refs), 1);
        let mut spread = stream(&[refs[..2].to_vec(), refs[2..3].to_vec()], 6);
        spread.extend_from_slice(&[0; 8]);
        spread.extend_from_slice(&stream(&[refs[3..].to_vec()], 0));
        for (name, xz) in [("one block", &one_block), ("blocks and streams", &spread)] {
            assert!(xz_native::decompress(xz).expect("oracle accepts the file") == want, "{name}: oracle");
            let mut seq = Vec::new();
            blazing_xz::decompress(&xz[..], &mut seq, Options::default()).expect("sequential");
            assert!(seq == want, "{name}: sequential output differs");
            for threads in [1, 2, 5] {
                // Tasks handed over whole (the default limits), then streamed in pieces.
                for queue_bytes in [ParOptions::default().queue_bytes, 1] {
                    let (out, st) = par(xz, ParOptions { queue_bytes, ..opts(threads) }).expect("parallel");
                    assert!(out == want, "{name}, {threads} threads, queue {queue_bytes}: output differs");
                    // Empty parts have no chunk, so they are not tasks.
                    assert_eq!(st.tasks as usize, p.iter().filter(|x| !x.is_empty()).count(), "{name}");
                    assert_eq!(st.bytes as usize, want.len());
                }
            }
            // Tasks merged up to a minimum size, and an output queue of one piece.
            let o = ParOptions { threads: 3, min_task_out: 3 << 20, queue_bytes: 1, ..ParOptions::default() };
            let (out, st) = par(xz, o).expect("parallel, merged tasks");
            assert!(out == want, "{name}: merged tasks: output differs");
            assert!((st.tasks as usize) < p.len());
        }
    }
}

#[test]
fn single_chain_files_decode_as_one_task() {
    let mut rng = StdRng::seed_from_u64(3);
    let data: Vec<u8> = (0..9_000_000).map(|j| if j % 5 == 0 { rng.random_range(b'0'..=b'9') } else { b"ab,\n"[j % 4] }).collect();
    for preset in [0, 6] {
        let xz = xz_native::compress(&data, preset).unwrap();
        let (out, st) = par(&xz, opts(4)).expect("parallel");
        assert!(out == data);
        assert_eq!(st.tasks, 1);
    }
    let (out, st) = par(&xz_native::compress(b"", 6).unwrap(), opts(4)).expect("empty");
    assert!(out.is_empty() && st.tasks == 0 && st.streams == 1);
}

#[test]
fn damage_is_an_error_never_wrong_output() {
    let p = parts(11);
    let want: Vec<u8> = p.concat();
    let refs: Vec<&[u8]> = p.iter().map(|x| &x[..]).collect();
    let xz = stream(&[refs[..5].to_vec(), refs[5..].to_vec()], 1);
    let mut rng = StdRng::seed_from_u64(5);
    let mut errors = 0;
    for case in 0..60 {
        let mut bad = xz.clone();
        if case % 10 == 9 {
            bad.truncate(rng.random_range(0..xz.len()));
        } else {
            let at = rng.random_range(0..xz.len());
            bad[at] ^= 1 << rng.random_range(0..8);
        }
        let queue_bytes = if case % 2 == 0 { 1 } else { ParOptions::default().queue_bytes };
        match par(&bad, ParOptions { queue_bytes, ..opts(1 + case % 4) }) {
            Err(_) => errors += 1,
            Ok((out, _)) => assert!(out == want, "case {case}: damaged input gave different output without an error"),
        }
    }
    assert!(errors >= 55, "only {errors} of 60 damaged inputs were rejected");
}

#[test]
fn a_failing_consumer_stops_the_decode() {
    let p = parts(2);
    let refs: Vec<&[u8]> = p.iter().map(|x| &x[..]).collect();
    let xz = stream(&[refs], 1);
    let mut seen = 0usize;
    let res = decompress_parallel(std::io::Cursor::new(&xz[..]), opts(4), &mut |b| {
        seen += b.len();
        if seen > 100_000 {
            return Err(std::io::Error::other("stop"));
        }
        Ok(())
    });
    assert!(matches!(res, Err(blazing_xz::Error::Io(_))));
}
