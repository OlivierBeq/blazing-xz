//! Times the decoder on the first MAX_MIB of output of one file and prints the best time of
//! ROUNDS in seconds, for tracking the effect of single changes. `--ref` times
//! `xz_native::XzReader` (4 MiB buffer) instead.
//!
//! `--stats` prints every round's time and the system's counters on stderr.
//! `--out=MODE` keeps the whole output in memory: `keep` (`decompress_slice` into a buffer of
//! the final size), `grow` (into a growing `Vec`) or `direct` (`decompress_to_vec`); beyond
//! MAX_MIB only the leading chunks that fit. `--threads=N`: `keep` and `grow` in parallel.
//!
//! Usage: cargo run --release --example track -- FILE.xz MAX_MIB ROUNDS [--ref] [--stats]
//!        [--out=keep|grow|direct] [--threads=N]

use std::io::{Read, Write};
use std::time::Instant;

struct Limit {
    left: usize,
    /// Bytes received so far.
    seen: usize,
}
impl Write for Limit {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Err(std::io::Error::other("limit"));
        }
        self.left = self.left.saturating_sub(b.len());
        self.seen += b.len();
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The calling thread's processor time, switches, page faults and, where available,
/// instruction and cycle counts (Linux only).
struct Counters {
    /// The hardware counters that could be opened: instructions, then cycles.
    hardware: Vec<(&'static str, std::fs::File)>,
}

/// One reading of `Counters`.
#[derive(Default)]
struct Reading {
    cpu: f64,
    switches: i64,
    faults: i64,
    hardware: Vec<u64>,
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
impl Counters {
    const AVAILABLE: bool = true;

    fn open() -> Self {
        use std::os::fd::FromRawFd;
        extern "C" {
            fn syscall(number: std::ffi::c_long, ...) -> std::ffi::c_long;
        }
        const PERF_EVENT_OPEN: std::ffi::c_long = if cfg!(target_arch = "x86_64") { 298 } else { 241 };
        let mut hardware = Vec::new();
        // Kind 0 is a hardware counter; number 1 counts instructions, number 0 cycles.
        for (name, number) in [("instructions", 1u64), ("cycles", 0)] {
            // `struct perf_event_attr` version 0, excluding kernel and hypervisor.
            let mut attr = [0u64; 8];
            attr[0] = 64 << 32;
            attr[1] = number;
            attr[5] = 1 << 5 | 1 << 6;
            // SAFETY: the block is valid for the size it states.
            let fd = unsafe { syscall(PERF_EVENT_OPEN, attr.as_ptr(), 0i64, -1i64, -1i64, 0u64) };
            if fd >= 0 {
                // SAFETY: a new descriptor that nothing else owns.
                hardware.push((name, unsafe { std::fs::File::from_raw_fd(fd as i32) }));
            }
        }
        Self { hardware }
    }

    fn read(&mut self) -> Reading {
        extern "C" {
            fn getrusage(who: std::ffi::c_int, usage: *mut [i64; 18]) -> std::ffi::c_int;
        }
        // `struct rusage` of 64-bit Linux.
        let mut u = [0i64; 18];
        // SAFETY: 1 is `RUSAGE_THREAD`, and the block has the size of the structure.
        unsafe { getrusage(1, &mut u) };
        let mut hardware = Vec::new();
        for (_, f) in &mut self.hardware {
            let mut v = [0u8; 8];
            hardware.push(if f.read_exact(&mut v).is_ok() { u64::from_ne_bytes(v) } else { 0 });
        }
        Reading { cpu: (u[0] + u[2]) as f64 + (u[1] + u[3]) as f64 / 1e6, switches: u[17], faults: u[8] + u[9], hardware }
    }
}

#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
impl Counters {
    const AVAILABLE: bool = false;

    fn open() -> Self {
        Self { hardware: Vec::new() }
    }

    fn read(&mut self) -> Reading {
        Reading::default()
    }
}

/// The current clock frequency in GHz, timed with a one-cycle-per-turn loop.
fn clock_ghz() -> Option<f64> {
    const TURNS: u64 = 1 << 22;
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        // The fastest of a few short runs.
        let mut seconds = f64::MAX;
        for _ in 0..4 {
            let t = Instant::now();
            // SAFETY: the loop changes one register and the flags.
            unsafe {
                #[cfg(target_arch = "x86_64")]
                std::arch::asm!("2:", "dec {n}", "jnz 2b", n = inout(reg) TURNS => _, options(nomem, nostack));
                #[cfg(target_arch = "aarch64")]
                std::arch::asm!("2:", "subs {n}, {n}, #1", "b.ne 2b", n = inout(reg) TURNS => _, options(nomem, nostack));
            }
            seconds = seconds.min(t.elapsed().as_secs_f64());
        }
        Some(TURNS as f64 / seconds / 1e9)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = TURNS;
        None
    }
}

/// A buffer of the final size, filled front to back.
struct Fixed {
    buf: Vec<u8>,
    pos: usize,
}
impl Write for Fixed {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.get_mut(self.pos..self.pos + b.len()).ok_or_else(|| std::io::Error::other("more output than declared"))?.copy_from_slice(b);
        self.pos += b.len();
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The leading chunks of the first block that fit in `cap` bytes, decoded as
/// `decompress_to_vec` does.
fn direct_prefix(data: &[u8], cap: usize) -> Vec<u8> {
    use blazing_xz::block::BlockDecoder;
    let layout = blazing_xz::read_layout(data).expect("layout");
    let b = &layout.blocks[0];
    let mut out = vec![0u8; cap];
    blazing_xz::prefer_huge_pages(out.as_ptr(), cap);
    let mut dec = BlockDecoder::without_window(b.dict_size, u64::MAX).expect("decoder");
    let mut ck = blazing_xz::check::Checker::new(b.check);
    let (mut off, end) = (b.payload_off as usize, (b.payload_off + b.payload_len) as usize - 1);
    let mut pos = 0;
    while off < end {
        let hdr = blazing_xz::scan::parse_header(&data[off..end]).expect("chunk header").expect("a chunk");
        let (start, len) = (off + hdr.header_len as usize, hdr.unpacked as usize);
        if cap - pos < len {
            break;
        }
        let seen = dec.decode_at_pieces(&hdr, &data[start..], &mut out, pos, Some(&mut |piece: &[u8]| ck.update(piece))).expect("decode");
        ck.update(&out[pos + seen..pos + len]);
        pos += len;
        off = start + hdr.packed as usize;
    }
    out.truncate(pos);
    out
}

/// One decode for `--out`, returning the output.
fn decode_keeping(mode: &str, data: &[u8], threads: usize, limit: usize) -> Vec<u8> {
    use blazing_xz::par::{decompress_parallel, ParOptions};
    let par = ParOptions { threads, ..ParOptions::default() };
    let opts = blazing_xz::Options::default();
    let size = blazing_xz::read_layout(data).expect("layout").uncompressed_size() as usize;
    let whole = size <= limit;
    assert!(whole || (threads == 1 && mode != "grow"), "a part of a file: keep or direct, on one thread");
    match mode {
        "keep" => {
            let mut out = Fixed { buf: vec![0u8; size.min(limit)], pos: 0 };
            blazing_xz::prefer_huge_pages(out.buf.as_ptr(), out.buf.len());
            if threads > 1 {
                decompress_parallel(data, par, &mut |b| out.write_all(b)).expect("decode");
            } else {
                match blazing_xz::decompress_slice(data, &mut out, opts) {
                    Ok(_) => {}
                    // The first chunk that does not fit ends the decode of a part.
                    Err(blazing_xz::Error::Io(_)) if !whole => {}
                    Err(e) => panic!("decode failed: {e}"),
                }
            }
            assert!(out.pos == size || !whole);
            out.buf.truncate(out.pos);
            out.buf
        }
        "grow" => {
            let mut out = Vec::new();
            if threads > 1 {
                decompress_parallel(data, par, &mut |b| out.write_all(b)).expect("decode");
            } else {
                blazing_xz::decompress_slice(data, &mut out, opts).expect("decode");
            }
            out
        }
        "direct" if whole => blazing_xz::decompress_to_vec(data, opts).expect("decode"),
        "direct" => direct_prefix(data, limit),
        other => panic!("unknown --out mode: {other}"),
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let limit = a[2].parse::<usize>().unwrap() << 20;
    let rounds: usize = a[3].parse().unwrap();
    let reference = a[4..].iter().any(|s| s == "--ref");
    let stats = a[4..].iter().any(|s| s == "--stats");
    let out_mode = a[4..].iter().find_map(|s| s.strip_prefix("--out="));
    let threads: usize = a[4..].iter().find_map(|s| s.strip_prefix("--threads=")).map_or(1, |n| n.parse().expect("thread count"));
    let data = std::fs::read(&a[1]).expect("read input");
    let mut buf = vec![0u8; 4 << 20];
    let mut counters = if stats { Counters::open() } else { Counters { hardware: Vec::new() } };
    // Per round: seconds, output bytes, and what the counters gained.
    let mut seen: Vec<(f64, usize, Reading)> = Vec::new();
    // The clock frequency after each round.
    let mut ghz: Vec<f64> = Vec::new();
    for _ in 0..rounds {
        let before = if stats { counters.read() } else { Reading::default() };
        let t = Instant::now();
        let mut total = 0;
        // Dropped after the clock is read.
        let mut kept = Vec::new();
        if let Some(mode) = out_mode {
            kept = decode_keeping(mode, &data, threads, limit);
            total = kept.len();
        } else if reference {
            let mut rdr = xz_native::XzReader::new(&data[..]);
            while total < limit {
                let n = rdr.read(&mut buf).expect("xz-native read");
                if n == 0 {
                    break;
                }
                total += n;
            }
        } else {
            let mut sink = Limit { left: limit, seen: 0 };
            match blazing_xz::decompress_slice(&data[..], &mut sink, blazing_xz::Options::default()) {
                Ok(_) | Err(blazing_xz::Error::Io(_)) => {}
                Err(e) => panic!("decode failed: {e}"),
            }
            total = sink.seen;
        }
        let seconds = t.elapsed().as_secs_f64();
        drop(kept);
        let mut gained = Reading::default();
        if stats {
            let after = counters.read();
            gained = Reading {
                cpu: after.cpu - before.cpu,
                switches: after.switches - before.switches,
                faults: after.faults - before.faults,
                hardware: after.hardware.iter().zip(&before.hardware).map(|(x, y)| x - y).collect(),
            };
            ghz.extend(clock_ghz());
        }
        seen.push((seconds, total, gained));
    }
    let best = seen.iter().map(|r| r.0).fold(f64::MAX, f64::min);
    println!("{best:.4}");
    if stats {
        let times: Vec<String> = seen.iter().map(|r| format!("{:.4}", r.0)).collect();
        let mut line = format!("rounds {}", times.join(" "));
        // The counters of the fastest round.
        let (seconds, bytes, got) = seen.iter().min_by(|x, y| x.0.total_cmp(&y.0)).expect("a round");
        if Counters::AVAILABLE {
            line += &format!(" | cpu {:.1}% | switches {} | faults {}", 100.0 * got.cpu / seconds, got.switches, got.faults);
        }
        if !ghz.is_empty() {
            let (low, high) = (ghz.iter().copied().fold(f64::MAX, f64::min), ghz.iter().copied().fold(0.0, f64::max));
            line += &format!(" | GHz {low:.2} to {high:.2}");
        }
        for ((name, _), value) in counters.hardware.iter().zip(&got.hardware) {
            line += &format!(" | {name} {value} ({:.2} per byte)", *value as f64 / (*bytes).max(1) as f64);
        }
        eprintln!("{line}");
    }
}
