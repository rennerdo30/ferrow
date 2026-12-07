//! Ferrow's compact in-memory file-name index.
//!
//! The layout is columnar (struct of arrays): per entry we store a parent
//! id, a name offset/length into one shared byte arena, and flags. A second
//! arena holds case-folded names at the same offsets, and one permutation
//! keeps entry ids in name-sort order. Full paths are never stored; they are
//! rebuilt from the parent chain on demand. See
//! `docs/decisions/0001-index-layout.md`.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rayon::prelude::*;

mod build;
mod metadata;
pub mod osname;
pub mod persist;
pub mod store;
mod trigram;
pub use build::{DEFAULT_SPILL_BUDGET, FileFreezeError, FileFreezeTimings, FileTarget};
pub use metadata::{
    ColumnSet, EntryMetadata, MetadataOrder, SortKey, SortStatus, SortTicket, metadata_timestamp,
    timestamp_ticks,
};
use metadata::{FolderOrder, MetadataColumns, ShardMeta};
use store::Col;
use trigram::TrigramSlot;
pub use trigram::{
    TRIGRAM_BLOCK, TRIGRAM_BUCKETS, TRIGRAM_MIN_ENTRIES, TrigramIndex, trigram_bucket,
};

pub use persist::{LoadError, LoadTimings, MetadataLoad, SaveError, VERIFY_BUFFER, Verified};

/// Entry flag bits stored in the `flags` column.
pub mod flags {
    /// Entry is a directory.
    pub const DIR: u16 = 1 << 0;
    /// Entry is hidden (dot-file on Unix, hidden attribute on Windows).
    pub const HIDDEN: u16 = 1 << 1;
    /// Entry is a symbolic link.
    pub const SYMLINK: u16 = 1 << 2;
    /// The raw name bytes are not valid UTF-8 (WTF-8 or raw Unix bytes).
    pub const NAME_NOT_UTF8: u16 = 1 << 3;
}

/// Parent id of root entries.
pub const ROOT_PARENT: u32 = u32::MAX;

/// Case-fold a name for case-insensitive search.
///
/// The fold is Unicode simple case folding (`CaseFolding.txt`, status C
/// and S, via the `casefold` crate), restricted to mappings that keep
/// the UTF-8 byte length so the folded arena can share offsets with the
/// original arena. That covers the full same-length equivalence classes,
/// including `Σ`/`σ`/`ς`, the micro sign `µ`/`μ`, and Cherokee, where
/// the fold target is the uppercase letter. Mappings that would change
/// the byte length (for example `K` U+212A → `k`, `ſ` → `s`) and all
/// full (multi-char) folds such as `ß` → `ss` are a known M1 limitation
/// documented in ADR 0001; those characters are left unchanged. Invalid
/// UTF-8 (raw Unix bytes, WTF-8) gets ASCII-only folding. The query side
/// folds with this same function, so matching stays consistent.
pub fn fold_name(name: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(name.len());
    if name.is_ascii() {
        // Simple case folding over ASCII is exactly A-Z -> a-z.
        out.extend(name.iter().map(u8::to_ascii_lowercase));
        return;
    }
    if let Ok(s) = std::str::from_utf8(name) {
        let mut buf = [0u8; 4];
        for ch in s.chars() {
            let folded = casefold::simple_fold_char(ch);
            let use_char = if folded.len_utf8() == ch.len_utf8() {
                folded
            } else {
                ch
            };
            out.extend_from_slice(use_char.encode_utf8(&mut buf).as_bytes());
        }
    } else {
        out.extend(name.iter().map(u8::to_ascii_lowercase));
    }
    debug_assert_eq!(out.len(), name.len());
}

/// Immutable, query-ready index. Share it as `Arc<Index>`.
#[derive(Debug)]
pub struct Index {
    metadata: MetadataColumns,
    trigrams: Arc<TrigramSlot>,
    folder_order: Arc<FolderOrder>,
    parent: Arc<Col<u32>>,
    name_off: Col<u32>,
    name_len: Col<u16>,
    flags: Col<u16>,
    arena: Col<u8>,
    folded_arena: Col<u8>,
    sorted: Arc<Col<u32>>,
    /// The checksum field of the file this index is mapped from.
    file_checksum: Option<u32>,
}

impl Drop for Index {
    fn drop(&mut self) {
        self.trigrams.retire();
        self.folder_order.retire();
    }
}

impl Index {
    pub fn columns_present(&self) -> ColumnSet {
        self.metadata.present()
    }
    pub fn metadata(&self, id: u32) -> EntryMetadata {
        self.metadata.get(id)
    }
    /// One metadata value without decoding the other columns (size in
    /// bytes or a time in ticks); `None` when absent or not indexed.
    pub fn metadata_value(&self, key: SortKey, id: u32) -> Option<i128> {
        self.metadata.value(key, id)
    }
    /// Attribute bits of one entry; `None` when absent or not indexed.
    pub fn attributes(&self, id: u32) -> Option<u32> {
        self.metadata.attributes(id)
    }
    /// Ready metadata order; `None` means the column was not indexed.
    pub fn metadata_order(&self, key: SortKey, descending: bool) -> Option<MetadataOrder<'_>> {
        if key == SortKey::Folder {
            return self.folder_order.order(descending);
        }
        self.metadata.order(key, descending)
    }
    /// Start preparation once, without waiting, allocating by entry count, or
    /// borrowing the query pool. Pending searches can keep using name order.
    pub fn request_sort(&self, key: SortKey) -> SortStatus {
        if key == SortKey::Folder {
            return self.folder_order.request_for(
                self.parent.clone(),
                self.sorted.clone(),
                None,
                || {},
            );
        }
        self.metadata.request(key, self.sorted.clone(), None)
    }
    /// [`Index::request_sort`], with `start` run first on the preparing
    /// thread (not at all when the order is ready or already being prepared).
    /// For a background warm-up that must not compete with searches: the
    /// caller passes a function that lowers the thread's priority.
    pub fn request_sort_starting(
        &self,
        key: SortKey,
        start: impl FnOnce() + Send + 'static,
    ) -> SortStatus {
        if key == SortKey::Folder {
            return self.folder_order.request_for(
                self.parent.clone(),
                self.sorted.clone(),
                None,
                start,
            );
        }
        self.metadata
            .request_starting(key, self.sorted.clone(), start)
    }
    /// Share preparation until every requesting token is cancelled. An
    /// uncancelled request continues warming the cache after search returns.
    /// Explicit `request_sort` calls keep it alive until ready or retirement.
    pub fn request_sort_cancellable(
        &self,
        key: SortKey,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> SortStatus {
        if key == SortKey::Folder {
            return self.folder_order.request_for(
                self.parent.clone(),
                self.sorted.clone(),
                Some(cancel),
                || {},
            );
        }
        self.metadata
            .request(key, self.sorted.clone(), Some(cancel))
    }
    #[cfg(feature = "test-hooks")]
    pub fn request_sort_with_hook(
        &self,
        key: SortKey,
        hook: Arc<dyn Fn() + Send + Sync>,
    ) -> SortStatus {
        if key == SortKey::Folder {
            return self.folder_order.request_for(
                self.parent.clone(),
                self.sorted.clone(),
                None,
                move || hook(),
            );
        }
        self.metadata
            .request_with_hook(key, self.sorted.clone(), hook)
    }
    pub fn sort_ticket(&self, key: SortKey) -> Option<SortTicket> {
        if key == SortKey::Folder {
            return Some(self.folder_order.ticket());
        }
        self.metadata.ticket(key)
    }
    #[cfg(feature = "bench-internals")]
    pub fn sort_value_for_benchmark(&self, key: SortKey, id: u32) -> Option<i128> {
        self.metadata.value(key, id)
    }
    pub fn metadata_heap_bytes(&self) -> usize {
        self.metadata.heap_bytes()
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.parent.len()
    }

    /// Whether the index is empty.
    pub fn is_empty(&self) -> bool {
        self.parent.is_empty()
    }

    /// Parent id of an entry, or [`ROOT_PARENT`] for roots.
    pub fn parent(&self, id: u32) -> u32 {
        self.parent[id as usize]
    }

    /// Flag bits of an entry (see [`flags`]).
    pub fn flags(&self, id: u32) -> u16 {
        self.flags[id as usize]
    }

    /// Raw name bytes of an entry (a single path component, or the full
    /// root path for roots).
    pub fn name(&self, id: u32) -> &[u8] {
        let i = id as usize;
        let off = self.name_off[i] as usize;
        &self.arena[off..off + self.name_len[i] as usize]
    }

    /// Case-folded name bytes of an entry, for case-insensitive matching.
    pub fn folded_name(&self, id: u32) -> &[u8] {
        let i = id as usize;
        let off = self.name_off[i] as usize;
        &self.folded_arena[off..off + self.name_len[i] as usize]
    }

    /// Raw packed name-offset column (entry `id` starts at `name_offsets()[id]`).
    #[inline]
    pub fn name_offsets(&self) -> &[u32] {
        &self.name_off
    }

    /// Raw packed name-length column (entry `id` has length `name_lengths()[id]`).
    #[inline]
    pub fn name_lengths(&self) -> &[u16] {
        &self.name_len
    }

    /// Contiguous case-folded name arena (all names packed in id order).
    #[inline]
    pub fn folded_arena(&self) -> &[u8] {
        &self.folded_arena
    }

    /// Contiguous raw name arena (all names packed in id order).
    #[inline]
    pub fn raw_arena(&self) -> &[u8] {
        &self.arena
    }

    /// Return the block-level trigram index if already built.
    #[inline]
    pub fn trigrams_if_ready(&self) -> Option<&TrigramIndex> {
        self.trigrams.get_if_ready()
    }

    /// Return the block-level trigram index, building it on demand if not yet
    /// built and not cancelled. Never blocks if another thread is building it.
    pub fn trigrams_or_build(
        &self,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<&TrigramIndex> {
        self.trigrams
            .get_or_build(&self.name_off, &self.name_len, &self.folded_arena, cancel)
    }

    /// Cancel any in-flight background trigram warmup for this index.
    pub fn retire_trigrams(&self) {
        self.trigrams.retire();
    }

    /// Warm the block-level trigram index on a background thread so early
    /// selective queries hit the ready trigram index immediately.
    pub fn warm_trigrams_background(self: &Arc<Self>) {
        if self.len() < TRIGRAM_MIN_ENTRIES || !self.trigrams.is_unbuilt_and_active() {
            return;
        }
        let idx = self.clone();
        let _ = std::thread::Builder::new()
            .name("ferrow-trigrams".into())
            .spawn(move || {
                idx.trigrams
                    .build_background(&idx.name_off, &idx.name_len, &idx.folded_arena);
            });
    }

    /// Entry ids in name-sort order (folded name, then raw name, then id).
    pub fn sorted(&self) -> &[u32] {
        &self.sorted
    }

    /// Rebuild the full path of an entry into `buf` as raw bytes, joined
    /// with the platform separator. Returns the byte range written length.
    pub fn path_bytes(&self, id: u32, buf: &mut Vec<u8>) {
        buf.clear();
        // Collect the chain root-first by walking up, then reversing.
        let mut chain: Vec<u32> = Vec::new();
        let mut cur = id;
        loop {
            chain.push(cur);
            let p = self.parent(cur);
            if p == ROOT_PARENT {
                break;
            }
            cur = p;
        }
        let sep = std::path::MAIN_SEPARATOR as u8;
        for (i, &part) in chain.iter().rev().enumerate() {
            if i > 0 && !buf.ends_with(&[sep]) {
                buf.push(sep);
            }
            buf.extend_from_slice(self.name(part));
        }
    }

    /// Rebuild the full path of an entry as a [`std::path::PathBuf`].
    pub fn path(&self, id: u32) -> std::path::PathBuf {
        let mut buf = Vec::new();
        self.path_bytes(id, &mut buf);
        osname::path_from_bytes(&buf)
    }

    /// Bytes held on the heap by all columns and arenas (a column mapped
    /// from the saved file holds none; see [`Index::mapped_bytes`]).
    pub fn heap_bytes(&self) -> usize {
        self.parent.heap_bytes()
            + self.name_off.heap_bytes()
            + self.name_len.heap_bytes()
            + self.flags.heap_bytes()
            + self.arena.heap_bytes()
            + self.folded_arena.heap_bytes()
            + self.sorted.heap_bytes()
            + self.trigrams.heap_bytes()
            + self.folder_order.heap_bytes()
            + self.metadata.heap_bytes()
            + std::mem::size_of::<Vec<u32>>()
            + 2 * std::mem::size_of::<usize>()
    }

    /// Bytes of the saved file this index reads through a memory map: the
    /// operating system's file cache, not this process's private memory.
    pub fn mapped_bytes(&self) -> usize {
        self.parent.mapped_bytes()
            + self.name_off.mapped_bytes()
            + self.name_len.mapped_bytes()
            + self.flags.mapped_bytes()
            + self.arena.mapped_bytes()
            + self.folded_arena.mapped_bytes()
            + self.sorted.mapped_bytes()
            + self.trigrams.mapped_bytes()
            + self.folder_order.mapped_bytes()
            + self.metadata.mapped_bytes()
    }

    /// The checksum field of the saved file this index is mapped from (it
    /// names that file's contents); `None` for an index in the heap.
    pub fn file_checksum(&self) -> Option<u32> {
        self.file_checksum
    }

    /// Prepare sort orders in temporary files beside `path` (the file this
    /// index is read from) instead of the heap.
    pub(crate) fn use_scratch_beside(&self, path: &std::path::Path) {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            self.metadata.set_scratch_dir(dir);
            self.trigrams.set_scratch_dir(dir);
            self.folder_order.set_scratch_dir(dir);
        }
    }

    /// Whether the columns are read from the saved file (it is on disk
    /// already: saving it again would write the same bytes).
    pub fn is_mapped(&self) -> bool {
        self.parent.is_mapped()
    }

    /// [`Index::heap_bytes`] split into named parts (capacity, not length):
    /// the columns, both name arenas, the name order and, per present
    /// metadata column, its values, validity bitmap, overflows, cached sort
    /// order (zero until prepared) and fixed objects. The parts add up to
    /// `heap_bytes()` exactly. Memory accounting only; allocates a short list.
    pub fn heap_parts(&self) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = vec![
            ("parent".into(), self.parent.heap_bytes()),
            ("name_off".into(), self.name_off.heap_bytes()),
            ("name_len".into(), self.name_len.heap_bytes()),
            ("flags".into(), self.flags.heap_bytes()),
            ("name_arena".into(), self.arena.heap_bytes()),
            ("folded_arena".into(), self.folded_arena.heap_bytes()),
            ("name_order".into(), self.sorted.heap_bytes()),
            ("trigrams".into(), self.trigrams.heap_bytes()),
            ("folder_order".into(), self.folder_order.heap_bytes()),
        ];
        let mut columns = Vec::new();
        self.metadata.heap_parts(&mut columns);
        out.extend(
            columns
                .into_iter()
                .map(|(name, bytes)| (format!("metadata.{name}"), bytes)),
        );
        out.push((
            "objects".into(),
            std::mem::size_of::<Vec<u32>>() + 2 * std::mem::size_of::<usize>(),
        ));
        out
    }

    /// Bytes of the saved file, which is also the size of the single buffer a
    /// save fills in memory before it writes (memory accounting).
    pub fn serialized_len(&self) -> Result<usize, SaveError> {
        persist::serialized_len(self)
    }

    /// Save to the versioned binary format. See [`persist`].
    pub fn save(&self, path: &std::path::Path) -> Result<(), SaveError> {
        persist::save(self, path)
    }

    /// Save, then read the same index from the file just written through a
    /// memory map, without checking the file again (only its header, length
    /// and checksum field against what was written). See ADR 0007.
    pub fn save_and_map(&self, path: &std::path::Path) -> Result<Index, SaveError> {
        persist::save_and_map(self, path)
    }

    /// Load from the versioned binary format. See [`persist`]. A current
    /// (version 4) file is memory-mapped, not read into the heap (read
    /// into it when the file cannot be mapped).
    pub fn load(path: &std::path::Path) -> Result<Index, LoadError> {
        persist::load(path)
    }

    /// Map a trusted, ACL-protected version 4 index file without faulting
    /// payload pages for whole-file checksum/validation. Returns an error on
    /// older versions, truncation, trailing bytes, or misaligned sections so
    /// callers can fall back to [`Index::load`]. Pair with background
    /// [`Index::verify_mapped`].
    pub fn load_trusted(path: &std::path::Path) -> Result<Index, LoadError> {
        persist::load_trusted(path)
    }

    /// Run full checksum, structural and metadata validation on the exact
    /// mapped file backing this index (no-op for heap indexes).
    pub fn verify_mapped(&self) -> Result<(), LoadError> {
        persist::verify_mapped(self)
    }

    /// Check a saved index without decoding it: header, length and the
    /// whole-file checksum over bounded reads (memory use is
    /// [`VERIFY_BUFFER`], not the index). See [`persist::Verified`].
    pub fn verify_file(path: &std::path::Path) -> Result<Verified, LoadError> {
        persist::verify_file(path)
    }

    /// Load with an additive timing breakdown (read, checksum,
    /// decode, structure validation, derived-data validation). See
    /// [`LoadTimings`].
    pub fn load_with_timings(path: &std::path::Path) -> Result<(Index, LoadTimings), LoadError> {
        persist::load_with_timings(path)
    }

    /// Column access for [`persist`] and tests.
    pub(crate) fn columns(&self) -> PersistColumns<'_> {
        PersistColumns {
            parent: &self.parent,
            name_off: &self.name_off,
            name_len: &self.name_len,
            flags: &self.flags,
            arena: &self.arena,
            folded_arena: &self.folded_arena,
            sorted: &self.sorted,
        }
    }

    pub(crate) fn from_columns(c: OwnedColumns) -> Index {
        Index {
            metadata: MetadataColumns::default(),
            trigrams: Arc::new(TrigramSlot::default()),
            folder_order: Arc::new(FolderOrder::default()),
            parent: Arc::new(c.parent),
            name_off: c.name_off,
            name_len: c.name_len,
            flags: c.flags,
            arena: c.arena,
            folded_arena: c.folded_arena,
            sorted: Arc::new(c.sorted),
            file_checksum: None,
        }
    }
}

pub(crate) struct PersistColumns<'a> {
    pub parent: &'a [u32],
    pub name_off: &'a [u32],
    pub name_len: &'a [u16],
    pub flags: &'a [u16],
    pub arena: &'a [u8],
    pub folded_arena: &'a [u8],
    pub sorted: &'a [u32],
}

/// The columns of an index, owned or mapped.
pub(crate) struct OwnedColumns {
    pub parent: Col<u32>,
    pub name_off: Col<u32>,
    pub name_len: Col<u16>,
    pub flags: Col<u16>,
    pub arena: Col<u8>,
    pub folded_arena: Col<u8>,
    pub sorted: Col<u32>,
}

/// What one builder shard has collected, column by column in arrival order:
/// no record or allocation per entry. Names are appended to one byte arena
/// (lengths in `name_len`), metadata is packed like the final columns.
pub(crate) struct Shard {
    /// The entry id of each arrival (dense ids, handed out in any order).
    ids: Vec<u32>,
    parent: Vec<u32>,
    flags: Vec<u16>,
    name_len: Vec<u16>,
    arena: Vec<u8>,
    meta: ShardMeta,
    /// Bytes the entries added so far take (a spilling builder writes the
    /// shard out when this reaches its share of the budget).
    held: usize,
}

impl Shard {
    fn new(columns: ColumnSet) -> Shard {
        Shard {
            ids: Vec::new(),
            parent: Vec::new(),
            flags: Vec::new(),
            name_len: Vec::new(),
            arena: Vec::new(),
            meta: ShardMeta::new(columns),
            held: 0,
        }
    }

    /// Forget the entries, keep the allocations.
    fn clear(&mut self) {
        self.ids.clear();
        self.parent.clear();
        self.flags.clear();
        self.name_len.clear();
        self.arena.clear();
        self.meta.clear();
        self.held = 0;
    }

    fn reserve(&mut self, entries: usize, name_bytes: usize) {
        self.ids.reserve_exact(entries);
        self.parent.reserve_exact(entries);
        self.flags.reserve_exact(entries);
        self.name_len.reserve_exact(entries);
        self.arena.reserve_exact(name_bytes);
        self.meta.reserve(entries);
    }

    fn columns_bytes(&self) -> usize {
        self.ids.capacity() * 4
            + self.parent.capacity() * 4
            + self.flags.capacity() * 2
            + self.name_len.capacity() * 2
    }
}

pub(crate) const SHARDS: usize = 16;

/// Freeze costs; metadata collection and sort are disjoint parts of total.
#[derive(Debug, Clone, Copy)]
pub struct FreezeTimings {
    pub total: std::time::Duration,
    pub metadata_collect: std::time::Duration,
    pub metadata_sort: std::time::Duration,
}

/// Thread-safe builder. Entries may be added from many threads in any
/// order; sharding keeps lock contention low. Ids are handed out densely,
/// so parent ids returned by [`IndexBuilder::add`] stay valid after
/// [`IndexBuilder::freeze`].
pub struct IndexBuilder {
    columns: ColumnSet,
    shards: Vec<Mutex<Shard>>,
    next_id: AtomicU32,
    next_shard: AtomicUsize,
    /// Bytes one entry takes in a shard besides its name.
    entry_bytes: usize,
    /// Bytes a shard may hold before it spills (`usize::MAX`: never).
    limit: usize,
    spill: Option<build::Spill>,
    #[cfg(test)]
    fail_before_replace: std::sync::atomic::AtomicBool,
}

impl Default for IndexBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl IndexBuilder {
    pub fn new() -> IndexBuilder {
        Self::with_columns(ColumnSet::NONE)
    }

    pub fn with_columns(columns: ColumnSet) -> IndexBuilder {
        IndexBuilder {
            columns,
            shards: (0..SHARDS)
                .map(|_| Mutex::new(Shard::new(columns)))
                .collect(),
            next_id: AtomicU32::new(0),
            next_shard: AtomicUsize::new(0),
            entry_bytes: build::entry_bytes(columns),
            limit: usize::MAX,
            spill: None,
            #[cfg(test)]
            fail_before_replace: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Add a root entry whose name is the root path. Returns its id.
    pub fn add_root(&self, name: &[u8], flags: u16) -> u32 {
        self.add(ROOT_PARENT, name, flags)
    }

    /// Add an entry under `parent`. Returns its id.
    ///
    /// Names longer than `u16::MAX` bytes are truncated to fit the column
    /// (real file systems cap components far below that).
    pub fn add(&self, parent: u32, name: &[u8], flags: u16) -> u32 {
        self.add_with_metadata(parent, name, flags, EntryMetadata::default())
    }

    pub fn add_with_metadata(
        &self,
        parent: u32,
        name: &[u8],
        flags: u16,
        metadata: EntryMetadata,
    ) -> u32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let shard = self.next_shard.fetch_add(1, Ordering::Relaxed) % SHARDS;
        let mut flags = flags;
        if std::str::from_utf8(name).is_err() {
            flags |= flags::NAME_NOT_UTF8;
        }
        let take = name.len().min(u16::MAX as usize);
        let mut s = self.shards[shard].lock().expect("builder shard poisoned");
        s.ids.push(id);
        s.parent.push(parent);
        s.flags.push(flags);
        s.name_len.push(take as u16);
        s.arena.extend_from_slice(&name[..take]);
        s.meta.push(&metadata);
        s.held += self.entry_bytes + take;
        if s.held >= self.limit
            && let Some(spill) = self.spill.as_ref().filter(|spill| !spill.failed())
        {
            // Swap the full shard for an empty one and write it out after the
            // lock is released: adders to this shard wait for the swap only.
            let full = std::mem::replace(&mut *s, spill.fresh(self.columns));
            drop(s);
            spill.write(shard, full);
        }
        id
    }

    /// Make room for `entries` more entries with `name_bytes` of names in
    /// total, spread over the shards, so the build does not grow its columns
    /// by doubling (which would hold up to twice what it needs). A hint: the
    /// builder still takes more. Entries go to the shards round-robin, so
    /// names are shared out evenly up to a small margin. A spilling builder
    /// reserves no more than its shards hold before they spill.
    pub fn reserve(&self, entries: usize, name_bytes: usize) {
        let (entries, name_bytes) = match &self.spill {
            Some(spill) => spill.cap_hint(entries, name_bytes, self.entry_bytes),
            None => (entries, name_bytes),
        };
        let per_entries = entries.div_ceil(SHARDS);
        let per_bytes = name_bytes.div_ceil(SHARDS);
        for shard in &self.shards {
            shard
                .lock()
                .expect("builder shard poisoned")
                .reserve(per_entries, per_bytes + per_bytes / 32 + 4096);
        }
    }

    /// Heap the builder holds, by capacity, as named parts (memory
    /// accounting; locks every shard briefly, so call it between phases).
    pub fn memory_parts(&self) -> Vec<(String, usize)> {
        let (mut columns, mut names, mut metadata) = self
            .spill
            .as_ref()
            .map_or((0, 0, 0), build::Spill::heap_parts);
        for shard in &self.shards {
            let shard = shard.lock().expect("builder shard poisoned");
            columns += shard.columns_bytes();
            names += shard.arena.capacity();
            metadata += shard.meta.heap_bytes();
        }
        vec![
            ("builder.columns".into(), columns),
            ("builder.names".into(), names),
            ("builder.metadata".into(), metadata),
        ]
    }

    /// Number of entries added so far.
    pub fn len(&self) -> usize {
        self.next_id.load(Ordering::Relaxed) as usize
    }

    /// Whether nothing was added yet.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Freeze into an immutable [`Index`]: builds the arenas (folding in
    /// parallel) and the name-sort permutation (parallel sort).
    pub fn freeze(self) -> Index {
        self.freeze_with_timings().0
    }

    pub fn freeze_with_timings(self) -> (Index, FreezeTimings) {
        self.freeze_checked()
            .expect("a spilled builder run could not be read back")
    }

    /// [`IndexBuilder::freeze_with_timings`] for a builder that may have
    /// spilled: reading the spilled runs back can fail (a builder that never
    /// spilled cannot fail). Everything is held in memory, as a builder that
    /// never spilled would; [`IndexBuilder::freeze_to_file`] is the bounded
    /// way to freeze one that did.
    pub fn freeze_checked(mut self) -> std::io::Result<(Index, FreezeTimings)> {
        let started = std::time::Instant::now();
        let n = self.len();
        let columns = self.columns;
        let mut shards = self.drain_shards()?;
        debug_assert_eq!(shards.iter().map(|s| s.ids.len()).sum::<usize>(), n);

        // Ids are dense, so every column is placed by id. Shards hold their
        // entries in arrival order, which is nearly id order: the writes run
        // as sixteen mostly sequential streams.
        let mut parent = vec![0u32; n];
        let mut ent_flags = vec![0u16; n];
        let mut name_len = vec![0u16; n];
        for s in &shards {
            for (k, &id) in s.ids.iter().enumerate() {
                let i = id as usize;
                parent[i] = s.parent[k];
                ent_flags[i] = s.flags[k];
                name_len[i] = s.name_len[k];
            }
        }
        let mut name_off = Vec::with_capacity(n);
        let mut total_name = 0usize;
        for &len in &name_len {
            name_off.push(total_name as u32);
            total_name += len as usize;
        }
        // Names and metadata move shard by shard; each shard is freed as soon
        // as it is placed, so the builder's memory drains while the final
        // columns fill.
        let mut arena = vec![0u8; total_name];
        let mut fill = MetadataColumns::fill(n, columns);
        let mut metadata_collect = std::time::Duration::ZERO;
        for s in shards.drain(..) {
            let mut at = 0;
            for (k, &id) in s.ids.iter().enumerate() {
                let len = s.name_len[k] as usize;
                let off = name_off[id as usize] as usize;
                arena[off..off + len].copy_from_slice(&s.arena[at..at + len]);
                at += len;
            }
            let t = std::time::Instant::now();
            fill.scatter(&s.meta, &s.ids);
            metadata_collect += t.elapsed();
        }
        let metadata = fill.finish();
        let mut folded_arena = vec![0; arena.len()];
        fold_arena(&name_off, &name_len, &arena, &mut folded_arena);
        let mut sorted = vec![0u32; n];
        sort_names(&mut sorted, &name_off, &name_len, &arena, &folded_arena);

        let metadata_sort = std::time::Duration::ZERO;
        let index = Index {
            metadata,
            trigrams: Arc::new(TrigramSlot::default()),
            folder_order: Arc::new(FolderOrder::default()),
            parent: Arc::new(parent.into()),
            name_off: name_off.into(),
            name_len: name_len.into(),
            flags: ent_flags.into(),
            arena: arena.into(),
            folded_arena: folded_arena.into(),
            sorted: Arc::new(sorted.into()),
            file_checksum: None,
        };
        Ok((
            index,
            FreezeTimings {
                total: started.elapsed(),
                metadata_collect,
                metadata_sort,
            },
        ))
    }
}

/// Fill `folded` with the case-folded names of `arena` (same offsets and
/// lengths). The arena is split only at entry boundaries and each worker
/// reuses scratch, so no per-name `Vec` or slice table survives.
pub(crate) fn fold_arena(name_off: &[u32], name_len: &[u16], arena: &[u8], folded: &mut [u8]) {
    let n = name_off.len();
    let chunk = n.div_ceil(rayon::current_num_threads() * 4).max(1024);
    let mut rest = folded;
    let mut work = Vec::new();
    for start in (0..n).step_by(chunk) {
        let end = (start + chunk).min(n);
        let byte_start = name_off[start] as usize;
        let byte_end = if end == n {
            arena.len()
        } else {
            name_off[end] as usize
        };
        let (out, tail) = rest.split_at_mut(byte_end - byte_start);
        rest = tail;
        work.push((start, end, byte_start, out));
    }
    work.into_par_iter()
        .for_each_init(Vec::new, |scratch, (start, end, byte_start, out)| {
            for i in start..end {
                let off = name_off[i] as usize;
                let len = name_len[i] as usize;
                fold_name(&arena[off..off + len], scratch);
                out[off - byte_start..off - byte_start + len].copy_from_slice(scratch);
            }
        });
}

/// Fill `sorted` with the entry ids `0..len` in name order: by folded name,
/// then raw name, then id.
pub(crate) fn sort_names(
    sorted: &mut [u32],
    name_off: &[u32],
    name_len: &[u16],
    arena: &[u8],
    folded: &[u8],
) {
    sort_names_in_dir(sorted, name_off, name_len, arena, folded, None);
}

/// Like [`sort_names`], placing the temporary prefix-key buffer in a mapped
/// scratch file inside `dir` when given so bounded file-backed builds stay
/// within private-memory limits (ADR 0007).
pub(crate) fn sort_names_in_dir(
    sorted: &mut [u32],
    name_off: &[u32],
    name_len: &[u16],
    arena: &[u8],
    folded: &[u8],
    dir: Option<&std::path::Path>,
) {
    let n = sorted.len();
    let folded_of = |id: u32| -> &[u8] {
        let i = id as usize;
        let off = name_off[i] as usize;
        &folded[off..off + name_len[i] as usize]
    };
    let raw_of = |id: u32| -> &[u8] {
        let i = id as usize;
        let off = name_off[i] as usize;
        &arena[off..off + name_len[i] as usize]
    };
    let fallback = |sorted: &mut [u32]| {
        sorted
            .par_iter_mut()
            .enumerate()
            .for_each(|(i, slot)| *slot = i as u32);
        sorted.par_sort_unstable_by(|&a, &b| {
            folded_of(a)
                .cmp(folded_of(b))
                .then_with(|| raw_of(a).cmp(raw_of(b)))
                .then_with(|| a.cmp(&b))
        });
    };
    if n < 4_096 {
        fallback(sorted);
        return;
    }

    // Allocate the 16-byte/entry prefix-key buffer: file-backed when `dir` is
    // provided (falling back to in-place sort if the disk is full, never heap).
    let mut keys_buf = match dir {
        Some(d) => match crate::store::Scratch::<[u64; 2]>::try_zeroed(n, d) {
            Ok(buf) => buf,
            Err(_) => {
                fallback(sorted);
                return;
            }
        },
        None => crate::store::Scratch::<[u64; 2]>::zeroed(n, None),
    };

    // Pack the first 12 bytes of each folded name (big-endian, zero-padded)
    // alongside `id`: `[k0: bytes 0..8, (k1: bytes 8..12) << 32 | id]`.
    // 0-padding preserves lexicographic order (monotonic even with NULs; equal
    // prefixes fall through to full folded/raw/id comparison).
    #[inline]
    fn pack_key(id: u32, name: &[u8]) -> [u64; 2] {
        let mut b = [0u8; 12];
        let take = name.len().min(12);
        b[..take].copy_from_slice(&name[..take]);
        let k0 = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        let k1 = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
        [k0, (u64::from(k1).wrapping_shl(32)) | u64::from(id)]
    }

    // 1-pass parallel 256-bucket MSD scatter by first folded byte.
    let workers = rayon::current_num_threads().max(1);
    let chunk = n.div_ceil(workers).max(1_024);
    let worker_hists: Vec<[usize; 256]> = (0..n.div_ceil(chunk))
        .into_par_iter()
        .map(|w| {
            let start = w * chunk;
            let end = (start + chunk).min(n);
            let mut h = [0usize; 256];
            for i in start..end {
                let len = name_len[i] as usize;
                let b0 = if len == 0 {
                    0
                } else {
                    folded[name_off[i] as usize] as usize
                };
                h[b0] += 1;
            }
            h
        })
        .collect();
    let num_chunks = worker_hists.len();
    let mut bucket_starts = [0usize; 257];
    let mut worker_offs = vec![[0usize; 256]; num_chunks];
    let mut cursor = 0usize;
    for b in 0..256 {
        bucket_starts[b] = cursor;
        for w in 0..num_chunks {
            worker_offs[w][b] = cursor;
            cursor += worker_hists[w][b];
        }
    }
    bucket_starts[256] = cursor;
    debug_assert_eq!(cursor, n);

    #[derive(Clone, Copy)]
    struct KeyPtr(*mut [u64; 2]);
    // SAFETY: each worker writes strictly into its disjoint `[worker_offs[w][b]..]`
    // slice per bucket `b`.
    unsafe impl Send for KeyPtr {}
    // SAFETY: as above.
    unsafe impl Sync for KeyPtr {}
    impl KeyPtr {
        #[inline]
        unsafe fn write(self, idx: usize, val: [u64; 2]) {
            unsafe { self.0.add(idx).write(val) };
        }
    }

    let kptr = KeyPtr(keys_buf.as_mut_slice().as_mut_ptr());
    worker_offs
        .into_par_iter()
        .enumerate()
        .for_each(|(w, mut offs)| {
            let start = w * chunk;
            let end = (start + chunk).min(n);
            for i in start..end {
                let off = name_off[i] as usize;
                let len = name_len[i] as usize;
                let name = &folded[off..off + len];
                let b0 = if len == 0 { 0 } else { name[0] as usize };
                let dst = offs[b0];
                offs[b0] = dst + 1;
                // SAFETY: `dst` is strictly within worker `w`'s disjoint range for bucket `b0`.
                unsafe { kptr.write(dst, pack_key(i as u32, name)) };
            }
        });

    // Sort each bucket in parallel using the 12-byte inline prefix before
    // ever touching `name_off` / `folded` / `arena`.
    let cmp_key = |a: &[u64; 2], b: &[u64; 2]| -> std::cmp::Ordering {
        let ord = a[0]
            .cmp(&b[0])
            .then_with(|| (a[1] >> 32).cmp(&(b[1] >> 32)));
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
        let ida = a[1] as u32;
        let idb = b[1] as u32;
        folded_of(ida)
            .cmp(folded_of(idb))
            .then_with(|| raw_of(ida).cmp(raw_of(idb)))
            .then_with(|| ida.cmp(&idb))
    };

    let mut rest = keys_buf.as_mut_slice();
    let mut slices: Vec<&mut [[u64; 2]]> = Vec::with_capacity(256);
    for b in 0..256 {
        let len = bucket_starts[b + 1] - bucket_starts[b];
        let (head, tail) = rest.split_at_mut(len);
        rest = tail;
        if head.len() > 1 {
            slices.push(head);
        }
    }
    slices.into_par_iter().for_each(|bucket| {
        bucket.par_sort_unstable_by(cmp_key);
    });

    let keys: &[[u64; 2]] = &keys_buf;
    sorted
        .par_iter_mut()
        .zip(keys.par_iter())
        .for_each(|(dst, key)| *dst = key[1] as u32);
}

#[cfg(test)]
mod build_tests;
#[cfg(test)]
mod tests {
    use super::*;

    fn small_index() -> Index {
        let b = IndexBuilder::new();
        let root = b.add_root(b"root", flags::DIR);
        let docs = b.add(root, b"Docs", flags::DIR);
        b.add(docs, b"Report 2024.txt", 0);
        b.add(docs, b"apple.log", 0);
        b.add(root, "Zebra.md".as_bytes(), 0);
        b.add(root, "Ärger.txt".as_bytes(), 0);
        b.freeze()
    }

    /// One entry as the scan hands it to the builder.
    #[derive(Clone)]
    pub(crate) struct Spec {
        pub(crate) parent: u32,
        pub(crate) name: Vec<u8>,
        pub(crate) flags: u16,
        pub(crate) meta: EntryMetadata,
    }

    /// The columns the format defines for entries in id order, computed with
    /// no builder code (the layout of ADR 0001: names packed in id order,
    /// folded arena at the same offsets, sort by folded, raw, id).
    struct Reference {
        parent: Vec<u32>,
        name_off: Vec<u32>,
        name_len: Vec<u16>,
        flags: Vec<u16>,
        arena: Vec<u8>,
        folded: Vec<u8>,
        sorted: Vec<u32>,
    }

    fn reference(specs: &[Spec]) -> Reference {
        let mut r = Reference {
            parent: vec![],
            name_off: vec![],
            name_len: vec![],
            flags: vec![],
            arena: vec![],
            folded: vec![],
            sorted: vec![],
        };
        let mut scratch = Vec::new();
        for s in specs {
            let take = s.name.len().min(u16::MAX as usize);
            r.parent.push(s.parent);
            r.name_off.push(r.arena.len() as u32);
            r.name_len.push(take as u16);
            let bad = std::str::from_utf8(&s.name).is_err();
            r.flags
                .push(s.flags | if bad { flags::NAME_NOT_UTF8 } else { 0 });
            r.arena.extend_from_slice(&s.name[..take]);
            fold_name(&s.name[..take], &mut scratch);
            r.folded.extend_from_slice(&scratch);
        }
        let name = |i: u32| {
            let off = r.name_off[i as usize] as usize;
            off..off + r.name_len[i as usize] as usize
        };
        let mut sorted: Vec<u32> = (0..specs.len() as u32).collect();
        sorted.sort_by(|&a, &b| {
            r.folded[name(a)]
                .cmp(&r.folded[name(b)])
                .then_with(|| r.arena[name(a)].cmp(&r.arena[name(b)]))
                .then(a.cmp(&b))
        });
        r.sorted = sorted;
        r
    }

    /// What a packed column keeps of a time: whole seconds when they fit the
    /// packed range, else the exact value (an overflow).
    fn kept_time(ticks: Option<i64>) -> Option<i64> {
        ticks.map(|t| {
            let seconds = t.div_euclid(10_000_000);
            if (0..=u32::MAX as i64).contains(&seconds) {
                seconds * 10_000_000
            } else {
                t
            }
        })
    }

    /// Check an index against the specs (entry i of `specs` has id i).
    pub(crate) fn assert_matches(idx: &Index, specs: &[Spec], set: ColumnSet) {
        let r = reference(specs);
        let c = idx.columns();
        assert_eq!(c.parent, r.parent.as_slice(), "parent");
        assert_eq!(c.name_off, r.name_off.as_slice(), "name_off");
        assert_eq!(c.name_len, r.name_len.as_slice(), "name_len");
        assert_eq!(c.flags, r.flags.as_slice(), "flags");
        assert_eq!(c.arena, r.arena.as_slice(), "arena");
        assert_eq!(c.folded_arena, r.folded.as_slice(), "folded arena");
        assert_eq!(c.sorted, r.sorted.as_slice(), "sorted");
        assert_eq!(idx.columns_present().bits(), set.bits());
        for (i, s) in specs.iter().enumerate() {
            let got = idx.metadata(i as u32);
            let has = |bit| set.contains(bit);
            let want = EntryMetadata {
                size: s.meta.size.filter(|_| has(ColumnSet::SIZE)),
                modified: kept_time(s.meta.modified).filter(|_| has(ColumnSet::MODIFIED)),
                created: kept_time(s.meta.created).filter(|_| has(ColumnSet::CREATED)),
                accessed: kept_time(s.meta.accessed).filter(|_| has(ColumnSet::ACCESSED)),
                attributes: s.meta.attributes.filter(|_| has(ColumnSet::ATTRIBUTES)),
            };
            assert_eq!(got, want, "metadata of entry {i}");
        }
    }

    /// Entries of every awkward kind, from a fixed generator: a deep chain,
    /// non-ASCII and invalid UTF-8 names, an over-long name, empty names,
    /// duplicates, and metadata that overflows the packed widths.
    pub(crate) fn awkward_specs(n: usize) -> Vec<Spec> {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut specs = vec![Spec {
            parent: ROOT_PARENT,
            name: b"C:".to_vec(),
            flags: flags::DIR,
            meta: EntryMetadata::default(),
        }];
        let words: [&[u8]; 8] = [
            b"report",
            b"Report",
            "Ärger".as_bytes(),
            "写真".as_bytes(),
            "Σίσυφος".as_bytes(),
            b"\xFF\xFEraw",
            b"",
            b"a",
        ];
        for i in 1..n {
            // The first 300 entries chain: each is the previous one's child.
            let parent = if i < 300 {
                i as u32 - 1
            } else {
                (next() % i as u64) as u32
            };
            let mut name = words[(next() % 8) as usize].to_vec();
            name.extend_from_slice(format!("-{}", next() % 50).as_bytes());
            if i == 777 {
                name = vec![b'L'; 70_000];
            }
            let big = next() % 7 == 0;
            specs.push(Spec {
                parent,
                name,
                flags: if next() % 5 == 0 { flags::DIR } else { 0 }
                    | ((next() % 3 == 0) as u16 * 2),
                meta: EntryMetadata {
                    size: (next() % 4 != 0).then(|| {
                        if big {
                            u64::MAX - i as u64
                        } else {
                            next() % (1 << 33)
                        }
                    }),
                    modified: (next() % 4 != 0).then(|| {
                        if big {
                            -(next() as i64 >> 20)
                        } else {
                            (next() % 4_000_000_000) as i64 * 10_000_000 + 123
                        }
                    }),
                    created: (next() % 3 == 0).then(|| (next() % 1_000_000) as i64 * 10_000_000),
                    accessed: (next() % 3 == 0).then(|| i64::MAX - (next() % 99) as i64),
                    attributes: (next() % 2 == 0).then(|| next() as u32),
                },
            });
        }
        specs
    }

    pub(crate) fn build(specs: &[Spec], set: ColumnSet, hint: Option<(usize, usize)>) -> Index {
        let b = IndexBuilder::with_columns(set);
        if let Some((entries, bytes)) = hint {
            b.reserve(entries, bytes);
        }
        for (i, s) in specs.iter().enumerate() {
            let id = b.add_with_metadata(s.parent, &s.name, s.flags, s.meta);
            assert_eq!(id as usize, i, "ids are handed out in order");
        }
        b.freeze()
    }

    #[test]
    fn built_index_equals_the_format_reference_for_every_column_set() {
        let specs = awkward_specs(4_000);
        let total: usize = specs.iter().map(|s| s.name.len().min(65_535)).sum();
        for set in [
            ColumnSet::NONE,
            ColumnSet::DEFAULT,
            ColumnSet::ALL,
            ColumnSet::ATTRIBUTES,
        ] {
            assert_matches(&build(&specs, set, None), &specs, set);
            // A hint that is too small, exact or far too large changes
            // nothing but capacity.
            for hint in [(10, 10), (specs.len(), total), (100_000, 10_000_000)] {
                assert_matches(&build(&specs, set, Some(hint)), &specs, set);
            }
        }
    }

    #[test]
    fn built_index_survives_a_save_and_load_unchanged() {
        let specs = awkward_specs(3_000);
        let idx = build(&specs, ColumnSet::ALL, None);
        let dir = std::env::temp_dir().join(format!("ferrow-build-eq-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bin");
        idx.save(&path).unwrap();
        let loaded = Index::load(&path).unwrap();
        assert_matches(&loaded, &specs, ColumnSet::ALL);
        let again = dir.join("again.bin");
        loaded.save(&again).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            std::fs::read(&again).unwrap(),
            "the saved file is byte-identical after a round trip"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_added_from_many_threads_land_at_their_ids() {
        let b = IndexBuilder::with_columns(ColumnSet::ALL);
        let root = b.add_root(b"r", flags::DIR);
        let mut all: Vec<(u32, Spec)> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..6)
                .map(|t| {
                    let b = &b;
                    s.spawn(move || {
                        (0..700)
                            .map(|i| {
                                let spec = Spec {
                                    parent: root,
                                    name: format!("t{t}-{i}-Ä").into_bytes(),
                                    flags: 0,
                                    meta: EntryMetadata {
                                        size: Some((t * 1000 + i) as u64),
                                        modified: Some(((t * 1000 + i) as i64) * 10_000_000),
                                        created: None,
                                        accessed: (i % 2 == 0).then_some(i64::MAX),
                                        attributes: Some(i as u32),
                                    },
                                };
                                let id = b.add_with_metadata(
                                    spec.parent,
                                    &spec.name,
                                    spec.flags,
                                    spec.meta,
                                );
                                (id, spec)
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        let idx = b.freeze();
        all.sort_by_key(|(id, _)| *id);
        let mut specs = vec![Spec {
            parent: ROOT_PARENT,
            name: b"r".to_vec(),
            flags: flags::DIR,
            meta: EntryMetadata::default(),
        }];
        for (i, (id, spec)) in all.into_iter().enumerate() {
            assert_eq!(id as usize, i + 1, "ids are dense");
            specs.push(spec);
        }
        assert_matches(&idx, &specs, ColumnSet::ALL);
    }

    #[test]
    fn empty_and_single_entry_builders_freeze() {
        let idx = IndexBuilder::with_columns(ColumnSet::ALL).freeze();
        assert!(idx.is_empty());
        let one = [Spec {
            parent: ROOT_PARENT,
            name: b"x".to_vec(),
            flags: flags::DIR,
            meta: EntryMetadata::default(),
        }];
        assert_matches(&build(&one, ColumnSet::ALL, None), &one, ColumnSet::ALL);
    }

    #[test]
    fn builder_memory_parts_cover_its_columns_names_and_metadata() {
        let specs = awkward_specs(2_000);
        let b = IndexBuilder::with_columns(ColumnSet::DEFAULT);
        b.reserve(specs.len(), 40_000);
        for s in &specs {
            b.add_with_metadata(s.parent, &s.name, s.flags, s.meta);
        }
        let parts: std::collections::HashMap<_, _> = b.memory_parts().into_iter().collect();
        let names: usize = specs.iter().map(|s| s.name.len().min(65_535)).sum();
        assert!(parts["builder.names"] >= names);
        assert!(parts["builder.columns"] >= specs.len() * 12);
        assert!(parts["builder.metadata"] >= specs.len() * 9);
    }

    #[test]
    fn path_rebuild() {
        let idx = small_index();
        let sep = std::path::MAIN_SEPARATOR;
        let mut buf = Vec::new();
        // ids: 0 root, 1 Docs, 2 Report..., in insertion order.
        idx.path_bytes(2, &mut buf);
        assert_eq!(
            String::from_utf8(buf.clone()).unwrap(),
            format!("root{sep}Docs{sep}Report 2024.txt")
        );
        idx.path_bytes(0, &mut buf);
        assert_eq!(String::from_utf8(buf).unwrap(), "root");
    }

    #[test]
    fn root_with_trailing_separator_is_not_doubled() {
        let b = IndexBuilder::new();
        let root_name = format!("root{}", std::path::MAIN_SEPARATOR);
        let root = b.add_root(root_name.as_bytes(), flags::DIR);
        let child = b.add(root, b"a.txt", 0);
        let idx = b.freeze();
        let mut buf = Vec::new();
        idx.path_bytes(child, &mut buf);
        let s = String::from_utf8(buf).unwrap();
        assert_eq!(s, format!("root{}a.txt", std::path::MAIN_SEPARATOR));
    }

    #[test]
    fn sort_order_is_folded_name_order() {
        let idx = small_index();
        let names: Vec<String> = idx
            .sorted()
            .iter()
            .map(|&id| String::from_utf8(idx.folded_name(id).to_vec()).unwrap())
            .collect();
        let mut expect = names.clone();
        expect.sort();
        assert_eq!(names, expect);
        // Case-insensitive: "apple.log" sorts before "Docs" (folded "docs").
        assert_eq!(names[0], "apple.log");
        // Non-ASCII folded name participates by its UTF-8 bytes.
        assert!(names.contains(&"ärger.txt".to_string()));
    }

    #[test]
    fn fold_preserves_len_and_folds_unicode() {
        let mut out = Vec::new();
        fold_name("ÄÖÜ ABC ΣΣ".as_bytes(), &mut out);
        assert_eq!(out.len(), "ÄÖÜ ABC ΣΣ".len());
        assert_eq!(String::from_utf8(out.clone()).unwrap(), "äöü abc σσ");
        // Non-UTF8 bytes: ASCII folds, other bytes pass through.
        fold_name(&[b'A', 0xFF, b'Z'], &mut out);
        assert_eq!(out, vec![b'a', 0xFF, b'z']);
    }

    #[test]
    fn parallel_adds_from_many_threads() {
        let b = IndexBuilder::new();
        let root = b.add_root(b"r", flags::DIR);
        std::thread::scope(|s| {
            for t in 0..4 {
                let b = &b;
                s.spawn(move || {
                    for i in 0..250 {
                        b.add(root, format!("f{t}-{i}.txt").as_bytes(), 0);
                    }
                });
            }
        });
        let idx = b.freeze();
        assert_eq!(idx.len(), 1001);
        assert!(
            idx.sorted()
                .windows(2)
                .all(|w| { idx.folded_name(w[0]) <= idx.folded_name(w[1]) })
        );
    }

    /// Independent oracle: expected folds written out by hand from
    /// Unicode CaseFolding.txt (status C and S), restricted to mappings
    /// that keep the UTF-8 byte length. This test deliberately does not
    /// derive its expectations from `fold_name` itself.
    #[test]
    fn fold_matches_unicode_simple_case_folding_same_length() {
        let cases: &[(char, char)] = &[
            ('A', 'a'),
            ('Ä', 'ä'),
            ('Σ', 'σ'), // GREEK CAPITAL SIGMA
            ('ς', 'σ'), // GREEK SMALL FINAL SIGMA folds to sigma
            ('σ', 'σ'),
            ('µ', 'μ'), // MICRO SIGN folds to GREEK SMALL MU
            ('Μ', 'μ'),
            ('\u{0345}', 'ι'), // COMBINING GREEK YPOGEGRAMMENI -> iota
            ('Ж', 'ж'),
            ('ǅ', 'ǆ'), // titlecase digraph -> lowercase digraph
            ('ꭰ', 'Ꭰ'), // CHEROKEE SMALL LETTER A -> CHEROKEE LETTER A
            ('Ꭰ', 'Ꭰ'),
            ('ᾈ', 'ᾀ'), // GREEK CAPITAL ... YPOGEGRAMMENI
            ('ß', 'ß'), // sharp s: simple fold is itself (ss is full folding)
            ('İ', 'İ'), // no simple fold; length-changing full fold is out of scope
        ];
        let mut out = Vec::new();
        for &(input, expected) in cases {
            assert_eq!(
                input.len_utf8(),
                expected.len_utf8(),
                "oracle pair U+{:04X} -> U+{:04X} must be same-length",
                input as u32,
                expected as u32
            );
            fold_name(input.to_string().as_bytes(), &mut out);
            assert_eq!(
                String::from_utf8(out.clone()).unwrap(),
                expected.to_string(),
                "fold of U+{:04X}",
                input as u32
            );
        }
        // Length-changing simple folds stay unfolded in M1 (documented
        // limitation): KELVIN SIGN -> k and LONG S -> s would shrink.
        for input in ['\u{212A}', 'ſ'] {
            fold_name(input.to_string().as_bytes(), &mut out);
            assert_eq!(
                String::from_utf8(out.clone()).unwrap(),
                input.to_string(),
                "length-changing fold of U+{:04X} must be left alone",
                input as u32
            );
        }
    }

    #[test]
    fn heap_bytes_counts_all_columns() {
        let mut idx = small_index();
        // Reserve extra capacity in every column and both arenas so
        // capacity and len differ everywhere: a heap_bytes() that used
        // len() instead of capacity() (or dropped a column) cannot
        // accidentally produce the same total.
        Arc::get_mut(&mut idx.parent)
            .unwrap()
            .owned_mut()
            .reserve(37);
        idx.name_off.owned_mut().reserve(41);
        idx.name_len.owned_mut().reserve(43);
        idx.flags.owned_mut().reserve(47);
        idx.arena.owned_mut().reserve(53);
        idx.folded_arena.owned_mut().reserve(59);
        Arc::get_mut(&mut idx.sorted)
            .unwrap()
            .owned_mut()
            .reserve(61);
        assert!(idx.parent.heap_bytes() > idx.parent.len() * 4);
        assert!(idx.name_off.heap_bytes() > idx.name_off.len() * 4);
        assert!(idx.name_len.heap_bytes() > idx.name_len.len() * 2);
        assert!(idx.flags.heap_bytes() > idx.flags.len() * 2);
        assert!(idx.arena.heap_bytes() > idx.arena.len());
        assert!(idx.folded_arena.heap_bytes() > idx.folded_arena.len());
        assert!(idx.sorted.heap_bytes() > idx.sorted.len() * 4);
        // Exact per-column capacity accounting: every column and both
        // arenas, by capacity.
        let expected = idx.parent.heap_bytes()
            + idx.name_off.heap_bytes()
            + idx.name_len.heap_bytes()
            + idx.flags.heap_bytes()
            + idx.arena.heap_bytes()
            + idx.folded_arena.heap_bytes()
            + idx.sorted.heap_bytes()
            + std::mem::size_of::<Vec<u32>>()
            + 2 * std::mem::size_of::<usize>();
        assert_eq!(idx.heap_bytes(), expected);
        assert_eq!(idx.arena.len(), idx.folded_arena.len());
        let live_floor = idx.len() * (4 + 4 + 2 + 2 + 4) + idx.arena.len() * 2;
        assert!(idx.heap_bytes() > live_floor);
    }

    #[test]
    fn heap_parts_add_up_to_heap_bytes_with_every_column_and_a_ready_order() {
        let b = IndexBuilder::with_columns(ColumnSet::ALL);
        let root = b.add_root(b"root", flags::DIR);
        for i in 0..40u64 {
            b.add_with_metadata(
                root,
                format!("file{i}.txt").as_bytes(),
                0,
                EntryMetadata {
                    size: Some(i * 1000),
                    modified: Some(i as i64 * 10_000_000),
                    created: Some(i as i64 * 10_000_000),
                    accessed: None,
                    attributes: Some(0x20),
                },
            );
        }
        let idx = b.freeze();
        let before = idx.heap_parts();
        let total = |parts: &[(String, usize)]| parts.iter().map(|(_, b)| b).sum::<usize>();
        assert_eq!(total(&before), idx.heap_bytes());
        for name in [
            "parent",
            "name_arena",
            "metadata.size.values",
            "metadata.modified.validity",
            "metadata.attributes.values",
        ] {
            assert!(before.iter().any(|(n, _)| n == name), "{name} missing");
        }
        let order = |parts: &[(String, usize)]| {
            parts
                .iter()
                .find(|(n, _)| n == "metadata.size.order")
                .unwrap()
                .1
        };
        assert_eq!(order(&before), 0, "a sort order is zero until prepared");
        idx.request_sort(SortKey::Size);
        let ticket = idx.sort_ticket(SortKey::Size).unwrap();
        assert_eq!(
            ticket.wait_timeout(std::time::Duration::from_secs(30)),
            SortStatus::Ready
        );
        let after = idx.heap_parts();
        assert!(order(&after) >= idx.len() * 3, "a ready order is counted");
        assert_eq!(total(&after), idx.heap_bytes());
    }

    #[test]
    fn sort_names_msd_prefix_matches_reference_above_threshold() {
        let mut specs = awkward_specs(6_000);
        // Add tricky edge cases: empty name, NUL-prefixed, and long shared >12-byte prefixes.
        for extra in [
            b"".as_slice(),
            b"\0".as_slice(),
            b"\0a".as_slice(),
            b"aaaaaaaaaaaa".as_slice(),
            b"aaaaaaaaaaaa1".as_slice(),
            b"AAAAAAAAAAAA1".as_slice(),
            b"aaaaaaaaaaaa0".as_slice(),
            b"same_prefix_12345_b.txt".as_slice(),
            b"same_prefix_12345_a.txt".as_slice(),
            b"Same_Prefix_12345_a.txt".as_slice(),
        ] {
            specs.push(Spec {
                parent: 0,
                name: extra.to_vec(),
                flags: 0,
                meta: EntryMetadata::default(),
            });
        }
        let idx = build(&specs, ColumnSet::NONE, None);
        let dir = std::env::temp_dir().join(format!("ferrow-sort-msd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("index.bin");
        let b = IndexBuilder::new();
        for s in &specs {
            b.add(s.parent, &s.name, s.flags);
        }
        let file_idx = b.freeze_to_file(&file).unwrap();
        let mut expected: Vec<u32> = (0..idx.len() as u32).collect();
        expected.sort_unstable_by(|&a, &b| {
            idx.folded_name(a)
                .cmp(idx.folded_name(b))
                .then_with(|| idx.name(a).cmp(idx.name(b)))
                .then_with(|| a.cmp(&b))
        });
        assert_eq!(idx.sorted(), expected.as_slice());
        assert_eq!(file_idx.sorted(), expected.as_slice());
        drop(file_idx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_trusted_round_trips_and_rejects_invalid_files() {
        let specs = awkward_specs(500);
        let idx = build(&specs, ColumnSet::ALL, None);
        let dir = std::env::temp_dir().join(format!("ferrow-trusted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bin");
        idx.save(&path).unwrap();

        let trusted = Index::load_trusted(&path).unwrap();
        assert!(trusted.is_mapped());
        assert_eq!(trusted.len(), idx.len());
        assert_eq!(trusted.sorted(), idx.sorted());
        assert_matches(&trusted, &specs, ColumnSet::ALL);
        trusted.verify_mapped().unwrap();
        drop(trusted);

        let raw = std::fs::read(&path).unwrap();
        // Empty (0-byte) file returns Truncated like Index::load
        let empty = dir.join("empty.bin");
        std::fs::write(&empty, []).unwrap();
        assert!(matches!(
            Index::load_trusted(&empty),
            Err(LoadError::Truncated)
        ));

        // Truncated
        let trunc = dir.join("trunc.bin");
        std::fs::write(&trunc, &raw[..raw.len() - 1]).unwrap();
        assert!(matches!(
            Index::load_trusted(&trunc),
            Err(LoadError::Truncated)
        ));

        // Trailing bytes
        let mut extra = raw.clone();
        extra.push(0);
        let trail = dir.join("trail.bin");
        std::fs::write(&trail, &extra).unwrap();
        assert!(matches!(
            Index::load_trusted(&trail),
            Err(LoadError::Corrupt(_))
        ));

        // Wrong magic
        let mut bad_magic = raw.clone();
        bad_magic[0] ^= 0xff;
        let magic = dir.join("magic.bin");
        std::fs::write(&magic, &bad_magic).unwrap();
        assert!(matches!(
            Index::load_trusted(&magic),
            Err(LoadError::WrongMagic)
        ));

        // Corrupt metadata overflow count (k > n)
        let n = u32::from_le_bytes(raw[12..16].try_into().unwrap()) as usize;
        let arena_len = u32::from_le_bytes(raw[16..20].try_into().unwrap()) as usize;
        let pad = (4 - ((arena_len * 2) % 4)) % 4;
        let meta_start = 32 + n * 12 + arena_len * 2 + pad + n * 4;
        let mut bad_k = raw.clone();
        bad_k[meta_start..meta_start + 4].copy_from_slice(&((n as u32) + 1).to_le_bytes());
        let bad_k_path = dir.join("bad_k.bin");
        std::fs::write(&bad_k_path, &bad_k).unwrap();
        assert!(matches!(
            Index::load_trusted(&bad_k_path),
            Err(LoadError::Corrupt(_))
        ));

        // Nonzero v4 padding (build an index whose 2*arena_len is not 4-byte aligned)
        let pb = IndexBuilder::new();
        pb.add_root(b"a", flags::DIR);
        let p_idx = pb.freeze();
        let pad_path = dir.join("pad.bin");
        p_idx.save(&pad_path).unwrap();
        let mut bad_pad = std::fs::read(&pad_path).unwrap();
        let pad_off = 32 + 12 + 2;
        bad_pad[pad_off] = 1;
        std::fs::write(&pad_path, &bad_pad).unwrap();
        assert!(matches!(
            Index::load_trusted(&pad_path),
            Err(LoadError::Corrupt(_))
        ));

        // Bitflip in payload is caught by verify_mapped
        let mut flipped = raw.clone();
        flipped[32] ^= 1;
        let flip_path = dir.join("flipped.bin");
        std::fs::write(&flip_path, &flipped).unwrap();
        let corrupt = Index::load_trusted(&flip_path).unwrap();
        assert!(matches!(
            corrupt.verify_mapped(),
            Err(LoadError::ChecksumMismatch)
        ));
        drop(corrupt);

        // Older version (< 4) rejected so caller falls back to Index::load
        let mut v3 = raw;
        v3[8..12].copy_from_slice(&3u32.to_le_bytes());
        let old = dir.join("v3.bin");
        std::fs::write(&old, &v3).unwrap();
        assert!(matches!(
            Index::load_trusted(&old),
            Err(LoadError::UnsupportedVersion(3))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
