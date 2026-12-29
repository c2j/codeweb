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
        Self {
            digest: 0xFFFF_FFFF,
        }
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
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            j += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

/// Fixed header: `magic[9] + version[4] + count[4] + flags[8]`.
pub const HEADER_LEN: usize = 25;
/// Width of one section-table entry: `tag + kind + offset + len + crc32 + reserved`.
pub const TABLE_ENTRY_LEN: usize = 32;
/// Hard sanity cap on the declared section count, so a corrupted `count`
/// cannot turn a tiny file into a huge allocation.
pub const MAX_SECTIONS: usize = 4096;

// Section tags — one per persisted field group (issue #202 Tier 4 §6.3).
// Numbers are part of the v20 format: never renumber, only append.
pub const SECTION_META: u32 = 1;
pub const SECTION_GRAPH: u32 = 2;
pub const SECTION_MANIFEST: u32 = 3;
pub const SECTION_FINGERPRINTS: u32 = 4;
pub const SECTION_LOCK_CLAUSES: u32 = 5;
pub const SECTION_PREDICATES: u32 = 6;
pub const SECTION_ROUTINE_PARAMS: u32 = 7;
// 5b-1 (§11.5-1): the two resident query-side index layers. GraphStore itself
// has no fields for them — they are consumed through
// `store_index::ResidentIndexes` — so `full()` deliberately omits both.
pub const SECTION_SYMBOL_SUMMARY: u32 = 8;
pub const SECTION_ADJACENCY_SUMMARY: u32 = 9;

/// Today's only section kind: a standalone `bincode::serialize` payload
/// (same fixint encoding as the v19 whole-stream body).
pub const KIND_BINCODE: u32 = 1;

/// Everything the store header itself used to carry, plus the two fields that
/// only qualify *how* the graph section's body pointers resolve (§6.3).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MetaSection {
    pub version: u32,
    pub project_name: String,
    pub created_at: u64,
    pub updated_at: u64,
    pub sidecar: Option<crate::graph::sidecar::SidecarMeta>,
    pub sidecar_body_records: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionEntry {
    pub tag: u32,
    pub kind: u32,
    pub offset: u64,
    pub len: u64,
    pub crc32: u32,
    pub reserved: u32,
}

impl SectionEntry {
    fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.tag.to_le_bytes());
        out.extend_from_slice(&self.kind.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&self.crc32.to_le_bytes());
        out.extend_from_slice(&self.reserved.to_le_bytes());
    }
}

/// The parsed section table, with every bound already validated against the
/// real file length (`parse_prefix` is the primitive; `parse` = same checks
/// over a whole-file slice, which is what the tests walk).
#[derive(Debug, Clone)]
pub struct SectionTable {
    pub version: u32,
    pub flags: u64,
    pub entries: Vec<SectionEntry>,
}

fn table_err(message: impl Into<String>) -> crate::error::CodeWebError {
    crate::error::CodeWebError::ExportError {
        message: format!("invalid v20 section table: {}", message.into()),
    }
}

impl SectionTable {
    /// Byte offset of the `index`-th table entry — the whole table sits at a
    /// fixed distance from the header, so tampering tests can aim at one entry
    /// without walking anything.
    pub fn entry_offset(index: usize) -> usize {
        HEADER_LEN + index * TABLE_ENTRY_LEN
    }

    /// Validate `bytes` (the file's first `HEADER_LEN + count × 32` bytes) as
    /// the table of a store whose total length is `file_len`. Every failure is
    /// reported as a section-table problem; payloads are never consulted.
    pub fn parse_prefix(
        bytes: &[u8],
        want_version: u32,
        file_len: u64,
    ) -> crate::error::Result<Self> {
        if bytes.len() < HEADER_LEN {
            return Err(table_err("file ends inside the header"));
        }
        if bytes[..9] != *b"CWEBSTORE" {
            return Err(table_err("bad magic"));
        }
        let version = u32::from_le_bytes(bytes[9..13].try_into().unwrap());
        if version != want_version {
            return Err(crate::error::CodeWebError::StoreVersionMismatch {
                path: std::path::PathBuf::new(),
                found: version,
                expected: want_version,
            });
        }
        let count = u32::from_le_bytes(bytes[13..17].try_into().unwrap()) as usize;
        if count == 0 || count > MAX_SECTIONS {
            return Err(table_err(format!(
                "declared section count {count} is out of range"
            )));
        }
        let table_end = Self::entry_offset(count);
        if bytes.len() < table_end {
            return Err(table_err("file ends inside the section table"));
        }
        let flags = u64::from_le_bytes(bytes[17..25].try_into().unwrap());

        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let at = Self::entry_offset(i);
            let field = |a: usize, b: usize| -> u64 {
                let mut w = [0u8; 8];
                w[..4].copy_from_slice(&bytes[at + a..at + b]);
                u32::from_le_bytes(w[..4].try_into().unwrap()) as u64
            };
            let entry = SectionEntry {
                tag: field(0, 4) as u32,
                kind: field(4, 8) as u32,
                offset: u64::from_le_bytes(bytes[at + 8..at + 16].try_into().unwrap()),
                len: u64::from_le_bytes(bytes[at + 16..at + 24].try_into().unwrap()),
                crc32: field(24, 28) as u32,
                reserved: field(28, 32) as u32,
            };
            if entry.tag >= 32 {
                // #221 注 4: a LoadProfile mask is 32 bits wide; a tag past it
                // can never be wanted *or* knowingly skipped.
                return Err(table_err(format!(
                    "section tag {:#x} is not addressable by a load profile",
                    entry.tag
                )));
            }
            if entry.offset < table_end as u64 || !entry.offset.is_multiple_of(8) {
                return Err(table_err(format!(
                    "section {:x} starts at unaligned offset {}",
                    entry.tag, entry.offset
                )));
            }
            let fits = entry
                .offset
                .checked_add(entry.len)
                .is_some_and(|end| end <= file_len);
            if !fits {
                return Err(table_err(format!(
                    "section {:x} (offset {}, len {}) runs past EOF ({file_len})",
                    entry.tag, entry.offset, entry.len
                )));
            }
            if entries.iter().any(|e: &SectionEntry| e.tag == entry.tag) {
                return Err(table_err(format!("duplicate section tag {:x}", entry.tag)));
            }
            entries.push(entry);
        }
        // #221 注 3: spans must tile, or two entries share bytes and every
        // later per-section gate proves the wrong range.
        let mut by_offset = entries.clone();
        by_offset.sort_unstable_by_key(|e| e.offset);
        for pair in by_offset.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if a.offset + a.len > b.offset {
                return Err(table_err(format!(
                    "sections {:#x} and {:#x} overlap",
                    a.tag, b.tag
                )));
            }
        }
        Ok(Self {
            version,
            flags,
            entries,
        })
    }

    /// Convenience over a whole-file slice (bounds checked against `bytes.len()`).
    pub fn parse(bytes: &[u8], want_version: u32) -> crate::error::Result<Self> {
        Self::parse_prefix(bytes, want_version, bytes.len() as u64)
    }

    /// Serialize header + table for the placeholder/back-fill write.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.entries.len() * TABLE_ENTRY_LEN);
        out.extend_from_slice(b"CWEBSTORE");
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        for entry in &self.entries {
            entry.encode_into(&mut out);
        }
        out
    }
}

/// Which section tags a load should materialize (§6.3). A section the profile
/// does not want is skipped positionally — never read, never deserialized —
/// and the field keeps its in-memory default. `full()` reproduces today's
/// single-shot behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadProfile {
    mask: u32,
}

const ALL_4D1_SECTIONS: u32 = (1 << SECTION_META)
    | (1 << SECTION_GRAPH)
    | (1 << SECTION_MANIFEST)
    | (1 << SECTION_FINGERPRINTS)
    | (1 << SECTION_LOCK_CLAUSES)
    | (1 << SECTION_PREDICATES)
    | (1 << SECTION_ROUTINE_PARAMS);

impl LoadProfile {
    pub fn full() -> Self {
        Self {
            mask: ALL_4D1_SECTIONS,
        }
    }

    /// 5b-1 (§11.5-1): the section set the resident query view needs — the two
    /// summary layers plus META, because META is what authorizes the records
    /// container the symbol refs address.
    pub fn serving() -> Self {
        Self {
            mask: (1 << SECTION_META)
                | (1 << SECTION_SYMBOL_SUMMARY)
                | (1 << SECTION_ADJACENCY_SUMMARY),
        }
    }

    pub fn without(mut self, tag: u32) -> Self {
        self.mask &= !(1u32.checked_shl(tag).unwrap_or(0));
        self
    }

    pub fn wants(&self, tag: u32) -> bool {
        self.mask & 1u32.checked_shl(tag).unwrap_or(0) != 0
    }
}

/// Tee writer: everything a section's bincode payload streams to disk also
/// flows through the crc32 accumulator, so the table learns `len` + `crc32`
/// without the payload ever being held whole in RAM (§6.3 streaming write).
pub struct SectionSink<'a, W: std::io::Write> {
    inner: &'a mut W,
    crc: Crc32,
    len: u64,
}

impl<'a, W: std::io::Write> SectionSink<'a, W> {
    pub fn new(inner: &'a mut W) -> Self {
        Self {
            inner,
            crc: Crc32::new(),
            len: 0,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn crc32(&self) -> u32 {
        self.crc.finalize()
    }
}

impl<W: std::io::Write> std::io::Write for SectionSink<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.crc.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.inner.write_all(buf)?;
        self.crc.update(buf);
        self.len += buf.len() as u64;
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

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
