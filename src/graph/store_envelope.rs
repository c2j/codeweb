//! Issue #202 Tier 4 §6.3 (4d-1): the v20 store section envelope.
//!
//! `store.bincode` gains a sectioned envelope so loading can skip or delay
//! whole sections instead of chewing through one indivisible bincode stream.
//! Layout (all little-endian, same fixint bincode payload encoding as v19,
//! one field-group per independently decodable section):
//!
//! ```text
//! [9]  "CWEBSTORE"
//! [4]  version = 20
//! [4]  section_count
//! [8]  flags (0 today)
//! section_count × [32] { tag: u32, kind: u32, offset: u64, len: u64,
//!                        crc32: u32, reserved: u32 }
//! sections, each starting at an 8-byte-aligned offset
//! ```
//!
//! The table sits at a fixed distance from the header, so a reader validates
//! bounds before touching any payload, and each section's crc32 is checked
//! against its exact byte range before deserialization.

/// IEEE CRC-32 (reflected, polynomial 0xEDB88320), the table variant of the
/// one every section's bytes are checksummed with at save and verified with
/// at load.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(bytes);
    c.finalize()
}

/// Streaming form, so `save_bincode` can checksum each section while it
/// streams to disk instead of buffering it (a 90 MB graph section must never
/// gain a second full copy in RAM).
#[derive(Debug, Clone, Default)]
pub struct Crc32 {
    digest: u32,
}

impl Crc32 {
    pub fn new() -> Self {
        Self { digest: 0xFFFF_FFFF }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            let idx = ((self.digest ^ b as u32) & 0xFF) as usize;
            self.digest = (self.digest >> 8) ^ CRC_TABLE[idx];
        }
    }

    pub fn finalize(&self) -> u32 {
        !self.digest
    }
}

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_compute_the_ieee_crc32_of_a_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0, "empty input is the zero digest");
        assert_eq!(crc32(b"a"), 0xE8_B7_BE_43);
    }

    #[test]
    fn should_match_the_streaming_digest_with_the_one_shot() {
        let mut h = Crc32::new();
        h.update(b"123");
        h.update(b"45678");
        h.update(b"9");
        assert_eq!(h.finalize(), crc32(b"123456789"));
    }
}
