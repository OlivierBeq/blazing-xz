//! Block and header checksums. CRC32, CRC64 and SHA-256 come from `xz-native`, which uses
//! carry-less multiplication and the SHA extensions where the CPU has them.

pub fn crc32(data: &[u8]) -> u32 {
    xz_native::crc32(data, 0)
}

pub fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    xz_native::crc32(data, crc)
}

pub fn crc64_update(crc: u64, data: &[u8]) -> u64 {
    xz_native::crc64(data, crc)
}

/// Integrity check carried by a stream, by `.xz` check ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckKind {
    None,
    Crc32,
    Crc64,
    Sha256,
    /// A reserved ID; the value is its size in bytes.
    Unknown(u8),
}

impl CheckKind {
    /// The kind for a check ID of the stream flags (0 to 15).
    pub fn from_id(id: u8) -> Self {
        match id {
            0 => CheckKind::None,
            1 => CheckKind::Crc32,
            4 => CheckKind::Crc64,
            10 => CheckKind::Sha256,
            2 | 3 => CheckKind::Unknown(4),
            5 | 6 => CheckKind::Unknown(8),
            7..=9 => CheckKind::Unknown(16),
            11 | 12 => CheckKind::Unknown(32),
            _ => CheckKind::Unknown(64),
        }
    }

    /// Size of the check field after each block, in bytes.
    pub fn size(self) -> usize {
        match self {
            CheckKind::None => 0,
            CheckKind::Crc32 => 4,
            CheckKind::Crc64 => 8,
            CheckKind::Sha256 => 32,
            CheckKind::Unknown(n) => n as usize,
        }
    }
}

/// Running block check of one of the kinds this crate verifies: CRC32, CRC64 and SHA-256.
/// The other kinds (`None` and the reserved IDs) are not computed and always pass.
pub struct Checker {
    kind: CheckKind,
    crc: u64,
    sha: Option<xz_native::Sha256>,
}

impl Checker {
    pub fn new(kind: CheckKind) -> Self {
        let sha = (kind == CheckKind::Sha256).then(xz_native::Sha256::new);
        Self { kind, crc: 0, sha }
    }

    #[inline]
    pub fn update(&mut self, data: &[u8]) {
        match self.kind {
            CheckKind::Crc32 => self.crc = crc32_update(self.crc as u32, data) as u64,
            CheckKind::Crc64 => self.crc = crc64_update(self.crc, data),
            CheckKind::Sha256 => self.sha.as_mut().expect("SHA-256 state").update(data),
            _ => {}
        }
    }

    /// Compares with the value stored in the file (`stored.len() == kind.size()`).
    pub fn matches(self, stored: &[u8]) -> bool {
        match self.kind {
            CheckKind::Crc32 => stored == (self.crc as u32).to_le_bytes(),
            CheckKind::Crc64 => stored == self.crc.to_le_bytes(),
            CheckKind::Sha256 => stored == self.sha.expect("SHA-256 state").finalize(),
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc64_update(0, b"123456789"), 0x995D_C9BB_DF19_39FA);
        // Longer than one 8-byte step, split at every point: the wide path must agree with itself.
        let data: Vec<u8> = (0..200u32).map(|i| (i * 37 + 11) as u8).collect();
        let (c32, c64) = (crc32(&data), crc64_update(0, &data));
        for cut in 0..data.len() {
            assert_eq!(crc32_update(crc32(&data[..cut]), &data[cut..]), c32);
            assert_eq!(crc64_update(crc64_update(0, &data[..cut]), &data[cut..]), c64);
        }
    }

    /// The vectors of upstream's `test_check.c` that `known_values` lacks.
    #[test]
    fn upstream_vectors() {
        const TEXT: &[u8] = b"123456789";
        // From an address that is not a multiple of the word size, and a byte per call.
        let mut unaligned = [0u8; 12];
        unaligned[3..].copy_from_slice(TEXT);
        assert_eq!(crc32(&unaligned[3..]), 0xCBF4_3926);
        assert_eq!(crc64_update(0, &unaligned[3..]), 0x995D_C9BB_DF19_39FA);
        assert_eq!(TEXT.iter().fold(0, |c, b| crc32_update(c, &[*b])), 0xCBF4_3926);
        assert_eq!(TEXT.iter().fold(0, |c, b| crc64_update(c, &[*b])), 0x995D_C9BB_DF19_39FA);

        // Many lengths from a non-zero start, over pseudo-random bytes made anew for each call.
        fn random256(seed: &mut u32) -> [u8; 256] {
            let mut buf = [0u8; 256];
            for b in &mut buf {
                *seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                *b = (*seed >> 22) as u8;
            }
            buf
        }
        let (mut seed, mut crc) = (23u32, 0x760C_D032u32);
        for _start in 0..32 {
            for size in 1..256 - 32 {
                crc = crc32_update(crc, &random256(&mut seed)[..size]);
            }
        }
        assert_eq!(crc, 0x924E_35FD);
        let (mut seed, mut crc) = (29u32, 0x96E3_0D51_84B7_FA2Cu64);
        for _start in 0..32 {
            for size in 1..256 - 32 {
                crc = crc64_update(crc, &random256(&mut seed)[..size]);
            }
        }
        assert_eq!(crc, 0x23AB_7871_7723_1C9F);

        // `test_lzma_check_size`: the size of the check field for every check ID.
        let sizes = [0, 4, 4, 4, 8, 8, 8, 16, 16, 16, 32, 32, 32, 64, 64, 64];
        for (id, size) in sizes.into_iter().enumerate() {
            assert_eq!(CheckKind::from_id(id as u8).size(), size, "check ID {id}");
        }

        // The same values through `Checker`, fed in pieces.
        for (kind, stored) in [
            (CheckKind::Crc32, 0xCBF4_3926u32.to_le_bytes().to_vec()),
            (CheckKind::Crc64, 0x995D_C9BB_DF19_39FAu64.to_le_bytes().to_vec()),
        ] {
            let mut c = Checker::new(kind);
            c.update(&TEXT[..4]);
            c.update(&TEXT[4..]);
            assert!(c.matches(&stored));
            let mut c = Checker::new(kind);
            c.update(&TEXT[..8]);
            assert!(!c.matches(&stored));
        }
    }
}
