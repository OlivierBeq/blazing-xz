//! End-to-end timing from the file on disk to the last decompressed byte. Prints the best
//! time of ROUNDS in seconds and the number of bytes decompressed.
//!
//! Usage: cargo run --release --example e2e -- FILE MODE ROUNDS
//!
//! Modes: `stream` (`decompress`, on the calling thread), `thread` (`decompress_file`: the
//! file is read ahead on a second thread), `reader[:THREADS]` (`Reader`),
//! `native` (`xz-native` over a 1 MiB `BufReader`), `auto[:THREADS]` (`xz-native`'s
//! `AutoReader`, any format, with that many threads).
use std::io::{Read, Write};
use std::time::Instant;

struct Count(u64);
impl Write for Count {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0 += b.len() as u64;
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let rounds: usize = a[3].parse().unwrap();
    let opts = blazing_xz::Options::default;
    let mut best = f64::MAX;
    let mut bytes = 0;
    for _ in 0..rounds {
        let t = Instant::now();
        let mut sink = Count(0);
        match a[2].as_str() {
            "stream" => {
                let f = blazing_xz::FileInput::open(&a[1]).expect("open");
                blazing_xz::decompress(&f, &mut sink, opts()).expect("decode");
            }
            "thread" => {
                blazing_xz::decompress_file(&a[1], &mut sink, opts()).expect("decode");
            }
            "native" => {
                let f = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(&a[1]).expect("open"));
                let mut rdr = xz_native::XzReader::new(f);
                let mut buf = vec![0u8; 4 << 20];
                loop {
                    let n = rdr.read(&mut buf).expect("xz-native read");
                    if n == 0 {
                        break;
                    }
                    sink.0 += n as u64;
                }
            }
            // `reader[:THREADS]`: the pull interface, read through a 4 MiB buffer.
            m if m.starts_with("reader") => {
                let threads = m.split(':').nth(1).map_or(1, |t| t.parse().expect("threads"));
                let o = blazing_xz::ReaderOptions { threads, ..Default::default() };
                let mut rdr = blazing_xz::Reader::open(&a[1], o).expect("open");
                let mut buf = vec![0u8; 4 << 20];
                loop {
                    let n = rdr.read(&mut buf).expect("read");
                    if n == 0 {
                        break;
                    }
                    sink.0 += n as u64;
                }
            }
            // `auto:THREADS`: `xz-native`'s `AutoReader` (any format) with that many threads.
            m if m.starts_with("auto") => {
                let threads = m.split(':').nth(1).map_or(1, |t| t.parse().expect("threads"));
                let f = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(&a[1]).expect("open"));
                let o = xz_native::DecoderOptions::new().threads(threads);
                let mut rdr = xz_native::AutoReader::with_options(f, o);
                let mut buf = vec![0u8; 4 << 20];
                loop {
                    let n = rdr.read(&mut buf).expect("xz-native read");
                    if n == 0 {
                        break;
                    }
                    sink.0 += n as u64;
                }
            }
            m => panic!("unknown mode {m}"),
        }
        best = best.min(t.elapsed().as_secs_f64());
        bytes = sink.0;
    }
    println!("{best:.4} {bytes}");
}
