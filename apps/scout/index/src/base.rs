//! The base's entries as columns, one array per field in name order, as the saved file holds them
//! (`docs/performance.md`, The proposed layout). A loaded base views its unchanging columns in the mapped file
//! (`Column`, `Backing`) instead of copying them; a built or merged one holds them on the heap until the next
//! checkpoint maps them. Live changes write only two things in the base, so those two stay resident: removals, a
//! bitmap, and dates, an array. `Store::entry` assembles an `Entry` by value from the columns, so the rest of the
//! index reads base and delta entries alike.
//!
//! Each file also has an extension id (`Extensions`), which answers `Kind::Extensions` from the column instead of
//! the names.
use crate::store::{Entry, FLAG_DELETED, extension};
use std::{collections::HashMap, marker::PhantomData, ops::Deref, sync::Arc};

// The file is little-endian and columns view its bytes in place.
#[cfg(not(target_endian = "little"))]
compile_error!("mapped columns assume a little-endian target");

/// The extension column's value for a folder or a name without a dot.
pub const NO_EXTENSION: u16 = 0;
/// The extension column's value for an extension the table doesn't hold (longer than `MAX_EXTENSION_BYTES`, or
/// past `MAX_EXTENSIONS` distinct ones); a query tests such a file's name instead.
pub const OTHER_EXTENSION: u16 = u16::MAX;
/// The most extensions a table holds: ids run from 1 to this, between the two reserved values.
pub const MAX_EXTENSIONS: usize = OTHER_EXTENSION as usize - 1;
/// The longest extension a table holds. Longer ones (`.d3dbsp12345678901`) are rarely a file type; the
/// prototype measured the table with this bound (`measure.rs`, performance.md, Today's layout).
pub const MAX_EXTENSION_BYTES: usize = 16;
/// Bits per word of the removal bitmap.
const WORD_BITS: usize = u64::BITS as usize;
/// The size column's value for a file of this many bytes or more, whose size is in `Sizes`' side table.
pub const LARGE_SIZE: u32 = u32::MAX;

/// A base's file sizes in bytes, one per entry (0 for a folder): 4 bytes each, with the few files of `LARGE_SIZE`
/// bytes or more (disk images, the page file) in a side table. A u64 column would cost 12 more MiB on the
/// laptop's 3.1 million entries (`docs/performance.md`, Memory budget). Resident, like dates: size changes write
/// it in place.
#[derive(Default)]
pub struct Sizes {
    column: Vec<u32>,
    /// Entry to size, for every entry whose column value is `LARGE_SIZE`.
    large: HashMap<u32, u64>,
}

impl Sizes {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            column: Vec::with_capacity(n),
            large: HashMap::new(),
        }
    }

    /// Sizes from a saved file's column and its side table (`persist.rs`), checked: the side table's entries
    /// ascend, are in the column, and are exactly those whose column value is `LARGE_SIZE`, each with a size of
    /// at least `LARGE_SIZE`.
    pub(crate) fn checked(
        column: Vec<u32>,
        entries: &[u32],
        sizes: &[u64],
    ) -> Result<Self, String> {
        if entries.len() != sizes.len() {
            return Err("the large sizes' two lists differ in length".into());
        }
        if !entries.windows(2).all(|w| w[0] < w[1]) {
            return Err("the large sizes' entries don't ascend".into());
        }
        let marked = column.iter().filter(|&&s| s == LARGE_SIZE).count();
        if marked != entries.len() {
            return Err(format!(
                "{marked} entries marked large for {} large sizes",
                entries.len()
            ));
        }
        let mut large = HashMap::new();
        if large.try_reserve(entries.len()).is_err() {
            return Err(format!("{} large sizes don't fit in memory", entries.len()));
        }
        for (&entry, &size) in entries.iter().zip(sizes) {
            if column.get(entry as usize) != Some(&LARGE_SIZE) || size < LARGE_SIZE as u64 {
                return Err(format!(
                    "entry {entry}'s large size {size} doesn't match its column"
                ));
            }
            large.insert(entry, size);
        }
        Ok(Self { column, large })
    }

    pub fn len(&self) -> usize {
        self.column.len()
    }

    pub fn is_empty(&self) -> bool {
        self.column.is_empty()
    }

    /// Grow or cut to `len` entries, new ones 0 bytes.
    pub fn resize(&mut self, len: usize) {
        self.column.resize(len, 0);
        self.large.retain(|&i, _| (i as usize) < len);
    }

    pub fn push(&mut self, size: u64) {
        self.column.push(0);
        self.set(self.column.len() - 1, size);
    }

    pub fn get(&self, i: usize) -> u64 {
        match self.column[i] {
            LARGE_SIZE => self
                .large
                .get(&(i as u32))
                .copied()
                .unwrap_or(LARGE_SIZE as u64),
            size => size as u64,
        }
    }

    pub fn set(&mut self, i: usize, size: u64) {
        if size >= LARGE_SIZE as u64 {
            self.column[i] = LARGE_SIZE;
            self.large.insert(i as u32, size);
        } else {
            self.column[i] = size as u32;
            self.large.remove(&(i as u32));
        }
    }

    /// Entries with a size in the side table.
    pub fn large_count(&self) -> usize {
        self.large.len()
    }

    /// Heap bytes of the column and of the side table (an estimate of its buckets).
    fn heap_bytes(&self) -> (usize, usize) {
        const PER_LARGE: usize = size_of::<(u32, u64)>() + 1;
        (
            self.column.capacity() * size_of::<u32>(),
            self.large.capacity() * PER_LARGE,
        )
    }
}

/// Bytes a column can view in place: a mapped index file, or a file's bytes in memory (tests). They never
/// change while viewed.
pub trait Backing: Send + Sync {
    fn bytes(&self) -> &[u8];
}

impl Backing for Vec<u8> {
    fn bytes(&self) -> &[u8] {
        self
    }
}

mod sealed {
    /// Keeps `Plain` to the integer types below: viewing bytes as any other type could make invalid values.
    pub trait Sealed {}
}

/// The element types a column may view in place: integers, for which every bit pattern is a value. Sealed, so
/// no other type can be viewed.
pub trait Plain: sealed::Sealed + Copy + Send + Sync + 'static {
    fn from_le(bytes: &[u8]) -> Self;
}

macro_rules! plain {
    ($($t:ty),*) => {$(
        impl sealed::Sealed for $t {}
        impl Plain for $t {
            fn from_le(bytes: &[u8]) -> Self {
                let mut b = [0u8; size_of::<$t>()];
                b.copy_from_slice(bytes);
                <$t>::from_le_bytes(b)
            }
        }
    )*};
}
plain!(u8, u16, u32, u64);

/// One column of the base: its own vector, or a view of `len` items at a place in a `Backing`.
pub struct Column<T> {
    inner: Inner<T>,
}

enum Inner<T> {
    Owned(Vec<T>),
    /// `ptr` points `len` aligned items into `_backing`'s bytes, which the `Arc` keeps alive and unchanged.
    View {
        ptr: *const T,
        len: usize,
        _backing: Arc<dyn Backing>,
        _items: PhantomData<T>,
    },
}

// A view only reads bytes its `Arc` keeps alive and that never change, so it can be shared like a `&[T]`; an
// owned column is a `Vec<T>`, so sending it moves its items too.
unsafe impl<T: Send + Sync> Send for Column<T> {}
unsafe impl<T: Sync> Sync for Column<T> {}

impl<T: Plain> Column<T> {
    /// The `len` items at byte `at` of `backing`, viewed in place when they are aligned for `T` and copied
    /// (decoded little-endian) when not. None when they run past the bytes.
    pub fn in_backing(backing: &Arc<dyn Backing>, at: usize, len: usize) -> Option<Self> {
        let bytes = backing
            .bytes()
            .get(at..at.checked_add(len.checked_mul(size_of::<T>())?)?)?;
        if !(bytes.as_ptr() as usize).is_multiple_of(align_of::<T>()) {
            let items: Vec<T> = bytes.chunks_exact(size_of::<T>()).map(T::from_le).collect();
            return Some(Self::from(items));
        }
        Some(Self {
            inner: Inner::View {
                ptr: bytes.as_ptr().cast(),
                len,
                _backing: backing.clone(),
                _items: PhantomData,
            },
        })
    }
}

impl<T> Deref for Column<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        match &self.inner {
            Inner::Owned(items) => items,
            // SAFETY: `in_backing` checked that `len` items of `T` (an integer type, `Plain`) fit at `ptr` and that
            // `ptr` is aligned for `T`; `_backing` keeps those bytes alive and unchanged as long as `self`.
            Inner::View { ptr, len, .. } => unsafe { std::slice::from_raw_parts(*ptr, *len) },
        }
    }
}

impl<T> From<Vec<T>> for Column<T> {
    fn from(items: Vec<T>) -> Self {
        Self {
            inner: Inner::Owned(items),
        }
    }
}

impl<T> Default for Column<T> {
    fn default() -> Self {
        Self::from(Vec::new())
    }
}

impl<T> Column<T> {
    /// Heap bytes: a view holds none of its own.
    pub(crate) fn heap_bytes(&self) -> usize {
        match &self.inner {
            Inner::Owned(items) => items.capacity() * size_of::<T>(),
            Inner::View { .. } => 0,
        }
    }

    pub(crate) fn is_view(&self) -> bool {
        matches!(self.inner, Inner::View { .. })
    }
}

/// Put the extension a table keys a file by in `key`: ASCII-lowercased, because `Kind::Extensions` compares
/// extensions ASCII-case-insensitively (`query.rs`). False when the entry has no extension.
pub fn extension_key(entry: &Entry, name: &[u8], key: &mut Vec<u8>) -> bool {
    let Some(ext) = extension(entry, name) else {
        return false;
    };
    key.clear();
    key.extend(ext.iter().map(u8::to_ascii_lowercase));
    true
}

/// A base's extension table: each distinct extension once, ids in the order they first occur.
#[derive(Clone, Default)]
pub struct Extensions {
    ids: HashMap<Vec<u8>, u16>,
    /// Extensions by id minus one.
    list: Vec<Vec<u8>>,
}

impl Extensions {
    /// The id a file gets, adding its extension to the table when there is room.
    pub fn id_of(&mut self, entry: &Entry, name: &[u8], key: &mut Vec<u8>) -> u16 {
        if !extension_key(entry, name, key) {
            return NO_EXTENSION;
        }
        if key.len() > MAX_EXTENSION_BYTES {
            return OTHER_EXTENSION;
        }
        if let Some(&id) = self.ids.get(key.as_slice()) {
            return id;
        }
        if self.list.len() == MAX_EXTENSIONS {
            return OTHER_EXTENSION;
        }
        self.push(key.clone());
        self.list.len() as u16
    }

    /// Add an extension the caller knows is new, lowercased, and within the limits (the loader checks them).
    pub(crate) fn push(&mut self, ext: Vec<u8>) {
        self.list.push(ext.clone());
        self.ids.insert(ext, self.list.len() as u16);
    }

    /// The id of an extension, if the table holds it; `ext` must be ASCII-lowercased.
    pub fn id(&self, ext: &[u8]) -> Option<u16> {
        self.ids.get(ext).copied()
    }

    /// The extensions in id order (id 1 first).
    pub fn list(&self) -> &[Vec<u8>] {
        &self.list
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Bytes of all the extensions together.
    pub fn bytes(&self) -> usize {
        self.list.iter().map(Vec::len).sum()
    }

    /// An estimate: each extension twice (list and map key) plus their vectors and the map's buckets.
    fn heap_bytes(&self) -> usize {
        const PER_EXTENSION: usize = 2 * size_of::<Vec<u8>>() + size_of::<u16>() + 1;
        2 * self.bytes() + self.list.capacity() * PER_EXTENSION
    }
}

/// The base: every column `len()` long, in name order.
#[derive(Default)]
pub struct Base {
    pub(crate) name_start: Column<u32>,
    pub(crate) parent: Column<u32>,
    pub(crate) name_len: Column<u16>,
    pub(crate) extension: Column<u16>,
    /// `FLAG_DIRECTORY` and `FLAG_ASCII`; removal is the bitmap.
    pub(crate) flags: Column<u8>,
    /// FILETIME ticks, 0 when unknown. Resident, since date changes write it in place.
    pub(crate) modified: Vec<u64>,
    pub(crate) size: Sizes,
    /// One bit per entry, set when a live change removed it.
    removed: Vec<u64>,
    pub(crate) extensions: Extensions,
}

impl Base {
    /// A base from its columns, which must all have the same length; nothing removed yet.
    pub(crate) fn from_columns(columns: impl Into<ColumnSet>, extensions: Extensions) -> Self {
        let columns = columns.into();
        let len = columns.name_start.len();
        debug_assert!(
            [
                columns.parent.len(),
                columns.name_len.len(),
                columns.extension.len(),
                columns.flags.len(),
                columns.modified.len(),
                columns.size.len()
            ]
            .iter()
            .all(|&n| n == len)
        );
        Self {
            name_start: columns.name_start,
            parent: columns.parent,
            name_len: columns.name_len,
            extension: columns.extension,
            flags: columns.flags,
            modified: columns.modified,
            size: columns.size,
            removed: vec![0; len.div_ceil(WORD_BITS)],
            extensions,
        }
    }

    /// Whether the columns are views of a mapped file rather than the base's own arrays.
    pub fn is_mapped(&self) -> bool {
        self.name_start.is_view()
    }

    pub fn len(&self) -> usize {
        self.name_start.len()
    }

    pub fn is_empty(&self) -> bool {
        self.name_start.is_empty()
    }

    /// Entry `i` by value, `FLAG_DELETED` set when it was removed.
    pub fn entry(&self, i: usize) -> Entry {
        let mut entry = self.entry_undated(i);
        entry.set_filetime(self.modified[i]);
        entry.set_size(self.size.get(i));
        entry
    }

    /// Entry `i` with its date and size left at 0: what a match test reads, without the date and size columns'
    /// 12 bytes per entry (a query that matches most of the base read them for every candidate).
    pub fn entry_undated(&self, i: usize) -> Entry {
        let mut entry = Entry {
            name_start: self.name_start[i],
            parent: self.parent[i],
            modified_low: 0,
            modified_high: 0,
            size_low: 0,
            size_high: 0,
            name_len: self.name_len[i],
            flags: self.flags[i] as u16,
        };
        if self.is_removed(i) {
            entry.flags |= FLAG_DELETED;
        }
        entry
    }

    pub fn is_removed(&self, i: usize) -> bool {
        self.removed[i / WORD_BITS] & (1 << (i % WORD_BITS)) != 0
    }

    pub(crate) fn remove(&mut self, i: usize) {
        self.removed[i / WORD_BITS] |= 1 << (i % WORD_BITS);
    }

    /// Heap bytes by part, named as `status` reports them (`Store::memory`).
    pub(crate) fn memory(&self, parts: &mut Vec<(&'static str, usize)>) {
        parts.extend([
            ("base_name_start", self.name_start.heap_bytes()),
            ("base_parent", self.parent.heap_bytes()),
            ("base_name_len", self.name_len.heap_bytes()),
            ("base_extension", self.extension.heap_bytes()),
            ("base_flags", self.flags.heap_bytes()),
            ("base_modified", self.modified.capacity() * size_of::<u64>()),
            ("base_size", self.size.heap_bytes().0),
            ("base_large_sizes", self.size.heap_bytes().1),
            ("base_removed", self.removed.capacity() * size_of::<u64>()),
            ("extension_table", self.extensions.heap_bytes()),
        ]);
    }

    /// Bytes of the columns that view a mapped file rather than the heap.
    pub(crate) fn mapped_bytes(&self) -> usize {
        let viewed = |is_view: bool, bytes: usize| if is_view { bytes } else { 0 };
        viewed(self.name_start.is_view(), self.len() * size_of::<u32>())
            + viewed(self.parent.is_view(), self.len() * size_of::<u32>())
            + viewed(self.name_len.is_view(), self.len() * size_of::<u16>())
            + viewed(self.extension.is_view(), self.len() * size_of::<u16>())
            + viewed(self.flags.is_view(), self.len())
    }
}

/// A base's columns as `Base` holds them: the unchanging ones as `Column`s (owned or viewed), dates resident.
pub struct ColumnSet {
    pub name_start: Column<u32>,
    pub parent: Column<u32>,
    pub name_len: Column<u16>,
    pub extension: Column<u16>,
    pub flags: Column<u8>,
    pub modified: Vec<u64>,
    pub size: Sizes,
}

impl From<Columns> for ColumnSet {
    fn from(c: Columns) -> Self {
        Self {
            name_start: c.name_start.into(),
            parent: c.parent.into(),
            name_len: c.name_len.into(),
            extension: c.extension.into(),
            flags: c.flags.into(),
            modified: c.modified,
            size: c.size,
        }
    }
}

/// A base's columns while they are filled (a build, a merge).
#[derive(Default)]
pub struct Columns {
    pub name_start: Vec<u32>,
    pub parent: Vec<u32>,
    pub name_len: Vec<u16>,
    pub extension: Vec<u16>,
    pub flags: Vec<u8>,
    pub modified: Vec<u64>,
    pub size: Sizes,
}

impl Columns {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            name_start: Vec::with_capacity(n),
            parent: Vec::with_capacity(n),
            name_len: Vec::with_capacity(n),
            extension: Vec::with_capacity(n),
            flags: Vec::with_capacity(n),
            modified: Vec::with_capacity(n),
            size: Sizes::with_capacity(n),
        }
    }

    pub fn len(&self) -> usize {
        self.name_start.len()
    }

    pub fn is_empty(&self) -> bool {
        self.name_start.is_empty()
    }

    /// Append `entry` (its flags cut to the column's) with extension id `extension`.
    pub fn push(&mut self, entry: &Entry, extension: u16) {
        self.name_start.push(entry.name_start);
        self.parent.push(entry.parent);
        self.name_len.push(entry.name_len);
        self.extension.push(extension);
        self.flags.push((entry.flags & SAVED_FLAGS) as u8);
        self.modified.push(entry.filetime());
        // A folder's size isn't tracked; saving 0 keeps the column's meaning one thing.
        self.size.push(if entry.is_directory() {
            0
        } else {
            entry.size()
        });
    }
}

/// The flags a base entry's column holds: a base keeps one name arena, and removals are the bitmap.
pub const SAVED_FLAGS: u16 = crate::store::FLAG_DIRECTORY | crate::store::FLAG_ASCII;

/// Fills a base's columns and its extension table entry by entry, in name order (a build, a merge).
pub struct BaseBuilder {
    pub columns: Columns,
    extensions: Extensions,
    key: Vec<u8>,
}

impl BaseBuilder {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            columns: Columns::with_capacity(n),
            extensions: Extensions::default(),
            key: Vec::new(),
        }
    }

    /// Append `entry`, whose name is `name`.
    pub fn push(&mut self, entry: &Entry, name: &[u8]) {
        let id = self.extensions.id_of(entry, name, &mut self.key);
        self.columns.push(entry, id);
    }

    pub fn len(&self) -> usize {
        self.columns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    pub fn finish(self) -> Base {
        Base::from_columns(self.columns, self.extensions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A size moves between the column and the side table as it crosses `LARGE_SIZE`, either way.
    #[test]
    fn sizes_of_4_gib_and_more_live_in_the_side_table() {
        let mut sizes = Sizes::default();
        for size in [0, 7, LARGE_SIZE as u64 - 1, LARGE_SIZE as u64, 6 << 30] {
            sizes.push(size);
            assert_eq!(sizes.get(sizes.len() - 1), size);
        }
        assert_eq!(sizes.large_count(), 2);
        sizes.set(4, 12);
        sizes.set(1, 1 << 40);
        assert_eq!(
            (0..5).map(|i| sizes.get(i)).collect::<Vec<_>>(),
            [0, 1 << 40, LARGE_SIZE as u64 - 1, LARGE_SIZE as u64, 12]
        );
        assert_eq!(sizes.large_count(), 2);
        sizes.resize(2);
        assert_eq!(sizes.large_count(), 1);
    }

    /// A column views its bytes when they're aligned for its type and copies them when they aren't, with the same
    /// values either way; one that doesn't fit in the backing is refused.
    #[test]
    fn a_column_views_aligned_bytes_and_copies_misaligned_ones() {
        let values = [1u32, 0x0102_0304, u32::MAX, 7];
        let encoded: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut seen = [false; 2];
        for offset in 0..size_of::<u32>() {
            let mut bytes = vec![0xAA; offset];
            bytes.extend_from_slice(&encoded);
            let backing: Arc<dyn Backing> = Arc::new(bytes);
            let aligned =
                (backing.bytes().as_ptr() as usize + offset).is_multiple_of(align_of::<u32>());
            let column = Column::<u32>::in_backing(&backing, offset, values.len()).unwrap();
            assert_eq!(&column[..], &values[..], "offset {offset}");
            assert_eq!(column.is_view(), aligned, "offset {offset}");
            assert_eq!(column.heap_bytes() == 0, aligned, "offset {offset}");
            seen[aligned as usize] = true;
            assert!(Column::<u32>::in_backing(&backing, offset, values.len() + 1).is_none());
            assert!(Column::<u32>::in_backing(&backing, usize::MAX, 1).is_none());
        }
        assert_eq!(
            seen,
            [true, true],
            "both an aligned and a misaligned offset ran"
        );
    }
}
