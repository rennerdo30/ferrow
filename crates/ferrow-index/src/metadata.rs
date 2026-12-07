//! Packed optional metadata, exact overflows and background sort preparation.
use crate::LoadError;
use crate::store::Col;
use memmap2::Mmap;
use std::cmp::Ordering;
use std::sync::{
    Arc, Condvar, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU8, Ordering as AtomicOrdering},
};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnSet(u32);
impl ColumnSet {
    pub const NONE: Self = Self(0);
    pub const SIZE: Self = Self(1);
    pub const MODIFIED: Self = Self(2);
    pub const CREATED: Self = Self(4);
    pub const ACCESSED: Self = Self(8);
    pub const ATTRIBUTES: Self = Self(16);
    pub const ALL: Self = Self(31);
    pub const DEFAULT: Self = Self(3);
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
    pub const fn bits(self) -> u32 {
        self.0
    }
    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !31 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }
}
impl Default for ColumnSet {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Times use signed Unix 100ns ticks. Packed dates have whole-second precision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryMetadata {
    pub size: Option<u64>,
    pub modified: Option<i64>,
    pub created: Option<i64>,
    pub accessed: Option<i64>,
    pub attributes: Option<u32>,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SortKey {
    #[default]
    Name,
    Folder,
    Size,
    Modified,
    Created,
    Accessed,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortStatus {
    Unprepared,
    Pending,
    Ready,
    Unavailable,
    Failed,
}

#[derive(Debug, Default)]
struct Signal {
    state: AtomicU8,
    retired: AtomicBool,
    pinned: AtomicBool,
    requests: Mutex<Vec<Arc<AtomicBool>>>,
    wait: Mutex<()>,
    ready: Condvar,
}
#[derive(Debug)]
struct PreparationCancelled;
const PREPARE_INTERVAL: usize = 1024;
impl Signal {
    fn status(&self) -> SortStatus {
        match self.state.load(AtomicOrdering::Acquire) {
            0 => SortStatus::Unprepared,
            1 => SortStatus::Pending,
            2 => SortStatus::Ready,
            _ => SortStatus::Failed,
        }
    }
    fn finish(&self, state: u8) {
        let _guard = self.wait.lock().unwrap_or_else(|e| e.into_inner());
        self.state.store(state, AtomicOrdering::Release);
        self.ready.notify_all();
    }
}
/// Wait only on a worker, then post a GUI event. Query paths never wait on this.
#[derive(Debug, Clone)]
pub struct SortTicket(Arc<Signal>);
impl SortTicket {
    pub fn status(&self) -> SortStatus {
        self.0.status()
    }
    pub fn wait_timeout(&self, timeout: Duration) -> SortStatus {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return self.status();
        };
        let mut guard = self.0.wait.lock().unwrap_or_else(|e| e.into_inner());
        while self.status() == SortStatus::Pending {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, result) = self
                .0
                .ready
                .wait_timeout(guard, left)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
            if result.timed_out() {
                break;
            }
        }
        self.status()
    }
}
#[derive(Debug)]
struct PackedIds {
    bytes: Col<u8>,
    width: usize,
    known: usize,
}
impl PackedIds {
    fn width(n: usize) -> usize {
        if n <= 1 << 23 {
            3
        } else if n <= 1 << 31 {
            4
        } else {
            5
        }
    }
    fn from_ids(
        ids: &[u32],
        known: usize,
        boundary: impl Fn(usize) -> bool,
        check: impl Fn() -> Result<(), PreparationCancelled>,
        dir: Option<&std::path::Path>,
    ) -> Result<Self, PreparationCancelled> {
        check()?;
        let width = Self::width(ids.len());
        let flag = 1u64 << (width * 8 - 1);
        let mut out = crate::store::Scratch::<u8>::zeroed(ids.len() * width, dir);
        let bytes = out.as_mut_slice();
        for (i, &id) in ids.iter().enumerate() {
            if i.is_multiple_of(PREPARE_INTERVAL) {
                check()?;
            }
            let code = u64::from(id) | if boundary(i) { flag } else { 0 };
            bytes[i * width..(i + 1) * width].copy_from_slice(&code.to_le_bytes()[..width]);
        }
        Ok(Self {
            bytes: out.freeze(),
            width,
            known,
        })
    }
    fn len(&self) -> usize {
        self.bytes.len() / self.width
    }
    fn group_start(&self, i: usize) -> bool {
        self.bytes[(i + 1) * self.width - 1] & 128 != 0
    }
    fn get(&self, i: usize) -> u32 {
        let bytes = &self.bytes[i * self.width..(i + 1) * self.width];
        match self.width {
            3 => u32::from_le_bytes([bytes[0], bytes[1], bytes[2] & 127, 0]),
            4 => u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3] & 127]),
            _ => u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        }
    }
}

trait Value: Copy + Default + Ord + Send + Sync + 'static {
    const WIDTH: usize;
    const RAW: usize;
    const MAX: u64;
    fn pack(self) -> (u64, Option<Self>);
    fn unpack(value: u64) -> Self;
    fn is_negative(self) -> bool {
        false
    }
    fn write(self, out: &mut Vec<u8>);
    fn read(bytes: &[u8]) -> Self;
}
macro_rules! raw {
    ($width:expr) => {
        const RAW: usize = $width;
        fn write(self, out: &mut Vec<u8>) {
            out.extend_from_slice(&self.to_le_bytes());
        }
        fn read(bytes: &[u8]) -> Self {
            Self::from_le_bytes(bytes.try_into().expect("checked width"))
        }
    };
}
impl Value for u64 {
    const WIDTH: usize = 5;
    const MAX: u64 = (1 << 40) - 1;
    raw!(8);
    fn pack(self) -> (u64, Option<Self>) {
        if self <= <Self as Value>::MAX {
            (self, None)
        } else {
            (<Self as Value>::MAX, Some(self))
        }
    }
    fn unpack(value: u64) -> Self {
        value
    }
}
impl Value for i64 {
    const WIDTH: usize = 4;
    const MAX: u64 = u32::MAX as u64;
    raw!(8);
    fn pack(self) -> (u64, Option<Self>) {
        let seconds = self.div_euclid(10_000_000);
        if (0..=u32::MAX as i64).contains(&seconds) {
            (seconds as u64, None)
        } else {
            (<Self as Value>::MAX, Some(self))
        }
    }
    fn unpack(value: u64) -> Self {
        value as i64 * 10_000_000
    }
    fn is_negative(self) -> bool {
        self < 0
    }
}
impl Value for u32 {
    const WIDTH: usize = 4;
    const MAX: u64 = u32::MAX as u64;
    raw!(4);
    fn pack(self) -> (u64, Option<Self>) {
        (u64::from(self), None)
    }
    fn unpack(value: u64) -> Self {
        value as u32
    }
}
#[derive(Debug)]
struct Column<T> {
    packed: Col<u8>,
    valid: Col<u8>,
    overflow_ids: Vec<u32>,
    overflow_values: Vec<T>,
    order: OnceLock<PackedIds>,
    signal: Arc<Signal>,
    /// Where a sort order is prepared and kept: temporary files beside the
    /// index file it was read from (ADR 0007); none: the heap.
    scratch: OnceLock<std::path::PathBuf>,
}
/// One column's values as a builder shard collects them, in arrival order,
/// already packed like the final column (same width, absent as zero, overflow
/// values beside by arrival index).
struct ShardColumn<T> {
    packed: Vec<u8>,
    valid: Vec<u8>,
    overflow: Vec<(u32, T)>,
    len: usize,
}
impl<T: Value> ShardColumn<T> {
    fn new() -> Self {
        Self {
            packed: Vec::new(),
            valid: Vec::new(),
            overflow: Vec::new(),
            len: 0,
        }
    }
    fn push(&mut self, value: Option<T>) {
        let k = self.len;
        self.len += 1;
        if k.is_multiple_of(8) {
            self.valid.push(0);
        }
        let (code, overflow) = value.map_or((0, None), |value| {
            self.valid[k / 8] |= 1 << (k % 8);
            value.pack()
        });
        self.packed
            .extend_from_slice(&code.to_le_bytes()[..T::WIDTH]);
        if let Some(value) = overflow {
            self.overflow.push((k as u32, value));
        }
    }
    fn heap_bytes(&self) -> usize {
        self.packed.capacity()
            + self.valid.capacity()
            + self.overflow.capacity() * size_of::<(u32, T)>()
    }
    /// Forget the values, keep the allocations (a recycled shard).
    fn clear(&mut self) {
        self.packed.clear();
        self.valid.clear();
        self.overflow.clear();
        self.len = 0;
    }
    /// The values as a spilled run: packed values, validity bitmap, the
    /// overflow count and the overflows (arrival index and exact value).
    fn write_run(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(&self.packed)?;
        out.write_all(&self.valid)?;
        out.write_all(&(self.overflow.len() as u32).to_le_bytes())?;
        let mut small = Vec::with_capacity(4096);
        for &(k, value) in &self.overflow {
            small.extend_from_slice(&k.to_le_bytes());
            value.write(&mut small);
            if small.len() >= 4096 - 16 {
                out.write_all(&small)?;
                small.clear();
            }
        }
        out.write_all(&small)
    }
    /// Read back what [`Self::write_run`] wrote for `k` entries.
    fn read_run(k: usize, from: &mut impl std::io::Read) -> std::io::Result<Self> {
        let mut packed = vec![0u8; k * T::WIDTH];
        from.read_exact(&mut packed)?;
        let mut valid = vec![0u8; k.div_ceil(8)];
        from.read_exact(&mut valid)?;
        let mut count = [0u8; 4];
        from.read_exact(&mut count)?;
        let count = u32::from_le_bytes(count) as usize;
        if count > k {
            return Err(std::io::Error::other("spilled run is corrupt"));
        }
        let mut raw = vec![0u8; count * (4 + T::RAW)];
        from.read_exact(&mut raw)?;
        let overflow = raw
            .chunks_exact(4 + T::RAW)
            .map(|c| {
                (
                    u32::from_le_bytes(c[..4].try_into().expect("checked width")),
                    T::read(&c[4..]),
                )
            })
            .collect();
        Ok(Self {
            packed,
            valid,
            overflow,
            len: k,
        })
    }
}

/// Place a shard's values at their entry ids in `packed` and `valid`
/// (`ids[k]` is the entry the shard's k-th value belongs to); every id must
/// be inside the columns.
fn scatter_values<T: Value>(
    packed: &mut [u8],
    valid: &mut [u8],
    part: &ShardColumn<T>,
    ids: &[u32],
) {
    for (k, &id) in ids.iter().enumerate() {
        let i = id as usize;
        packed[i * T::WIDTH..(i + 1) * T::WIDTH]
            .copy_from_slice(&part.packed[k * T::WIDTH..(k + 1) * T::WIDTH]);
        if part.valid[k / 8] & (1 << (k % 8)) != 0 {
            valid[i / 8] |= 1 << (i % 8);
        }
    }
}

/// The selected metadata columns of one builder shard.
pub(crate) struct ShardMeta {
    size: Option<ShardColumn<u64>>,
    modified: Option<ShardColumn<i64>>,
    created: Option<ShardColumn<i64>>,
    accessed: Option<ShardColumn<i64>>,
    attributes: Option<ShardColumn<u32>>,
}
impl ShardMeta {
    pub(crate) fn new(set: ColumnSet) -> Self {
        let col = |bit| set.contains(bit);
        Self {
            size: col(ColumnSet::SIZE).then(ShardColumn::new),
            modified: col(ColumnSet::MODIFIED).then(ShardColumn::new),
            created: col(ColumnSet::CREATED).then(ShardColumn::new),
            accessed: col(ColumnSet::ACCESSED).then(ShardColumn::new),
            attributes: col(ColumnSet::ATTRIBUTES).then(ShardColumn::new),
        }
    }
    pub(crate) fn push(&mut self, m: &EntryMetadata) {
        if let Some(c) = &mut self.size {
            c.push(m.size);
        }
        if let Some(c) = &mut self.modified {
            c.push(m.modified);
        }
        if let Some(c) = &mut self.created {
            c.push(m.created);
        }
        if let Some(c) = &mut self.accessed {
            c.push(m.accessed);
        }
        if let Some(c) = &mut self.attributes {
            c.push(m.attributes);
        }
    }
    pub(crate) fn reserve(&mut self, n: usize) {
        fn grow<T: Value>(c: &mut Option<ShardColumn<T>>, n: usize) {
            if let Some(c) = c {
                c.packed.reserve_exact(n * T::WIDTH);
                c.valid.reserve_exact(n / 8 + 1);
            }
        }
        grow(&mut self.size, n);
        grow(&mut self.modified, n);
        grow(&mut self.created, n);
        grow(&mut self.accessed, n);
        grow(&mut self.attributes, n);
    }
    pub(crate) fn heap_bytes(&self) -> usize {
        self.size.as_ref().map_or(0, ShardColumn::heap_bytes)
            + self.modified.as_ref().map_or(0, ShardColumn::heap_bytes)
            + self.created.as_ref().map_or(0, ShardColumn::heap_bytes)
            + self.accessed.as_ref().map_or(0, ShardColumn::heap_bytes)
            + self.attributes.as_ref().map_or(0, ShardColumn::heap_bytes)
    }
    /// Forget the values, keep the allocations (a recycled shard).
    pub(crate) fn clear(&mut self) {
        fn wipe<T: Value>(c: &mut Option<ShardColumn<T>>) {
            if let Some(c) = c {
                c.clear();
            }
        }
        wipe(&mut self.size);
        wipe(&mut self.modified);
        wipe(&mut self.created);
        wipe(&mut self.accessed);
        wipe(&mut self.attributes);
    }
    /// How many values of each column do not fit the packed width, in column
    /// bit order (size, modified, created, accessed, attributes; 0 for a
    /// column that is not collected).
    pub(crate) fn overflow_counts(&self) -> [usize; 5] {
        fn count<T>(c: &Option<ShardColumn<T>>) -> usize {
            c.as_ref().map_or(0, |c| c.overflow.len())
        }
        [
            count(&self.size),
            count(&self.modified),
            count(&self.created),
            count(&self.accessed),
            count(&self.attributes),
        ]
    }
    /// The selected columns as a spilled run, in column bit order.
    pub(crate) fn write_run(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        fn put<T: Value>(
            c: &Option<ShardColumn<T>>,
            out: &mut impl std::io::Write,
        ) -> std::io::Result<()> {
            c.as_ref().map_or(Ok(()), |c| c.write_run(out))
        }
        put(&self.size, out)?;
        put(&self.modified, out)?;
        put(&self.created, out)?;
        put(&self.accessed, out)?;
        put(&self.attributes, out)
    }
    /// Read back what [`Self::write_run`] wrote for `k` entries of `set`.
    pub(crate) fn read_run(
        set: ColumnSet,
        k: usize,
        from: &mut impl std::io::Read,
    ) -> std::io::Result<Self> {
        fn get<T: Value>(
            on: bool,
            k: usize,
            from: &mut impl std::io::Read,
        ) -> std::io::Result<Option<ShardColumn<T>>> {
            on.then(|| ShardColumn::read_run(k, from)).transpose()
        }
        Ok(Self {
            size: get(set.contains(ColumnSet::SIZE), k, from)?,
            modified: get(set.contains(ColumnSet::MODIFIED), k, from)?,
            created: get(set.contains(ColumnSet::CREATED), k, from)?,
            accessed: get(set.contains(ColumnSet::ACCESSED), k, from)?,
            attributes: get(set.contains(ColumnSet::ATTRIBUTES), k, from)?,
        })
    }
}

/// One metadata column of an index file that is being built: its packed
/// values and validity bitmap are regions of the file, and the exact
/// overflows (few) wait in the heap until every shard is placed.
struct FileColumn<'a, T> {
    count: &'a mut [u8],
    packed: &'a mut [u8],
    valid: &'a mut [u8],
    tail: &'a mut [u8],
    overflow: Vec<(u32, T)>,
}
impl<'a, T: Value> FileColumn<'a, T> {
    /// Split this column's region (see [`Column::write`]) for `n` entries
    /// and `k` overflows; `region` is exactly `column_len::<T>(n, k)` long.
    fn split(region: &'a mut [u8], n: usize, k: usize) -> Self {
        let (count, rest) = region.split_at_mut(4);
        let (packed, rest) = rest.split_at_mut(n * T::WIDTH);
        let (valid, tail) = rest.split_at_mut(n.div_ceil(8));
        debug_assert_eq!(tail.len(), k * (4 + T::RAW));
        Self {
            count,
            packed,
            valid,
            tail,
            overflow: Vec::with_capacity(k),
        }
    }
    fn scatter(&mut self, part: &ShardColumn<T>, ids: &[u32]) {
        scatter_values(self.packed, self.valid, part, ids);
        for &(k, value) in &part.overflow {
            self.overflow.push((ids[k as usize], value));
        }
    }
    /// Write the overflows (by entry id, as [`Column::seal`] orders them);
    /// `false` when their number is not the one the region was sized for.
    fn finish(mut self) -> bool {
        self.overflow.sort_unstable_by_key(|p| p.0);
        let k = self.overflow.len();
        if k * (4 + T::RAW) != self.tail.len() {
            return false;
        }
        self.count.copy_from_slice(&(k as u32).to_le_bytes());
        let (ids, values) = self.tail.split_at_mut(k * 4);
        for (slot, &(id, _)) in ids.as_chunks_mut::<4>().0.iter_mut().zip(&self.overflow) {
            slot.copy_from_slice(&id.to_le_bytes());
        }
        let mut raw = Vec::with_capacity(T::RAW);
        for (slot, &(_, value)) in values.chunks_exact_mut(T::RAW).zip(&self.overflow) {
            raw.clear();
            value.write(&mut raw);
            slot.copy_from_slice(&raw);
        }
        true
    }
}

/// Bytes of one column in a saved file: the overflow count, the packed
/// values, the validity bitmap and `k` overflows.
fn column_len<T: Value>(n: usize, k: usize) -> usize {
    4 + n * T::WIDTH + n.div_ceil(8) + k * (4 + T::RAW)
}

/// Bytes of the metadata payload of a saved file for `n` entries of `set`,
/// given each column's overflow count (column bit order).
pub(crate) fn payload_len(n: usize, set: ColumnSet, overflows: [usize; 5]) -> usize {
    let on = |bit| set.contains(bit);
    let mut total = 0;
    if on(ColumnSet::SIZE) {
        total += column_len::<u64>(n, overflows[0]);
    }
    if on(ColumnSet::MODIFIED) {
        total += column_len::<i64>(n, overflows[1]);
    }
    if on(ColumnSet::CREATED) {
        total += column_len::<i64>(n, overflows[2]);
    }
    if on(ColumnSet::ACCESSED) {
        total += column_len::<i64>(n, overflows[3]);
    }
    if on(ColumnSet::ATTRIBUTES) {
        total += column_len::<u32>(n, overflows[4]);
    }
    total
}

/// The metadata payload of an index file that is being built: the selected
/// columns, placed shard by shard straight into the file's region.
pub(crate) struct FileMeta<'a> {
    size: Option<FileColumn<'a, u64>>,
    modified: Option<FileColumn<'a, i64>>,
    created: Option<FileColumn<'a, i64>>,
    accessed: Option<FileColumn<'a, i64>>,
    attributes: Option<FileColumn<'a, u32>>,
}
impl<'a> FileMeta<'a> {
    /// Split `region` (exactly [`payload_len`] bytes, zeroed) into columns.
    pub(crate) fn split(
        region: &'a mut [u8],
        n: usize,
        set: ColumnSet,
        overflows: [usize; 5],
    ) -> Self {
        fn take<'a, T: Value>(
            on: bool,
            rest: &mut &'a mut [u8],
            n: usize,
            k: usize,
        ) -> Option<FileColumn<'a, T>> {
            on.then(|| {
                let (mine, tail) = std::mem::take(rest).split_at_mut(column_len::<T>(n, k));
                *rest = tail;
                FileColumn::split(mine, n, k)
            })
        }
        let mut rest = region;
        let size = take(set.contains(ColumnSet::SIZE), &mut rest, n, overflows[0]);
        let modified = take(
            set.contains(ColumnSet::MODIFIED),
            &mut rest,
            n,
            overflows[1],
        );
        let created = take(set.contains(ColumnSet::CREATED), &mut rest, n, overflows[2]);
        let accessed = take(
            set.contains(ColumnSet::ACCESSED),
            &mut rest,
            n,
            overflows[3],
        );
        let attributes = take(
            set.contains(ColumnSet::ATTRIBUTES),
            &mut rest,
            n,
            overflows[4],
        );
        debug_assert!(rest.is_empty());
        Self {
            size,
            modified,
            created,
            accessed,
            attributes,
        }
    }
    /// Place one shard's values; `ids[k]` is the entry its k-th value is
    /// for, and every id must be inside the columns.
    pub(crate) fn scatter(&mut self, shard: &ShardMeta, ids: &[u32]) {
        fn put<T: Value>(
            to: &mut Option<FileColumn<'_, T>>,
            from: &Option<ShardColumn<T>>,
            ids: &[u32],
        ) {
            if let (Some(to), Some(from)) = (to, from) {
                to.scatter(from, ids);
            }
        }
        put(&mut self.size, &shard.size, ids);
        put(&mut self.modified, &shard.modified, ids);
        put(&mut self.created, &shard.created, ids);
        put(&mut self.accessed, &shard.accessed, ids);
        put(&mut self.attributes, &shard.attributes, ids);
    }
    /// Write the overflows; `false` when a column got a different number of
    /// them than its region was sized for.
    pub(crate) fn finish(self) -> bool {
        fn end<T: Value>(c: Option<FileColumn<'_, T>>) -> bool {
            c.is_none_or(FileColumn::finish)
        }
        end(self.size)
            & end(self.modified)
            & end(self.created)
            & end(self.accessed)
            & end(self.attributes)
    }
}

/// The final columns while the freeze places the shards' values in them.
pub(crate) struct MetadataFill {
    size: Option<Column<u64>>,
    modified: Option<Column<i64>>,
    created: Option<Column<i64>>,
    accessed: Option<Column<i64>>,
    attributes: Option<Column<u32>>,
}
impl MetadataFill {
    /// Place one shard's values; `ids[k]` is the entry its k-th value is for.
    pub(crate) fn scatter(&mut self, shard: &ShardMeta, ids: &[u32]) {
        fn put<T: Value>(to: &mut Option<Column<T>>, from: &Option<ShardColumn<T>>, ids: &[u32]) {
            if let (Some(to), Some(from)) = (to, from) {
                to.scatter(from, ids);
            }
        }
        put(&mut self.size, &shard.size, ids);
        put(&mut self.modified, &shard.modified, ids);
        put(&mut self.created, &shard.created, ids);
        put(&mut self.accessed, &shard.accessed, ids);
        put(&mut self.attributes, &shard.attributes, ids);
    }
    pub(crate) fn finish(self) -> MetadataColumns {
        MetadataColumns {
            size: self.size.map(Column::seal),
            modified: self.modified.map(Column::seal),
            created: self.created.map(Column::seal),
            accessed: self.accessed.map(Column::seal),
            attributes: self.attributes.map(Column::seal),
        }
    }
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct KeyId32 {
    key: u32,
    id: u32,
}
// SAFETY: `repr(C)`, plain integers only, no padding (4 + 4 bytes).
unsafe impl crate::store::Plain for KeyId32 {}
const _: () = assert!(size_of::<KeyId32>() == 8);

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct KeyId64 {
    key: u64,
    id: u32,
    _pad: u32,
}
// SAFETY: `repr(C)`, plain integers only, no padding (8 + 4 + 4 bytes).
unsafe impl crate::store::Plain for KeyId64 {}
const _: () = assert!(size_of::<KeyId64>() == 16);

trait RadixPair: crate::store::Plain + Default {
    const PASSES: usize;
    fn make(key: u64, id: u32) -> Self;
    fn key(self) -> u64;
    fn id(self) -> u32;
    fn with_id(self, id: u32) -> Self;
    #[inline]
    fn byte(self, pass: usize) -> usize {
        ((self.key() >> (pass * 8)) & 0xFF) as usize
    }
}

impl RadixPair for KeyId32 {
    const PASSES: usize = 4;
    #[inline]
    fn make(key: u64, id: u32) -> Self {
        Self {
            key: key as u32,
            id,
        }
    }
    #[inline]
    fn key(self) -> u64 {
        u64::from(self.key)
    }
    #[inline]
    fn id(self) -> u32 {
        self.id
    }
    #[inline]
    fn with_id(self, id: u32) -> Self {
        Self { key: self.key, id }
    }
}

impl RadixPair for KeyId64 {
    const PASSES: usize = 5;
    #[inline]
    fn make(key: u64, id: u32) -> Self {
        Self { key, id, _pad: 0 }
    }
    #[inline]
    fn key(self) -> u64 {
        self.key
    }
    #[inline]
    fn id(self) -> u32 {
        self.id
    }
    #[inline]
    fn with_id(self, id: u32) -> Self {
        Self {
            key: self.key,
            id,
            _pad: 0,
        }
    }
}

/// Disjoint-slice writer handle for parallel radix scatter passes.
#[derive(Clone, Copy)]
struct DisjointPtr<T>(*mut T);
// SAFETY: callers only hand out non-overlapping index intervals per worker.
unsafe impl<T: Send> Send for DisjointPtr<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Sync for DisjointPtr<T> {}
impl<T: Copy> DisjointPtr<T> {
    /// # Safety
    /// `idx` must be in-bounds of the backing slice and exclusively owned by
    /// the calling worker (disjoint from every other concurrent writer).
    #[inline]
    unsafe fn write(self, idx: usize, val: T) {
        unsafe { self.0.add(idx).write(val) };
    }
}

const RADIX_ID_MASK: u32 = (1 << 30) - 1;
const RADIX_TAG_MASK: u32 = 3 << 30;
const RADIX_TAG_NORMAL: u32 = 0;
const RADIX_TAG_NEG: u32 = 1 << 30;
const RADIX_TAG_POS: u32 = 2 << 30;
const RADIX_TAG_UNK: u32 = 3 << 30;
const RADIX_PARALLEL_MIN: usize = 65_536;

fn sort_worker_count(n: usize) -> usize {
    if n < RADIX_PARALLEL_MIN {
        1
    } else {
        std::thread::available_parallelism()
            .map_or(1, |p| p.get())
            .clamp(1, 4)
    }
}

fn take<'a>(data: &'a [u8], at: &mut usize, n: usize) -> Result<&'a [u8], LoadError> {
    let end = at
        .checked_add(n)
        .ok_or(LoadError::Corrupt("column size overflow"))?;
    let result = data.get(*at..end).ok_or(LoadError::Truncated)?;
    *at = end;
    Ok(result)
}
impl<T: Value> Column<T> {
    fn check_live(&self) -> Result<(), PreparationCancelled> {
        if self.signal.retired.load(AtomicOrdering::Relaxed)
            || (!self.signal.pinned.load(AtomicOrdering::Relaxed)
                && !self
                    .signal
                    .requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .any(|cancel| !cancel.load(AtomicOrdering::Relaxed)))
        {
            return Err(PreparationCancelled);
        }
        Ok(())
    }
    // Stable name ties, one reusable half-size scratch buffer, and bounded
    // cancellation even in panic=abort builds. Only the small leaf sorts use
    // the standard library; merges check every PREPARE_INTERVAL output ids.
    fn sort_ids(
        &self,
        ids: &mut [u32],
        scratch: &mut [u32],
        check: &mut impl FnMut() -> Result<(), PreparationCancelled>,
    ) -> Result<(), PreparationCancelled> {
        check()?;
        if ids.len() <= PREPARE_INTERVAL {
            ids.sort_by(|&a, &b| self.cmp(a, b));
            return check();
        }
        let mid = ids.len() / 2;
        let (left, right) = ids.split_at_mut(mid);
        self.sort_ids(left, scratch, check)?;
        self.sort_ids(right, scratch, check)?;
        if self.cmp(ids[mid - 1], ids[mid]) != Ordering::Greater {
            return check();
        }
        for (i, chunk) in ids[..mid].chunks(PREPARE_INTERVAL).enumerate() {
            check()?;
            let at = i * PREPARE_INTERVAL;
            scratch[at..at + chunk.len()].copy_from_slice(chunk);
        }
        let (mut left, mut right, mut out) = (0, mid, 0usize);
        while left < mid {
            if out.is_multiple_of(PREPARE_INTERVAL) {
                check()?;
            }
            if right == ids.len() || self.cmp(scratch[left], ids[right]) != Ordering::Greater {
                ids[out] = scratch[left];
                left += 1;
            } else {
                ids[out] = ids[right];
                right += 1;
            }
            out += 1;
        }
        check()
    }
    /// An all-absent column of `n` entries, filled by [`Column::scatter`].
    fn with_len(n: usize) -> Self {
        Self {
            packed: vec![0; n * T::WIDTH].into(),
            valid: vec![0; n.div_ceil(8)].into(),
            overflow_ids: Vec::new(),
            overflow_values: Vec::new(),
            order: OnceLock::new(),
            scratch: OnceLock::new(),
            signal: Arc::default(),
        }
    }
    /// Place a shard's values at their entry ids (`ids[k]` is the entry the
    /// shard's k-th value belongs to).
    fn scatter(&mut self, part: &ShardColumn<T>, ids: &[u32]) {
        scatter_values(
            &mut self.packed.owned_mut(),
            &mut self.valid.owned_mut(),
            part,
            ids,
        );
        for &(k, value) in &part.overflow {
            self.overflow_ids.push(ids[k as usize]);
            self.overflow_values.push(value);
        }
    }
    /// Overflows arrive shard by shard; the column keeps them in id order.
    fn seal(mut self) -> Arc<Self> {
        let mut pairs: Vec<(u32, T)> = self
            .overflow_ids
            .drain(..)
            .zip(self.overflow_values.drain(..))
            .collect();
        pairs.sort_unstable_by_key(|p| p.0);
        for (id, value) in pairs {
            self.overflow_ids.push(id);
            self.overflow_values.push(value);
        }
        self.overflow_ids.shrink_to_fit();
        self.overflow_values.shrink_to_fit();
        Arc::new(self)
    }
    fn code(&self, id: usize) -> u64 {
        let mut bytes = [0; 8];
        bytes[..T::WIDTH].copy_from_slice(&self.packed[id * T::WIDTH..(id + 1) * T::WIDTH]);
        u64::from_le_bytes(bytes)
    }
    fn get(&self, id: u32) -> Option<T> {
        let i = id as usize;
        if self.valid[i / 8] & (1 << (i % 8)) == 0 {
            return None;
        }
        let code = self.code(i);
        if code == T::MAX
            && let Ok(slot) = self.overflow_ids.binary_search(&id)
        {
            return Some(self.overflow_values[slot]);
        }
        Some(T::unpack(code))
    }
    fn cmp(&self, a: u32, b: u32) -> Ordering {
        match (self.get(a), self.get(b)) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            _ => Ordering::Equal,
        }
    }
    #[cfg(test)]
    fn request(self: &Arc<Self>, names: Arc<Col<u32>>) -> SortStatus {
        self.request_using(names, || {})
    }
    #[cfg(any(test, feature = "test-hooks"))]
    fn request_using(
        self: &Arc<Self>,
        names: Arc<Col<u32>>,
        before: impl FnOnce() + Send + 'static,
    ) -> SortStatus {
        self.request_for(names, None, before)
    }
    /// Stable, cancellable, zero-heap merge sort for overflow slices using an
    /// already-allocated scratch slice of the same length.
    fn sort_pairs<P: RadixPair>(
        &self,
        pairs: &mut [P],
        scratch: &mut [P],
    ) -> Result<(), PreparationCancelled> {
        self.check_live()?;
        if pairs.len() <= PREPARE_INTERVAL {
            pairs.sort_by(|a, b| self.cmp(a.id(), b.id()));
            return self.check_live();
        }
        let mid = pairs.len() / 2;
        let (left, right) = pairs.split_at_mut(mid);
        let rlen = right.len();
        self.sort_pairs(left, &mut scratch[..mid])?;
        self.sort_pairs(right, &mut scratch[..rlen])?;
        if self.cmp(pairs[mid - 1].id(), pairs[mid].id()) != Ordering::Greater {
            return self.check_live();
        }
        for (i, chunk) in pairs[..mid].chunks(PREPARE_INTERVAL).enumerate() {
            self.check_live()?;
            let at = i * PREPARE_INTERVAL;
            scratch[at..at + chunk.len()].copy_from_slice(chunk);
        }
        let (mut l, mut r, mut out) = (0, mid, 0usize);
        while l < mid {
            if out.is_multiple_of(PREPARE_INTERVAL) {
                self.check_live()?;
            }
            if r == pairs.len() || self.cmp(scratch[l].id(), pairs[r].id()) != Ordering::Greater {
                pairs[out] = scratch[l];
                l += 1;
            } else {
                pairs[out] = pairs[r];
                r += 1;
            }
            out += 1;
        }
        self.check_live()
    }

    fn build_order(
        &self,
        names: &[u32],
        dir: Option<&std::path::Path>,
    ) -> Result<PackedIds, PreparationCancelled> {
        let n = names.len();
        if n <= PREPARE_INTERVAL || n >= (1 << 30) {
            let mut ids_buf = crate::store::Scratch::<u32>::zeroed(n, dir);
            let ids = ids_buf.as_mut_slice();
            for (i, chunk) in names.chunks(PREPARE_INTERVAL).enumerate() {
                self.check_live()?;
                let at = i * PREPARE_INTERVAL;
                ids[at..at + chunk.len()].copy_from_slice(chunk);
            }
            self.check_live()?;
            let mut scratch = crate::store::Scratch::<u32>::zeroed(
                if ids.len() > PREPARE_INTERVAL {
                    ids.len() / 2
                } else {
                    0
                },
                dir,
            );
            self.sort_ids(ids, scratch.as_mut_slice(), &mut || self.check_live())?;
            drop(scratch);
            self.check_live()?;
            let known = ids.partition_point(|&id| self.get(id).is_some());
            return PackedIds::from_ids(
                ids,
                known,
                |i| i == 0 || self.cmp(ids[i - 1], ids[i]) != Ordering::Equal,
                || self.check_live(),
                dir,
            );
        }
        if T::WIDTH <= 4 {
            self.build_order_radix::<KeyId32>(names, dir)
        } else {
            self.build_order_radix::<KeyId64>(names, dir)
        }
    }

    /// Parallel, stable, cancellable LSD radix sort over packed unsigned keys,
    /// keeping temporary buffers in file-backed `Scratch` maps (0 per-entry
    /// private heap) while preserving exact name-order tie-breaking and
    /// signed/large overflows.
    fn build_order_radix<P: RadixPair>(
        &self,
        names: &[u32],
        dir: Option<&std::path::Path>,
    ) -> Result<PackedIds, PreparationCancelled> {
        let n = names.len();
        let workers = sort_worker_count(n);
        let chunk = n.div_ceil(workers);
        let mut buf_a = crate::store::Scratch::<P>::zeroed(n, dir);
        let mut buf_b = crate::store::Scratch::<P>::zeroed(n, dir);
        let aborted = AtomicBool::new(false);
        let has_overflows = !self.overflow_ids.is_empty();

        // Pass 1: gather (key, tagged_id) once per entry, classify into
        // neg/normal/pos/unknown, and build per-worker byte histograms.
        let mut worker_counts = vec![[0usize; 4]; workers];
        let mut worker_hists = vec![vec![[0usize; 256]; P::PASSES]; workers];
        let mut worker_minmax = vec![(0u64, u64::MAX); workers];
        {
            let a_slice = buf_a.as_mut_slice();
            std::thread::scope(|s| {
                let mut a_rest = a_slice;
                for (w, ((counts, hists), minmax)) in worker_counts
                    .iter_mut()
                    .zip(worker_hists.iter_mut())
                    .zip(worker_minmax.iter_mut())
                    .enumerate()
                {
                    let start = (w * chunk).min(n);
                    let end = (start + chunk).min(n);
                    let len = end - start;
                    let (a_chunk, tail) = a_rest.split_at_mut(len);
                    a_rest = tail;
                    let name_chunk = &names[start..end];
                    let aborted = &aborted;
                    let mut work = move || {
                        let (mut or_k, mut and_k) = (0u64, u64::MAX);
                        for (i, (&id, slot)) in
                            name_chunk.iter().zip(a_chunk.iter_mut()).enumerate()
                        {
                            if i.is_multiple_of(PREPARE_INTERVAL)
                                && (aborted.load(AtomicOrdering::Relaxed)
                                    || self.check_live().is_err())
                            {
                                aborted.store(true, AtomicOrdering::Relaxed);
                                return;
                            }
                            let idx = id as usize;
                            if self.valid[idx / 8] & (1 << (idx % 8)) == 0 {
                                *slot = P::make(0, id | RADIX_TAG_UNK);
                                counts[3] += 1;
                                continue;
                            }
                            let code = self.code(idx);
                            if has_overflows
                                && code == T::MAX
                                && let Ok(ov) = self.overflow_ids.binary_search(&id)
                            {
                                if self.overflow_values[ov].is_negative() {
                                    *slot = P::make(0, id | RADIX_TAG_NEG);
                                    counts[0] += 1;
                                } else {
                                    *slot = P::make(0, id | RADIX_TAG_POS);
                                    counts[2] += 1;
                                }
                                continue;
                            }
                            let pair = P::make(code, id | RADIX_TAG_NORMAL);
                            *slot = pair;
                            counts[1] += 1;
                            or_k |= code;
                            and_k &= code;
                            for (p, hist) in hists.iter_mut().enumerate() {
                                hist[pair.byte(p)] += 1;
                            }
                        }
                        *minmax = (or_k, and_k);
                    };
                    if workers == 1 {
                        work();
                    } else {
                        s.spawn(work);
                    }
                }
            });
        }
        if aborted.load(AtomicOrdering::Relaxed) || self.check_live().is_err() {
            return Err(PreparationCancelled);
        }

        let mut total_neg = 0usize;
        let mut total_norm = 0usize;
        let mut total_pos = 0usize;
        let mut or_all = 0u64;
        let mut and_all = u64::MAX;
        for (c, &(o, a)) in worker_counts.iter().zip(&worker_minmax) {
            total_neg += c[0];
            total_norm += c[1];
            total_pos += c[2];
            if c[1] > 0 {
                or_all |= o;
                and_all &= a;
            }
        }
        let neg_end = total_neg;
        let norm_end = neg_end + total_norm;
        let known = norm_end + total_pos;

        let diff = if total_norm > 1 { or_all ^ and_all } else { 0 };
        let mut active_passes = Vec::with_capacity(P::PASSES);
        for p in 0..P::PASSES {
            if (diff >> (p * 8)) & 0xFF != 0 {
                active_passes.push(p);
            }
        }

        // Compute per-worker write cursors for Pass 2: partition [neg | norm | pos | unk]
        // and simultaneously perform active_passes[0] (if any) on norm.
        let first_pass = active_passes.first().copied();
        let mut neg_off = vec![0usize; workers];
        let mut pos_off = vec![0usize; workers];
        let mut unk_off = vec![0usize; workers];
        let mut norm_off = vec![0usize; workers];
        let mut norm_bucket_off = vec![[0usize; 256]; workers];
        {
            let (mut cn, mut cm, mut cp, mut cu) = (0, neg_end, norm_end, known);
            for w in 0..workers {
                neg_off[w] = cn;
                norm_off[w] = cm;
                pos_off[w] = cp;
                unk_off[w] = cu;
                cn += worker_counts[w][0];
                cm += worker_counts[w][1];
                cp += worker_counts[w][2];
                cu += worker_counts[w][3];
            }
            if let Some(p0) = first_pass {
                let mut cur = neg_end;
                for b in 0..256 {
                    for w in 0..workers {
                        norm_bucket_off[w][b] = cur;
                        cur += worker_hists[w][p0][b];
                    }
                }
            }
        }
        drop(worker_hists);

        // Pass 2: partition buf_a -> buf_b (stripping tags) + first radix pass on norm.
        {
            let a_slice: &[P] = &buf_a;
            let b_ptr = DisjointPtr(buf_b.as_mut_slice().as_mut_ptr());
            std::thread::scope(|s| {
                for w in 0..workers {
                    let start = (w * chunk).min(n);
                    let end = (start + chunk).min(n);
                    let src = &a_slice[start..end];
                    let mut cn = neg_off[w];
                    let mut cm = norm_off[w];
                    let mut cp = pos_off[w];
                    let mut cu = unk_off[w];
                    let mut buckets = norm_bucket_off[w];
                    let aborted = &aborted;
                    let mut work = move || {
                        for (i, &pair) in src.iter().enumerate() {
                            if i.is_multiple_of(PREPARE_INTERVAL)
                                && (aborted.load(AtomicOrdering::Relaxed)
                                    || self.check_live().is_err())
                            {
                                aborted.store(true, AtomicOrdering::Relaxed);
                                return;
                            }
                            let raw_id = pair.id() & RADIX_ID_MASK;
                            let clean = pair.with_id(raw_id);
                            let dst_idx = match pair.id() & RADIX_TAG_MASK {
                                RADIX_TAG_NORMAL => {
                                    if let Some(p0) = first_pass {
                                        let b = clean.byte(p0);
                                        let at = buckets[b];
                                        buckets[b] = at + 1;
                                        at
                                    } else {
                                        let at = cm;
                                        cm += 1;
                                        at
                                    }
                                }
                                RADIX_TAG_NEG => {
                                    let at = cn;
                                    cn += 1;
                                    at
                                }
                                RADIX_TAG_POS => {
                                    let at = cp;
                                    cp += 1;
                                    at
                                }
                                _ => {
                                    let at = cu;
                                    cu += 1;
                                    at
                                }
                            };
                            // SAFETY: each worker's partition and per-bucket ranges
                            // are mutually disjoint prefix sums covering 0..n.
                            unsafe { b_ptr.write(dst_idx, clean) };
                        }
                    };
                    if workers == 1 {
                        work();
                    } else {
                        s.spawn(work);
                    }
                }
            });
        }
        if aborted.load(AtomicOrdering::Relaxed) || self.check_live().is_err() {
            return Err(PreparationCancelled);
        }

        // Overflow regions (usually empty, but NTFS can have pre-1970 FILETIMEs):
        // stable, cancellable, zero-heap merge sort using unused slices of `buf_a`.
        if total_neg > 1 {
            self.sort_pairs(
                &mut buf_b.as_mut_slice()[..neg_end],
                &mut buf_a.as_mut_slice()[..neg_end],
            )?;
        }
        if total_pos > 1 {
            self.sort_pairs(
                &mut buf_b.as_mut_slice()[norm_end..known],
                &mut buf_a.as_mut_slice()[norm_end..known],
            )?;
        }

        // Remaining radix passes over ONLY the normal range [neg_end..norm_end].
        let mut norm_in_a = false;
        for &pass in active_passes.iter().skip(1) {
            let (src_norm, dst_norm) = if norm_in_a {
                (
                    &buf_a[neg_end..norm_end],
                    &mut buf_b.as_mut_slice()[neg_end..norm_end],
                )
            } else {
                (
                    &buf_b[neg_end..norm_end],
                    &mut buf_a.as_mut_slice()[neg_end..norm_end],
                )
            };
            let m = src_norm.len();
            let p_workers = sort_worker_count(m);
            let p_chunk = m.div_ceil(p_workers);
            let mut hists = vec![[0usize; 256]; p_workers];
            std::thread::scope(|s| {
                for (w, hist) in hists.iter_mut().enumerate() {
                    let start = (w * p_chunk).min(m);
                    let end = (start + p_chunk).min(m);
                    let slice = &src_norm[start..end];
                    let aborted = &aborted;
                    let mut work = move || {
                        for (i, &pair) in slice.iter().enumerate() {
                            if i.is_multiple_of(PREPARE_INTERVAL)
                                && (aborted.load(AtomicOrdering::Relaxed)
                                    || self.check_live().is_err())
                            {
                                aborted.store(true, AtomicOrdering::Relaxed);
                                return;
                            }
                            hist[pair.byte(pass)] += 1;
                        }
                    };
                    if p_workers == 1 {
                        work();
                    } else {
                        s.spawn(work);
                    }
                }
            });
            if aborted.load(AtomicOrdering::Relaxed) || self.check_live().is_err() {
                return Err(PreparationCancelled);
            }
            let mut offsets = vec![[0usize; 256]; p_workers];
            let mut cur = 0usize;
            for b in 0..256 {
                for w in 0..p_workers {
                    offsets[w][b] = cur;
                    cur += hists[w][b];
                }
            }
            let dst_ptr = DisjointPtr(dst_norm.as_mut_ptr());
            std::thread::scope(|s| {
                for (w, mut buckets) in offsets.into_iter().enumerate() {
                    let start = (w * p_chunk).min(m);
                    let end = (start + p_chunk).min(m);
                    let slice = &src_norm[start..end];
                    let aborted = &aborted;
                    let mut work = move || {
                        for (i, &pair) in slice.iter().enumerate() {
                            if i.is_multiple_of(PREPARE_INTERVAL)
                                && (aborted.load(AtomicOrdering::Relaxed)
                                    || self.check_live().is_err())
                            {
                                aborted.store(true, AtomicOrdering::Relaxed);
                                return;
                            }
                            let b = pair.byte(pass);
                            let at = buckets[b];
                            buckets[b] = at + 1;
                            // SAFETY: each worker writes strictly to its own
                            // disjoint prefix-sum bucket subranges of dst_norm.
                            unsafe { dst_ptr.write(at, pair) };
                        }
                    };
                    if p_workers == 1 {
                        work();
                    } else {
                        s.spawn(work);
                    }
                }
            });
            if aborted.load(AtomicOrdering::Relaxed) || self.check_live().is_err() {
                return Err(PreparationCancelled);
            }
            norm_in_a = !norm_in_a;
        }

        // Final pass: pack PackedIds in parallel with exact group-start bits.
        // Drop `buf_a` before allocating `out` when it is no longer needed,
        // reducing peak temporary disk usage.
        let buf_a = if norm_in_a {
            Some(buf_a)
        } else {
            drop(buf_a);
            None
        };
        let width = PackedIds::width(n);
        let flag = 1u64 << (width * 8 - 1);
        let mut out = crate::store::Scratch::<u8>::zeroed(n * width, dir);
        {
            let a_slice: &[P] = buf_a.as_deref().unwrap_or(&[]);
            let b_slice: &[P] = &buf_b;
            let entry_at = |i: usize| -> P {
                if norm_in_a && i >= neg_end && i < norm_end {
                    a_slice[i]
                } else {
                    b_slice[i]
                }
            };
            let out_slice = out.as_mut_slice();
            std::thread::scope(|s| {
                let mut rest = out_slice;
                for w in 0..workers {
                    let start = (w * chunk).min(n);
                    let end = (start + chunk).min(n);
                    let (dst, tail) = rest.split_at_mut((end - start) * width);
                    rest = tail;
                    let aborted = &aborted;
                    let mut work = move || {
                        for (local, i) in (start..end).enumerate() {
                            if local.is_multiple_of(PREPARE_INTERVAL)
                                && (aborted.load(AtomicOrdering::Relaxed)
                                    || self.check_live().is_err())
                            {
                                aborted.store(true, AtomicOrdering::Relaxed);
                                return;
                            }
                            let cur = entry_at(i);
                            let is_start = if i == 0 {
                                true
                            } else if i > neg_end && i < norm_end {
                                entry_at(i - 1).key() != cur.key()
                            } else if i > known {
                                false
                            } else {
                                self.cmp(entry_at(i - 1).id(), cur.id()) != Ordering::Equal
                            };
                            let code = u64::from(cur.id()) | if is_start { flag } else { 0 };
                            dst[local * width..(local + 1) * width]
                                .copy_from_slice(&code.to_le_bytes()[..width]);
                        }
                    };
                    if workers == 1 {
                        work();
                    } else {
                        s.spawn(work);
                    }
                }
            });
        }
        if aborted.load(AtomicOrdering::Relaxed) || self.check_live().is_err() {
            return Err(PreparationCancelled);
        }
        Ok(PackedIds {
            bytes: out.freeze(),
            width,
            known,
        })
    }

    fn request_for(
        self: &Arc<Self>,
        names: Arc<Col<u32>>,
        cancel: Option<Arc<AtomicBool>>,
        before: impl FnOnce() + Send + 'static,
    ) -> SortStatus {
        let status = self.signal.status();
        if matches!(status, SortStatus::Ready | SortStatus::Failed) {
            return status;
        }
        // Admission and completion share this lock: a live request arriving
        // while cancellation unwinds must either keep this worker or start one.
        let mut requests = self
            .signal
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let status = self.signal.status();
        if !matches!(status, SortStatus::Unprepared | SortStatus::Pending)
            || cancel
                .as_ref()
                .is_some_and(|c| c.load(AtomicOrdering::Relaxed))
        {
            return status;
        }
        if let Some(cancel) = cancel {
            requests.retain(|c| !c.load(AtomicOrdering::Relaxed));
            if !requests.iter().any(|c| Arc::ptr_eq(c, &cancel)) {
                requests.push(cancel);
            }
        } else {
            self.signal.pinned.store(true, AtomicOrdering::Relaxed);
        }
        if self
            .signal
            .state
            .compare_exchange(0, 1, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_ok()
        {
            let column = self.clone();
            let launched = std::thread::Builder::new()
                .name("ferrow-sort".into())
                .spawn(move || {
                    let signal = column.signal.clone();
                    let mut before = Some(before);
                    loop {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if let Some(before) = before.take() {
                                before();
                            }
                            column.check_live()?;
                            let dir = column.scratch.get().map(std::path::PathBuf::as_path);
                            let order = column.build_order(&names, dir)?;
                            column.check_live()?;
                            let _ = column.order.set(order);
                            Ok::<_, PreparationCancelled>(())
                        }));
                        let state = match result {
                            Ok(Ok(())) => 2,
                            Ok(Err(_)) => 0,
                            Err(_) => 3,
                        };
                        let mut requests =
                            signal.requests.lock().unwrap_or_else(|e| e.into_inner());
                        if state == 0
                            && !column.signal.retired.load(AtomicOrdering::Relaxed)
                            && (column.signal.pinned.load(AtomicOrdering::Relaxed)
                                || requests.iter().any(|c| !c.load(AtomicOrdering::Relaxed)))
                        {
                            // New demand arrived after the cancellation checkpoint.
                            // Old scratch has already dropped; reuse this worker.
                            continue;
                        }
                        *requests = Vec::new();
                        column.signal.pinned.store(false, AtomicOrdering::Relaxed);
                        // A completion ticket retains only the small signal, never
                        // retired columns or the name permutation.
                        drop(column);
                        drop(names);
                        // Finish under the admission lock so no request observes a
                        // pending worker that has already decided to stop.
                        signal.finish(state);
                        drop(requests);
                        break;
                    }
                });
            if launched.is_err() {
                *requests = Vec::new();
                self.signal.pinned.store(false, AtomicOrdering::Relaxed);
                self.signal.finish(3);
            }
        }
        self.signal.status()
    }
    fn heap_bytes(&self) -> usize {
        self.heap_parts().iter().map(|&(_, bytes)| bytes).sum()
    }
    /// The parts of [`Self::heap_bytes`], by capacity: packed values,
    /// validity bitmap, exact overflows, the cached sort order (zero until
    /// prepared) and the fixed objects.
    fn heap_parts(&self) -> [(&'static str, usize); 5] {
        [
            ("values", self.packed.heap_bytes()),
            ("validity", self.valid.heap_bytes()),
            (
                "overflow",
                self.overflow_ids.capacity() * 4 + self.overflow_values.capacity() * T::RAW,
            ),
            (
                "order",
                self.order.get().map_or(0, |o| o.bytes.heap_bytes()),
            ),
            (
                "objects",
                std::mem::size_of::<Self>()
                    + std::mem::size_of::<Signal>()
                    + self
                        .signal
                        .requests
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .capacity()
                        * std::mem::size_of::<Arc<AtomicBool>>()
                    + 4 * std::mem::size_of::<usize>(),
            ),
        ]
    }
    fn mapped_bytes(&self) -> usize {
        self.packed.mapped_bytes()
            + self.valid.mapped_bytes()
            + self.order.get().map_or(0, |o| o.bytes.mapped_bytes())
    }
    fn serialized_len(&self) -> usize {
        4 + self.packed.len() + self.valid.len() + self.overflow_ids.len() * (4 + T::RAW)
    }
    fn write(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(&(self.overflow_ids.len() as u32).to_le_bytes())?;
        out.write_all(&self.packed)?;
        out.write_all(&self.valid)?;
        let mut small = Vec::with_capacity(4096);
        for id in &self.overflow_ids {
            small.extend_from_slice(&id.to_le_bytes());
            if small.len() >= 4096 - 8 {
                out.write_all(&small)?;
                small.clear();
            }
        }
        for value in &self.overflow_values {
            value.write(&mut small);
            if small.len() >= 4096 - 16 {
                out.write_all(&small)?;
                small.clear();
            }
        }
        out.write_all(&small)
    }
    /// Read one column from `data` at `at`. With `map` (whose bytes `data`
    /// is), the packed values and the validity bitmap stay in the map.
    fn read(
        data: &[u8],
        at: &mut usize,
        n: usize,
        map: Option<&Arc<Mmap>>,
        validate: bool,
    ) -> Result<Arc<Self>, LoadError> {
        let k = u32::from_le_bytes(take(data, at, 4)?.try_into().expect("checked width")) as usize;
        if k > n {
            return Err(LoadError::Corrupt("too many metadata overflows"));
        }
        let section = |at: &mut usize, len: usize| -> Result<Col<u8>, LoadError> {
            let start = *at;
            let bytes = take(data, at, len)?;
            Ok(match map {
                Some(map) => {
                    Col::mapped(map, start, len).ok_or(LoadError::Corrupt("misaligned section"))?
                }
                None => bytes.to_vec().into(),
            })
        };
        let packed = section(at, n * T::WIDTH)?;
        let valid = section(at, n.div_ceil(8))?;
        let overflow_ids: Vec<_> = take(data, at, k * 4)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| u32::from_le_bytes(*b))
            .collect();
        let overflow_values = take(data, at, k * T::RAW)?
            .chunks_exact(T::RAW)
            .map(T::read)
            .collect();
        let c = Self {
            packed,
            valid,
            overflow_ids,
            overflow_values,
            order: OnceLock::new(),
            scratch: OnceLock::new(),
            signal: Arc::default(),
        };
        if !validate {
            return Ok(Arc::new(c));
        }
        if !n.is_multiple_of(8) && c.valid.last().is_some_and(|v| *v >> (n % 8) != 0) {
            return Err(LoadError::Corrupt("noncanonical validity bitmap"));
        }
        const VALID_CHUNK_BYTES: usize = 8_192;
        let check_chunk = |chunk_idx: usize, chunk: &[u8]| -> Result<(), LoadError> {
            let base_byte = chunk_idx * VALID_CHUNK_BYTES;
            for (offset, &mask) in chunk.iter().enumerate() {
                if mask == 255 {
                    continue;
                }
                let byte = base_byte + offset;
                for bit in 0..8usize {
                    let i = byte * 8 + bit;
                    if i < n && (mask & 1u8.wrapping_shl(bit as u32)) == 0 && c.code(i) != 0 {
                        return Err(LoadError::Corrupt("noncanonical unknown metadata"));
                    }
                }
            }
            Ok(())
        };
        if c.valid.len() >= VALID_CHUNK_BYTES * 2 {
            use rayon::prelude::*;
            c.valid
                .par_chunks(VALID_CHUNK_BYTES)
                .enumerate()
                .try_for_each(|(idx, chunk)| check_chunk(idx, chunk))?;
        } else {
            check_chunk(0, &c.valid)?;
        }
        for (slot, &id) in c.overflow_ids.iter().enumerate() {
            if id as usize >= n
                || (slot > 0 && c.overflow_ids[slot - 1] >= id)
                || c.valid[id as usize / 8] & (1 << (id % 8)) == 0
                || c.code(id as usize) != T::MAX
                || c.overflow_values[slot].pack().1.is_none()
            {
                return Err(LoadError::Corrupt("invalid metadata overflow"));
            }
        }
        Ok(Arc::new(c))
    }
}
#[derive(Debug)]
struct FolderSortData {
    ids: PackedIds,
    /// Strictly increasing start index of every non-empty folder group in `ids`.
    group_starts: Col<u32>,
}

/// Lazy, cancellable folder-path sort order stored directly on [`crate::Index`].
#[derive(Debug)]
pub(crate) struct FolderOrder {
    order: OnceLock<FolderSortData>,
    signal: Arc<Signal>,
    scratch: OnceLock<std::path::PathBuf>,
}

impl Default for FolderOrder {
    fn default() -> Self {
        Self {
            order: OnceLock::new(),
            signal: Arc::default(),
            scratch: OnceLock::new(),
        }
    }
}

impl Drop for FolderOrder {
    fn drop(&mut self) {
        self.signal.retired.store(true, AtomicOrdering::Relaxed);
    }
}

impl FolderOrder {
    pub(crate) fn retire(&self) {
        self.signal.retired.store(true, AtomicOrdering::Relaxed);
    }
    pub(crate) fn set_scratch_dir(&self, dir: &std::path::Path) {
        let _ = self.scratch.set(dir.to_path_buf());
    }
    pub(crate) fn ticket(&self) -> SortTicket {
        SortTicket(self.signal.clone())
    }
    pub(crate) fn order(&self, descending: bool) -> Option<MetadataOrder<'_>> {
        let data = self.order.get()?;
        Some(MetadataOrder {
            source: OrderSource::Folder {
                group_starts: &data.group_starts,
            },
            ids: &data.ids,
            descending,
            known: data.ids.known,
        })
    }
    pub(crate) fn heap_bytes(&self) -> usize {
        self.order.get().map_or(0, |o| {
            o.ids.bytes.heap_bytes() + o.group_starts.heap_bytes()
        })
    }
    pub(crate) fn mapped_bytes(&self) -> usize {
        self.order.get().map_or(0, |o| {
            o.ids.bytes.mapped_bytes() + o.group_starts.mapped_bytes()
        })
    }
    fn check_live(signal: &Signal) -> Result<(), PreparationCancelled> {
        if signal.retired.load(AtomicOrdering::Relaxed)
            || (!signal.pinned.load(AtomicOrdering::Relaxed)
                && !signal
                    .requests
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .any(|cancel| !cancel.load(AtomicOrdering::Relaxed)))
        {
            return Err(PreparationCancelled);
        }
        Ok(())
    }
    pub(crate) fn request_for(
        self: &Arc<Self>,
        parent: Arc<Col<u32>>,
        names: Arc<Col<u32>>,
        cancel: Option<Arc<AtomicBool>>,
        before: impl FnOnce() + Send + 'static,
    ) -> SortStatus {
        let status = self.signal.status();
        if matches!(status, SortStatus::Ready | SortStatus::Failed) {
            return status;
        }
        let mut requests = self
            .signal
            .requests
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let status = self.signal.status();
        if !matches!(status, SortStatus::Unprepared | SortStatus::Pending)
            || cancel
                .as_ref()
                .is_some_and(|c| c.load(AtomicOrdering::Relaxed))
        {
            return status;
        }
        if let Some(cancel) = cancel {
            requests.retain(|c| !c.load(AtomicOrdering::Relaxed));
            if !requests.iter().any(|c| Arc::ptr_eq(c, &cancel)) {
                requests.push(cancel);
            }
        } else {
            self.signal.pinned.store(true, AtomicOrdering::Relaxed);
        }
        if self
            .signal
            .state
            .compare_exchange(0, 1, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_ok()
        {
            let folder = self.clone();
            let launched = std::thread::Builder::new()
                .name("ferrow-sort".into())
                .spawn(move || {
                    let signal = folder.signal.clone();
                    let mut before = Some(before);
                    loop {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if let Some(before) = before.take() {
                                before();
                            }
                            Self::check_live(&folder.signal)?;
                            let dir = folder.scratch.get().map(std::path::PathBuf::as_path);
                            let data = build_folder_order(&parent, &names, dir, || {
                                Self::check_live(&folder.signal)
                            })?;
                            Self::check_live(&folder.signal)?;
                            let _ = folder.order.set(data);
                            Ok::<_, PreparationCancelled>(())
                        }));
                        let state = match result {
                            Ok(Ok(())) => 2,
                            Ok(Err(_)) => 0,
                            Err(_) => 3,
                        };
                        let mut requests =
                            signal.requests.lock().unwrap_or_else(|e| e.into_inner());
                        if state == 0
                            && !folder.signal.retired.load(AtomicOrdering::Relaxed)
                            && (folder.signal.pinned.load(AtomicOrdering::Relaxed)
                                || requests.iter().any(|c| !c.load(AtomicOrdering::Relaxed)))
                        {
                            continue;
                        }
                        *requests = Vec::new();
                        folder.signal.pinned.store(false, AtomicOrdering::Relaxed);
                        drop(folder);
                        drop(parent);
                        drop(names);
                        signal.finish(state);
                        drop(requests);
                        break;
                    }
                });
            if launched.is_err() {
                *requests = Vec::new();
                self.signal.pinned.store(false, AtomicOrdering::Relaxed);
                self.signal.finish(3);
            }
        }
        self.signal.status()
    }
}

/// Build the O(N) folder-path sort order (DFS pre-order over parent folders
/// with children ordered by `names`, preserving exact name order inside each
/// folder). All large buffers live in `Scratch` temporary files beside the index.
fn build_folder_order(
    parent: &[u32],
    names: &[u32],
    dir: Option<&std::path::Path>,
    check: impl Fn() -> Result<(), PreparationCancelled>,
) -> Result<FolderSortData, PreparationCancelled> {
    let n = names.len();
    if n == 0 {
        return Ok(FolderSortData {
            ids: PackedIds {
                bytes: Col::default(),
                width: PackedIds::width(0),
                known: 0,
            },
            group_starts: Col::default(),
        });
    }
    check()?;
    // Step 1: mark every entry that appears as an ancestor of at least one entry.
    let mut is_dir_buf = crate::store::Scratch::<u8>::zeroed(n.div_ceil(8), dir);
    let is_dir = is_dir_buf.as_mut_slice();
    for (i, &p) in parent.iter().enumerate() {
        if i.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        let mut cur = p;
        while cur != crate::ROOT_PARENT {
            let idx = cur as usize;
            let bit = 1u8 << (idx % 8);
            if is_dir[idx / 8] & bit != 0 {
                break;
            }
            is_dir[idx / 8] |= bit;
            cur = parent[idx];
        }
    }

    // Step 2: count directory nodes and child directories per parent.
    let mut child_count_buf = crate::store::Scratch::<u32>::zeroed(n, dir);
    let child_count = child_count_buf.as_mut_slice();
    let mut num_dirs = 0usize;
    let mut num_roots = 0usize;
    for (i, &p) in parent.iter().enumerate() {
        if i.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        if is_dir[i / 8] & (1u8 << (i % 8)) != 0 {
            num_dirs += 1;
            if p == crate::ROOT_PARENT {
                num_roots += 1;
            } else {
                child_count[p as usize] += 1;
            }
        }
    }

    let mut child_off_buf = crate::store::Scratch::<u32>::zeroed(n, dir);
    let child_off = child_off_buf.as_mut_slice();
    let mut child_cur_buf = crate::store::Scratch::<u32>::zeroed(n, dir);
    let child_cur = child_cur_buf.as_mut_slice();
    let mut non_root_dirs = 0u32;
    for i in 0..n {
        if i.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        child_off[i] = non_root_dirs;
        child_cur[i] = non_root_dirs;
        non_root_dirs += child_count[i];
    }

    // Walk `names` (already in exact folded/raw name order) so every directory's
    // child list is built in sorted name order without any string comparisons.
    let mut root_dirs_buf = crate::store::Scratch::<u32>::zeroed(num_roots, dir);
    let root_dirs = root_dirs_buf.as_mut_slice();
    let mut child_dirs_buf = crate::store::Scratch::<u32>::zeroed(non_root_dirs as usize, dir);
    let child_dirs = child_dirs_buf.as_mut_slice();
    let mut root_cur = 0usize;
    for (i, &id) in names.iter().enumerate() {
        if i.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        let idx = id as usize;
        if is_dir[idx / 8] & (1u8 << (idx % 8)) != 0 {
            let p = parent[idx];
            if p == crate::ROOT_PARENT {
                root_dirs[root_cur] = id;
                root_cur += 1;
            } else {
                let p_idx = p as usize;
                let pos = child_cur[p_idx] as usize;
                child_cur[p_idx] = (pos + 1) as u32;
                child_dirs[pos] = id;
            }
        }
    }
    drop(child_cur_buf);
    drop(is_dir_buf);

    // Step 3: iterative DFS pre-order assigns dense folder ranks 1..=num_dirs
    // (rank 0 is reserved for ROOT_PARENT, i.e. root entries with empty folder).
    let mut dir_rank_buf = crate::store::Scratch::<u32>::zeroed(n, dir);
    let dir_rank = dir_rank_buf.as_mut_slice();
    let mut stack_buf = crate::store::Scratch::<u32>::zeroed(num_dirs, dir);
    let stack = stack_buf.as_mut_slice();
    let mut sp = 0usize;
    for &r in root_dirs.iter().rev() {
        stack[sp] = r;
        sp += 1;
    }
    let mut next_rank = 1u32;
    let mut steps = 0usize;
    while sp > 0 {
        if steps.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        steps += 1;
        sp -= 1;
        let d = stack[sp] as usize;
        if dir_rank[d] != 0 {
            continue;
        }
        dir_rank[d] = next_rank;
        next_rank += 1;
        let start = child_off[d] as usize;
        let end = start + child_count[d] as usize;
        for &c in child_dirs[start..end].iter().rev() {
            stack[sp] = c;
            sp += 1;
        }
    }
    drop(stack_buf);
    drop(child_dirs_buf);
    drop(root_dirs_buf);
    drop(child_off_buf);
    drop(child_count_buf);

    // Step 4: single O(N) stable counting sort of `names` by parent's folder rank.
    let mut bucket_buf = crate::store::Scratch::<u32>::zeroed(num_dirs + 1, dir);
    let buckets = bucket_buf.as_mut_slice();
    for (i, &p) in parent.iter().enumerate() {
        if i.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        let r = if p == crate::ROOT_PARENT {
            0
        } else {
            dir_rank[p as usize] as usize
        };
        buckets[r] += 1;
    }
    let mut num_groups = 0usize;
    for (i, &c) in buckets.iter().enumerate() {
        if i.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        if c > 0 {
            num_groups += 1;
        }
    }
    let mut group_starts_buf = crate::store::Scratch::<u32>::zeroed(num_groups, dir);
    let group_starts = group_starts_buf.as_mut_slice();
    let mut running = 0u32;
    let mut g = 0usize;
    for (i, slot) in buckets.iter_mut().enumerate() {
        if i.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        let count = *slot;
        *slot = running;
        if count > 0 {
            group_starts[g] = running;
            g += 1;
            running += count;
        }
    }
    let mut sorted_buf = crate::store::Scratch::<u32>::zeroed(n, dir);
    let sorted = sorted_buf.as_mut_slice();
    for (i, &id) in names.iter().enumerate() {
        if i.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        let p = parent[id as usize];
        let r = if p == crate::ROOT_PARENT {
            0
        } else {
            dir_rank[p as usize] as usize
        };
        let pos = buckets[r] as usize;
        buckets[r] = (pos + 1) as u32;
        sorted[pos] = id;
    }
    drop(bucket_buf);
    drop(dir_rank_buf);

    // Step 5: pack `sorted` into PackedIds with exact group-start bits.
    let width = PackedIds::width(n);
    let flag = 1u64 << (width * 8 - 1);
    let mut out = crate::store::Scratch::<u8>::zeroed(n * width, dir);
    let out_bytes = out.as_mut_slice();
    let mut g_idx = 0usize;
    for (i, &id) in sorted.iter().enumerate() {
        if i.is_multiple_of(PREPARE_INTERVAL) {
            check()?;
        }
        let is_start = g_idx < group_starts.len() && group_starts[g_idx] as usize == i;
        if is_start {
            g_idx += 1;
        }
        let code = u64::from(id) | if is_start { flag } else { 0 };
        out_bytes[i * width..(i + 1) * width].copy_from_slice(&code.to_le_bytes()[..width]);
    }
    drop(sorted_buf);

    Ok(FolderSortData {
        ids: PackedIds {
            bytes: out.freeze(),
            width,
            known: n,
        },
        group_starts: group_starts_buf.freeze(),
    })
}

#[derive(Debug, Default)]
pub(crate) struct MetadataColumns {
    size: Option<Arc<Column<u64>>>,
    modified: Option<Arc<Column<i64>>>,
    created: Option<Arc<Column<i64>>>,
    accessed: Option<Arc<Column<i64>>>,
    attributes: Option<Arc<Column<u32>>>,
}
impl Drop for MetadataColumns {
    fn drop(&mut self) {
        fn retire<T>(column: &Option<Arc<Column<T>>>) {
            if let Some(c) = column {
                c.signal.retired.store(true, AtomicOrdering::Relaxed);
            }
        }
        retire(&self.size);
        retire(&self.modified);
        retire(&self.created);
        retire(&self.accessed);
        retire(&self.attributes);
    }
}
impl MetadataColumns {
    #[cfg(feature = "test-hooks")]
    pub(crate) fn request_with_hook(
        &self,
        key: SortKey,
        names: Arc<Col<u32>>,
        hook: Arc<dyn Fn() + Send + Sync>,
    ) -> SortStatus {
        match key {
            SortKey::Name | SortKey::Folder => SortStatus::Ready,
            SortKey::Size => self.size.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_using(names, move || hook())
            }),
            SortKey::Modified => self.modified.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_using(names, move || hook())
            }),
            SortKey::Created => self.created.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_using(names, move || hook())
            }),
            SortKey::Accessed => self.accessed.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_using(names, move || hook())
            }),
        }
    }
    /// [`Self::request`] for a worker that runs `start` first, on its own
    /// thread (the service lowers that thread's priority with it). `start`
    /// is dropped unrun when the order is ready or another request started
    /// the worker.
    pub(crate) fn request_starting(
        &self,
        key: SortKey,
        names: Arc<Col<u32>>,
        start: impl FnOnce() + Send + 'static,
    ) -> SortStatus {
        match key {
            SortKey::Name | SortKey::Folder => SortStatus::Ready,
            SortKey::Size => self.size.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_for(names, None, start)
            }),
            SortKey::Modified => self.modified.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_for(names, None, start)
            }),
            SortKey::Created => self.created.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_for(names, None, start)
            }),
            SortKey::Accessed => self.accessed.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_for(names, None, start)
            }),
        }
    }
    /// Empty columns of `n` entries (the selected ones) for the freeze to fill
    /// shard by shard, so a shard can be freed as soon as it is placed.
    pub(crate) fn fill(n: usize, set: ColumnSet) -> MetadataFill {
        let col = |bit| set.contains(bit);
        MetadataFill {
            size: col(ColumnSet::SIZE).then(|| Column::with_len(n)),
            modified: col(ColumnSet::MODIFIED).then(|| Column::with_len(n)),
            created: col(ColumnSet::CREATED).then(|| Column::with_len(n)),
            accessed: col(ColumnSet::ACCESSED).then(|| Column::with_len(n)),
            attributes: col(ColumnSet::ATTRIBUTES).then(|| Column::with_len(n)),
        }
    }
    /// Prepare sort orders in temporary files in `dir` (the index file's
    /// directory) instead of the heap.
    pub(crate) fn set_scratch_dir(&self, dir: &std::path::Path) {
        fn set<T>(c: &Option<Arc<Column<T>>>, dir: &std::path::Path) {
            if let Some(c) = c {
                let _ = c.scratch.set(dir.to_path_buf());
            }
        }
        set(&self.size, dir);
        set(&self.modified, dir);
        set(&self.created, dir);
        set(&self.accessed, dir);
        set(&self.attributes, dir);
    }
    pub(crate) fn present(&self) -> ColumnSet {
        ColumnSet(
            u32::from(self.size.is_some())
                | (u32::from(self.modified.is_some()) << 1)
                | (u32::from(self.created.is_some()) << 2)
                | (u32::from(self.accessed.is_some()) << 3)
                | (u32::from(self.attributes.is_some()) << 4),
        )
    }
    pub(crate) fn get(&self, id: u32) -> EntryMetadata {
        EntryMetadata {
            size: self.size.as_ref().and_then(|c| c.get(id)),
            modified: self.modified.as_ref().and_then(|c| c.get(id)),
            created: self.created.as_ref().and_then(|c| c.get(id)),
            accessed: self.accessed.as_ref().and_then(|c| c.get(id)),
            attributes: self.attributes.as_ref().and_then(|c| c.get(id)),
        }
    }
    pub(crate) fn request(
        &self,
        key: SortKey,
        names: Arc<Col<u32>>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> SortStatus {
        match key {
            SortKey::Name | SortKey::Folder => SortStatus::Ready,
            SortKey::Size => self.size.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_for(names, cancel, || {})
            }),
            SortKey::Modified => self.modified.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_for(names, cancel, || {})
            }),
            SortKey::Created => self.created.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_for(names, cancel, || {})
            }),
            SortKey::Accessed => self.accessed.as_ref().map_or(SortStatus::Unavailable, |c| {
                c.request_for(names, cancel, || {})
            }),
        }
    }
    pub(crate) fn ticket(&self, key: SortKey) -> Option<SortTicket> {
        let signal = match key {
            SortKey::Size => self.size.as_ref().map(|c| c.signal.clone()),
            SortKey::Modified => self.modified.as_ref().map(|c| c.signal.clone()),
            SortKey::Created => self.created.as_ref().map(|c| c.signal.clone()),
            SortKey::Accessed => self.accessed.as_ref().map(|c| c.signal.clone()),
            _ => None,
        };
        signal.map(SortTicket)
    }
    pub(crate) fn attributes(&self, id: u32) -> Option<u32> {
        self.attributes.as_ref().and_then(|c| c.get(id))
    }
    pub(crate) fn value(&self, key: SortKey, id: u32) -> Option<i128> {
        match key {
            SortKey::Size => self.size.as_ref().and_then(|c| c.get(id)).map(i128::from),
            SortKey::Modified => self
                .modified
                .as_ref()
                .and_then(|c| c.get(id))
                .map(i128::from),
            SortKey::Created => self
                .created
                .as_ref()
                .and_then(|c| c.get(id))
                .map(i128::from),
            SortKey::Accessed => self
                .accessed
                .as_ref()
                .and_then(|c| c.get(id))
                .map(i128::from),
            _ => None,
        }
    }
    pub(crate) fn order(&self, key: SortKey, descending: bool) -> Option<MetadataOrder<'_>> {
        let ids = match key {
            SortKey::Size => self.size.as_ref().and_then(|c| c.order.get()),
            SortKey::Modified => self.modified.as_ref().and_then(|c| c.order.get()),
            SortKey::Created => self.created.as_ref().and_then(|c| c.order.get()),
            SortKey::Accessed => self.accessed.as_ref().and_then(|c| c.order.get()),
            _ => None,
        }?;
        let result = MetadataOrder {
            source: OrderSource::Column { columns: self, key },
            ids,
            descending,
            known: ids.known,
        };
        Some(result)
    }
    /// Every present column's parts as `("size.values", bytes)`, …
    pub(crate) fn heap_parts(&self, out: &mut Vec<(String, usize)>) {
        fn add<T: Value>(
            out: &mut Vec<(String, usize)>,
            name: &str,
            column: &Option<Arc<Column<T>>>,
        ) {
            if let Some(c) = column {
                for (part, bytes) in c.heap_parts() {
                    out.push((format!("{name}.{part}"), bytes));
                }
            }
        }
        add(out, "size", &self.size);
        add(out, "modified", &self.modified);
        add(out, "created", &self.created);
        add(out, "accessed", &self.accessed);
        add(out, "attributes", &self.attributes);
    }
    pub(crate) fn heap_bytes(&self) -> usize {
        self.size.as_ref().map_or(0, |c| c.heap_bytes())
            + self.attributes.as_ref().map_or(0, |c| c.heap_bytes())
            + [&self.modified, &self.created, &self.accessed]
                .into_iter()
                .flatten()
                .map(|c| c.heap_bytes())
                .sum::<usize>()
    }
    pub(crate) fn mapped_bytes(&self) -> usize {
        self.size.as_ref().map_or(0, |c| c.mapped_bytes())
            + self.attributes.as_ref().map_or(0, |c| c.mapped_bytes())
            + [&self.modified, &self.created, &self.accessed]
                .into_iter()
                .flatten()
                .map(|c| c.mapped_bytes())
                .sum::<usize>()
    }
    pub(crate) fn serialized_len(&self) -> usize {
        self.size.as_ref().map_or(0, |c| c.serialized_len())
            + self.attributes.as_ref().map_or(0, |c| c.serialized_len())
            + [&self.modified, &self.created, &self.accessed]
                .into_iter()
                .flatten()
                .map(|c| c.serialized_len())
                .sum::<usize>()
    }
    pub(crate) fn write(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        if let Some(c) = &self.size {
            c.write(out)?;
        }
        for c in [&self.modified, &self.created, &self.accessed]
            .into_iter()
            .flatten()
        {
            c.write(out)?;
        }
        if let Some(c) = &self.attributes {
            c.write(out)?;
        }
        Ok(())
    }
    /// Read the present columns from `data` at `at`; with `map` (whose
    /// bytes `data` is) their values stay in the map.
    pub(crate) fn read(
        data: &[u8],
        at: &mut usize,
        n: usize,
        set: ColumnSet,
        map: Option<&Arc<Mmap>>,
        validate: bool,
    ) -> Result<Self, LoadError> {
        Ok(Self {
            size: if set.contains(ColumnSet::SIZE) {
                Some(Column::read(data, at, n, map, validate)?)
            } else {
                None
            },
            modified: if set.contains(ColumnSet::MODIFIED) {
                Some(Column::read(data, at, n, map, validate)?)
            } else {
                None
            },
            created: if set.contains(ColumnSet::CREATED) {
                Some(Column::read(data, at, n, map, validate)?)
            } else {
                None
            },
            accessed: if set.contains(ColumnSet::ACCESSED) {
                Some(Column::read(data, at, n, map, validate)?)
            } else {
                None
            },
            attributes: if set.contains(ColumnSet::ATTRIBUTES) {
                Some(Column::read(data, at, n, map, validate)?)
            } else {
                None
            },
        })
    }
}
#[derive(Clone, Copy)]
enum OrderSource<'a> {
    Column {
        columns: &'a MetadataColumns,
        key: SortKey,
    },
    Folder {
        group_starts: &'a [u32],
    },
}

/// Prepared ids with a direction-aware range iterator. No allocation or waiting.
#[derive(Clone, Copy)]
pub struct MetadataOrder<'a> {
    source: OrderSource<'a>,
    ids: &'a PackedIds,
    descending: bool,
    known: usize,
}
impl MetadataOrder<'_> {
    pub fn len(&self) -> usize {
        self.ids.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn bound(&self, mut lo: usize, mut hi: usize, predicate: impl Fn(u32) -> bool) -> usize {
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if predicate(self.ids.get(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }
    pub fn range(&self, start: usize, end: usize) -> impl Iterator<Item = u32> + '_ {
        assert!(start <= end && end <= self.len());
        let mut virtual_pos = start;
        let mut group_end = 0;
        let mut group_pos = 0;
        std::iter::from_fn(move || {
            if virtual_pos == end {
                return None;
            }
            let id = if !self.descending || virtual_pos >= self.known {
                self.ids.get(virtual_pos)
            } else {
                if group_pos == group_end {
                    let mirrored = self.known - 1 - virtual_pos;
                    let start = match self.source {
                        OrderSource::Folder { group_starts } => {
                            let g = group_starts
                                .partition_point(|&s| (s as usize) <= mirrored)
                                .saturating_sub(1);
                            group_end = group_starts.get(g + 1).map_or(self.known, |&s| s as usize);
                            group_starts[g] as usize
                        }
                        OrderSource::Column { columns, key } => {
                            // The spare high bit marks value-group starts. Singleton
                            // and two-row groups need no random metadata reads.
                            let start = if self.ids.group_start(mirrored) {
                                mirrored
                            } else if mirrored > 0 && self.ids.group_start(mirrored - 1) {
                                mirrored - 1
                            } else {
                                let value = columns.value(key, self.ids.get(mirrored));
                                self.bound(0, mirrored, |id| columns.value(key, id) < value)
                            };
                            group_end = if mirrored + 1 == self.known
                                || self.ids.group_start(mirrored + 1)
                            {
                                mirrored + 1
                            } else if mirrored + 2 == self.known
                                || self.ids.group_start(mirrored + 2)
                            {
                                mirrored + 2
                            } else {
                                let value = columns.value(key, self.ids.get(mirrored));
                                self.bound(mirrored + 1, self.known, |id| {
                                    columns.value(key, id) <= value
                                })
                            };
                            start
                        }
                    };
                    group_pos = start + virtual_pos - (self.known - group_end);
                }
                let id = self.ids.get(group_pos);
                group_pos += 1;
                id
            };
            virtual_pos += 1;
            Some(id)
        })
    }
}
pub fn timestamp_ticks(time: std::time::SystemTime) -> Option<i64> {
    let (duration, negative) = match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d, false),
        Err(e) => (e.duration(), true),
    };
    let nanos = i128::try_from(duration.as_nanos()).ok()?;
    i64::try_from(if negative {
        (-nanos).div_euclid(100)
    } else {
        nanos / 100
    })
    .ok()
}

/// Whole-second precision in the packed epoch range; exact ticks outside it.
pub fn metadata_timestamp(time: std::time::SystemTime) -> Option<i64> {
    let ticks = timestamp_ticks(time)?;
    let (packed, overflow) = ticks.pack();
    Some(overflow.unwrap_or_else(|| i64::unpack(packed)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellable_merge_matches_stable_oracle_and_returns_errors_normally() {
        let builder = crate::IndexBuilder::with_columns(ColumnSet::MODIFIED);
        for i in 0..4097 {
            builder.add_with_metadata(
                crate::ROOT_PARENT,
                format!("file-{i:04}").as_bytes(),
                0,
                EntryMetadata {
                    modified: (i % 7 != 0).then_some((i * 7919 % 101) * 10_000_000),
                    ..Default::default()
                },
            );
        }
        let index = builder.freeze();
        let column = index.metadata.modified.as_ref().unwrap();
        for len in [0, 4, 1024, 1025, 2049, 4097] {
            let mut ids = index.sorted[..len].to_vec();
            let mut expected = ids.clone();
            expected.sort_by(|&a, &b| column.cmp(a, b));
            let mut scratch = vec![0u32; len / 2];
            column
                .sort_ids(&mut ids, &mut scratch, &mut || Ok(()))
                .unwrap();
            assert_eq!(ids, expected, "len={len}");
        }
        let mut ids = index.sorted.to_vec();
        let mut calls = 0;
        let mut scratch = vec![0u32; ids.len() / 2];
        let result = column.sort_ids(&mut ids, &mut scratch, &mut || {
            calls += 1;
            if calls == 20 {
                Err(PreparationCancelled)
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(calls, 20);
        // Cancellation at the second packing block, without a timing race.
        let calls = std::cell::Cell::new(0usize);
        let result = PackedIds::from_ids(
            &index.sorted,
            0,
            |_| false,
            || {
                calls.set(calls.get() + 1);
                if calls.get() == 3 {
                    Err(PreparationCancelled)
                } else {
                    Ok(())
                }
            },
            None,
        );
        assert!(result.is_err());
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn cancelled_requests_stop_shared_preparation_and_allow_retry() {
        use std::sync::mpsc;
        for keep_second in [false, true] {
            let builder = crate::IndexBuilder::with_columns(ColumnSet::MODIFIED);
            for i in 0..4 {
                builder.add_with_metadata(
                    crate::ROOT_PARENT,
                    b"file",
                    0,
                    EntryMetadata {
                        modified: Some(i),
                        ..Default::default()
                    },
                );
            }
            let index = builder.freeze();
            let column = index.metadata.modified.as_ref().unwrap();
            let ticket = SortTicket(column.signal.clone());
            let first = Arc::new(AtomicBool::new(false));
            let second = Arc::new(AtomicBool::new(false));
            let (started_tx, started_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            column.request_for(index.sorted.clone(), Some(first.clone()), move || {
                started_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                column.request_for(index.sorted.clone(), Some(second.clone()), || {
                    panic!("a second request must share the existing worker")
                }),
                SortStatus::Pending
            );
            first.store(true, AtomicOrdering::Relaxed);
            second.store(!keep_second, AtomicOrdering::Relaxed);
            release_tx.send(()).unwrap();
            assert_eq!(
                ticket.wait_timeout(Duration::from_secs(2)),
                if keep_second {
                    SortStatus::Ready
                } else {
                    SortStatus::Unprepared
                }
            );
            assert_eq!(column.order.get().is_some(), keep_second);
            assert_eq!(Arc::strong_count(&first), 1);
            assert_eq!(Arc::strong_count(&second), 1);
            if !keep_second {
                column.request_for(
                    index.sorted.clone(),
                    Some(Arc::new(AtomicBool::new(false))),
                    || {},
                );
                assert_eq!(
                    ticket.wait_timeout(Duration::from_secs(2)),
                    SortStatus::Ready
                );
            }
        }
    }

    #[test]
    fn retired_worker_releases_columns_and_names_before_signalling() {
        use std::sync::mpsc;
        let builder = crate::IndexBuilder::with_columns(ColumnSet::MODIFIED);
        for i in 0..4 {
            builder.add_with_metadata(
                crate::ROOT_PARENT,
                b"file",
                0,
                EntryMetadata {
                    modified: Some(i),
                    ..Default::default()
                },
            );
        }
        let index = builder.freeze();
        let column = index.metadata.modified.as_ref().unwrap();
        let weak_column = Arc::downgrade(column);
        let weak_names = Arc::downgrade(&index.sorted);
        let ticket = SortTicket(column.signal.clone());
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        column.request_using(index.sorted.clone(), move || {
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(index);
        release_tx.send(()).unwrap();
        assert_eq!(
            ticket.wait_timeout(Duration::from_secs(2)),
            SortStatus::Unprepared
        );
        assert!(weak_column.upgrade().is_none());
        assert!(weak_names.upgrade().is_none());
    }

    #[test]
    fn packed_boundaries_seconds_and_exact_overflows() {
        for value in [
            0,
            (1u64 << 32) - 1,
            1 << 32,
            (1 << 40) - 1,
            1 << 40,
            u64::MAX,
        ] {
            let (packed, overflow) = value.pack();
            assert_eq!(overflow.unwrap_or_else(|| u64::unpack(packed)), value);
            assert_eq!(overflow.is_some(), value >= 1 << 40);
        }
        for value in [
            i64::MIN,
            -1,
            0,
            10_000_001,
            u32::MAX as i64 * 10_000_000,
            (u32::MAX as i64 + 1) * 10_000_000,
            i64::MAX,
        ] {
            let (packed, overflow) = value.pack();
            let expected = if value >= 0 && value / 10_000_000 <= u32::MAX as i64 {
                value / 10_000_000 * 10_000_000
            } else {
                value
            };
            assert_eq!(overflow.unwrap_or_else(|| i64::unpack(packed)), expected);
        }
        assert_eq!(PackedIds::width(1 << 23), 3);
        assert_eq!(PackedIds::width((1 << 23) + 1), 4);
        let ids = PackedIds {
            bytes: vec![255, 255, 255, 0, 0, 0].into(),
            width: 3,
            known: 0,
        };
        assert_eq!(ids.get(0), 0x7fffff);
        assert!(ids.group_start(0));
        assert_eq!(ids.get(1), 0);
        let ids = PackedIds {
            bytes: vec![255, 255, 255, 255, 128].into(),
            width: 5,
            known: 0,
        };
        assert_eq!(ids.get(0), u32::MAX);
    }
    #[test]
    fn failed_preparation_is_explicit_and_not_retried() {
        let column = Arc::new(Column::<u64>::with_len(0));
        column.request_using(Arc::new(Col::default()), || panic!("mock sort failure"));
        let ticket = SortTicket(column.signal.clone());
        assert_eq!(
            ticket.wait_timeout(Duration::from_secs(2)),
            SortStatus::Failed
        );
        assert_eq!(column.request(Arc::new(Col::default())), SortStatus::Failed);
        assert!(column.order.get().is_none());
    }
}
