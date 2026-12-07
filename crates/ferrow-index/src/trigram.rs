//! Compact block-level trigram index for 100x+ substring, wildcard, and
//! extension filtering with zero per-entry private heap on mapped indexes.
//!
//! Entries are grouped into contiguous blocks of [`TRIGRAM_BLOCK`] (256) IDs.
//! Each 3-byte window (plus start/end 2-byte sentinel trigrams) of every
//! case-folded name hashes into one of [`TRIGRAM_BUCKETS`] (4096) buckets.
//! The table is stored bucket-major: bucket `b` holds `words_per_bucket`
//! `u64` words (1 bit per 256-entry block, 1 word = 16,384 entries).
//!
//! Querying intersects a handful of tiny contiguous bucket bitsets (2.4 KB
//! per bucket at 5M entries, 13 KB at 27M entries) in microseconds and skips
//! 99%+ of blocks on rare/medium queries, with zero false negatives.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use rayon::prelude::*;

use crate::store::{Col, Scratch};

/// Entries per trigram block (16 blocks = one 4096-entry query chunk).
pub const TRIGRAM_BLOCK: usize = 256;
/// Number of hashed trigram buckets (4096 bits / 256 entries = 2.0 B/entry).
pub const TRIGRAM_BUCKETS: usize = 4096;
/// Indexes smaller than this scan fast enough without building a trigram table.
pub const TRIGRAM_MIN_ENTRIES: usize = 65_536;

/// Fast 12-bit multiplicative hash of a 3-byte trigram into `0..TRIGRAM_BUCKETS`.
#[inline]
pub fn trigram_bucket(b0: u8, b1: u8, b2: u8) -> usize {
    let v = u32::from_le_bytes([b0, b1, b2, 0]);
    ((v.wrapping_mul(0x9E37_79B1)) >> 20) as usize
}

/// Immutable bucket-major block-bitmap trigram index.
#[derive(Debug)]
pub struct TrigramIndex {
    /// `TRIGRAM_BUCKETS * words_per_bucket` words, bucket-major.
    table: Col<u64>,
    words_per_bucket: usize,
    num_blocks: usize,
}

impl TrigramIndex {
    /// Number of 256-entry blocks covered.
    #[inline]
    pub fn num_blocks(&self) -> usize {
        self.num_blocks
    }

    /// Number of `u64` words per bucket bitset.
    #[inline]
    pub fn words_per_bucket(&self) -> usize {
        self.words_per_bucket
    }

    /// Bitset for one hashed trigram bucket (`words_per_bucket` words).
    #[inline]
    pub fn bucket(&self, bucket: usize) -> &[u64] {
        let start = bucket * self.words_per_bucket;
        &self.table[start..start + self.words_per_bucket]
    }

    /// Heap bytes held (0 when backed by a mapped `Scratch` file).
    pub fn heap_bytes(&self) -> usize {
        self.table.heap_bytes()
    }

    /// Mapped bytes held (0 when owned in heap).
    pub fn mapped_bytes(&self) -> usize {
        self.table.mapped_bytes()
    }

    /// Build the trigram index in parallel over disjoint 16,384-entry words
    /// (64 blocks per word). Writes directly into a file-backed `Scratch<u64>`
    /// when `dir` is set so private heap stays O(1) (32 KB per worker).
    /// Returns `None` if `cancelled` becomes true mid-build.
    pub(crate) fn build(
        name_off: &[u32],
        name_len: &[u16],
        folded_arena: &[u8],
        dir: Option<&Path>,
        cancelled: &AtomicBool,
        parallel: bool,
    ) -> Option<TrigramIndex> {
        let n = name_off.len();
        let num_blocks = n.div_ceil(TRIGRAM_BLOCK);
        let words_per_bucket = num_blocks.div_ceil(64);
        let total_words = TRIGRAM_BUCKETS * words_per_bucket;
        if total_words == 0 {
            return Some(TrigramIndex {
                table: Col::default(),
                words_per_bucket: 0,
                num_blocks: 0,
            });
        }

        // For file-backed indexes (`dir.is_some()`), never silently fall back
        // to private heap on a full disk (ADR 0007): skip trigrams instead.
        let mut scratch = match dir {
            Some(d) => Scratch::<u64>::try_zeroed(total_words, d).ok()?,
            None => Scratch::<u64>::zeroed(total_words, None),
        };
        let aborted = AtomicBool::new(false);

        /// Disjoint-column writer: word `word_idx` writes only to
        /// `b * words_per_bucket + word_idx` for `b in 0..TRIGRAM_BUCKETS`.
        #[derive(Clone, Copy)]
        struct TablePtr(*mut u64);
        // SAFETY: distinct `word_idx` tasks write to strictly disjoint indices.
        unsafe impl Send for TablePtr {}
        // SAFETY: as above.
        unsafe impl Sync for TablePtr {}
        impl TablePtr {
            #[inline]
            unsafe fn write(self, idx: usize, val: u64) {
                unsafe { self.0.add(idx).write(val) };
            }
        }

        let ptr = TablePtr(scratch.as_mut_slice().as_mut_ptr());
        let fill_word = |local: &mut Vec<u64>, word_idx: usize| {
            if aborted.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
                aborted.store(true, Ordering::Relaxed);
                return;
            }
            local.fill(0);
            let first_block = word_idx * 64;
            let block_count = 64.min(num_blocks - first_block);
            for j in 0..block_count {
                let bit = 1u64.wrapping_shl(j as u32);
                let entry_start = (first_block + j) * TRIGRAM_BLOCK;
                let entry_end = (entry_start + TRIGRAM_BLOCK).min(n);
                for i in entry_start..entry_end {
                    let off = name_off[i] as usize;
                    let len = name_len[i] as usize;
                    if len < 2 {
                        continue;
                    }
                    let name = &folded_arena[off..off + len];
                    local[trigram_bucket(0, name[0], name[1])] |= bit;
                    local[trigram_bucket(name[len - 2], name[len - 1], 0)] |= bit;
                    if len >= 3 {
                        for w in name.windows(3) {
                            local[trigram_bucket(w[0], w[1], w[2])] |= bit;
                        }
                    }
                }
            }
            for (b, &word) in local.iter().enumerate() {
                if word != 0 {
                    // SAFETY: `b * words_per_bucket + word_idx` is in-bounds
                    // and unique to this `word_idx` task.
                    unsafe { ptr.write(b * words_per_bucket + word_idx, word) };
                }
            }
        };

        if parallel {
            (0..words_per_bucket).into_par_iter().for_each_init(
                || vec![0u64; TRIGRAM_BUCKETS],
                |local, word_idx| fill_word(local, word_idx),
            );
        } else {
            let mut local = vec![0u64; TRIGRAM_BUCKETS];
            for word_idx in 0..words_per_bucket {
                fill_word(&mut local, word_idx);
                if aborted.load(Ordering::Relaxed) {
                    break;
                }
            }
        }

        if aborted.load(Ordering::Relaxed) || cancelled.load(Ordering::Relaxed) {
            return None;
        }
        Some(TrigramIndex {
            table: scratch.freeze(),
            words_per_bucket,
            num_blocks,
        })
    }
}

struct ResetOnDrop<'a> {
    state: &'a AtomicU8,
    armed: bool,
}

impl Drop for ResetOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.state.store(0, Ordering::Release);
        }
    }
}

/// Non-blocking lazy slot for [`TrigramIndex`] on [`crate::Index`].
///
/// State transitions: `0 = Unbuilt`, `1 = Building`, `2 = Ready`.
/// Readers that arrive while another thread is building return `None`
/// immediately instead of blocking (never freeze).
#[derive(Debug)]
pub(crate) struct TrigramSlot {
    state: AtomicU8,
    retired: AtomicBool,
    index: OnceLock<TrigramIndex>,
    scratch: OnceLock<PathBuf>,
}

impl Default for TrigramSlot {
    fn default() -> Self {
        Self {
            state: AtomicU8::new(0),
            retired: AtomicBool::new(false),
            index: OnceLock::new(),
            scratch: OnceLock::new(),
        }
    }
}

impl TrigramSlot {
    pub(crate) fn set_scratch_dir(&self, dir: &Path) {
        let _ = self.scratch.set(dir.to_path_buf());
    }

    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_unbuilt_and_active(&self) -> bool {
        self.state.load(Ordering::Acquire) == 0 && !self.retired.load(Ordering::Relaxed)
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.index.get().map_or(0, TrigramIndex::heap_bytes)
    }

    pub(crate) fn mapped_bytes(&self) -> usize {
        self.index.get().map_or(0, TrigramIndex::mapped_bytes)
    }

    /// Return the trigram index if already built, without triggering a build.
    #[inline]
    pub(crate) fn get_if_ready(&self) -> Option<&TrigramIndex> {
        if self.state.load(Ordering::Acquire) == 2 {
            self.index.get()
        } else {
            None
        }
    }

    /// Return the trigram index if ready, or build it if currently unbuilt and
    /// not cancelled. Never blocks if another thread is already building it.
    pub(crate) fn get_or_build(
        &self,
        name_off: &[u32],
        name_len: &[u16],
        folded_arena: &[u8],
        cancel: &AtomicBool,
    ) -> Option<&TrigramIndex> {
        self.get_or_build_mode(name_off, name_len, folded_arena, cancel, true)
    }

    fn get_or_build_mode(
        &self,
        name_off: &[u32],
        name_len: &[u16],
        folded_arena: &[u8],
        cancel: &AtomicBool,
        parallel: bool,
    ) -> Option<&TrigramIndex> {
        let state = self.state.load(Ordering::Acquire);
        if state == 2 {
            return self.index.get();
        }
        if state == 1 || name_off.len() < TRIGRAM_MIN_ENTRIES || cancel.load(Ordering::Relaxed) {
            return None;
        }
        if self
            .state
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return self.get_if_ready();
        }
        let mut guard = ResetOnDrop {
            state: &self.state,
            armed: true,
        };
        let dir = self.scratch.get().map(PathBuf::as_path);
        let built = if self.retired.load(Ordering::Relaxed) {
            None
        } else {
            TrigramIndex::build(name_off, name_len, folded_arena, dir, cancel, parallel)
        };
        match built {
            Some(tri) => {
                let _ = self.index.set(tri);
                guard.armed = false;
                self.state.store(2, Ordering::Release);
                self.index.get()
            }
            None => None,
        }
    }

    /// Build using the slot's own retirement flag (for background warmup).
    /// Runs in parallel so warmup finishes quickly after daemon startup instead
    /// of lingering on a single core during early interactive queries.
    pub(crate) fn build_background(
        self: &Arc<Self>,
        name_off: &[u32],
        name_len: &[u16],
        folded_arena: &[u8],
    ) {
        let _ = self.get_or_build_mode(name_off, name_len, folded_arena, &self.retired, true);
    }
}
