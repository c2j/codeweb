//! Tier 5a-2 (issue #202 §11.4-1): shard skeleton container.
//!
//! The build-side shard container is a transient parallel artifact: the parsed
//! graph skeleton, partitioned into per-shard node blocks in run order, one
//! global edge block in insertion order, and per-shard sorted symbol runs.
//! It changes nothing about `store.bincode` (the RAM graph keeps being the
//! source of truth until 5a-3 lets the flush free the skeleton); it exists so
//! the flush points, the on-disk layout, and the symbol runs get pinned by
//! tests before any memory win depends on them.
//!
//! Byte layout (all framing little-endian):
//!
//! ```text
//! [8  "CWEB_SHD"][4 version]
//! per shard i:  [4 tag=1][8 len][bincode Vec<Node>]           nodes[base_start..base_end)
//!               [4 tag=3][8 len][sym run i]                   (§11.4-2; empty until filled)
//! one global:   [4 tag=2][8 len][bincode Vec<(u32,u32,Edge)>] edge insertion order
//! footer:       block_count × [8 node_off][8 node_len][4 node_count]
//!                             [8 sym_off][8 sym_len][4 sym_count]
//!               [8 edge_off][8 edge_len][4 edge_count][8 total_len][4 block_count][8 "CWEB_SHF"]
//! ```
//!
//! The reader locates everything from the tail, so a truncated file fails the
//! magic/length checks before any block is trusted. Positional reads use the
//! same `read_at` family as `sidecar.rs` (§3.5: no mmap, no `unsafe`), and the
//! symbol runs are framed for binary search: a fixed-size offset table in front
//! of a byte blob, so probing entry `i` costs two positional reads.

use std::io::Write;
use std::path::{Path, PathBuf};

use bincode::Options;
use petgraph::graph::NodeIndex;

use crate::graph::{CodeGraph, Edge, Node};

const SHARD_MAGIC: [u8; 8] = *b"CWEB_SHD";
const SHARD_FOOTER_MAGIC: [u8; 8] = *b"CWEB_SHF";
const SHARD_FORMAT_VERSION: u32 = 1;

/// Block tags, one `u32` at the head of every block.
const TAG_NODE_BLOCK: u32 = 1;
const TAG_EDGE_BLOCK: u32 = 2;
const TAG_SYMBOL_RUN: u32 = 3;

/// `[tag][len]` framing on every block.
const FRAME_LEN: u64 = 12;

/// Fixed footer tail: edge meta 20 + total_len 8 + block_count 4 + footer
/// magic 8. One block entry is 40 bytes, laid out ahead of the tail.
const FOOTER_TAIL_LEN: u64 = 40;
const FOOTER_ENTRY_LEN: usize = 40;

/// Summary of a written container, for the `stage=shard_flush` bill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardContainerMeta {
    pub blocks: usize,
    pub node_total: usize,
    pub edge_total: usize,
    pub sym_total: usize,
    pub bytes: u64,
}

/// What one shard contributes to the container: `nodes[base_start..base_end)`
/// and the symbol run sorted from the same range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardBlockMeta {
    pub base_start: usize,
    pub node_count: usize,
    pub sym_count: usize,
}

struct LocatedBlock {
    node_off: u64,
    node_len: u64,
    sym_off: u64,
    sym_len: u64,
    meta: ShardBlockMeta,
}

/// A written shard container, opened for positional reads.
pub struct ShardContainer {
    path: PathBuf,
    file: std::fs::File,
    blocks: Vec<LocatedBlock>,
    edge_off: u64,
    edge_len: u64,
    edge_count: u32,
    node_total: usize,
    sym_total: usize,
}

/// `fixint` everywhere: block lengths are already raw fixed slots, and the
/// payload's internal sizes must match that convention (same choice as the
/// manifest sidecar framing).
fn payload_bytes<T: serde::Serialize>(value: &T) -> crate::error::Result<Vec<u8>> {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .serialize(value)
        .map_err(|e| crate::error::CodeWebError::ExportError {
            message: format!("shard container serialize: {e}"),
        })
}

fn io_err(path: &Path, e: std::io::Error) -> crate::error::CodeWebError {
    crate::error::CodeWebError::FileRead {
        path: path.to_path_buf(),
        source: e,
    }
}

fn container_error(path: &Path, message: String) -> crate::error::CodeWebError {
    crate::error::CodeWebError::ExportError {
        message: format!("shard container {}: {message}", path.display()),
    }
}

/// Encode one sorted symbol run (§11.4-2): `[4 count][8*(count+1) offsets]`
/// over an entry blob of `[4 name_len][name][4 global_idx]` slots. The fixed
/// offset table is what makes `lookup_symbol` a binary search of positional
/// reads instead of a scan.
fn symbol_run_bytes(entries: &[(String, u32)]) -> Vec<u8> {
    let mut blob = Vec::new();
    let mut offsets = Vec::with_capacity(entries.len() + 1);
    offsets.push(0u64);
    for (name, idx) in entries {
        blob.extend_from_slice(&(name.len() as u32).to_le_bytes());
        blob.extend_from_slice(name.as_bytes());
        blob.extend_from_slice(&idx.to_le_bytes());
        offsets.push(blob.len() as u64);
    }
    let mut buf = Vec::with_capacity(4 + 8 * offsets.len() + blob.len());
    buf.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for o in offsets {
        buf.extend_from_slice(&o.to_le_bytes());
    }
    buf.extend_from_slice(&blob);
    buf
}

/// One sorted (lowercased NodeKey, global index) entry per node in the range,
/// ordered by `(key, index)` so the leftmost hit is the first occurrence —
/// the same stable-sort result `GraphStore::name_index` produces.
fn symbol_entries(graph: &CodeGraph, range: std::ops::Range<usize>) -> Vec<(String, u32)> {
    use crate::graph::key::NodeKey;
    let mut entries: Vec<(String, u32)> = range
        .map(|i| {
            (
                NodeKey::from_node(&graph[NodeIndex::new(i)])
                    .to_string()
                    .to_lowercase(),
                i as u32,
            )
        })
        .collect();
    entries.sort();
    entries
}

/// Append `payload` framed by `[tag][len]`; returns `(offset, payload_len)`.
fn write_framed_block(
    file: &mut std::fs::File,
    path: &Path,
    written: &mut u64,
    tag: u32,
    payload: &[u8],
) -> crate::error::Result<(u64, u64)> {
    let block_off = *written;
    let mut buf = Vec::with_capacity(FRAME_LEN as usize + payload.len());
    buf.extend_from_slice(&tag.to_le_bytes());
    buf.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    buf.extend_from_slice(payload);
    file.write_all(&buf).map_err(|e| io_err(path, e))?;
    *written += buf.len() as u64;
    Ok((block_off, payload.len() as u64))
}

impl ShardContainer {
    /// Write the skeleton of `graph` partitioned by `node_bases` (cumulative
    /// exclusive node-count ends, one per shard, run order), then the global
    /// edge block in graph insertion order.
    pub fn write(
        path: &Path,
        graph: &CodeGraph,
        node_bases: &[usize],
    ) -> crate::error::Result<ShardContainerMeta> {
        let node_count = graph.node_count();
        validate_bases(path, node_bases, node_count)?;

        let mut file = std::fs::File::create(path).map_err(|e| io_err(path, e))?;
        let mut written = 0u64;
        let header = [SHARD_MAGIC.as_slice(), &SHARD_FORMAT_VERSION.to_le_bytes()].concat();
        file.write_all(&header).map_err(|e| io_err(path, e))?;
        written += header.len() as u64;

        let mut blocks = Vec::with_capacity(node_bases.len());
        let mut base_start = 0usize;
        for &base_end in node_bases {
            let nodes: Vec<Node> = (base_start..base_end)
                .map(|i| graph[NodeIndex::new(i)].clone())
                .collect();
            let payload = payload_bytes(&nodes)?;
            let (node_off, node_len) =
                write_framed_block(&mut file, path, &mut written, TAG_NODE_BLOCK, &payload)?;
            let entries = symbol_entries(graph, base_start..base_end);
            let (sym_off, sym_len) = write_framed_block(
                &mut file,
                path,
                &mut written,
                TAG_SYMBOL_RUN,
                &symbol_run_bytes(&entries),
            )?;
            blocks.push(LocatedBlock {
                node_off,
                node_len,
                sym_off,
                sym_len,
                meta: ShardBlockMeta {
                    base_start,
                    node_count: base_end - base_start,
                    sym_count: entries.len(),
                },
            });
            base_start = base_end;
        }

        let edges: Vec<(u32, u32, Edge)> = graph
            .edge_indices()
            .map(|ei| {
                let (s, d) = graph.edge_endpoints(ei).expect("edge endpoints");
                (s.index() as u32, d.index() as u32, graph[ei].clone())
            })
            .collect();
        let edge_payload = payload_bytes(&edges)?;
        let (edge_off, edge_len) =
            write_framed_block(&mut file, path, &mut written, TAG_EDGE_BLOCK, &edge_payload)?;

        let mut footer = Vec::new();
        for b in &blocks {
            footer.extend_from_slice(&b.node_off.to_le_bytes());
            footer.extend_from_slice(&b.node_len.to_le_bytes());
            footer.extend_from_slice(&(b.meta.node_count as u32).to_le_bytes());
            footer.extend_from_slice(&b.sym_off.to_le_bytes());
            footer.extend_from_slice(&b.sym_len.to_le_bytes());
            footer.extend_from_slice(&(b.meta.sym_count as u32).to_le_bytes());
        }
        footer.extend_from_slice(&edge_off.to_le_bytes());
        footer.extend_from_slice(&edge_len.to_le_bytes());
        footer.extend_from_slice(&(edges.len() as u32).to_le_bytes());
        // `footer` already holds the 40 B per-block entries and the edge
        // meta; the fixed tail is total_len 8 + block_count 4 + magic 8.
        let total_len = written + footer.len() as u64 + 20;
        footer.extend_from_slice(&total_len.to_le_bytes());
        footer.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
        footer.extend_from_slice(&SHARD_FOOTER_MAGIC);
        file.write_all(&footer).map_err(|e| io_err(path, e))?;
        written += footer.len() as u64;
        file.flush().map_err(|e| io_err(path, e))?;

        debug_assert_eq!(written, total_len, "footer total_len must match file");

        Ok(ShardContainerMeta {
            blocks: blocks.len(),
            node_total: node_count,
            edge_total: edges.len(),
            sym_total: blocks.iter().map(|b| b.meta.sym_count).sum(),
            bytes: written,
        })
    }

    pub fn open(path: &Path) -> crate::error::Result<Self> {
        let bad = |message: String| container_error(path, message);
        let file = std::fs::File::open(path).map_err(|e| io_err(path, e))?;
        let len = file.metadata().map_err(|e| io_err(path, e))?.len();
        let header_len: u64 = 12; // magic 8 + version 4

        if len < header_len + FOOTER_TAIL_LEN {
            return Err(bad("file shorter than header + footer tail".into()));
        }
        let header = read_exact_at(&file, path, 0, header_len as usize)?;
        if header[..8] != SHARD_MAGIC {
            return Err(bad("magic mismatch".into()));
        }
        if u32::from_le_bytes(header[8..12].try_into().expect("4 bytes")) != SHARD_FORMAT_VERSION {
            return Err(bad("format version mismatch".into()));
        }

        let tail = read_exact_at(&file, path, len - FOOTER_TAIL_LEN, FOOTER_TAIL_LEN as usize)?;
        if tail[FOOTER_TAIL_LEN as usize - 8..] != SHARD_FOOTER_MAGIC {
            return Err(bad(
                "footer magic mismatch (truncated or foreign file)".into()
            ));
        }
        let edge_off = u64::from_le_bytes(tail[0..8].try_into().expect("8 bytes"));
        let edge_len = u64::from_le_bytes(tail[8..16].try_into().expect("8 bytes"));
        let edge_count = u32::from_le_bytes(tail[16..20].try_into().expect("4 bytes"));
        let total_len = u64::from_le_bytes(tail[20..28].try_into().expect("8 bytes"));
        if total_len != len {
            return Err(bad(format!(
                "footer total_len {total_len} != file len {len}"
            )));
        }

        // Fixed tail slots: edge meta 20 + total_len 8 + block_count 4 + magic 8.
        let block_count = u32::from_le_bytes(tail[28..32].try_into().expect("4 bytes")) as usize;
        let footer_start =
            (len - FOOTER_TAIL_LEN).checked_sub(FOOTER_ENTRY_LEN as u64 * block_count as u64);
        let footer_start = match footer_start {
            Some(v) if v >= header_len => v,
            _ => return Err(bad("footer block table exceeds file".into())),
        };
        let table = read_exact_at(&file, path, footer_start, FOOTER_ENTRY_LEN * block_count)?;

        let mut blocks = Vec::with_capacity(block_count);
        let mut expect_base = 0usize;
        for i in 0..block_count {
            let e = &table[FOOTER_ENTRY_LEN * i..FOOTER_ENTRY_LEN * (i + 1)];
            let node_off = u64::from_le_bytes(e[0..8].try_into().expect("8 bytes"));
            let node_len = u64::from_le_bytes(e[8..16].try_into().expect("8 bytes"));
            let node_count = u32::from_le_bytes(e[16..20].try_into().expect("4 bytes")) as usize;
            let sym_off = u64::from_le_bytes(e[20..28].try_into().expect("8 bytes"));
            let sym_len = u64::from_le_bytes(e[28..36].try_into().expect("8 bytes"));
            let sym_count = u32::from_le_bytes(e[36..40].try_into().expect("4 bytes")) as usize;
            for &(off, l) in &[(node_off, node_len), (sym_off, sym_len)] {
                if off
                    .checked_add(FRAME_LEN + l)
                    .is_none_or(|end| end > footer_start)
                {
                    return Err(bad(format!("block {i} range out of bounds")));
                }
            }
            blocks.push(LocatedBlock {
                node_off,
                node_len,
                sym_off,
                sym_len,
                meta: ShardBlockMeta {
                    base_start: expect_base,
                    node_count,
                    sym_count,
                },
            });
            expect_base += node_count;
        }
        if edge_off
            .checked_add(FRAME_LEN + edge_len)
            .is_none_or(|end| end > footer_start)
        {
            return Err(bad("edge block range out of bounds".into()));
        }

        let node_total = expect_base;
        let sym_total = blocks.iter().map(|b| b.meta.sym_count).sum();
        Ok(Self {
            path: path.to_path_buf(),
            file,
            blocks,
            edge_off,
            edge_len,
            edge_count,
            node_total,
            sym_total,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    pub fn block_meta(&self, i: usize) -> Option<ShardBlockMeta> {
        self.blocks.get(i).map(|b| b.meta)
    }

    pub fn node_total(&self) -> usize {
        self.node_total
    }

    pub fn sym_total(&self) -> usize {
        self.sym_total
    }

    /// Deserialize one node block; the payload is trusted only through the
    /// block's recorded byte length.
    pub fn node_block(&self, i: usize) -> crate::error::Result<Vec<Node>> {
        let Some(b) = self.blocks.get(i) else {
            return Err(container_error(&self.path, format!("no block {i}")));
        };
        let payload = self.read_block_payload(b.node_off, b.node_len, TAG_NODE_BLOCK)?;
        bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(payload.len() as u64)
            .deserialize(&payload)
            .map_err(|e| container_error(&self.path, format!("node block {i} deserialize: {e}")))
    }

    /// The global edge block in insertion order.
    pub fn edges(&self) -> crate::error::Result<Vec<(u32, u32, Edge)>> {
        let payload = self.read_block_payload(self.edge_off, self.edge_len, TAG_EDGE_BLOCK)?;
        let edges: Vec<(u32, u32, Edge)> = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(payload.len() as u64)
            .deserialize(&payload)
            .map_err(|e| container_error(&self.path, format!("edge block deserialize: {e}")))?;
        if edges.len() != self.edge_count as usize {
            return Err(container_error(
                &self.path,
                format!(
                    "edge block holds {} entries, footer says {}",
                    edges.len(),
                    self.edge_count
                ),
            ));
        }
        Ok(edges)
    }

    /// Decode one symbol run in full (tests, 5a-3's sequential merge path).
    pub fn symbol_run(&self, i: usize) -> crate::error::Result<Vec<(String, u32)>> {
        let Some(b) = self.blocks.get(i) else {
            return Err(container_error(&self.path, format!("no symbol run {i}")));
        };
        let payload = self.read_block_payload(b.sym_off, b.sym_len, TAG_SYMBOL_RUN)?;
        self.decode_run(i, &payload, b.meta.sym_count)
    }

    fn decode_run(
        &self,
        i: usize,
        payload: &[u8],
        count: usize,
    ) -> crate::error::Result<Vec<(String, u32)>> {
        let bad = |why: String| container_error(&self.path, format!("symbol run {i}: {why}"));
        if payload.len() < 4 + 8 * (count + 1) {
            return Err(bad("run shorter than its offset table".into()));
        }
        let declared = u32::from_le_bytes(payload[0..4].try_into().expect("4 bytes")) as usize;
        if declared != count {
            return Err(bad(format!(
                "footer says {count} entries, run header {declared}"
            )));
        }
        let blob_start = 4 + 8 * (count + 1);
        let mut out = Vec::with_capacity(count);
        for e in 0..count {
            let o0 = u64::from_le_bytes(payload[4 + 8 * e..12 + 8 * e].try_into().expect("8 bytes"))
                as usize;
            let o1 =
                u64::from_le_bytes(payload[12 + 8 * e..20 + 8 * e].try_into().expect("8 bytes"))
                    as usize;
            let (name, idx) = Self::decode_entry(payload, blob_start, o0, o1)
                .ok_or_else(|| bad(format!("entry {e} out of bounds")))?;
            out.push((name.to_string(), idx));
        }
        Ok(out)
    }

    /// `(lowercased key, global node index)` for one run entry, or None when
    /// the recorded offsets leave the blob.
    fn decode_entry(
        payload: &[u8],
        blob_start: usize,
        o0: usize,
        o1: usize,
    ) -> Option<(&str, u32)> {
        let rel0 = blob_start.checked_add(o0)?;
        let rel1 = blob_start.checked_add(o1)?;
        let slot = payload.get(rel0..rel1)?;
        if slot.len() < 8 {
            return None;
        }
        let name_len = u32::from_le_bytes(slot[0..4].try_into().expect("4 bytes")) as usize;
        if slot.len() != 4 + name_len + 4 {
            return None;
        }
        let name = std::str::from_utf8(&slot[4..4 + name_len]).ok()?;
        let idx = u32::from_le_bytes(
            slot[4 + name_len..8 + name_len]
                .try_into()
                .expect("4 bytes"),
        );
        Some((name, idx))
    }

    /// First occurrence of `key` (already lowercased) across the runs, shards
    /// scanned in ascending order, binary search per run: the offset table is
    /// one positional read, each probe one more (§11.4-2 pread framing).
    /// Returns `(block, global node index)`.
    pub fn lookup_symbol(&self, key: &str) -> Option<(usize, u32)> {
        (0..self.blocks.len()).find_map(|i| self.lookup_in_run(i, key))
    }

    fn lookup_in_run(&self, i: usize, key: &str) -> Option<(usize, u32)> {
        let b = &self.blocks[i];
        if b.meta.sym_count == 0 {
            return None;
        }
        let count = b.meta.sym_count;
        let table_len = 4 + 8 * (count + 1);
        let head = read_exact_at(&self.file, &self.path, b.sym_off + FRAME_LEN, table_len).ok()?;
        let off_at =
            |m: usize| u64::from_le_bytes(head[4 + 8 * m..12 + 8 * m].try_into().expect("8 bytes"));
        let blob_start = b.sym_off + FRAME_LEN + table_len as u64;

        // Leftmost binary search: runs are sorted by `(key, index)`, so the
        // first hit carries the smallest global index for the key.
        let mut lo = 0usize;
        let mut hi = count;
        let mut hit: Option<(usize, u32)> = None;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (name, idx) = self.entry_at(blob_start, off_at(mid), off_at(mid + 1))?;
            match name.as_str().cmp(key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    hit = Some((i, idx));
                    hi = mid;
                }
            }
        }
        hit
    }

    /// One entry slot read: `[4 name_len][name][4 global_idx]`.
    fn entry_at(&self, blob_start: u64, o0: u64, o1: u64) -> Option<(String, u32)> {
        let len = (o1 - o0) as usize;
        let slot = read_exact_at(&self.file, &self.path, blob_start + o0, len).ok()?;
        if slot.len() < 8 {
            return None;
        }
        let name_len = u32::from_le_bytes(slot[0..4].try_into().expect("4 bytes")) as usize;
        if slot.len() != 4 + name_len + 4 {
            return None;
        }
        let name = String::from_utf8(slot[4..4 + name_len].to_vec()).ok()?;
        let idx = u32::from_le_bytes(
            slot[4 + name_len..8 + name_len]
                .try_into()
                .expect("4 bytes"),
        );
        Some((name, idx))
    }

    /// Read a block's payload after verifying its `[tag][len]` frame matches
    /// what the footer recorded.
    fn read_block_payload(&self, off: u64, len: u64, tag: u32) -> crate::error::Result<Vec<u8>> {
        let frame = read_exact_at(&self.file, &self.path, off, FRAME_LEN as usize)?;
        let want_tag = u32::from_le_bytes(frame[0..4].try_into().expect("4 bytes"));
        let want_len = u64::from_le_bytes(frame[4..12].try_into().expect("8 bytes"));
        if want_tag != tag || want_len != len {
            return Err(container_error(
                &self.path,
                format!("block at {off}: frame says tag={want_tag} len={want_len}, footer says tag={tag} len={len}"),
            ));
        }
        read_exact_at(&self.file, &self.path, off + FRAME_LEN, len as usize)
    }
}

/// Bases are cumulative exclusive ends in run order: non-decreasing (equal
/// neighbours = a shard that flushed no new nodes, e.g. one chunk-boundary
/// sample settling several shards at once), inside the node count, covering
/// it exactly.
fn validate_bases(
    path: &Path,
    node_bases: &[usize],
    node_count: usize,
) -> crate::error::Result<()> {
    if node_bases.is_empty() && node_count > 0 {
        return Err(container_error(
            path,
            "empty boundary table cannot cover a non-empty graph".into(),
        ));
    }
    let mut prev = 0usize;
    for &base in node_bases {
        if base < prev || base > node_count {
            return Err(container_error(
                path,
                format!(
                    "boundary table must be non-decreasing within node count {node_count}, got {node_bases:?}"
                ),
            ));
        }
        prev = base;
    }
    if prev != node_count {
        return Err(container_error(
            path,
            format!("boundary table ends at {prev}, graph has {node_count} nodes"),
        ));
    }
    Ok(())
}

// Positional reads: same family as `sidecar.rs` — no mmap, no `unsafe`.
#[cfg(unix)]
pub(crate) fn read_exact_at(
    file: &std::fs::File,
    path: &Path,
    offset: u64,
    len: usize,
) -> crate::error::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; len];
    let mut done = 0usize;
    while done < len {
        let read = file
            .read_at(&mut buf[done..], offset + done as u64)
            .map_err(|e| io_err(path, e))?;
        if read == 0 {
            return Err(io_err(
                path,
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "read_at short"),
            ));
        }
        done += read;
    }
    Ok(buf)
}

#[cfg(not(unix))]
pub(crate) fn read_exact_at(
    file: &std::fs::File,
    path: &Path,
    offset: u64,
    len: usize,
) -> crate::error::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = file.try_clone().map_err(|e| io_err(path, e))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| io_err(path, e))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).map_err(|e| io_err(path, e))?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{
        BodySqlSlot, CallScope, ColumnDataSlot, RoutineId, RoutineKind, SourceLocation,
    };
    use std::path::PathBuf;
    use std::sync::Arc;

    fn loc(file: &str) -> SourceLocation {
        SourceLocation {
            file: Arc::new(PathBuf::from(file)),
            line: 1,
        }
    }

    fn proc(name: &str, file: &str) -> Node {
        Node::Procedure {
            id: RoutineId {
                schema: Some("s".to_string()),
                package: None,
                name: name.to_string(),
                kind: RoutineKind::Procedure,
            },
            location: loc(file),
            partial: false,
            body_sql: BodySqlSlot::default(),
        }
    }

    fn sample_graph() -> CodeGraph {
        let mut g = CodeGraph::new();
        let a = g.add_node(proc("p_a", "t01.sql"));
        let b = g.add_node(proc("p_b", "t01.sql"));
        let c = g.add_node(proc("p_c", "t02.sql"));
        let d = g.add_node(proc("p_d", "t03.sql"));
        let e = g.add_node(proc("p_e", "t03.sql"));
        g.add_edge(
            a,
            b,
            Edge::DirectCall {
                scope: CallScope::External,
                location: loc("t01.sql"),
            },
        );
        g.add_edge(
            b,
            c,
            Edge::CallsProcedure {
                location: loc("t01.sql"),
            },
        );
        g.add_edge(
            c,
            e,
            Edge::DirectCall {
                scope: CallScope::CrossPackage,
                location: loc("t02.sql"),
            },
        );
        g.add_edge(
            a,
            e,
            Edge::DependsOn {
                location: loc("t01.sql"),
                column_analysis: ColumnDataSlot::Empty,
            },
        );
        g
    }

    fn ser<T: serde::Serialize>(v: &T) -> Vec<u8> {
        bincode::serialize(v).expect("serialize")
    }

    #[test]
    fn should_roundtrip_skeleton_blocks_in_run_order() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("s.cwebshard");
        let graph = sample_graph();

        let meta = ShardContainer::write(&path, &graph, &[2, 5]).unwrap();
        assert_eq!(meta.blocks, 2);
        assert_eq!(meta.node_total, 5);
        assert_eq!(meta.edge_total, 4);
        assert!(meta.bytes > 0);

        let container = ShardContainer::open(&path).unwrap();
        assert_eq!(container.block_count(), 2);
        assert_eq!(container.node_total(), 5);
        assert_eq!(
            container.block_meta(1),
            Some(ShardBlockMeta {
                base_start: 2,
                node_count: 3,
                sym_count: 3
            })
        );
        for (block, range) in [(0usize, 0..2usize), (1, 2..5)] {
            let nodes = container.node_block(block).unwrap();
            let live: Vec<_> = range.map(|i| graph[NodeIndex::new(i)].clone()).collect();
            assert_eq!(ser(&nodes), ser(&live), "node block {block} payload");
        }
        let edges = container.edges().unwrap();
        let live_edges: Vec<(u32, u32, Edge)> = graph
            .edge_indices()
            .map(|ei| {
                let (s, d) = graph.edge_endpoints(ei).unwrap();
                (s.index() as u32, d.index() as u32, graph[ei].clone())
            })
            .collect();
        assert_eq!(ser(&edges), ser(&live_edges), "edge block payload");
    }

    #[test]
    fn should_reject_bases_that_do_not_cover_the_graph() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("s.cwebshard");
        let graph = sample_graph();

        // last base short of node_count
        assert!(ShardContainer::write(&path, &graph, &[2, 4]).is_err());
        // non-monotonic bases
        assert!(ShardContainer::write(&path, &graph, &[3, 1, 5]).is_err());
        // empty bases with a non-empty graph
        assert!(ShardContainer::write(&path, &graph, &[]).is_err());
        // a well-formed single-shard table still writes
        assert!(ShardContainer::write(&path, &graph, &[5]).is_ok());
    }

    #[test]
    fn should_reject_foreign_or_truncated_containers() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("s.cwebshard");
        let graph = sample_graph();
        ShardContainer::write(&path, &graph, &[2, 5]).unwrap();

        // foreign bytes
        std::fs::write(dir.path().join("other.bin"), b"NOT A SHARD CONTAINER").unwrap();
        assert!(ShardContainer::open(&dir.path().join("other.bin")).is_err());

        // truncated tail: footer no longer ends on the footer magic
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 4]).unwrap();
        assert!(ShardContainer::open(&path).is_err());

        // untouched copy still opens (sanity after the overwrite dance)
        ShardContainer::write(&path, &graph, &[2, 5]).unwrap();
        assert!(ShardContainer::open(&path).is_ok());
    }

    fn expected_run(graph: &CodeGraph, range: std::ops::Range<usize>) -> Vec<(String, u32)> {
        use crate::graph::key::NodeKey;
        let mut entries: Vec<(String, u32)> = range
            .map(|i| {
                (
                    NodeKey::from_node(&graph[NodeIndex::new(i)])
                        .to_string()
                        .to_lowercase(),
                    i as u32,
                )
            })
            .collect();
        entries.sort();
        entries
    }

    #[test]
    fn should_fill_per_shard_symbol_runs_sorted_with_global_indices() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("s.cwebshard");
        let graph = sample_graph();
        let meta = ShardContainer::write(&path, &graph, &[2, 5]).unwrap();
        assert_eq!(meta.sym_total, 5, "every node gets exactly one run entry");

        let container = ShardContainer::open(&path).unwrap();
        assert_eq!(container.sym_total(), 5);
        assert_eq!(
            container.symbol_run(0).unwrap(),
            expected_run(&graph, 0..2),
            "shard 0 run"
        );
        assert_eq!(
            container.symbol_run(1).unwrap(),
            expected_run(&graph, 2..5),
            "shard 1 run"
        );
    }

    #[test]
    fn should_lookup_first_occurrence_across_runs_by_binary_search() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("s.cwebshard");
        let mut graph = sample_graph();
        // Duplicate name spanning the shard boundary: p_a reappears in shard 1.
        graph.add_node(proc("p_a", "t04.sql"));
        let bases = [2usize, 6];
        ShardContainer::write(&path, &graph, &bases).unwrap();

        let container = ShardContainer::open(&path).unwrap();
        let key_a = {
            use crate::graph::key::NodeKey;
            NodeKey::from_node(&graph[NodeIndex::new(0)])
                .to_string()
                .to_lowercase()
        };
        let key_z = {
            use crate::graph::key::NodeKey;
            NodeKey::from_node(&graph[NodeIndex::new(3)])
                .to_string()
                .to_lowercase()
        };
        // first occurrence = smallest global index, even though the duplicate
        // lives in a later run (mirrors name_index's stable-sort semantics).
        assert_eq!(container.lookup_symbol(&key_a), Some((0, 0)));
        assert_eq!(container.lookup_symbol(&key_z), Some((1, 3)));
        assert_eq!(container.lookup_symbol("procedure:s.no_such_proc"), None);
    }

    #[test]
    fn should_prefer_smallest_global_index_for_duplicate_keys_inside_one_run() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("s.cwebshard");
        let mut graph = sample_graph();
        // Same-name duplicate *inside a single shard*: the run holds two equal
        // keys; name_index's stable sort makes the lowest global index win.
        graph.add_node(proc("p_a", "t04.sql"));
        ShardContainer::write(&path, &graph, &[6]).unwrap();

        let container = ShardContainer::open(&path).unwrap();
        assert_eq!(container.block_count(), 1);
        use crate::graph::key::NodeKey;
        let key_a = NodeKey::from_node(&graph[NodeIndex::new(0)])
            .to_string()
            .to_lowercase();
        assert_eq!(container.lookup_symbol(&key_a), Some((0, 0)));
    }

    #[test]
    fn should_reject_frames_whose_tag_disagrees_with_the_footer() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("s.cwebshard");
        let graph = sample_graph();
        ShardContainer::write(&path, &graph, &[5]).unwrap();

        // Flip the first node block's frame tag to the symbol-run tag. The
        // footer still bills it as a node block, so the frame-vs-footer tag
        // check must reject the read even though offset/len are untouched.
        let mut patched = std::fs::read(&path).unwrap();
        patched[12..16].copy_from_slice(&TAG_SYMBOL_RUN.to_le_bytes());
        std::fs::write(&path, &patched).unwrap();

        let container = ShardContainer::open(&path).unwrap();
        assert!(
            container.node_block(0).is_err(),
            "a frame whose tag contradicts the footer is corrupt"
        );
        assert!(
            container.edges().is_ok(),
            "untouched frames must still read after one block is corrupted"
        );
    }
}
