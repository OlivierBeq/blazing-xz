//! The memory of the byte window.
//!
//! The window is flat: when it is full, its last `dict_size` bytes go back to the front (the
//! "slide"). With a large dictionary, copying them costs time and evicts the history from
//! the caches.
//!
//! On Linux the window is mapped directly, aligned to the huge-page size, and the slide moves
//! its pages instead of their bytes (`mremap`): the bytes stay where they are in physical
//! memory, and so in the caches; only their addresses change. The slide distance is rounded
//! down to a whole number of 2 MiB units for that. Everywhere else, for small windows, and
//! whenever the kernel refuses, the window is a `Vec` and the slide is a copy.

use std::ops::{Deref, DerefMut};

/// Windows below this many bytes stay in a `Vec`: their slide copies little.
const MAP_MIN: usize = 16 << 20;

pub struct WinBuf {
    vec: Vec<u8>,
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    map: Option<map::Map>,
}

impl WinBuf {
    /// A zeroed window of at least `len` bytes. `mode`: 0 = always a `Vec`, 1 = mapped where
    /// possible and sliding by moving pages, 2 = mapped but sliding by copying.
    pub fn new(len: usize, mode: u8) -> Self {
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if len >= MAP_MIN && mode != 0 {
            if let Some(m) = map::Map::new(len, mode == 1) {
                return Self { vec: Vec::new(), map: Some(m) };
            }
        }
        let _ = (MAP_MIN, mode);
        Self {
            vec: vec![0; len],
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            map: None,
        }
    }

    /// Brings the bytes `from..to` towards the front and returns how far they moved (at most
    /// `from`; a position `p` becomes `p - shift`). Bytes outside that range are unspecified
    /// afterwards.
    pub fn slide(&mut self, from: usize, to: usize) -> usize {
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if let Some(m) = &mut self.map {
            if let Some(shift) = m.rotate(from) {
                return shift;
            }
        }
        self.copy_within(from..to, 0);
        from
    }
}

impl Deref for WinBuf {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if let Some(m) = &self.map {
            return m.bytes();
        }
        &self.vec
    }
}

impl DerefMut for WinBuf {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if let Some(m) = &mut self.map {
            return m.bytes_mut();
        }
        &mut self.vec
    }
}

/// Asks for huge pages behind the whole 2 MiB units of `len` bytes at `addr`, before they are
/// written. Only has an effect on Linux with `transparent_hugepage` set to `madvise`.
pub fn prefer_huge_pages(addr: *const u8, len: usize) {
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    map::advise_huge(addr, len);
    #[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
    let _ = (addr, len);
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod map {
    use std::ffi::{c_int, c_void};

    extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
        fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;
        fn mremap(old: *mut c_void, old_len: usize, new_len: usize, flags: c_int, ...) -> *mut c_void;
    }
    // Values of the Linux ABI on x86-64 and AArch64.
    const PROT_READ: c_int = 1;
    const PROT_WRITE: c_int = 2;
    const MAP_PRIVATE: c_int = 2;
    const MAP_ANONYMOUS: c_int = 0x20;
    const MAP_NORESERVE: c_int = 0x4000;
    const MADV_HUGEPAGE: c_int = 14;
    const MREMAP_MAYMOVE: c_int = 1;
    const MREMAP_FIXED: c_int = 2;
    /// Linux 5.7: the old range stays mapped (empty), so no other thread's mapping can
    /// land in it between two calls.
    const MREMAP_DONTUNMAP: c_int = 4;

    /// The unit pages are moved in: the huge-page size on both architectures (with 4 KiB
    /// base pages), so a unit backed by one huge page moves as one page-table entry.
    const UNIT: usize = 2 << 20;

    /// See [`super::prefer_huge_pages`].
    pub fn advise_huge(addr: *const u8, len: usize) {
        let from = (addr as usize).next_multiple_of(UNIT);
        let to = (addr as usize).saturating_add(len) & !(UNIT - 1);
        if from < to {
            // SAFETY: the advice changes no byte and maps nothing; a bad range is just refused.
            unsafe { madvise(from as *mut c_void, to - from, MADV_HUGEPAGE) };
        }
    }

    /// `cap` bytes of window at `base`, followed by `cap` bytes of address space that hold
    /// pages only during a slide.
    pub struct Map {
        raw: *mut u8,
        raw_len: usize,
        base: *mut u8,
        cap: usize,
        /// False once the kernel has refused to move a unit: slides are copies from then on.
        movable: bool,
        /// Tests: the number of moves after which one is treated as refused.
        #[cfg(test)]
        pub refuse_after: usize,
    }

    // SAFETY: the mapping is owned by this value and reached through it only.
    unsafe impl Send for Map {}
    unsafe impl Sync for Map {}

    impl Map {
        pub fn new(len: usize, movable: bool) -> Option<Self> {
            let cap = len.checked_next_multiple_of(UNIT)?;
            let raw_len = cap.checked_mul(2)?.checked_add(UNIT)?;
            // SAFETY: a new anonymous mapping; nothing else refers to it.
            let raw = unsafe { mmap(std::ptr::null_mut(), raw_len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0) };
            if raw as isize == -1 || raw.is_null() {
                return None;
            }
            let raw = raw.cast::<u8>();
            let base = raw.wrapping_add(raw.align_offset(UNIT));
            // Ask for huge pages where they are given on request only. A refusal changes
            // nothing but speed.
            // SAFETY: the range lies inside the mapping.
            unsafe { madvise(base.cast(), 2 * cap, MADV_HUGEPAGE) };
            Some(Self {
                raw,
                raw_len,
                base,
                cap,
                movable,
                #[cfg(test)]
                refuse_after: usize::MAX,
            })
        }

        #[inline]
        pub fn bytes(&self) -> &[u8] {
            // SAFETY: `cap` readable and writable bytes at `base`, zero-filled by the kernel
            // until written, owned by `self`.
            unsafe { std::slice::from_raw_parts(self.base, self.cap) }
        }

        #[inline]
        pub fn bytes_mut(&mut self) -> &mut [u8] {
            // SAFETY: as in `bytes`; `&mut self` makes the access exclusive.
            unsafe { std::slice::from_raw_parts_mut(self.base, self.cap) }
        }

        /// Moves the pages of one unit from `from` to `to`, where `to` holds no pages, and
        /// says whether the kernel did it. A refused call has moved nothing, and both
        /// ranges stay mapped either way.
        ///
        /// SAFETY: both are unit-aligned addresses of whole units inside the mapping, and
        /// no reference into the mapping is alive.
        unsafe fn try_move(&mut self, from: *mut u8, to: *mut u8) -> bool {
            #[cfg(test)]
            {
                if self.refuse_after == 0 {
                    return false;
                }
                self.refuse_after -= 1;
            }
            let r = mremap(from.cast(), UNIT, UNIT, MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP, to.cast::<c_void>());
            r.cast::<u8>() == to
        }

        /// As `try_move`, but if the kernel refuses, the bytes are copied instead (the
        /// result is the same) and pages are not moved again.
        ///
        /// SAFETY: as for `try_move`.
        unsafe fn move_unit(&mut self, from: *mut u8, to: *mut u8) {
            if !self.movable || !self.try_move(from, to) {
                self.movable = false;
                std::ptr::copy_nonoverlapping(from, to, UNIT);
            }
        }

        /// Rotates the window towards the front by the largest whole number of units that is
        /// at most `from` bytes, and returns that distance; `None` if it is zero or pages
        /// cannot be moved (nothing has changed then).
        pub fn rotate(&mut self, from: usize) -> Option<usize> {
            let k = from.min(self.cap) / UNIT;
            let n = self.cap / UNIT;
            if k == 0 || k >= n || !self.movable {
                return None;
            }
            let w = self.base;
            let t = self.base.wrapping_add(self.cap);
            // SAFETY: all addresses are whole units inside the mapping (the window has `n`
            // units and the spare range after it as many), and `&mut self` excludes any
            // reference to the bytes. Each destination is empty when it is written: the
            // spare range holds no pages between slides, and every later destination was
            // the source of an earlier move.
            unsafe {
                // The units in front, whose bytes are no longer needed, step aside. A kernel
                // that cannot do this (before Linux 5.7) says so at the first one, when
                // nothing has changed yet.
                if !self.try_move(w, t) {
                    self.movable = false;
                    return None;
                }
                for u in 1..k {
                    self.move_unit(w.add(u * UNIT), t.add(u * UNIT));
                }
                // ...the rest moves down, lowest first...
                for u in k..n {
                    self.move_unit(w.add(u * UNIT), w.add((u - k) * UNIT));
                }
                // ...and the first ones become the end of the window: their pages are
                // used again, so nothing is allocated or cleared.
                for u in 0..k {
                    self.move_unit(t.add(u * UNIT), w.add((n - k + u) * UNIT));
                }
            }
            Some(k * UNIT)
        }
    }

    impl Drop for Map {
        fn drop(&mut self) {
            // SAFETY: the whole mapping, made in `new`; no reference outlives `self`.
            unsafe { munmap(self.raw.cast(), self.raw_len) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The request for huge pages must leave the bytes alone, whatever the range.
    #[test]
    fn huge_page_request_keeps_the_bytes() {
        for (len, skip) in [(0usize, 0usize), (100, 3), (2 << 20, 0), ((2 << 20) + 5, 4095), (9 << 20, 1), ((6 << 20) + 123, 77)] {
            let mut v: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
            let part = &v[skip.min(len)..];
            prefer_huge_pages(part.as_ptr(), part.len());
            assert!(v.iter().enumerate().all(|(i, &b)| b == (i * 31 + 7) as u8), "len {len}");
            // Still writable afterwards.
            v.iter_mut().for_each(|b| *b = b.wrapping_add(1));
            assert!(v.iter().enumerate().all(|(i, &b)| b == ((i * 31 + 7) as u8).wrapping_add(1)), "len {len}");
        }
    }

    /// A slide must keep the bytes `from..to` in order, whatever backs the window.
    #[test]
    fn slide_keeps_the_history() {
        // The last cases: the kernel refuses to move pages at the first move of the first
        // slide, in the middle of it, and in the middle of a later one.
        for (len, mode, refuse) in [
            (1usize << 16, 1, usize::MAX),
            (MAP_MIN, 1, usize::MAX),
            (MAP_MIN + (5 << 20) + 123, 1, usize::MAX),
            (MAP_MIN, 2, usize::MAX),
            (MAP_MIN, 0, usize::MAX),
            (MAP_MIN, 1, 0),
            (MAP_MIN, 1, 1),
            (MAP_MIN, 1, 7),
            (MAP_MIN, 1, 30),
        ] {
            let mut w = WinBuf::new(len, mode);
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            if let Some(m) = &mut w.map {
                m.refuse_after = refuse;
            }
            let _ = refuse;
            assert!(w.len() >= len);
            assert!(w.iter().all(|&b| b == 0));
            let cap = w.len();
            let mut seed = 1u64;
            let mut next = move || {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 33) as u8
            };
            let mut model: Vec<u8> = (0..cap).map(|_| next()).collect();
            w.copy_from_slice(&model);
            let mut to = cap - 77;
            for round in 0..40 {
                // Keep a varying amount of history, as a decoder with a small or a large
                // dictionary would.
                let keep = [cap / 2 + 4097, cap / 3, cap - (3 << 20) / 2, 1, cap / 2][round % 5].min(to);
                let from = to - keep;
                let shift = w.slide(from, to);
                assert!(shift <= from && (from == 0 || from < (2 << 20) || shift > 0));
                assert_eq!(&w[from - shift..to - shift], &model[from..to], "round {round}");
                model.copy_within(from..to, from - shift);
                let pos = to - shift;
                // New output after the history, up to the end.
                for i in pos..cap {
                    let b = next();
                    w[i] = b;
                    model[i] = b;
                }
                to = cap - round;
                assert_eq!(&w[pos - keep..to], &model[pos - keep..to]);
            }
        }
    }
}
