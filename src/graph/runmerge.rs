//! Issue #202 · Tier 5a-3 — disk-resident sorted key runs (§11.4-3 machinery).
//!
//! The resolve post-pass must answer `(key → smallest idx)` and
//! `(key → all entries, idx-ascending)` without keeping the four RAM maps
//! alive next to the full skeleton.  This module provides an external
//! sort-merge index: entries spill as sorted runs at a bounded buffer cap,
//! `finish` k-way-merges them into one run file, and lookups binary-search
//! the run through a resident offset table (8 B/entry) plus positional reads
//! of the matched entry group.
//!
//! Layout of a merged run file (little-endian throughout):
//!
//! ```text
//! [8 magic "CWEB_RUN"][4 version=1][4 mode]
//! blob: entry_count variable entries, sorted by (key, val):
//!   [4 klen][key][1 has_schema][4 slen][schema if has][4 val]
//! footer at EOF: [8*(entry_count+1) blob-relative offsets][8 entry_count]
//!                  [8 magic "CWEB_RUF"]
//! ```

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::error::{CodeWebError, Result};

const RUN_MAGIC: [u8; 8] = *b"CWEB_RUN";
const RUN_FOOT_MAGIC: [u8; 8] = *b"CWEB_RUF";
const RUN_VERSION: u32 = 1;
const RUN_HEADER_LEN: u64 = 16;
/// Variable-length fields are hard-capped so a corrupt run cannot steer a
/// huge allocation (mirrors the `with_limit` discipline of `shard.rs`).
const RUN_FIELD_CAP: u32 = 1 << 16;

fn run_error(path: &Path, message: impl Into<String>) -> CodeWebError {
    CodeWebError::ExportError {
        message: format!("run file {}: {}", path.display(), message.into()),
    }
}

fn io_err(path: &Path, e: std::io::Error) -> CodeWebError {
    CodeWebError::FileRead {
        path: path.to_path_buf(),
        source: e,
    }
}

/// Duplicate-key policy applied during the merge pass.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunMode {
    /// Keep only the smallest-val entry per key (`first` semantics).
    FoldMin,
    /// Keep every entry; equal keys stay adjacent, val-ascending.
    KeepAll,
}

impl RunMode {
    fn code(self) -> u32 {
        match self {
            RunMode::FoldMin => 1,
            RunMode::KeepAll => 2,
        }
    }

    fn from_code(v: u32) -> Option<Self> {
        match v {
            1 => Some(RunMode::FoldMin),
            2 => Some(RunMode::KeepAll),
            _ => None,
        }
    }
}

type Entry = (Vec<u8>, Option<Vec<u8>>, u32);

fn write_entry(out: &mut Vec<u8>, key: &[u8], schema: &Option<Vec<u8>>, val: u32) {
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    out.extend_from_slice(key);
    match schema {
        None => out.push(0),
        Some(s) => {
            out.push(1);
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s);
        }
    }
    out.extend_from_slice(&val.to_le_bytes());
}

/// Read one entry from a sequential reader; `Ok(None)` only at a clean EOF
/// before the next entry boundary.
fn read_entry<R: Read>(r: &mut R, path: &Path) -> Result<Option<Entry>> {
    let mut head = [0u8; 4];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(io_err(path, e)),
    }
    let klen = u32::from_le_bytes(head);
    if klen > RUN_FIELD_CAP {
        return Err(run_error(path, format!("key length {klen} over cap")));
    }
    let mut key = vec![0u8; klen as usize];
    r.read_exact(&mut key).map_err(|e| io_err(path, e))?;
    let mut flag = [0u8; 1];
    r.read_exact(&mut flag).map_err(|e| io_err(path, e))?;
    let schema = if flag[0] == 0 {
        None
    } else if flag[0] == 1 {
        let mut slen = [0u8; 4];
        r.read_exact(&mut slen).map_err(|e| io_err(path, e))?;
        let slen = u32::from_le_bytes(slen);
        if slen > RUN_FIELD_CAP {
            return Err(run_error(path, format!("schema length {slen} over cap")));
        }
        let mut s = vec![0u8; slen as usize];
        r.read_exact(&mut s).map_err(|e| io_err(path, e))?;
        Some(s)
    } else {
        return Err(run_error(path, "bad has_schema flag"));
    };
    let mut vbuf = [0u8; 4];
    r.read_exact(&mut vbuf).map_err(|e| io_err(path, e))?;
    Ok(Some((key, schema, u32::from_le_bytes(vbuf))))
}

/// Streaming external sort-merge builder: bounded buffer, sorted spill runs,
/// one merged run file on `finish`.
pub(crate) struct DiskRunBuilder {
    base: PathBuf,
    mode: RunMode,
    cap: usize,
    buf: Vec<(Vec<u8>, Option<Vec<u8>>, u32)>,
    spills: Vec<PathBuf>,
    records: u64,
    /// Set only once `finish` has produced a readable merged run; until then
    /// Drop treats every file this builder owns as transient (#219 注 2).
    consumed: bool,
}

impl Drop for DiskRunBuilder {
    fn drop(&mut self) {
        if self.consumed {
            return;
        }
        for p in &self.spills {
            let _ = fs::remove_file(p);
        }
        let _ = fs::remove_file(&self.base);
    }
}

impl DiskRunBuilder {
    pub(crate) fn create(base: &Path, mode: RunMode, cap: usize) -> Result<Self> {
        Ok(Self {
            base: base.to_path_buf(),
            mode,
            cap: cap.max(1),
            buf: Vec::new(),
            spills: Vec::new(),
            records: 0,
            consumed: false,
        })
    }

    pub(crate) fn push(&mut self, key: String, schema: Option<String>, val: u32) -> Result<()> {
        self.buf
            .push((key.into_bytes(), schema.map(|s| s.into_bytes()), val));
        self.records += 1;
        if self.buf.len() >= self.cap {
            self.spill()?;
        }
        Ok(())
    }

    fn spill(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        self.buf.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)));
        let path = self.base.with_file_name(format!(
            ".{}.{}.crunpart",
            file_stem(&self.base),
            self.spills.len()
        ));
        let mut out = Vec::with_capacity(64 * self.buf.len());
        for (k, s, v) in &self.buf {
            write_entry(&mut out, k, s, *v);
        }
        let mut f = File::create(&path).map_err(|e| io_err(&path, e))?;
        f.write_all(&out).map_err(|e| io_err(&path, e))?;
        f.flush().map_err(|e| io_err(&path, e))?;
        self.spills.push(path);
        self.buf.clear();
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<DiskRunIndex> {
        self.spill()?;
        let runs = self.spills.len();
        let records = self.records;
        let mode = self.mode;
        let base = self.base.clone();

        let mut cursors: Vec<RunCursor> = self
            .spills
            .iter()
            .map(|p| RunCursor::open(p))
            .collect::<Result<_>>()?;
        let mut heap: BinaryHeap<Reverse<HeapItem>> = BinaryHeap::new();
        for (slot, cur) in cursors.iter_mut().enumerate() {
            if let Some(item) = cur.peek_item(slot) {
                heap.push(Reverse(item));
            }
        }

        let mut file = File::create(&base).map_err(|e| io_err(&base, e))?;
        let mut w = BufWriter::new(&mut file);
        w.write_all(&RUN_MAGIC).map_err(|e| io_err(&base, e))?;
        w.write_all(&RUN_VERSION.to_le_bytes())
            .map_err(|e| io_err(&base, e))?;
        w.write_all(&mode.code().to_le_bytes())
            .map_err(|e| io_err(&base, e))?;

        let mut offsets: Vec<u64> = Vec::with_capacity(records as usize + 1);
        let mut written: u64 = 0;
        let mut last_key: Vec<u8> = Vec::new();
        let mut have_last = false;
        let mut count: u64 = 0;
        while let Some(Reverse(HeapItem {
            key,
            val,
            schema,
            slot,
        })) = heap.pop()
        {
            let fold_skip = mode == RunMode::FoldMin && have_last && last_key == key;
            if fold_skip {
                if let Some(item) = cursors[slot].advance(slot)? {
                    heap.push(Reverse(item));
                }
                continue;
            }
            let mut bytes = Vec::with_capacity(key.len() + 16);
            write_entry(&mut bytes, &key, &schema, val);
            offsets.push(written);
            w.write_all(&bytes).map_err(|e| io_err(&base, e))?;
            written += bytes.len() as u64;
            count += 1;
            last_key = key;
            have_last = true;
            if let Some(item) = cursors[slot].advance(slot)? {
                heap.push(Reverse(item));
            }
        }
        offsets.push(written);

        // Footer order is offsets first so [count][magic] sits at a fixed
        // distance from EOF: `open` needs count before the table is located.
        for off in &offsets {
            w.write_all(&off.to_le_bytes())
                .map_err(|e| io_err(&base, e))?;
        }
        w.write_all(&count.to_le_bytes())
            .map_err(|e| io_err(&base, e))?;
        w.write_all(&RUN_FOOT_MAGIC).map_err(|e| io_err(&base, e))?;
        w.flush().map_err(|e| io_err(&base, e))?;
        drop(w);
        file.sync_all().map_err(|e| io_err(&base, e))?;
        drop(file);

        for p in self.spills.iter() {
            let _ = fs::remove_file(p);
        }
        self.spills.clear();

        let mut index = DiskRunIndex::open(&base)?;
        // From here the base file belongs to the index (its Drop deletes it);
        // every earlier exit takes the Drop cleanup path instead.
        self.consumed = true;
        index.records = records;
        index.runs = runs;
        Ok(index)
    }
}

fn file_stem(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "run".to_string())
}

struct HeapItem {
    key: Vec<u8>,
    val: u32,
    schema: Option<Vec<u8>>,
    slot: usize,
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        (self.key.as_slice(), self.val) == (other.key.as_slice(), other.val)
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.key.as_slice(), self.val).cmp(&(other.key.as_slice(), other.val))
    }
}

struct RunCursor {
    path: PathBuf,
    reader: BufReader<File>,
    next: Option<(Vec<u8>, Option<Vec<u8>>, u32)>,
}

impl RunCursor {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| io_err(path, e))?;
        let mut cur = Self {
            path: path.to_path_buf(),
            reader: BufReader::new(file),
            next: None,
        };
        cur.next = read_entry(&mut cur.reader, path)?;
        Ok(cur)
    }

    fn peek_item(&mut self, slot: usize) -> Option<HeapItem> {
        self.next.as_ref().map(|(k, s, v)| HeapItem {
            key: k.clone(),
            val: *v,
            schema: s.clone(),
            slot,
        })
    }

    fn advance(&mut self, slot: usize) -> Result<Option<HeapItem>> {
        // #219 注 1: a mid-entry read failure aborts the whole merge; the
        // caller's maps_fallback path owns the degradation decision. Silently
        // truncating one run produced an incomplete index with no WARN.
        self.next = read_entry(&mut self.reader, &self.path)?;
        Ok(self.peek_item(slot))
    }
}

/// Read-only view of a merged run: resident offset table + positional probes.
#[derive(Debug)]
pub(crate) struct DiskRunIndex {
    path: PathBuf,
    file: File,
    count: u64,
    blob_start: u64,
    offsets: Vec<u64>,
    pub(crate) records: u64,
    pub(crate) runs: usize,
}

impl DiskRunIndex {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(|e| io_err(path, e))?;
        let len = file.metadata().map_err(|e| io_err(path, e))?.len();
        let header = crate::graph::shard::read_exact_at(
            &file,
            path,
            0,
            std::cmp::min(len as usize, RUN_HEADER_LEN as usize + 8),
        )?;
        if len < RUN_HEADER_LEN + 24
            || header[0..8] != RUN_MAGIC
            || u32::from_le_bytes(header[8..12].try_into().expect("4")) != RUN_VERSION
        {
            return Err(run_error(path, "bad magic or version"));
        }
        RunMode::from_code(u32::from_le_bytes(header[12..16].try_into().expect("4")))
            .ok_or_else(|| run_error(path, "unknown run mode"))?;
        // Footer: [8 count][8*(count+1) offsets][8 magic] anchored at EOF.
        if len < RUN_HEADER_LEN + 24 {
            return Err(run_error(path, "file shorter than minimal footer"));
        }
        let tail_probe = crate::graph::shard::read_exact_at(&file, path, len - 16, 16)?;
        if tail_probe[8..16] != RUN_FOOT_MAGIC {
            return Err(run_error(path, "missing tail magic"));
        }
        let count = u64::from_le_bytes(tail_probe[0..8].try_into().expect("8"));
        let table_len = count
            .checked_add(1)
            .and_then(|n| n.checked_mul(8))
            .ok_or_else(|| run_error(path, "offset table overflows"))?;
        let foot_start = len
            .checked_sub(16 + table_len)
            .ok_or_else(|| run_error(path, "footer overruns file"))?;
        if foot_start < RUN_HEADER_LEN {
            return Err(run_error(path, "footer overruns header"));
        }
        let table =
            crate::graph::shard::read_exact_at(&file, path, foot_start, table_len as usize)?;
        let mut offsets = Vec::with_capacity(count as usize + 1);
        for m in 0..count as usize + 1 {
            offsets.push(u64::from_le_bytes(
                table[8 * m..8 * m + 8].try_into().expect("8"),
            ));
        }
        // #219 注 2: decode() subtracts adjacent offsets, so the table must be
        // anchored at zero and non-decreasing — refuse crafted tables here
        // instead of underflowing into a panic later (same family as #218 注 1).
        if offsets.first().copied().unwrap_or(1) != 0 {
            return Err(run_error(path, "first offset is not zero"));
        }
        if offsets.windows(2).any(|w| w[1] < w[0]) {
            return Err(run_error(path, "offset table is not monotonic"));
        }
        let blob_start = RUN_HEADER_LEN;
        if offsets.last().copied().unwrap_or(u64::MAX) > foot_start - blob_start {
            return Err(run_error(path, "entry offsets overrun the footer"));
        }
        Ok(Self {
            path: path.to_path_buf(),
            file,
            count,
            blob_start,
            offsets,
            records: count,
            runs: 1,
        })
    }

    fn entry_key_at(&self, i: usize) -> Result<Vec<u8>> {
        let off = self.blob_start + self.offsets[i];
        let head = crate::graph::shard::read_exact_at(&self.file, &self.path, off, 4)?;
        let klen = u32::from_le_bytes(head[..4].try_into().expect("4"));
        if klen > RUN_FIELD_CAP {
            return Err(run_error(&self.path, "key length over cap"));
        }
        crate::graph::shard::read_exact_at(&self.file, &self.path, off + 4, klen as usize)
    }

    fn lower_bound(&self, probe: &[u8]) -> Result<usize> {
        let (mut lo, mut hi) = (0usize, self.count as usize);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.entry_key_at(mid)? < probe.to_vec() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    fn upper_bound(&self, probe: &[u8]) -> Result<usize> {
        let (mut lo, mut hi) = (0usize, self.count as usize);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.entry_key_at(mid)? <= probe.to_vec() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    fn decode(&self, i: usize) -> Result<(Vec<u8>, Option<Vec<u8>>, u32)> {
        let start = self.blob_start + self.offsets[i];
        let end = self.blob_start + self.offsets[i + 1];
        let span = (end - start) as usize;
        let bytes = crate::graph::shard::read_exact_at(&self.file, &self.path, start, span)?;
        let mut cur = std::io::Cursor::new(bytes);
        read_entry(&mut cur, &self.path)?.ok_or_else(|| run_error(&self.path, "short entry"))
    }

    pub(crate) fn first(&self, key: &str) -> Option<u32> {
        let probe = key.as_bytes();
        let lo = self.lower_bound(probe).ok()?;
        if lo >= self.count as usize {
            return None;
        }
        let (k, _, v) = self.decode(lo).ok()?;
        (k == probe).then_some(v)
    }

    pub(crate) fn all(&self, key: &str) -> Vec<(Option<String>, u32)> {
        let probe = key.as_bytes();
        let Ok(lo) = self.lower_bound(probe) else {
            return Vec::new();
        };
        let Ok(hi) = self.upper_bound(probe) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(hi.saturating_sub(lo));
        for i in lo..hi {
            if let Ok((_, schema, v)) = self.decode(i) {
                out.push((schema.map(|s| String::from_utf8_lossy(&s).into_owned()), v));
            }
        }
        out
    }

    /// All entry values in (key, val) order — used by the capped
    /// nearest-candidate diagnostics, which need the survivor set itself.
    pub(crate) fn values(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.count as usize);
        for i in 0..self.count as usize {
            if let Ok((_, _, v)) = self.decode(i) {
                out.push(v);
            }
        }
        out
    }
}

impl Drop for DiskRunIndex {
    fn drop(&mut self) {
        // Build-transient artifact, like BuildColumnSpill: never outlives the
        // resolve pass on the happy path.
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(b: &mut DiskRunBuilder, items: &[(&str, u32)]) {
        for (k, v) in items {
            b.push(k.to_string(), None, *v).unwrap();
        }
    }

    #[test]
    fn should_fold_duplicate_keys_to_smallest_value_across_spill_runs() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("r.crun");
        let mut b = DiskRunBuilder::create(&base, RunMode::FoldMin, 3).unwrap();
        push(
            &mut b,
            &[
                ("beta", 5),
                ("alpha", 9),
                ("beta", 2),
                ("gamma", 7),
                ("alpha", 4),
                ("delta", 1),
                ("beta", 3),
                ("alpha", 6),
            ],
        );
        let idx = b.finish().unwrap();
        assert_eq!(idx.values().len(), 4, "fold keeps one entry per key");
        assert_eq!(idx.first("alpha"), Some(4));
        assert_eq!(idx.first("beta"), Some(2));
        assert_eq!(idx.first("gamma"), Some(7));
        assert_eq!(idx.first("delta"), Some(1));
        assert_eq!(idx.first("nope"), None);
        assert_eq!(idx.first("alph"), None, "prefix of a key is not a key");
        assert_eq!(idx.first(""), None);
        // Spill fragments must not outlive the merge.
        let leftovers = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".crunpart"))
            .count();
        assert_eq!(leftovers, 0, "merged spill runs must be deleted");
    }

    #[test]
    fn should_keep_all_equal_entries_in_ascending_value_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("r.crun");
        let mut b = DiskRunBuilder::create(&base, RunMode::KeepAll, 2).unwrap();
        push(&mut b, &[("x", 9), ("w", 5), ("x", 2), ("x", 4)]);
        let idx = b.finish().unwrap();
        assert_eq!(idx.values().len(), 4);
        assert_eq!(idx.first("x"), Some(2), "first is the group minimum");
        assert_eq!(
            idx.all("x"),
            vec![(None, 2u32), (None, 4), (None, 9)],
            "all() returns the whole group, idx-ascending"
        );
        assert_eq!(idx.all("w"), vec![(None, 5)]);
        assert_eq!(idx.all("missing"), vec![]);
        assert_eq!(idx.values(), vec![5, 2, 4, 9], "values in (key, val) order");
    }

    #[test]
    fn should_round_trip_optional_schema_per_entry() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("r.crun");
        let mut b = DiskRunBuilder::create(&base, RunMode::KeepAll, 1).unwrap();
        b.push("k".into(), Some("s1".into()), 3).unwrap();
        b.push("k".into(), None, 1).unwrap();
        b.push("k".into(), Some("s2".into()), 2).unwrap();
        let idx = b.finish().unwrap();
        assert_eq!(
            idx.all("k"),
            vec![
                (None, 1),
                (Some("s2".to_string()), 2),
                (Some("s1".to_string()), 3),
            ],
            "schema Some/None survives and entries stay val-ascending"
        );
    }

    #[test]
    fn should_build_an_empty_index_and_reject_foreign_or_truncated_runs() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("e.crun");
        let b = DiskRunBuilder::create(&base, RunMode::FoldMin, 4).unwrap();
        let idx = b.finish().unwrap();
        assert_eq!(idx.values().len(), 0);
        assert!(idx.first("a").is_none());
        assert_eq!(idx.values(), Vec::<u32>::new());

        let foreign = dir.path().join("f.crun");
        fs::write(&foreign, b"not a run file at all, not even close").unwrap();
        assert!(DiskRunIndex::open(&foreign).is_err());

        let truncated = dir.path().join("t.crun");
        let mut b = DiskRunBuilder::create(&truncated, RunMode::KeepAll, 2).unwrap();
        push(&mut b, &[("aa", 1), ("bb", 2)]);
        let idx = b.finish().unwrap();
        let bytes = fs::read(&truncated).unwrap();
        drop(idx);
        fs::write(&truncated, &bytes[..bytes.len() - 4]).unwrap();
        assert!(
            DiskRunIndex::open(&truncated).is_err(),
            "tail magic gone means corrupt"
        );
    }

    #[test]
    fn should_reject_corrupt_tail_magic_and_overrunning_offset_tables() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("c.crun");
        let mut b = DiskRunBuilder::create(&base, RunMode::KeepAll, 8).unwrap();
        push(&mut b, &[("aa", 1), ("bb", 2), ("cc", 3)]);
        let idx = b.finish().unwrap();
        let good = fs::read(&base).unwrap();
        drop(idx);

        // Identical file except the 8-byte tail magic: only the tail probe can
        // reject this (a plain truncation would trip the other bounds checks).
        let no_magic = dir.path().join("m.crun");
        let mut bytes = good.clone();
        let n = bytes.len();
        bytes[n - 8..].copy_from_slice(b"XXXXXXXX");
        fs::write(&no_magic, &bytes).unwrap();
        assert!(
            DiskRunIndex::open(&no_magic).is_err(),
            "tail magic must be verified"
        );

        // Intact magic and count, but the last offset entry overruns the footer.
        let overrun = dir.path().join("o.crun");
        let mut bytes = good.clone();
        let n = bytes.len();
        bytes[n - 24..n - 16].copy_from_slice(&u64::MAX.to_le_bytes());
        fs::write(&overrun, &bytes).unwrap();
        assert!(
            DiskRunIndex::open(&overrun).is_err(),
            "offset table bounds must be enforced"
        );

        // Well-formed v1 file claiming a future version must be refused.
        let future = dir.path().join("v.crun");
        bytes = good;
        bytes[8..12].copy_from_slice(&(RUN_VERSION + 1).to_le_bytes());
        fs::write(&future, &bytes).unwrap();
        assert!(
            DiskRunIndex::open(&future).is_err(),
            "version must be checked, not trusted"
        );
    }

    #[test]
    fn should_delete_the_merged_run_when_the_index_drops() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("d.crun");
        let mut b = DiskRunBuilder::create(&base, RunMode::FoldMin, 2).unwrap();
        push(&mut b, &[("a", 1), ("b", 2)]);
        let idx = b.finish().unwrap();
        assert!(base.exists(), "run file lives as long as the index");
        drop(idx);
        assert!(
            !base.exists(),
            "build-transient runs must not outlive the pass (Drop contract)"
        );
    }

    #[test]
    fn should_report_build_stats_records_and_run_count() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("r.crun");
        let mut b = DiskRunBuilder::create(&base, RunMode::FoldMin, 3).unwrap();
        push(
            &mut b,
            &[
                ("a", 1),
                ("b", 2),
                ("c", 3),
                ("d", 4),
                ("e", 5),
                ("f", 6),
                ("g", 7),
                ("h", 8),
            ],
        );
        assert_eq!(
            (b.records, b.spills.len()),
            (8, 2),
            "cap 3 over 8 spilled twice"
        );
        let idx = b.finish().unwrap();
        assert_eq!(idx.records, 8);
        assert_eq!(
            idx.runs, 3,
            "two full spill runs plus the buffered tail merged"
        );
    }

    /// #219 注 1 Red: a mid-entry IO failure inside a spill run must abort the
    /// merge (`finish` → `Err` → the caller's maps_fallback), never silently
    /// drop the rest of that run and bill a short index.
    #[test]
    fn should_fail_the_merge_when_a_spill_run_is_truncated_mid_entry() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("m.crun");
        let mut b = DiskRunBuilder::create(&base, RunMode::KeepAll, 2).unwrap();
        push(&mut b, &[("a", 1), ("b", 2), ("c", 3), ("d", 4)]);
        // Two spill fragments are on disk; cut the second mid-entry so the
        // cursor trips an UnexpectedEof after a fully readable first entry.
        let spill = dir.path().join(".m.crun.1.crunpart");
        let bytes = fs::read(&spill).unwrap();
        fs::write(&spill, &bytes[..bytes.len() - 3]).unwrap();

        let err = b
            .finish()
            .expect_err("a truncated spill entry is a hard merge failure");
        assert!(err.to_string().contains("m.crun"), "{err}");
        // Failure path cleans up like Drop would: no fragments, no base.
        assert!(
            !dir.path().join(".m.crun.0.crunpart").exists(),
            "spill fragment 0 must not survive a failed merge"
        );
        assert!(
            !dir.path().join(".m.crun.1.crunpart").exists(),
            "spill fragment 1 must not survive a failed merge"
        );
        assert!(!base.exists(), "the half-written run must not survive");
    }

    /// #219 注 2 Red: a builder abandoned mid-build (no `finish`) must not
    /// leak its spill fragments or a partially written base — the same
    /// transient-lifetime contract `DiskRunIndex::drop` honors.
    #[test]
    fn should_remove_spill_files_when_a_builder_is_dropped_unfinished() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("u.crun");
        let mut b = DiskRunBuilder::create(&base, RunMode::FoldMin, 2).unwrap();
        push(&mut b, &[("a", 1), ("b", 2), ("c", 3), ("d", 4)]);
        assert!(dir.path().join(".u.crun.0.crunpart").exists());
        drop(b);
        let leftovers = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.contains(".crunpart") || n == "u.crun"
            })
            .count();
        assert_eq!(leftovers, 0, "an abandoned builder cleans its own files");
        assert!(!base.exists());
    }

    /// #219 注 2 Red: `decode` computes `end - start` on the resident offset
    /// table, so a table with a non-zero first entry or a descending step must
    /// be refused at `open` — otherwise a crafted run underflows into a panic
    /// (same family as #218 注 1).
    #[test]
    fn should_refuse_non_monotonic_or_misaligned_offset_tables() {
        let dir = tempfile::TempDir::new().unwrap();
        let base = dir.path().join("n.crun");
        let mut b = DiskRunBuilder::create(&base, RunMode::KeepAll, 8).unwrap();
        push(&mut b, &[("aa", 1), ("bb", 2), ("cc", 3)]);
        let idx = b.finish().unwrap();
        let good = fs::read(&base).unwrap();
        drop(idx);

        // count = 3 → table is 4 × 8 B at EOF-48. Misalign the first offset.
        let misaligned = dir.path().join("z.crun");
        let mut bytes = good.clone();
        let n = bytes.len();
        bytes[n - 48..n - 40].copy_from_slice(&7u64.to_le_bytes());
        fs::write(&misaligned, &bytes).unwrap();
        let err = DiskRunIndex::open(&misaligned)
            .expect_err("the first entry must start at zero");
        assert!(err.to_string().contains("first offset"), "{err}");

        // Punch the third offset below the second: descending steps must fail
        // open, not surface later as an underflow in decode.
        let descending = dir.path().join("w.crun");
        let mut bytes = good;
        let n = bytes.len();
        bytes[n - 32..n - 24].copy_from_slice(&0u64.to_le_bytes());
        fs::write(&descending, &bytes).unwrap();
        let err = DiskRunIndex::open(&descending)
            .expect_err("offset tables must be non-decreasing");
        assert!(err.to_string().contains("monotonic"), "{err}");
    }
}
