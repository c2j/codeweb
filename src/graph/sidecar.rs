//! Records sidecar (`.codeweb/store.bincode.records`) — the on-disk home for the
//! bulky per-node / per-edge payloads (`body_sql`, `column_analysis`) that must
//! stop being resident just so a query *can* read them.
//!
//! Design: `docs/tier4-memory-linearization-design.md` §3. This module is the
//! container format only; wiring it into `Node`/`Edge` payloads happens in 4b-2
//! and 4c-1.
//!
//! Layout (little-endian, natural width, matching the `FixintEncoding` the store
//! itself uses):
//!
//! ```text
//! header (64 B)
//!   0  8  magic  b"CWEBRECS"
//!   8  4  container format version
//!  12  4  header size
//!  16  8  generation
//!  24 16  blake3(records region)[..16]
//!  40  4  record count
//!  44  4  kind bits (bit `n - 1` set when a record of kind `n` exists)
//!  48  8  records region start
//!  56  8  records region length
//! records region
//!   repeated: u32 record_len | u32 kind | payload   (record_len counts these 4+4)
//! ```
//!
//! `SidecarRef::offset` is relative to the records region start, so a record stays
//! addressable even if the header grows.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Distinguishes this file from an unrelated one renamed into place.
const RECORDS_MAGIC: [u8; 8] = *b"CWEBRECS";
/// Bumped only for incompatible *container* changes; payload layout is governed by
/// `STORE_VERSION` in [`crate::graph::store`].
const RECORDS_FORMAT_VERSION: u32 = 1;
const HEADER_SIZE: u32 = 64;
const RECORD_HEADER_SIZE: u32 = 8;
const DIGEST_LEN: usize = 16;
const WRITE_BUF_BYTES: usize = 256 * 1024;

/// What kind of payload a sidecar record holds. The discriminants are part of the
/// on-disk contract: adding a kind appends a value, never renumbers an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum RecordKind {
    /// `Vec<ProcedureBodySql>` belonging to one `Node::Procedure` / `Node::Function`.
    BodySql = 1,
    /// A full `ColumnAnalysis` belonging to one `Edge::TableAccess`.
    ColumnAnalysis = 2,
    /// Only `Vec<ColumnMapping>`, for `Edge::DependsOn`, whose view edges keep no
    /// other field (see the view `DependsOn` construction in `graph/builder.rs`).
    ColumnMappings = 3,
}

/// Every kind the container knows about. Adding a variant means appending here too —
/// `should_keep_every_record_kind_within_the_kind_bits_field` then fails if the new
/// kind no longer fits in the `u32` `kind_bits` header field.
pub const ALL_RECORD_KINDS: [RecordKind; 3] = [
    RecordKind::BodySql,
    RecordKind::ColumnAnalysis,
    RecordKind::ColumnMappings,
];

impl RecordKind {
    fn as_u32(self) -> u32 {
        self as u32
    }

    fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(RecordKind::BodySql),
            2 => Some(RecordKind::ColumnAnalysis),
            3 => Some(RecordKind::ColumnMappings),
            _ => None,
        }
    }

    /// `kind_bits` is a `u32`, so only kinds `1..=32` have a bit. A 33rd kind must
    /// widen the header field (and bump the container version) rather than wrap:
    /// in release the shift would mask to bit 0 and set the wrong flag silently.
    fn bit(self) -> u32 {
        debug_assert!(
            (1..=u32::BITS).contains(&self.as_u32()),
            "RecordKind {} no longer fits in the u32 kind_bits field",
            self.as_u32()
        );
        1u32 << (self.as_u32() - 1)
    }
}

/// Pointer from an inline graph payload into the records region.
///
/// Serialized inside `Node`/`Edge` payloads from 4b-2 onward, therefore **this
/// layout must stay feature-independent** — no `#[cfg(feature = ...)]` on the
/// struct or its fields, per the guard test
/// `should_keep_persisted_enum_variants_feature_independent` in `graph/mod.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarRef {
    /// Offset of the record header, relative to the records region start.
    pub offset: u64,
    /// Total record length including the 8-byte record header.
    pub len: u32,
}

/// A payload type that lives in the sidecar. Carrying `KIND` on the type, rather
/// than passing it at each call site, is what stops the kind a record was written
/// under from drifting away from the kind a reader expects.
pub trait SidecarRecord: Serialize + DeserializeOwned {
    const KIND: RecordKind;
}

impl SidecarRecord for Vec<crate::graph::ProcedureBodySql> {
    const KIND: RecordKind = RecordKind::BodySql;
}

/// A `Edge::TableAccess` column analysis, written with `read_tables` cleared (it lives
/// inline in the [`crate::graph::ColumnDataSlot`] instead) and grafted back on hydrate.
impl SidecarRecord for crate::parser::ColumnAnalysis {
    const KIND: RecordKind = RecordKind::ColumnAnalysis;
}

/// The `column_mappings` of a view `Edge::DependsOn`, stored bare (issue #202 §5.3 row 7)
/// so a view dependency skips the eleven empty `ColumnAnalysis` field headers and §6's
/// selective rebuild can skip this kind entirely when a query wants only table access.
impl SidecarRecord for Vec<crate::parser::ColumnMapping> {
    const KIND: RecordKind = RecordKind::ColumnMappings;
}

/// Identity of one published sidecar generation, persisted in the store so the two
/// files can be cross-checked on load. Serialized inside `GraphStore` from 4b-2
/// onward, therefore feature-independent like every other persisted type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarMeta {
    pub generation: u64,
    pub digest: [u8; DIGEST_LEN],
    pub record_count: u32,
    pub records_len: u64,
}

/// Sidecar path for a given store path, following the `store.bincode.manifest`
/// precedent in [`crate::graph::store`]: derived from the *full* file name, so two
/// stores in one directory can never share one sidecar.
pub fn records_sidecar_path(store_path: &Path) -> PathBuf {
    let stem = store_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "store".to_string());
    store_path.with_file_name(format!("{stem}.records"))
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn tmp_path_for(records_path: &Path) -> PathBuf {
    let file_name = records_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "records".to_string());
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    records_path.with_file_name(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq))
}

/// Temporary files left behind by a save that never reached its rename. A process
/// killed by `SIGKILL` skips [`Drop`], so `.store.bincode.<pid>.<seq>.tmp` and
/// `.store.bincode.records.<pid>.<seq>.tmp` can survive in `.codeweb/`.
///
/// Returns candidates only; the caller decides whether to delete them. `older_than`
/// is the guard against racing a save that is in flight right now — a concurrent
/// `codeweb analyze` writes its own tmp with a different pid, and deleting it mid
/// rename would turn a healthy save into a spurious failure.
///
/// Only names this module could have produced are reported: `.{prefix}.<pid>.<seq>.tmp`
/// with both numeric components, so an unrelated user file is never a candidate.
pub fn stale_tmp_paths(store_path: &Path, older_than: std::time::Duration) -> Vec<PathBuf> {
    let Some(parent) = store_path.parent() else {
        return Vec::new();
    };
    let prefixes: Vec<String> = {
        let store_name = store_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let records_name = records_sidecar_path(store_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        vec![format!(".{store_name}."), format!(".{records_name}.")]
    };

    let cutoff = std::time::SystemTime::now()
        .checked_sub(older_than)
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };

    entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                return false;
            };
            if !name.ends_with(".tmp") {
                return false;
            }
            // `.store.bincode.` is a prefix of `.store.bincode.records.`, so every
            // candidate prefix must be tried: stopping at the first textual match
            // would reject the records tmp name and never sweep it.
            let ours = prefixes
                .iter()
                .filter_map(|p| name.strip_prefix(p.as_str()))
                .any(|rest| match rest.trim_end_matches(".tmp").split_once('.') {
                    Some((pid, seq)) => pid.parse::<u32>().is_ok() && seq.parse::<u64>().is_ok(),
                    None => false,
                });
            if !ours {
                return false;
            }
            let modified = path
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            modified < cutoff
        })
        .collect()
}

fn io_err(path: &Path, source: std::io::Error) -> crate::error::CodeWebError {
    crate::error::CodeWebError::FileRead {
        path: path.to_path_buf(),
        source,
    }
}

fn mismatch(path: &Path, reason: impl Into<String>) -> crate::error::CodeWebError {
    crate::error::CodeWebError::SidecarMismatch {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

fn corrupt(path: &Path, offset: u64, reason: impl Into<String>) -> crate::error::CodeWebError {
    crate::error::CodeWebError::CorruptRecord {
        path: path.to_path_buf(),
        offset,
        reason: reason.into(),
    }
}

fn oversize(message: String) -> crate::error::CodeWebError {
    crate::error::CodeWebError::ExportError { message }
}

/// Writes all records of one generation, then atomically publishes the file.
///
/// Records stream straight into a `BufWriter<File>`, so the sidecar is never
/// duplicated in RAM — that is the whole point of Tier 4. Only one record's
/// serialized bytes are buffered at a time.
pub struct SidecarWriter {
    records_path: PathBuf,
    tmp_path: PathBuf,
    inner: BufWriter<File>,
    generation: u64,
    /// Bytes in the records region so far, i.e. the offset of the next record.
    offset: u64,
    record_count: u32,
    kind_bits: u32,
    hasher: blake3::Hasher,
    finished: bool,
}

impl SidecarWriter {
    /// Create (or truncate) the sidecar's temporary file for `generation`.
    pub fn create(store_path: &Path, generation: u64) -> crate::error::Result<Self> {
        let records_path = records_sidecar_path(store_path);
        if let Some(parent) = records_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
            }
        }
        let tmp_path = tmp_path_for(&records_path);
        let file = File::create(&tmp_path).map_err(|e| io_err(&tmp_path, e))?;
        let mut inner = BufWriter::with_capacity(WRITE_BUF_BYTES, file);
        let placeholder = [0u8; HEADER_SIZE as usize];
        inner
            .write_all(&placeholder)
            .map_err(|e| io_err(&tmp_path, e))?;
        Ok(Self {
            records_path,
            tmp_path,
            inner,
            generation,
            offset: 0,
            record_count: 0,
            kind_bits: 0,
            hasher: blake3::Hasher::new(),
            finished: false,
        })
    }

    pub fn record_count(&self) -> u32 {
        self.record_count
    }

    /// Append one record and return the pointer to keep inline in the graph.
    pub fn append<T: SidecarRecord>(&mut self, value: &T) -> crate::error::Result<SidecarRef> {
        use bincode::Options;
        let payload = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .serialize(value)
            .map_err(|e| oversize(format!("records sidecar serialize: {}", e)))?;
        self.append_payload(T::KIND, &payload)
    }

    /// Append a payload that is already encoded, e.g. copied out of the previous
    /// generation by [`SidecarReader::read_raw`].
    pub fn append_raw(
        &mut self,
        kind: RecordKind,
        payload: &[u8],
    ) -> crate::error::Result<SidecarRef> {
        self.append_payload(kind, payload)
    }

    fn append_payload(
        &mut self,
        kind: RecordKind,
        payload: &[u8],
    ) -> crate::error::Result<SidecarRef> {
        let payload_len = u32::try_from(payload.len()).map_err(|_| {
            oversize(format!(
                "records sidecar record of {} bytes exceeds the 4 GiB per-record limit",
                payload.len()
            ))
        })?;
        let record_len = RECORD_HEADER_SIZE + payload_len;
        let offset = self.offset;

        let mut frame = [0u8; RECORD_HEADER_SIZE as usize];
        frame[..4].copy_from_slice(&record_len.to_le_bytes());
        frame[4..].copy_from_slice(&kind.as_u32().to_le_bytes());

        self.inner
            .write_all(&frame)
            .and_then(|()| self.inner.write_all(payload))
            .map_err(|e| io_err(&self.tmp_path, e))?;
        self.hasher.update(&frame);
        self.hasher.update(payload);

        self.kind_bits |= kind.bit();
        self.offset += u64::from(record_len);
        self.record_count = u32::checked_add(self.record_count, 1)
            .ok_or_else(|| oversize("records sidecar exceeds the 4-billion-record limit".into()))?;

        Ok(SidecarRef {
            offset,
            len: record_len,
        })
    }

    /// Backfill the header, fsync, and rename into place.
    ///
    /// Durability: the sidecar is fsynced *before* the store that references its
    /// generation, so a crash between the two renames leaves a store whose
    /// `sidecar_generation` no longer matches — surfaced as
    /// [`crate::error::CodeWebError::SidecarMismatch`] on load, never as a silently
    /// empty payload.
    pub fn finish(mut self) -> crate::error::Result<SidecarMeta> {
        let meta = self.build_meta();
        let kind_bits = self.kind_bits;
        self.publish(&meta, kind_bits)?;
        self.finished = true;
        Ok(meta)
    }

    fn build_meta(&self) -> SidecarMeta {
        let mut digest = [0u8; DIGEST_LEN];
        digest.copy_from_slice(&self.hasher.finalize().as_bytes()[..DIGEST_LEN]);
        SidecarMeta {
            generation: self.generation,
            digest,
            record_count: self.record_count,
            records_len: self.offset,
        }
    }

    fn publish(&mut self, meta: &SidecarMeta, kind_bits: u32) -> crate::error::Result<()> {
        let header = encode_header(meta, kind_bits);
        self.inner
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.inner.write_all(&header))
            .and_then(|()| self.inner.flush())
            .map_err(|e| io_err(&self.tmp_path, e))?;
        self.inner
            .get_ref()
            .sync_all()
            .map_err(|e| io_err(&self.tmp_path, e))?;

        let rename_res = std::fs::rename(&self.tmp_path, &self.records_path);
        #[cfg(windows)]
        let rename_res = rename_res.or_else(|_| {
            let _ = std::fs::remove_file(&self.records_path);
            std::fs::rename(&self.tmp_path, &self.records_path)
        });
        rename_res.map_err(|e| io_err(&self.records_path, e))?;
        Ok(())
    }
}

impl Drop for SidecarWriter {
    fn drop(&mut self) {
        // An unfinished writer must not leave a publishable file behind: without
        // this, a later load could mistake a half-written sidecar for the current one.
        if !self.finished {
            let _ = std::fs::remove_file(&self.tmp_path);
        }
    }
}

fn encode_header(meta: &SidecarMeta, kind_bits: u32) -> [u8; HEADER_SIZE as usize] {
    let mut buf = [0u8; HEADER_SIZE as usize];
    buf[0..8].copy_from_slice(&RECORDS_MAGIC);
    buf[8..12].copy_from_slice(&RECORDS_FORMAT_VERSION.to_le_bytes());
    buf[12..16].copy_from_slice(&HEADER_SIZE.to_le_bytes());
    buf[16..24].copy_from_slice(&meta.generation.to_le_bytes());
    buf[24..40].copy_from_slice(&meta.digest);
    buf[40..44].copy_from_slice(&meta.record_count.to_le_bytes());
    buf[44..48].copy_from_slice(&kind_bits.to_le_bytes());
    buf[48..56].copy_from_slice(&u64::from(HEADER_SIZE).to_le_bytes());
    buf[56..64].copy_from_slice(&meta.records_len.to_le_bytes());
    buf
}

/// Parsed, validated view of one sidecar header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SidecarHeader {
    meta: SidecarMeta,
    kind_bits: u32,
    records_start: u64,
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

fn u64_at(buf: &[u8], at: usize) -> u64 {
    let mut chunk = [0u8; 8];
    chunk.copy_from_slice(&buf[at..at + 8]);
    u64::from_le_bytes(chunk)
}

fn decode_header(path: &Path, buf: &[u8]) -> crate::error::Result<SidecarHeader> {
    if buf.len() < HEADER_SIZE as usize {
        return Err(mismatch(
            path,
            format!(
                "file is only {} bytes, shorter than the {}-byte header",
                buf.len(),
                HEADER_SIZE
            ),
        ));
    }
    if buf[..8] != RECORDS_MAGIC {
        return Err(mismatch(path, "magic bytes do not match CWEBRECS"));
    }
    let format = u32_at(buf, 8);
    if format != RECORDS_FORMAT_VERSION {
        return Err(mismatch(
            path,
            format!("records container version {} is not supported", format),
        ));
    }
    let header_size = u32_at(buf, 12);
    if header_size < HEADER_SIZE {
        return Err(mismatch(
            path,
            format!(
                "header size {} is below the minimum {}",
                header_size, HEADER_SIZE
            ),
        ));
    }
    let mut digest = [0u8; DIGEST_LEN];
    digest.copy_from_slice(&buf[24..40]);
    let header = SidecarHeader {
        meta: SidecarMeta {
            generation: u64_at(buf, 16),
            digest,
            record_count: u32_at(buf, 40),
            records_len: u64_at(buf, 56),
        },
        kind_bits: u32_at(buf, 44),
        records_start: u64_at(buf, 48),
    };
    if header.records_start < u64::from(header_size) {
        return Err(mismatch(
            path,
            format!(
                "records region starts at {}, inside the {}-byte header",
                header.records_start, header_size
            ),
        ));
    }
    if header.meta.record_count == 0 && header.meta.records_len != 0 {
        return Err(mismatch(
            path,
            "record count is zero but the records region is not empty",
        ));
    }
    Ok(header)
}

/// Reads records back out of a published sidecar.
#[derive(Debug)]
pub struct SidecarReader {
    records_path: PathBuf,
    file: PositionalFile,
    header: SidecarHeader,
    hydrate_count: AtomicU64,
    scan_count: AtomicU64,
}

/// On unix `read_at` is a positional read that needs no mutable file offset, so
/// `&self` suffices and concurrent readers never interfere.
/// Windows offers only `seek_read`, which moves the shared file pointer, so the
/// handle sits behind a lock there. Any other non-unix target gets the same lock
/// with plain `seek` + `read`, which is semantically identical and needs no
/// platform extension trait at all. No path uses `unsafe` or adds a dependency.
#[cfg(unix)]
type PositionalFile = File;

#[cfg(not(unix))]
type PositionalFile = std::sync::Mutex<File>;

#[cfg(unix)]
fn read_at(file: &PositionalFile, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let read = file.read_at(&mut buf[done..], offset + done as u64)?;
        if read == 0 {
            break;
        }
        done += read;
    }
    Ok(done)
}

#[cfg(windows)]
fn read_at(file: &PositionalFile, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt;
    let guard = match file.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let mut done = 0;
    while done < buf.len() {
        let read = guard.seek_read(&mut buf[done..], offset + done as u64)?;
        if read == 0 {
            break;
        }
        done += read;
    }
    Ok(done)
}

#[cfg(not(any(unix, windows)))]
fn read_at(file: &PositionalFile, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::io::Read;
    let mut guard = match file.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.seek(SeekFrom::Start(offset))?;
    let mut done = 0;
    while done < buf.len() {
        let read = guard.read(&mut buf[done..])?;
        if read == 0 {
            break;
        }
        done += read;
    }
    Ok(done)
}

impl SidecarReader {
    /// Open the sidecar belonging to `store_path` and bind it to the generation the
    /// store claims.
    ///
    /// Cost is O(1) by design: the header's own digest field is compared against
    /// `expected_digest`, but the records region is deliberately **not** rehashed —
    /// hashing ~160 MB on every `mcp` startup would eat the win Tier 4 exists to get.
    /// Call [`SidecarReader::verify_digest`] where a deep check is wanted.
    pub fn open(
        store_path: &Path,
        expected_generation: u64,
        expected_digest: &[u8; DIGEST_LEN],
    ) -> crate::error::Result<Self> {
        let records_path = records_sidecar_path(store_path);
        let file = File::open(&records_path)
            .map_err(|e| mismatch(&records_path, format!("cannot open sidecar: {}", e)))?;
        let file_len = file.metadata().map_err(|e| io_err(&records_path, e))?.len();
        let file = wrap_file(file);

        let mut buf = vec![0u8; HEADER_SIZE as usize];
        read_exact(&file, &mut buf, 0, &records_path)?;
        let header = decode_header(&records_path, &buf)?;

        if header.meta.generation != expected_generation {
            return Err(mismatch(
                &records_path,
                format!(
                    "store references generation {}, sidecar is generation {}",
                    expected_generation, header.meta.generation
                ),
            ));
        }
        if &header.meta.digest != expected_digest {
            return Err(mismatch(
                &records_path,
                "store and sidecar disagree on the records digest",
            ));
        }
        let needed = header
            .records_start
            .checked_add(header.meta.records_len)
            .ok_or_else(|| mismatch(&records_path, "records length overflows the file offset"))?;
        if needed > file_len {
            return Err(mismatch(
                &records_path,
                format!(
                    "header claims {} records bytes but the file only holds {}",
                    needed, file_len
                ),
            ));
        }

        Ok(Self {
            records_path,
            file,
            header,
            hydrate_count: AtomicU64::new(0),
            scan_count: AtomicU64::new(0),
        })
    }

    pub fn generation(&self) -> u64 {
        self.header.meta.generation
    }

    pub fn record_count(&self) -> u32 {
        self.header.meta.record_count
    }

    /// Whether any record of `kind` exists, answered from the header alone.
    pub fn has_kind(&self, kind: RecordKind) -> bool {
        self.header.kind_bits & kind.bit() != 0
    }

    /// Records decoded so far. Lets a test assert that a query path which should
    /// only need inline summaries really never touched the sidecar.
    pub fn hydrate_count(&self) -> u64 {
        self.hydrate_count.load(Ordering::Relaxed)
    }

    /// Sequential scans started against this container, counted separately from
    /// [`Self::hydrate_count`] so a whole-region pass can never be mistaken for
    /// on-demand reads in the §9.2 acceptance oracle.
    pub fn scan_count(&self) -> u64 {
        self.scan_count.load(Ordering::Relaxed)
    }

    /// Decode the record `reference` points at.
    pub fn read<T: SidecarRecord>(&self, reference: &SidecarRef) -> crate::error::Result<T> {
        let (stored_kind, frame) = self.read_frame(reference)?;
        if stored_kind != T::KIND {
            return Err(corrupt(
                &self.records_path,
                reference.offset,
                format!(
                    "record is a {:?} but the caller asked for {:?}",
                    stored_kind,
                    T::KIND
                ),
            ));
        }

        let payload = &frame[RECORD_HEADER_SIZE as usize..];
        use bincode::Options;
        let value = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(payload.len() as u64)
            .deserialize(payload)
            .map_err(|e| {
                corrupt(
                    &self.records_path,
                    reference.offset,
                    format!("bincode: {}", e),
                )
            })?;
        self.hydrate_count.fetch_add(1, Ordering::Relaxed);
        Ok(value)
    }

    /// A record's kind plus its payload bytes, with the payload left encoded.
    ///
    /// 4b-2 uses this to move surviving records into the next generation: re-encoding
    /// ~180 MB of bodies on every incremental save would put back in RAM exactly what
    /// the sidecar took out. Validation is shared with [`Self::read`] via
    /// [`Self::read_frame`], and this does not count as a hydration.
    pub fn read_raw(&self, reference: &SidecarRef) -> crate::error::Result<(RecordKind, Vec<u8>)> {
        let (kind, frame) = self.read_frame(reference)?;
        Ok((kind, frame[RECORD_HEADER_SIZE as usize..].to_vec()))
    }

    fn read_frame(&self, reference: &SidecarRef) -> crate::error::Result<(RecordKind, Vec<u8>)> {
        if reference.len < RECORD_HEADER_SIZE {
            return Err(corrupt(
                &self.records_path,
                reference.offset,
                format!(
                    "record length {} is shorter than the {}-byte record header",
                    reference.len, RECORD_HEADER_SIZE
                ),
            ));
        }
        let end = reference
            .offset
            .checked_add(u64::from(reference.len))
            .ok_or_else(|| {
                corrupt(
                    &self.records_path,
                    reference.offset,
                    "record length overflows",
                )
            })?;
        if end > self.header.meta.records_len {
            return Err(corrupt(
                &self.records_path,
                reference.offset,
                format!(
                    "record ends at {}, past the {}-byte records region",
                    end, self.header.meta.records_len
                ),
            ));
        }

        let mut buf = vec![0u8; reference.len as usize];
        read_exact(
            &self.file,
            &mut buf,
            self.header.records_start + reference.offset,
            &self.records_path,
        )?;

        if u32_at(&buf, 0) != reference.len {
            return Err(corrupt(
                &self.records_path,
                reference.offset,
                format!(
                    "inline pointer says {} bytes but the record header says {}",
                    reference.len,
                    u32_at(&buf, 0)
                ),
            ));
        }
        let stored_kind = RecordKind::from_u32(u32_at(&buf, 4)).ok_or_else(|| {
            corrupt(
                &self.records_path,
                reference.offset,
                format!("unknown record kind {}", u32_at(&buf, 4)),
            )
        })?;
        Ok((stored_kind, buf))
    }

    /// Recompute the records-region digest and compare it with the header. Streams
    /// the whole file, so it belongs in `doctor`/tests, not in startup.
    pub fn verify_digest(&self) -> crate::error::Result<bool> {
        let mut hasher = blake3::Hasher::new();
        let mut chunk = vec![0u8; WRITE_BUF_BYTES];
        let mut done = 0u64;
        while done < self.header.meta.records_len {
            let want = std::cmp::min(
                u64::try_from(WRITE_BUF_BYTES).unwrap_or(u64::MAX),
                self.header.meta.records_len - done,
            ) as usize;
            read_exact(
                &self.file,
                &mut chunk[..want],
                self.header.records_start + done,
                &self.records_path,
            )?;
            hasher.update(&chunk[..want]);
            done += want as u64;
        }
        Ok(hasher.finalize().as_bytes()[..DIGEST_LEN] == self.header.meta.digest)
    }

    /// Walk the records region in append order as one buffered pass.
    ///
    /// `search_by_sql` used to ask for one record per routine — 17,566 positional reads
    /// on the delivery corpus — which is the same bytes as this single sequential pass.
    /// Two properties are deliberate: the region's `records_len` is the boundary rather
    /// than the file's EOF, so bytes written after a region can never be mistaken for a
    /// record; and each frame is validated as it is met, because [`Self::open`] only
    /// compares the header digest against the store's copy and leaves intra-region rot
    /// to be found record by record. A damaged frame ends the walk with
    /// `CorruptRecord` instead of jumping on the bad length prefix.
    ///
    /// Scanning is not hydrating: it never decodes and never touches
    /// [`Self::hydrate_count`], so callers that count on-demand reads keep measuring
    /// what they mean.
    pub fn scan_records(&self) -> RecordScan<'_> {
        self.scan_count.fetch_add(1, Ordering::Relaxed);
        RecordScan {
            reader: self,
            cursor: self.header.records_start,
            window_at: self.header.records_start,
            next_read: self.header.records_start,
            // `open` already proved this sum fits in a `u64` and lies inside the file.
            region_end: self.header.records_start + self.header.meta.records_len,
            buf: Vec::new(),
            lo: 0,
            filled: false,
            done: false,
        }
    }
}

/// Decode a scanned `BodySql` payload with the same options [`SidecarReader::read`]
/// uses, so the sequential pass and the per-record path cannot disagree about what a
/// record means. The error travels as a string: the caller reports a scan that cannot be
/// decoded on stderr and switches strategy, and it has no record offset left to name.
pub(crate) fn decode_body_payload(
    payload: &[u8],
) -> Result<Vec<crate::graph::ProcedureBodySql>, String> {
    use bincode::Options;
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(payload.len() as u64)
        .deserialize(payload)
        .map_err(|e| e.to_string())
}

/// Append-order iterator over raw records, produced by [`SidecarReader::scan_records`].
#[derive(Debug)]
pub struct RecordScan<'a> {
    reader: &'a SidecarReader,
    /// Absolute offset of the next frame's header; equals `window_at + lo`.
    cursor: u64,
    /// Absolute offset of `buf[lo]`.
    window_at: u64,
    next_read: u64,
    region_end: u64,
    buf: Vec<u8>,
    lo: usize,
    filled: bool,
    done: bool,
}

/// Read-ahead window: same size as the writer's buffer so a save and a scan move
/// equal amounts of bytes per syscall.
const SCAN_BUF_BYTES: usize = WRITE_BUF_BYTES;

impl<'a> RecordScan<'a> {
    fn avail(&self) -> usize {
        self.buf.len() - self.lo
    }

    fn fail(&mut self, offset: u64, reason: String) -> crate::error::CodeWebError {
        self.done = true;
        corrupt(&self.reader.records_path, offset, reason)
    }

    /// Make sure at least `min` unread bytes sit in the window, reading the region in
    /// windows until it is exhausted.
    fn want(&mut self, min: usize) -> crate::error::Result<()> {
        while self.avail() < min && !self.filled {
            if self.lo > 0 {
                self.buf.drain(..self.lo);
                self.window_at += self.lo as u64;
                self.lo = 0;
            }
            let remaining = self.region_end - self.next_read;
            let want = std::cmp::min(
                std::cmp::max(SCAN_BUF_BYTES, min - self.avail()) as u64,
                remaining,
            ) as usize;
            if want == 0 {
                self.filled = true;
                break;
            }
            let base = self.buf.len();
            self.buf.resize(base + want, 0);
            let read = read_at(&self.reader.file, &mut self.buf[base..], self.next_read)
                .map_err(|e| io_err(&self.reader.records_path, e))?;
            self.buf.truncate(base + read);
            self.next_read += read as u64;
            if read < want {
                self.filled = true;
            }
        }
        Ok(())
    }
}

impl<'a> Iterator for RecordScan<'a> {
    type Item = crate::error::Result<(RecordKind, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if self.cursor >= self.region_end {
            self.done = true;
            return None;
        }
        let offset = self.cursor - self.reader.header.records_start;
        if let Err(e) = self.want(RECORD_HEADER_SIZE as usize) {
            self.done = true;
            return Some(Err(e));
        }
        if self.avail() < RECORD_HEADER_SIZE as usize {
            return Some(Err(self.fail(
                offset,
                "records region ends inside a record header".to_string(),
            )));
        }
        let head = self.buf[self.lo..self.lo + RECORD_HEADER_SIZE as usize].to_vec();
        let record_len = u32_at(&head, 0);
        let kind = match RecordKind::from_u32(u32_at(&head, 4)) {
            Some(kind) => kind,
            None => {
                return Some(Err(
                    self.fail(offset, format!("unknown record kind {}", u32_at(&head, 4)))
                ))
            }
        };
        if record_len < RECORD_HEADER_SIZE {
            return Some(Err(self.fail(
                offset,
                format!(
                    "record length {} is shorter than the {}-byte record header",
                    record_len, RECORD_HEADER_SIZE
                ),
            )));
        }
        let frame_end = offset + u64::from(record_len);
        if frame_end > self.reader.header.meta.records_len {
            return Some(Err(self.fail(
                offset,
                format!(
                    "record ends at {}, past the {}-byte records region",
                    frame_end, self.reader.header.meta.records_len
                ),
            )));
        }
        if let Err(e) = self.want(record_len as usize) {
            self.done = true;
            return Some(Err(e));
        }
        if self.avail() < record_len as usize {
            return Some(Err(self.fail(
                offset,
                format!(
                    "record is truncated after {} of {} bytes",
                    self.avail(),
                    record_len
                ),
            )));
        }
        let payload =
            self.buf[self.lo + RECORD_HEADER_SIZE as usize..self.lo + record_len as usize].to_vec();
        self.lo += record_len as usize;
        self.cursor = self.window_at + self.lo as u64;
        Some(Ok((kind, payload)))
    }
}

#[cfg(unix)]
fn wrap_file(file: File) -> PositionalFile {
    file
}

#[cfg(not(unix))]
fn wrap_file(file: File) -> PositionalFile {
    std::sync::Mutex::new(file)
}

/// Sequential-append sink for [`BuildColumnSpill`]'s buffered handle. On unix the
/// handle is a bare `File`, so this is just a re-export; where [`PositionalFile`]
/// parks the handle behind a lock, `BufWriter` cannot accept it directly because
/// `Mutex<File>` implements neither `Write` nor a local extension of it, so a thin
/// adapter forwards `write`/`flush` through the same lock discipline as
/// [`read_at`]. The append tail lives on its own handle, away from the positional
/// reader, so forwarding via the handle's own file offset is exactly what the
/// spill container needs.
#[cfg(unix)]
type SpillSink = File;

#[cfg(not(unix))]
struct SpillSink(PositionalFile);

#[cfg(not(unix))]
impl Write for SpillSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.flush()
    }
}

#[cfg(unix)]
fn wrap_spill(file: File) -> SpillSink {
    file
}

#[cfg(not(unix))]
fn wrap_spill(file: File) -> SpillSink {
    SpillSink(std::sync::Mutex::new(file))
}

fn read_exact(
    file: &PositionalFile,
    buf: &mut [u8],
    offset: u64,
    path: &Path,
) -> crate::error::Result<()> {
    let read = read_at(file, buf, offset).map_err(|e| io_err(path, e))?;
    if read != buf.len() {
        return Err(mismatch(
            path,
            format!(
                "expected {} bytes at offset {}, got {}",
                buf.len(),
                offset,
                read
            ),
        ));
    }
    Ok(())
}

/// Transient build-time container for `column_analysis` payloads (issue #202 Tier 4 §5.4, 4c-2).
///
/// During a chunked init/incremental build the payloads spill here as soon as each chunk's
/// edges exist, so the heap frees before the next AST batch lands; `merge_table_access_edges`
/// then reconstructs its operands **while the container is still being appended to** — the one
/// capability [`SidecarWriter`] lacks, since it only publishes at `finish()`.
///
/// The record framing is identical to the canonical container
/// (`u32 record_len | u32 kind | payload`, bincode `FixintEncoding`) so `flush_records` can
/// re-pack a surviving record byte-for-byte; there is deliberately no header or digest — this
/// file never outlives the build ([`Drop`] removes it).
///
/// [`Self::append`] returns refs whose `offset` carries bit 63 ([`Self::SPILL_TAG`]): temp and
/// canonical offsets share the same numbering space (both regions start at 0), and a `Stored`
/// slot holding a temp ref is a transitional state that `flush_records` must rewrite — the tag
/// lets the save pass tell them apart without a side table.
pub struct BuildColumnSpill {
    path: PathBuf,
    /// Appends go through one buffered handle; reads flush it, then go through a *separate*
    /// positional handle, so a read mid-write can never disturb the append tail (Windows
    /// `seek_read` moves the file pointer, which the shared-handle shape would corrupt).
    inner: std::sync::Mutex<SpillInner>,
    read: PositionalFile,
}

struct SpillInner {
    file: BufWriter<SpillSink>,
    /// Untagged region length so far, i.e. the offset of the next record.
    offset: u64,
    record_count: u32,
}

fn lock_spill<T>(cell: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl BuildColumnSpill {
    /// Offset bit marking a ref as belonging to a temp container rather than any canonical one.
    pub const SPILL_TAG: u64 = 1 << 63;

    /// Create the temp container next to `store_path`, reusing the save-tmp naming so the
    /// existing [`stale_tmp_paths`] sweep also reaps spills abandoned by a killed build.
    pub fn create(store_path: &Path) -> crate::error::Result<Self> {
        let records_path = records_sidecar_path(store_path);
        if let Some(parent) = records_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
            }
        }
        let path = tmp_path_for(&records_path);
        let write = File::create(&path).map_err(|e| io_err(&path, e))?;
        let read = File::open(&path).map_err(|e| io_err(&path, e))?;
        Ok(Self {
            path,
            inner: std::sync::Mutex::new(SpillInner {
                file: BufWriter::with_capacity(WRITE_BUF_BYTES, wrap_spill(write)),
                offset: 0,
                record_count: 0,
            }),
            read: wrap_file(read),
        })
    }

    /// Whether `reference` points into a temp container instead of the canonical one.
    pub fn owns(reference: &SidecarRef) -> bool {
        reference.offset & Self::SPILL_TAG != 0
    }

    /// Append one record and return the tagged pointer to keep inline in the graph.
    pub fn append<T: SidecarRecord>(&self, value: &T) -> crate::error::Result<SidecarRef> {
        use bincode::Options;
        let payload = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .serialize(value)
            .map_err(|e| oversize(format!("build spill serialize: {}", e)))?;
        let payload_len = u32::try_from(payload.len()).map_err(|_| {
            oversize(format!(
                "build spill record of {} bytes exceeds the 4 GiB per-record limit",
                payload.len()
            ))
        })?;
        let record_len = RECORD_HEADER_SIZE + payload_len;

        let mut inner = lock_spill(&self.inner);
        let mut frame = [0u8; RECORD_HEADER_SIZE as usize];
        frame[..4].copy_from_slice(&record_len.to_le_bytes());
        frame[4..].copy_from_slice(&T::KIND.as_u32().to_le_bytes());
        inner
            .file
            .write_all(&frame)
            .and_then(|()| inner.file.write_all(&payload))
            .map_err(|e| io_err(&self.path, e))?;
        let reference = SidecarRef {
            offset: Self::SPILL_TAG + inner.offset,
            len: record_len,
        };
        inner.offset += u64::from(record_len);
        inner.record_count = u32::checked_add(inner.record_count, 1)
            .ok_or_else(|| oversize("build spill exceeds the 4-billion-record limit".into()))?;
        Ok(reference)
    }

    pub fn record_count(&self) -> u32 {
        lock_spill(&self.inner).record_count
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A record's kind plus its still-encoded payload bytes. Flushes pending appends first:
    /// an empty `BufWriter` flush is a no-op, so only the first read after a write round pays
    /// the syscall.
    pub fn read_raw(&self, reference: &SidecarRef) -> crate::error::Result<(RecordKind, Vec<u8>)> {
        let offset = reference
            .offset
            .checked_sub(Self::SPILL_TAG)
            .ok_or_else(|| {
                corrupt(
                    &self.path,
                    reference.offset,
                    "reference does not carry the build-spill tag".to_string(),
                )
            })?;
        if reference.len < RECORD_HEADER_SIZE {
            return Err(corrupt(
                &self.path,
                reference.offset,
                format!(
                    "record length {} is shorter than the {}-byte record header",
                    reference.len, RECORD_HEADER_SIZE
                ),
            ));
        }
        {
            let mut inner = lock_spill(&self.inner);
            inner.file.flush().map_err(|e| io_err(&self.path, e))?;
        }
        let mut frame = [0u8; RECORD_HEADER_SIZE as usize];
        read_exact(&self.read, &mut frame, offset, &self.path)?;
        let stored_len = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
        let kind =
            RecordKind::from_u32(u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]))
                .ok_or_else(|| {
                    corrupt(
                        &self.path,
                        reference.offset,
                        "unknown record kind in build spill".to_string(),
                    )
                })?;
        if stored_len != reference.len {
            return Err(corrupt(
                &self.path,
                reference.offset,
                format!(
                    "record header declares {} bytes but the inline reference says {}",
                    stored_len, reference.len
                ),
            ));
        }
        let mut payload = vec![0u8; (stored_len - RECORD_HEADER_SIZE) as usize];
        read_exact(
            &self.read,
            &mut payload,
            offset + u64::from(RECORD_HEADER_SIZE),
            &self.path,
        )?;
        Ok((kind, payload))
    }

    /// Decode the record `reference` points at, with the same kind guard as
    /// [`SidecarReader::read`].
    pub fn read<T: SidecarRecord>(&self, reference: &SidecarRef) -> crate::error::Result<T> {
        let (stored_kind, payload) = self.read_raw(reference)?;
        if stored_kind != T::KIND {
            return Err(corrupt(
                &self.path,
                reference.offset,
                format!(
                    "record is a {:?} but the caller asked for {:?}",
                    stored_kind,
                    T::KIND
                ),
            ));
        }
        use bincode::Options;
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(payload.len() as u64)
            .deserialize(&payload)
            .map_err(|e| corrupt(&self.path, reference.offset, format!("bincode: {}", e)))
    }
}

impl std::fmt::Debug for BuildColumnSpill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = lock_spill(&self.inner);
        f.debug_struct("BuildColumnSpill")
            .field("path", &self.path)
            .field("offset", &inner.offset)
            .field("record_count", &inner.record_count)
            .finish_non_exhaustive()
    }
}

impl Drop for BuildColumnSpill {
    fn drop(&mut self) {
        // Best effort: the store never references this file once `flush_records` has
        // rewritten the slots, and a failed unlink is reaped by the stale-tmp sweep.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use crate::error::CodeWebError;
    use crate::graph::sidecar::{
        records_sidecar_path, stale_tmp_paths, BuildColumnSpill, RecordKind, SidecarMeta,
        SidecarReader, SidecarRecord, SidecarRef, SidecarWriter, ALL_RECORD_KINDS, HEADER_SIZE,
    };
    use crate::graph::ProcedureBodySql;
    use serde::{Deserialize, Serialize};
    use std::path::Path;

    fn body(sql: &str, kind: &str, line: Option<usize>) -> ProcedureBodySql {
        ProcedureBodySql {
            sql_text: sql.to_string(),
            kind: kind.to_string(),
            line,
        }
    }

    /// 三条记录：单片段、多片段（含一条 400 B 长串）、空 payload。第三条紧贴第二条，
    /// 长度前缀一旦算错就会把它的字节读进第二条。
    fn sample_records() -> Vec<Vec<ProcedureBodySql>> {
        vec![
            vec![body("SELECT 1 FROM dual", "select", Some(3))],
            vec![
                body(
                    &format!("INSERT INTO t VALUES ({})", "x".repeat(400)),
                    "insert",
                    Some(9),
                ),
                body("COMMIT", "plsql", None),
            ],
            vec![],
        ]
    }

    fn write_sample(store_path: &Path, generation: u64) -> (Vec<SidecarRef>, SidecarMeta) {
        let mut writer = SidecarWriter::create(store_path, generation).unwrap();
        let refs: Vec<SidecarRef> = sample_records()
            .iter()
            .map(|r| writer.append(r).unwrap())
            .collect();
        let meta = writer.finish().unwrap();
        (refs, meta)
    }

    /// 代替 4c 的 `ColumnAnalysis`，只为验证容器会拒绝按错误 kind 读取。
    #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
    struct OtherRecord(Vec<u8>);

    impl SidecarRecord for OtherRecord {
        const KIND: RecordKind = RecordKind::ColumnAnalysis;
    }

    /// 一个 SidecarRef 必须原样取回写入时那条记录，且相邻记录字节互不越界。
    #[test]
    fn should_round_trip_sidecar_records_by_ref() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");

        let records = sample_records();

        let mut writer = SidecarWriter::create(&store_path, 7).unwrap();
        let refs: Vec<SidecarRef> = records.iter().map(|r| writer.append(r).unwrap()).collect();
        assert_eq!(writer.record_count(), 3);
        let meta = writer.finish().unwrap();
        assert_eq!(meta.generation, 7);
        assert_eq!(meta.record_count, 3);
        assert_eq!(
            meta.records_len,
            refs.iter().map(|r| u64::from(r.len)).sum::<u64>()
        );

        // 稠密追加：offset 相对 records 区起始，首条为 0、后一条紧接前一条末尾。
        // 4b-3 的顺序扫描依赖这一点，所以在此钉死而非留作实现细节。
        assert_eq!(refs[0].offset, 0);
        for pair in refs.windows(2) {
            assert_eq!(pair[1].offset, pair[0].offset + u64::from(pair[0].len));
        }

        let sidecar_path = dir.path().join("store.bincode.records");
        assert!(sidecar_path.is_file(), "sidecar must sit next to the store");
        assert_eq!(
            sidecar_path,
            crate::graph::sidecar::records_sidecar_path(&store_path)
        );

        let reader = SidecarReader::open(&store_path, meta.generation, &meta.digest).unwrap();
        assert_eq!(reader.record_count(), 3);
        assert_eq!(reader.generation(), 7);
        assert!(reader.has_kind(RecordKind::BodySql));
        assert!(!reader.has_kind(RecordKind::ColumnAnalysis));
        for (reference, expected) in refs.iter().zip(&records) {
            let got: Vec<ProcedureBodySql> = reader.read(reference).unwrap();
            assert_eq!(&got, expected);
        }
        assert_eq!(reader.hydrate_count(), 3);
        assert!(reader.verify_digest().unwrap());
    }

    /// store 与 sidecar 是同一代的两个文件：任何错位都必须显式报错，
    /// 不能退化成「这条记录没有 payload」这种静默的错误结果。
    #[test]
    fn should_refuse_to_serve_a_sidecar_that_is_not_the_stores_generation() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");

        // sidecar 缺失（旧 store 升级、或崩溃在两次 rename 之间）
        let absent = SidecarReader::open(&store_path, 1, &[0u8; 16]).unwrap_err();
        assert!(
            matches!(absent, CodeWebError::SidecarMismatch { .. }),
            "missing sidecar must be a mismatch, got {absent:?}"
        );

        let (_, meta) = write_sample(&store_path, 11);

        // 代次落后于 store 的引用
        let stale = SidecarReader::open(&store_path, 12, &meta.digest).unwrap_err();
        assert!(matches!(stale, CodeWebError::SidecarMismatch { .. }));
        assert!(
            stale.to_string().contains("generation"),
            "message must name the generation, got {stale}"
        );

        // 同代次但 digest 不同（从另一次构建拷来的 sidecar）
        let mut foreign_digest = meta.digest;
        foreign_digest[0] ^= 0xFF;
        let foreign = SidecarReader::open(&store_path, 11, &foreign_digest).unwrap_err();
        assert!(matches!(foreign, CodeWebError::SidecarMismatch { .. }));
        // 自愈路径要求提示命令可直接执行（与 StoreVersionMismatch 同口径）
        assert!(
            foreign.to_string().contains("codeweb analyze -p"),
            "mismatch advice must be actionable, got {foreign}"
        );
    }

    /// records 区被截断时要在 open 阶段按 header 声明的长度拒绝，
    /// 而不是等 read 走到 EOF 才失败。
    #[test]
    fn should_reject_truncated_sidecar_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");
        let (_, meta) = write_sample(&store_path, 1);
        let sidecar_path = records_sidecar_path(&store_path);

        let full = std::fs::read(&sidecar_path).unwrap();
        std::fs::write(&sidecar_path, &full[..full.len() - 10]).unwrap();

        let err = SidecarReader::open(&store_path, meta.generation, &meta.digest).unwrap_err();
        assert!(
            matches!(err, CodeWebError::SidecarMismatch { .. }),
            "truncated sidecar must be a mismatch, got {err:?}"
        );
        assert!(
            err.to_string().contains("the file only holds"),
            "message must state the shortfall, got {err}"
        );
    }

    /// records 区内部被改写时：定位到具体记录并报 CorruptRecord，不 panic，
    /// 也不把邻居记录的字节当成本条内容返回。
    #[test]
    fn should_report_which_record_is_corrupt_instead_of_reading_neighbours() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");
        let (refs, meta) = write_sample(&store_path, 4);
        let sidecar_path = records_sidecar_path(&store_path);

        // 抹掉第二条记录的 record_len，使它与内联指针不一致。
        let mut bytes = std::fs::read(&sidecar_path).unwrap();
        let second = 64 + refs[1].offset as usize;
        bytes[second..second + 4].copy_from_slice(&999_999u32.to_le_bytes());
        std::fs::write(&sidecar_path, &bytes).unwrap();

        let reader = SidecarReader::open(&store_path, meta.generation, &meta.digest).unwrap();
        let err = reader
            .read::<Vec<ProcedureBodySql>>(&refs[1])
            .expect_err("a lying record header must not decode");
        match err {
            CodeWebError::CorruptRecord { offset, .. } => assert_eq!(offset, refs[1].offset),
            other => panic!("expected a corrupt-record error, got {other:?}"),
        }
        // 邻居不受影响：第一条仍然可读。
        assert_eq!(
            reader
                .read::<Vec<ProcedureBodySql>>(&refs[0])
                .unwrap()
                .len(),
            1
        );
        // 深检路径能指出整区不一致，供 doctor 使用。
        assert!(!reader.verify_digest().unwrap());
    }

    /// 内联指针的 len 若越过 records 区（或小于 record header），必须在发起 IO
    /// 之前被拦住。
    #[test]
    fn should_reject_a_reference_that_points_outside_the_records_region() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");
        let (refs, meta) = write_sample(&store_path, 2);

        let reader = SidecarReader::open(&store_path, meta.generation, &meta.digest).unwrap();
        let beyond = SidecarRef {
            offset: refs[2].offset,
            len: refs[2].len + 1,
        };
        assert!(matches!(
            reader.read::<Vec<ProcedureBodySql>>(&beyond).unwrap_err(),
            CodeWebError::CorruptRecord { .. }
        ));
        let tiny = SidecarRef { offset: 0, len: 4 };
        assert!(matches!(
            reader.read::<Vec<ProcedureBodySql>>(&tiny).unwrap_err(),
            CodeWebError::CorruptRecord { .. }
        ));
        // 失败的读取不得计入水合计数，否则 §5.5「不该碰 sidecar」的断言会失真。
        assert_eq!(reader.hydrate_count(), 0);
    }

    /// 用错误的记录类型读一条记录时必须拒绝，而不是按宽度猜着解出来。
    #[test]
    fn should_refuse_to_decode_a_record_as_the_wrong_kind() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");
        let (refs, meta) = write_sample(&store_path, 5);

        let reader = SidecarReader::open(&store_path, meta.generation, &meta.digest).unwrap();
        let err = reader
            .read::<OtherRecord>(&refs[0])
            .expect_err("kind must be checked, not guessed");
        assert!(matches!(err, CodeWebError::CorruptRecord { .. }));
        assert!(
            err.to_string().contains("ColumnAnalysis"),
            "message should name the requested kind, got {err}"
        );
        assert_eq!(reader.hydrate_count(), 0);
    }

    /// 未 finish 的 writer 不得留下可被误认成当前代的半成品。
    #[test]
    fn should_publish_nothing_when_the_writer_is_dropped_before_finish() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");

        {
            let mut writer = SidecarWriter::create(&store_path, 1).unwrap();
            writer.append(&sample_records()[0]).unwrap();
        }

        assert!(!records_sidecar_path(&store_path).exists());
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0, "aborted writer must clean its temp file");

        // 空 sidecar 也是合法的一代：header 自洽，能正常打开且读不到记录。
        let empty = SidecarWriter::create(&store_path, 2)
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(empty.record_count, 0);
        assert_eq!(empty.records_len, 0);
        let reader = SidecarReader::open(&store_path, empty.generation, &empty.digest).unwrap();
        assert_eq!(reader.record_count(), 0);
        assert!(reader.verify_digest().unwrap());
        assert!(!reader.has_kind(RecordKind::BodySql));
    }

    /// #175：generation 固定时，同一批记录必须写出逐字节相同的 sidecar，
    /// 否则 rewrite-per-save 的确定性主张不成立。
    #[test]
    fn should_write_byte_identical_sidecar_for_the_same_records() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let store_a = first.path().join("store.bincode");
        let store_b = second.path().join("store.bincode");

        write_sample(&store_a, 42);
        write_sample(&store_b, 42);
        let bytes_a = std::fs::read(records_sidecar_path(&store_a)).unwrap();
        let bytes_b = std::fs::read(records_sidecar_path(&store_b)).unwrap();
        assert_eq!(bytes_a, bytes_b);

        // generation 是 header 里唯一的版本性字段：换代次只动那 8 个字节。
        write_sample(&store_a, 43);
        let bytes_c = std::fs::read(records_sidecar_path(&store_a)).unwrap();
        assert_eq!(bytes_a.len(), bytes_c.len());
        assert_ne!(&bytes_a[16..24], &bytes_c[16..24]);
        assert_eq!(&bytes_a[..16], &bytes_c[..16]);
        assert_eq!(
            &bytes_a[24..],
            &bytes_c[24..],
            "records region must not depend on the generation"
        );
    }

    /// §3.7/§6.5 的常驻预算以「每条 payload 内联只占 12 B」为前提，锁死它。
    #[test]
    fn should_keep_sidecar_ref_at_twelve_wire_bytes() {
        use bincode::Options;
        let reference = SidecarRef {
            offset: 4_294_967_296, // 占满 u64 宽度
            len: 4_000_000,
        };
        let bytes = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .serialize(&reference)
            .unwrap();
        assert_eq!(bytes.len(), 12, "SidecarRef inline cost is a budget input");

        let back: SidecarRef = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .deserialize(&bytes)
            .unwrap();
        assert_eq!(back, reference);
    }

    /// `kind_bits` is a `u32`, so a 33rd kind would wrap and flag the wrong bit in
    /// release (the shift masks to 0). Asserted through the public bit function so it
    /// fails on every feature combination, not only under `debug_assertions`.
    #[test]
    fn should_copy_records_through_raw_bytes_without_reencoding() {
        // 4b-2 re-pack: a save must move an already-stored record into the next
        // generation without decoding it — a routine body can be ~1.2 MB and the whole
        // region ~180 MB, so decode+re-encode on every incremental save would put the
        // payload back in RAM, which is what Tier 4 exists to avoid.
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");
        let (refs, meta) = write_sample(&store_path, 7);
        let records_path = records_sidecar_path(&store_path);
        let before = std::fs::read(&records_path).unwrap();
        let region = HEADER_SIZE as usize..HEADER_SIZE as usize + meta.records_len as usize;

        let reader = SidecarReader::open(&store_path, meta.generation, &meta.digest).unwrap();
        let mut repacked = SidecarWriter::create(&store_path, 8).unwrap();
        let mut new_refs = Vec::new();
        for r in &refs {
            let (kind, payload) = reader.read_raw(r).unwrap();
            new_refs.push(repacked.append_raw(kind, &payload).unwrap());
        }
        let second = repacked.finish().unwrap();

        let after = std::fs::read(&records_path).unwrap();
        assert_eq!(meta.records_len, second.records_len);
        assert_eq!(
            &after[region.clone()],
            &before[region],
            "重打包后的 records 区必须逐字节相同"
        );
        assert_eq!(new_refs, refs, "稠密追加的 offset 必须可复现");
        assert_eq!(second.generation, 8);

        // The copied records still decode under their kind.
        let reread = SidecarReader::open(&store_path, 8, &second.digest).unwrap();
        assert_eq!(reread.hydrate_count(), 0, "raw 搬运本身不该计入水合次数");
        let copied = reread
            .read::<Vec<ProcedureBodySql>>(&refs[1])
            .expect("copied record must decode");
        assert_eq!(reread.hydrate_count(), 1, "解码一条才计一次水合");
        assert_eq!(
            copied,
            reader.read::<Vec<ProcedureBodySql>>(&refs[1]).unwrap()
        );
        assert_eq!(reread.record_count(), refs.len() as u32);

        // A ref past the region is an error, not a panic and not a short read.
        let bogus = SidecarRef {
            offset: meta.records_len,
            len: 8,
        };
        assert!(matches!(
            reader.read_raw(&bogus),
            Err(CodeWebError::CorruptRecord { .. })
        ));
    }

    #[test]
    fn should_keep_every_record_kind_within_the_kind_bits_field() {
        assert_eq!(
            ALL_RECORD_KINDS.len(),
            3,
            "追加 RecordKind 时必须同时登记进 ALL_RECORD_KINDS，否则本守卫形同虚设"
        );
        let mut seen = 0u32;
        for kind in ALL_RECORD_KINDS {
            let raw = kind.as_u32();
            assert!(
                (1..=u32::BITS).contains(&raw),
                "RecordKind {raw} 超出 u32 kind_bits 可表示范围"
            );
            let bit = kind.bit();
            assert_ne!(bit, 0, "RecordKind {raw} 的 bit 不该为 0");
            assert_eq!(
                bit & seen,
                0,
                "RecordKind {raw} 与已登记的 kind 共用同一个 bit"
            );
            seen |= bit;
            assert_eq!(
                RecordKind::from_u32(raw),
                Some(kind),
                "kind {raw} 的编号必须能原样读回"
            );
        }
    }

    #[test]
    fn should_only_report_sidecar_tmp_files_old_enough_to_be_abandoned() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");
        let records_path = records_sidecar_path(&store_path);

        // Live artefacts must never be sweep candidates, however old they look.
        std::fs::write(&store_path, b"store").unwrap();
        std::fs::write(&records_path, b"records").unwrap();
        // Abandoned saves from this exact naming scheme.
        let stale_store = dir.path().join(".store.bincode.99991.0.tmp");
        let stale_records = dir.path().join(".store.bincode.records.99992.3.tmp");
        std::fs::write(&stale_store, b"half").unwrap();
        std::fs::write(&stale_records, b"half").unwrap();
        // Look-alikes this module could not have produced.
        std::fs::write(dir.path().join(".store.bincode.notation.tmp"), b"mine").unwrap();
        std::fs::write(dir.path().join("store.bincode.records.1.0.tmp"), b"no-dot").unwrap();
        std::fs::write(dir.path().join(".notes.tmp"), b"unrelated").unwrap();

        let cutoff = std::time::Duration::from_secs(60);
        let found = stale_tmp_paths(&store_path, std::time::Duration::ZERO);
        assert!(
            found.contains(&stale_store) && found.contains(&stale_records),
            "刚写下的陈旧 tmp 在 ZERO 阈值下应被列出: {found:?}"
        );
        for path in &found {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            assert!(
                !name.contains("notation") && !name.starts_with("store."),
                "非本模块命名格式的 .tmp 不该成为候选: {name}"
            );
            assert_ne!(path, &store_path);
            assert_ne!(path, &records_path);
        }

        // A threshold in the future means "nothing is old enough yet", so a save that
        // is genuinely in flight is never reported.
        assert!(
            stale_tmp_paths(&store_path, cutoff).is_empty(),
            "mtime 新于阈值的 tmp 不得被报告，否则会误删并发保存的中间态"
        );
        // The records path itself is a store path of nothing: only its own naming
        // family is a candidate, never the neighbouring store's.
        assert_eq!(
            stale_tmp_paths(&records_path, std::time::Duration::ZERO),
            vec![stale_records],
            "以 records 文件为锚点时只能命中它自己的 tmp"
        );
    }

    /// 4b-3：`search_by_sql` 不能再逐条随机读（交付语料上 17,566 次 / ~86 MB）。
    /// 顺序扫描用一趟替换它们，所以它的顺序、终止条件与计数口径先在这里钉住。
    #[test]
    fn should_stream_the_records_region_in_append_order_as_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");
        let records_path = records_sidecar_path(&store_path);

        let bodies = sample_records();
        let mut writer = SidecarWriter::create(&store_path, 4).unwrap();
        let mut refs = Vec::new();
        for record in &bodies {
            refs.push(writer.append(record).unwrap());
        }
        let other = OtherRecord(vec![7, 8, 9]);
        refs.push(writer.append(&other).unwrap());
        let meta = writer.finish().unwrap();
        assert_eq!(meta.record_count, 4);

        // 区尾之后的字节不是记录；一路读到 EOF 的实现会把它们当数据。
        {
            use std::io::Write;
            let mut tail = std::fs::OpenOptions::new()
                .append(true)
                .open(&records_path)
                .unwrap();
            tail.write_all(b"trailing bytes that are not a record")
                .unwrap();
        }

        let reader = SidecarReader::open(&store_path, meta.generation, &meta.digest).unwrap();
        let scanned: Vec<(RecordKind, Vec<u8>)> = reader
            .scan_records()
            .collect::<crate::error::Result<Vec<_>>>()
            .expect("干净的区必须能扫完");

        assert_eq!(scanned.len(), 4, "扫描必须停在区尾，把尾部垃圾留给区长度");
        assert_eq!(
            scanned.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            vec![
                RecordKind::BodySql,
                RecordKind::BodySql,
                RecordKind::BodySql,
                RecordKind::ColumnAnalysis
            ],
            "顺序扫描必须按追加顺序回报 kind"
        );
        for (reference, (kind, payload)) in refs.iter().zip(&scanned) {
            let (read_kind, read_payload) = reader.read_raw(reference).unwrap();
            assert_eq!(&read_kind, kind);
            assert_eq!(
                &read_payload, payload,
                "同一条记录的两条读取路径必须逐字节相同"
            );
        }
        use bincode::Options;
        let decoded: Vec<ProcedureBodySql> = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .deserialize(&scanned[1].1)
            .expect("扫到的 payload 必须和按 ref 读到的一样可解");
        assert_eq!(decoded, bodies[1]);

        // 空 body 记录（第 3 条）payload 是空 vec 的编码，不是零字节，但它仍占一条记录位。
        let empty_decoded: Vec<ProcedureBodySql> = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .deserialize(&scanned[2].1)
            .expect("空 body 记录必须仍被扫到且可解");
        assert!(
            empty_decoded.is_empty(),
            "空 body 记录扫到即空 vec，不能被跳过"
        );

        assert_eq!(
            reader.hydrate_count(),
            0,
            "顺序扫描不是逐条水合，不能污染「按需读了几条」的验收口径"
        );
        assert_eq!(
            reader.scan_count(),
            1,
            "一趟扫描记一次，供 stats 区分两种读法"
        );
    }

    /// 区内的位腐只在扫到那条记录时才暴露：必须报 `CorruptRecord` 并停下，
    /// 既不能 panic，也不能按损坏的长度继续跳（§4.5 fuzz 行的契约）。
    #[test]
    fn should_stop_the_scan_at_a_corrupt_frame_instead_of_reading_past_the_region() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");
        let records_path = records_sidecar_path(&store_path);
        let (refs, meta) = write_sample(&store_path, 5);

        let mut bytes = std::fs::read(&records_path).unwrap();
        let at = HEADER_SIZE as usize + refs[1].offset as usize;
        let declared = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        assert!(declared < meta.records_len as u32);
        // 把第二条记录声称成「一直到区尾」，指针与区长度从此不一致。
        bytes[at..at + 4].copy_from_slice(&(meta.records_len as u32).to_le_bytes());
        std::fs::write(&records_path, bytes).unwrap();

        let reader = SidecarReader::open(&store_path, meta.generation, &meta.digest).unwrap();
        let mut items = reader.scan_records();
        let first = items
            .next()
            .expect("损坏点之前的记录必须照常扫到")
            .expect("第一条完好");
        assert_eq!(first.0, RecordKind::BodySql);
        let second = items
            .next()
            .expect("越区的长度前缀必须被报出来，不能静默跳过");
        match second {
            Err(CodeWebError::CorruptRecord { offset, reason, .. }) => {
                assert_eq!(offset, refs[1].offset, "报错要定位在损坏的那条记录上");
                assert!(
                    reason.contains("past the"),
                    "越区的长度前缀要说「越过区尾」，不能退化成「字节不够」：{reason}"
                );
            }
            other => panic!("越区长度前缀必须是 CorruptRecord，实际是 {other:?}"),
        }
        assert!(
            items.next().is_none(),
            "报错之后扫描必须停下，不能继续按损坏的长度往下跳"
        );
    }

    /// 4c-2 构建期 spill 容器：记录必须**边追加边可读**（merge 发生在最后一个 chunk 之前），
    /// 引用必须落在与 canonical 容器不相交的 offset tag 域（builder 侧的 `Stored` 槽位只是
    /// 过渡态，flush_records 会改写每一个），文件必须随容器消失。
    #[test]
    fn should_round_trip_build_spill_records_while_still_appending() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store.bincode");

        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct FullPayload(Option<Vec<String>>);
        impl SidecarRecord for FullPayload {
            const KIND: RecordKind = RecordKind::ColumnAnalysis;
        }
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct MapsPayload(Vec<u32>);
        impl SidecarRecord for MapsPayload {
            const KIND: RecordKind = RecordKind::ColumnMappings;
        }

        let spill = BuildColumnSpill::create(&store_path).unwrap();
        let r_full = spill
            .append(&FullPayload(Some(vec!["s".to_string()])))
            .unwrap();
        // tagged 域：首条即从 tag 起，canonical 的 offset 0 永不与构建期引用混淆。
        assert_eq!(r_full.offset, BuildColumnSpill::SPILL_TAG);
        assert!(BuildColumnSpill::owns(&r_full));
        assert!(!BuildColumnSpill::owns(&SidecarRef { offset: 0, len: 8 }));

        let r_maps = spill.append(&MapsPayload(vec![1, 2, 3])).unwrap();
        assert_eq!(spill.record_count(), 2);
        // 稠密追加与 canonical 容器同构：去掉 tag 后 offset 逐条相接。
        assert_eq!(
            r_maps.offset - BuildColumnSpill::SPILL_TAG,
            u64::from(r_full.len)
        );

        // 未 finish 即可读 —— 这正是它与 `SidecarWriter` 的区别。
        assert_eq!(
            spill.read::<FullPayload>(&r_full).unwrap(),
            FullPayload(Some(vec!["s".to_string()]))
        );
        let (kind, payload) = spill.read_raw(&r_maps).unwrap();
        assert_eq!(kind, RecordKind::ColumnMappings);
        assert!(!payload.is_empty());
        assert_eq!(
            spill.read::<MapsPayload>(&r_maps).unwrap(),
            MapsPayload(vec![1, 2, 3])
        );
        // kind 守卫与 canonical 一致：按错误类型解码必须报错而非读到邻条。
        assert!(spill.read::<MapsPayload>(&r_full).is_err());
        // 越区引用同样报错。
        assert!(spill
            .read_raw(&SidecarRef {
                offset: BuildColumnSpill::SPILL_TAG + 999_999,
                len: 8,
            })
            .is_err());

        let path = spill.path().to_path_buf();
        assert!(path.exists());
        drop(spill);
        assert!(!path.exists(), "temp spill 文件不得比容器活得更久");
    }
}
