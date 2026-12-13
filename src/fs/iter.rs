use crate::fs::{DirEntryLike, RawDirEntry};
#[allow(unused)]
use crate::{
    Unique, dirent64,
    fs::{self, DirEntry, DirStream, FileType, OwnedDir, Result},
    util,
};
use core::{
    cell::Cell, ffi::CStr, hint::assert_unchecked, marker::PhantomData, mem::MaybeUninit, slice,
};
use libc::{AT_SYMLINK_NOFOLLOW, fstatat, stat};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
/**
 Bookmarked path-construction state shared by every directory iterator.

 Combines the base-path buffer with the index marking where filenames start,
 so the two always stay in sync.
*/
#[derive(Debug)]
pub struct Metadata<'dir> {
    buffer: Vec<MaybeUninit<u8>>,
    /// Index into `buffer` where filenames start (avoids recalculating)
    file_index: usize,
    /// Depth of the bookmarked base path relative to the traversal root
    depth: u32,
    // Used as an internal hack, may need to remove
    fd: BorrowedFd<'dir>,
}

impl AsRawFd for Metadata<'_> {
    #[inline]
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}
impl AsFd for Metadata<'_> {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Metadata<'_> {
    const FAST_PATH: usize = 256;

    /**
    Shared tail of [`Self::new`]/[`Self::new_with`]: given a `buffer` whose capacity is
    already known to be at least `total_capacity`, sets its length, writes the base path plus
    trailing `/` at the front, and assembles the [`Metadata`].

    */
    #[inline]
    #[expect(clippy::indexing_slicing, reason = "panic free")]
    fn finish<T: DirEntryLike>(
        path: &T,
        fd: BorrowedFd,
        mut buffer: Vec<MaybeUninit<u8>>,
        total_capacity: usize,
    ) -> Self {
        let needs_slash = usize::from(path != b"/".as_ref());
        let len = path.len();

        // SAFETY: callers guarantee `buffer.capacity() >= total_capacity`; we immediately write
        // the bytes we read from and later overwrite filename bytes. The memory remains
        // uninitialised though but we track capacity via its len, as len==capacity.
        unsafe { buffer.set_len(total_capacity) };

        //SAFETY: always true, allow compiler to elide panics
        unsafe { assert_unchecked(buffer.len() > len) };

        // (this is internally a `memcpy`)
        buffer[..len].write_copy_of_slice(path);

        // In-bounds always
        buffer[len].write(b'/');
        #[expect(clippy::cast_possible_truncation, reason = "below u32")]
        Self {
            buffer,
            file_index: len + needs_slash,
            depth: path.depth() as u32,
            // SAFETY: It is always a valid fd and this struct is ONLY EVER DROPPED when the main struct its part of is dropped.
            fd: unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) },
        }
        // for 'len' we only read up to len bytes, so inc the ase it's not a directory, we intentionally omit the last slash by truncation.
    }

    #[inline]
    fn new<T: DirEntryLike>(path: &T, fd: BorrowedFd) -> Self {
        let needs_slash = usize::from(path != b"/".as_ref());
        /*
        Fast-path filename capacity (+NUL is included in the filename during append).
        Longer names take the cold slow-path reserve in `reserve_for_long_name`.
        Most filepaths will never be longer than this. In the odd-case they are, it's really rare
        with no negligible affect otherwise
        */
        let len = path.len();
        let total_capacity = len + Self::FAST_PATH + needs_slash;

        let buffer: Vec<MaybeUninit<u8>> = Vec::with_capacity(total_capacity);

        Self::finish(path, fd, buffer, total_capacity)
    }

    /**
    Builds a [`Metadata`] the same way as [`Self::new`], but reuses a previously obtained
    `storage` buffer (e.g. one reclaimed via [`DirIter::to_raw_storage`]) instead of allocating
    a fresh one.

    The old contents of `storage` are discarded (`Vec::clear`, a no-op for `MaybeUninit<u8>`),
    and the new base path is written over the existing allocation. When `storage`'s capacity is
    already at least `path.len() + FAST_PATH`, this is allocation-free; otherwise
    it is grown via `Vec::reserve_exact` rather than `Vec::reserve`, since `storage` is typically
    an *inherited* buffer (reclaimed from a previous, unrelated directory) that may already carry
    a sizeable capacity of its own — amortised (doubling) growth on top of that would waste
    memory for a size we don't expect to need again, so we only grow by exactly what's required.
    */
    #[inline]
    fn new_with<T: DirEntryLike>(
        path: &T,
        fd: BorrowedFd,
        mut buffer: Vec<MaybeUninit<u8>>,
    ) -> Self {
        let needs_slash = usize::from(path != b"/".as_ref());
        let len = path.len();
        #[allow(clippy::integer_division, clippy::integer_division_remainder_used)]
        // The value 2 is heuristically chosen, as there is no perfect value.
        // Tuning this value turned 1700 allocations in heaptrack into a total of 70... (for this specific code path)
        let total_capacity = len + const { Self::FAST_PATH / 2 } + needs_slash;

        // Drop the previous contents but keep the allocation, then only grow it (cold path)
        // if the new base path doesn't already fit in what's left over from last time.
        buffer.clear();
        if util::unlikely(buffer.capacity() < total_capacity) {
            // Let the allocator round up for us, this gives very few reallocations in practice
            buffer.reserve(total_capacity - buffer.len());
        }

        Self::finish(path, fd, buffer, total_capacity)
    }


    #[inline]
    #[must_use]
    #[rustfmt::skip]
    // just keeps code clean
    fn _dirent_statcall(&self,drnt: &Unique<dirent64>) -> FileType {
        // NOFOLLOW to keep readdir semantic
        stat_syscall!(fstatat,self,drnt.d_name(),AT_SYMLINK_NOFOLLOW,FileType::Unknown)
    }

    /**
    Gets file metadata for the given `dirent64`, without following symbolic links.
    following symbolic links.

    # Errors
    Returns `DirEntryError::IOError` if the stat operation fails.

    # Examples

    Exercises both [`Self::get_stat`] and [`Self::get_lstat`] against a symlink, showing that
    the former reports the link itself while the latter reports its target:

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _, DirStream as _, FileType};
    use std::fs::{self, File};
    use std::os::unix::fs::symlink;

    let temp_dir = std::env::temp_dir().join("test_diriter_get_stat_get_lstat");
    let _=fs::remove_dir_all(&temp_dir);
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();
    symlink(temp_dir.join("file1.txt"), temp_dir.join("link1")).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    let mut iter = dir.readdir().unwrap();

    let mut checked = false;
    while let Some(drnt) = iter.fd.next_pointer() {
        // Not null terminated, cheap to check before doing any syscalls.
        if unsafe { drnt.d_name_slice() } != b"link1" {
            continue;
        }

        // `get_stat` does not follow symlinks, so the link itself is reported.
        let st = iter.meta.get_stat(drnt).unwrap();
        assert!(FileType::from(&st).is_symlink());

        // `get_lstat` follows symlinks, so the link's target is reported instead.
        let lst = iter.meta.get_lstat(drnt).unwrap();
        assert!(FileType::from(&lst).is_regular_file());
        checked = true;
    }

    assert!(checked);
    fs::remove_dir_all(&temp_dir).unwrap();
    ```
    */
    #[inline]
    pub fn get_stat(&self, drnt: &Unique<dirent64>) -> fs::Result<stat> {
        stat_syscall!(fstatat, self, drnt.d_name(), AT_SYMLINK_NOFOLLOW)
    }

    /**
    Gets file metadata for the given `dirent64`,  following symbolic links.

    # Errors
    Returns `DirEntryError::IOError` if the stat operation fails.

    See [`Self::get_stat`]'s docs for an example exercising both methods together.
    */
    #[inline]
    pub fn get_lstat(&self, drnt: &Unique<dirent64>) -> fs::Result<stat> {
        stat_syscall!(fstatat, self, drnt.d_name(), 0)
    }

    #[must_use]
    #[inline]
    /// Returns the [`FileType`] of the given `dirent64`, falling back to a `stat` syscall
    /// when `d_type` is unavailable or reports `DT_UNKNOWN`.
    pub fn get_filetype(&self, drnt: &Unique<dirent64>) -> FileType {
        #[cfg(not(has_d_type))]
        {
            self._dirent_statcall(drnt)
        }
        #[cfg(has_d_type)]
        {
            // SAFETY: valid to access
            match FileType::from_dtype(unsafe { drnt.d_type() }) {
                FileType::Unknown => self._dirent_statcall(drnt),
                known => known,
            }
        }
    }

    #[inline(never)]
    fn reserve_for_long_name(&mut self, required_len: usize) {
        let current_len = self.buffer.len();
        self.buffer.reserve(required_len - current_len);
        // SAFETY: we reserved+(some extra, we assume weird fs here, like reiser or openzfs ) enough capacity and bytes in the extended range
        // are immediately written by `copy_to_nonoverlapping`.
        unsafe { self.buffer.set_len(required_len) };
    }

    #[inline]
    #[expect(clippy::indexing_slicing, reason = "panic free")]
    /**
    Copies a NUL-terminated directory-entry name (`d_name_cstr`, including its NUL byte) into the
    buffer right after the bookmarked base path, growing the buffer first if required.

    Returns the resulting full path (base path + '/' + name) as a `&CStr`.
    */
    pub fn copy_dname(&mut self, drnt: &Unique<dirent64>) -> &CStr {
        // Where the start of the file name should be in the buffer.
        let base_len = self.file_index;
        // SAFETY: just obtained, pointer is aligned, alive etc.
        let d_name_cstr = unsafe { drnt.d_name_cstr().to_bytes_with_nul() };
        let name_len = d_name_cstr.len(); //technically should be a u16 but we need it for indexing :( // we need +1 bc this strlen omits null terminator
        let required_len = base_len + name_len;
        //SAFETY: trivial, name_len=>1 (POSIX standard) ; ALLOWS US TO ELIDE BOUNDS CHECKS
        // rustc knows this but it's unsigned overflow conditions being annoying.
        unsafe { assert_unchecked(required_len > base_len) };

        // Ensure the buffer can hold `required_len` bytes, growing it (cold path) if necessary.
        if util::unlikely(required_len > self.buffer.len()) {
            self.reserve_for_long_name(required_len);
        }
        // SAFETY: the branch above guarantees `buffer.len() >= required_len`.
        // (Possibly due to )
        unsafe { assert_unchecked(required_len <= self.buffer.len()) }
        // Get the amount of the buffer we wish to initialise, truncated to the required length.
        let buffer = &mut self.buffer[..required_len];

        // Get the portion of the buffer that goes past the last slash, up to the name+NUL
        // and then copy name into the uninit memory.
        buffer[base_len..].write_copy_of_slice(d_name_cstr);
        //^this is a memcpy.
        // SAFETY: the buffer is guaranteed null terminated(copying a null terminated string)
        // &CStr is a &[u8]/&[i8] underneath.
        let bytes = unsafe { slice::from_raw_parts(buffer.as_ptr().cast(), required_len) };
        // SAFETY: guraranteed to have no interior nulls, length is suited etc etc.
        unsafe { CStr::from_bytes_with_nul_unchecked(bytes) }
    }

    /**
    Returns the directory path this iterator was created for (including its trailing `/`,
    or just `/` for the root) as a NUL-terminated `&CStr`.

    Reuses the shared path buffer instead of allocating: `buffer[..file_index]` already holds
    the base path plus its separator, written once in [`Self::finish`] and never touched again
    by [`Self::copy_dname`], so this only needs to stamp a NUL right after it — the first byte
    of the very scratch area the next `copy_dname` call would overwrite anyway, so nothing of
    value is lost by writing to it here. Takes `&mut self` because of that write, the same as
    `copy_dname`.
    */
    #[inline]
    #[must_use]
    pub fn dirpath(&mut self) -> &CStr {
        let base_len = self.file_index;
        // `buffer`'s length only ever grows (see `finish`/`reserve_for_long_name`) and starts
        // out at least `FAST_PATH` bytes past `file_index`, so this is always in bounds.
        // SAFETY:as above
        unsafe { self.buffer.get_unchecked_mut(base_len).write(0) };
        // SAFETY: `buffer[..base_len]` is the base path + separator (a real filesystem path,
        // so no interior NULs), immediately followed by the NUL byte just written above.
        let bytes = unsafe { slice::from_raw_parts(self.buffer.as_ptr().cast(), base_len + 1) };
        // SAFETY:as above
        unsafe { CStr::from_bytes_with_nul_unchecked(bytes) }
    }

    /**
    Builds an owned [`DirEntry`] from a raw `dirent64` pointer, using the bookmarked base path.

    This is the single place where a raw kernel/libc entry becomes a [`DirEntry`]. Each call:

    1. Determines the [`FileType`]. `d_type` is used when the platform and filesystem supply it;
       only when it is `DT_UNKNOWN` (or unavailable on the target) does it fall back to an
       `fstatat` against the directory fd. Skipping that syscall is a major performance win.
    2. Copies the entry name into the shared buffer after the base path (see [`Self::copy_dname`])
       and allocates the full path (`base/name`) from it.
    3. Records the inode (`d_ino`), `depth` (base depth + 1) and `file_name_index`
       (where the filename starts inside the path, so `file_name()` is a free slice).

    The shared buffer is overwritten on every call, which is why the returned [`DirEntry`] owns a
    copy of the path rather than borrowing from `self`.

    # Notes
    - This does **not** filter `.` and `..`; [`Iterator::next`] does that before calling this.
    - `drnt` must come from the stream this `Metadata` belongs to, and must not have been
      invalidated by advancing that stream (the same rule as `get_next_entry`).
    - Because `get_next_entry` borrows the whole [`DirIter`] mutably, you cannot hold its entry
      and also call this through `iter.meta`. [`DirIter::next`] avoids that by borrowing the
      stream and `meta` as disjoint fields, so prefer `next()` unless you are implementing
      your own iterator on top of a [`DirStream`].

    # Examples

    The entry produced by this function is what [`DirIter::next`] yields:

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _, FileType};
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_construct_direntry");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    #[cfg(not(target_os = "linux"))]
    let mut iter = dir.readdir().unwrap();
    #[cfg(target_os = "linux")]
    let mut iter = dir.getdents().unwrap();

    let entry = iter.next().unwrap();
    // The filename is the tail of the full path, which starts with the base path.
    assert_eq!(entry.file_name(), b"file1.txt");
    assert!(entry.starts_with(&dir));
    assert!(entry.ends_with(b"/file1.txt"));
    // One level deeper than the directory it was read from.
    assert_eq!(entry.depth(), dir.depth() + 1);
    assert!(entry.is_regular_file());
    fs::remove_dir_all(&temp_dir).unwrap();
    ```
    */
    #[inline]
    pub fn construct_direntry(&mut self, drnt: &Unique<dirent64>) -> DirEntry {
        self.construct_raw_direntry(drnt).into()
    }

    /**
    Builds a borrowed [`RawDirEntry`] from a raw `dirent64` pointer, using the bookmarked base path.

    This is the actual implementation behind [`Self::construct_direntry`] (which just calls this
    and converts the result `.into()` an owned [`DirEntry`]); see that method's docs above for the
    full breakdown of how the file type, path, inode, depth and `file_name_index` are derived.

    The returned [`RawDirEntry`] borrows its path from `self`'s shared buffer rather than
    allocating, which is cheaper when the entry doesn't need to outlive the next call into this
    `Metadata` (the buffer is overwritten on every call, see [`Self::copy_dname`]).

    # Examples

    Because the returned [`RawDirEntry`] borrows `self` (`iter.meta`) mutably, it must be
    consumed (e.g. inspected or promoted via [`RawDirEntry::to_owned`]) before the next call to
    [`Self::construct_raw_direntry`]/[`Self::construct_direntry`] can run — the same borrow this
    pattern uses in [`DirIter::get_next_entry`]'s docs, except here each entry stays borrowed
    instead of being copied out:

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _, DirStream as _};
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_construct_raw_direntry");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    let mut iter = dir.readdir().unwrap();

    let mut seen = false;
    // `iter.fd.next_pointer()` borrows only `fd`, leaving `iter.meta` free to borrow below.
    while let Some(drnt) = iter.fd.next_pointer() {
        let name = unsafe { drnt.d_name_slice() }; // Note: not null terminated.
        if name == b"." || name == b".." {
            continue;
        }

        // `raw` borrows `iter.meta`'s shared buffer, so it must be used within this iteration.
        let raw = iter.meta.construct_raw_direntry(drnt);
        assert_eq!(raw.file_name(), b"file1.txt");
        assert!(raw.starts_with(&dir));
        assert_eq!(raw.depth(), dir.depth() + 1);
        assert!(raw.is_regular_file());

        // Promote to an owned `DirEntry` only if it needs to outlive this iteration.
        let owned = raw.to_owned();
        assert_eq!(owned.file_name(), b"file1.txt");
        seen = true;
    }

    assert!(seen);
    fs::remove_dir_all(&temp_dir).unwrap();
    ```
    */
    #[inline]
    pub fn construct_raw_direntry(&mut self, drnt: &Unique<dirent64>) -> RawDirEntry<'_> {
        RawDirEntry {
            depth: self.depth + 1,
            file_name_index: self.file_index,
            // filetype Only fall back to an `fstatat` when the filesystem doesn't supply `d_type`  (skipping the syscall is a massive perf win).
            file_type: self.get_filetype(drnt),
            path: self.copy_dname(drnt),
            // SAFETY: Just obtained, safe to access memory
            inode: unsafe { drnt.d_ino() },
            is_cached_traversable: Cell::new(None), // Lazy cache for traversal checks
        }
    }
}

/**
 POSIX-compliant directory iterator using libc's `readdir`.

 This iterator traverses directory entries using the standard POSIX directory-reading API
 ([`OwnedDir`] owns the underlying `DIR*` stream). It automatically skips `.` and `..` entries
 and provides a safe Rust interface over the underlying C library functions.
*/
pub type ReadDir<'dir> = DirIter<'dir, OwnedDir>;

/**
 High-throughput directory iterator backed by `getdents` or `getdirentries` (via
 [`fs::OwnedFdDir`]), depending on the target platform.

 This implementation reads directory entries in batches directly from the kernel, which
 reduces libc overhead and is typically faster than [`ReadDir`] (`readdir`) when walking large
 directories.

 It also avoids implicit `stat` calls for each entry — see [`Metadata::construct_direntry`] —
 and only falls back to metadata lookups via `fstatat` when the filesystem does not provide a
 usable entry type.
*/
#[cfg(has_faster_readdir)]
pub type GetDents<'dir, const BUFFER_SIZE: usize = { fs::BUFFER_SIZE }> =
    DirIter<'dir, fs::OwnedFdDir<BUFFER_SIZE>>;

/**
   Directory iterator shared by [`ReadDir`] and [`GetDents`]: a raw entry stream plus the
   bookmarked base path used to build each entry's full path.

   # Lending-style design

   The raw stream is a *lending* iterator (see the `lending-iterator` / `streaming-iterator`
   crates): [`DirIter::get_next_entry`] returns a reference *borrowed from the iterator itself*
   (a pointer into the kernel/libc buffer), valid only until the next call. The borrow checker
   therefore forbids advancing while an entry is still held, which `std::iter::Iterator` cannot
   express.

   The [`Iterator`] implementation sits on top of that: each step reads one raw entry, then
   [`Metadata::construct_direntry`] copies it into an owned [`DirEntry`], so items can be
   collected, sent across threads, etc.

   # Path construction

   The base directory path is written **once** into a single buffer (`meta`), followed by `/`.
   For every entry only the filename (plus NUL) is copied after that slash
   ([`Metadata::copy_dname`]) and the full path is allocated from the buffer. No per-entry
   join/format/`strlen` is needed, and the buffer is reused for the whole directory.

   ```text
   buffer:  /home/user/dir/ file1.txt\0
            ^ base path    ^ file_index (filenames start here, overwritten per entry)
   ```

   # Examples

   ```
   use fdf::fs::{DirEntry, DirEntryLike as _};
   use std::fs::{self, File};

   let temp_dir = std::env::temp_dir().join("test_dir_iter_docs");
   fs::create_dir(&temp_dir).unwrap();
   File::create(temp_dir.join("a.txt")).unwrap();
   File::create(temp_dir.join("b.txt")).unwrap();

   let dir = DirEntry::new(&temp_dir).unwrap();
   #[cfg(not(target_os = "linux"))]
   let iter = dir.readdir().unwrap();
   #[cfg(target_os = "linux")]
   let iter = dir.getdents().unwrap();

   // Items are owned, so they outlive the iterator step that produced them.
   let mut names: Vec<_> = iter.map(|e| e.file_name().to_vec()).collect();
   names.sort();
   assert_eq!(names, [b"a.txt".to_vec(), b"b.txt".to_vec()]);
   fs::remove_dir_all(&temp_dir).unwrap();
   ```

   See [`DirIter::get_next_entry`] for an example that drives the raw entry stream and
   [`Metadata::construct_direntry`] manually, bypassing the [`Iterator`] impl.
*/
#[derive(Debug)]
#[allow(clippy::partial_pub_fields)]
pub struct DirIter<'dir, S: DirStream> {
    /// The raw entry stream, closed when the iterator is dropped.
    ///
    /// Public so callers can invoke [`DirStream::next_pointer`] directly (disjoint from
    /// `meta`), mirroring what [`DirIter::next`] does internally — see
    /// [`DirIter::get_next_entry`] for a worked example.
    pub fd: S,
    /// Bookmarked base-path state (buffer + filename index + depth+static fd), reused for every entry
    /// (only constructed once per dir).
    ///
    /// Explicitly allowed public metadata for formation of full paths, see API examples how to use.
    pub meta: Metadata<'dir>,
    // Give it a marker so it can't be publicly constructed
    _marker: PhantomData<S>,
}

impl<S: DirStream> AsRawFd for DirIter<'_, S> {
    #[inline]
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl<S: DirStream> AsFd for DirIter<'_, S> {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl<S: DirStream> DirIter<'_, S> {
    /**
    Reads the next directory entry using the libc `readdir` function.

    This function provides a safe wrapper around the libc `readdir` call, advancing
    the directory stream and returning a pointer to the next directory entry.

    The function handles the underlying directory stream management automatically,
    including positioning and error conditions.

    This was mainly implemented to expose a lower-level interface so that callers can drive the
    stream themselves, e.g. with [`std::iter::from_fn`]. It is not meant to be used without an
    explicit reason — prefer [`DirIter::next`] (via the [`Iterator`] impl) for normal traversal.

    > **Note:** unlike [`DirIter::next`], this returns *all* directory entries, including `.`
    > and `..`. Filtering those out is left to the caller.

    # Returns
    `Some` with a reference to the next [`Unique<dirent64>`](Unique) when an entry is
    successfully read, or `None` once the end of the directory is reached (or an error occurs).

    # Note
    The directory stream is always valid and open for the lifetime of `self` (the destructor
    closes it). The returned reference borrows `self` mutably, so the borrow checker enforces
    that it is consumed (e.g. copied out, or passed to [`Metadata::construct_direntry`]) before
    the next call to [`get_next_entry`](Self::get_next_entry) can advance the stream again —
    no `unsafe` is required to uphold this.

    # Examples

    ```
    use fdf::fs::{DirEntry,DirEntryLike as _};
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_get_next_entry");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    let mut iter = dir.readdir().unwrap();

    // The returned reference borrows the stream, so copy the name out before advancing.
    let mut names: Vec<_> = std::iter::from_fn(|| {
        iter.get_next_entry()
            .map(|entry| unsafe { entry.d_name_cstr() }.to_owned())
    })
    .collect();
    names.sort();

    // Unlike the `Iterator` implementation, "." and ".." are included.
    assert_eq!(names.len(), 3);
    assert_eq!(names[0].as_bytes(), b".");
    assert_eq!(names[1].as_bytes(), b"..");
    assert_eq!(names[2].as_bytes(), b"file1.txt");
    fs::remove_dir_all(&temp_dir).unwrap();
    ```

    Combined with [`Metadata::construct_direntry`], this is effectively a manual, inlined
    reimplementation of [`DirIter::next`]: read a raw pointer via the public `fd` field (which
    implements [`DirStream`](fs::DirStream)), skip `.`/`..`, then build an owned [`DirEntry`]
    from it before advancing again. `fd` and `meta` are disjoint fields, so the borrow checker
    lets this borrow `fd` alone, leaving `meta` free — unlike
    [`get_next_entry`](Self::get_next_entry), which takes `&mut self` and so would also lock
    `meta` for the lifetime of the returned reference:

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _, DirStream as _};
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_get_next_entry_construct");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    let mut iter = dir.readdir().unwrap();

    let mut entries = Vec::new();
    // `iter.fd.next_pointer()` borrows only `fd`, leaving `iter.meta` free to borrow below.
    while let Some(drnt) = iter.fd.next_pointer() {
        // `d_name_slice` is cheap to check and avoids allocating for "." and "..".
        let name = unsafe { drnt.d_name_slice() }; // Note: not null terminated.
        if name == b"." || name == b".." {
            continue;
        }
        entries.push(iter.meta.construct_direntry(drnt));
    }

    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].file_name(), b"file1.txt");
    fs::remove_dir_all(&temp_dir).unwrap();
    ```
    */
    #[inline]
    pub fn get_next_entry(&mut self) -> Option<&Unique<dirent64>> {
        self.fd.next_pointer()
    }

    #[doc(hidden)]
    /**
    Reclaims the bookmarked path buffer backing this iterator, discarding the rest of the
    iterator's state (the open fd/stream is dropped/closed as usual).

    This is meant to be paired with [`Self::from_fd_with_storage`] /
    [`Self::new_with_storage`] (exposed on [`DirEntryLike`] as `readdir_with_storage` and
    `getdents_with_storage`): once an iterator for one directory is exhausted, its buffer can
    be handed to the constructor for the *next* directory instead of letting a fresh
    allocation happen, which matters when walking many sibling/child directories in sequence.

    The returned `Vec` may contain uninitialised bytes past the portion that was last written
    (the base path + filename); it carries no useful contents of its own; only its allocation
    (capacity) is worth keeping.

    # Examples

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _};
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_to_raw_storage");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();
    let subdir = temp_dir.join("subdir");
    fs::create_dir(&subdir).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    let subdir_entry = DirEntry::new(&subdir).unwrap();

    let mut iter = dir.readdir().unwrap();
    assert!(iter.next().is_some());
    // Reclaim the buffer once we're done with this directory...
    let storage = iter.to_raw_storage();

    // ...and reuse it for the next directory, avoiding a fresh allocation.
    let mut next_iter = subdir_entry.readdir_with_storage(storage).unwrap();
    assert!(next_iter.next().is_none()); // `subdir` is empty
    fs::remove_dir_all(&temp_dir).unwrap();
    ```
    */
    #[inline]
    pub fn to_raw_storage(self) -> Vec<MaybeUninit<u8>> {
        self.meta.buffer
    }

    #[inline]
    /// A simple wrapper around [`Metadata::get_filetype`].
    pub fn get_filetype(&self, drnt: &Unique<dirent64>) -> FileType {
        // `drnt` is a valid reference obtained from this iterator's own stream,
        // so it has not been invalidated by another `readdir`/`getdents(64)` call.
        self.meta.get_filetype(drnt)
    }

    #[inline]
    #[must_use]
    /// A simple wrapper around [`Metadata::dirpath`].
    pub fn dirpath(&mut self) -> &CStr {
        self.meta.dirpath()
    }

    /// Opens `dir` and wraps it in an iterator.
    #[inline]
    pub(crate) fn new<T: DirEntryLike>(dir: &T) -> Result<Self> {
        Self::from_fd(dir.open()?, dir)
    }

    /// Constructs a `DirIter` from a pre-opened file descriptor, skipping the `open()` call.
    ///
    /// Used when the caller already holds an fd obtained via `openat`, avoiding a second
    /// full-path resolution for the child directory.
    #[inline]
    pub(crate) fn from_fd<T: DirEntryLike>(dfd: OwnedFd, dir: &T) -> Result<Self> {
        S::from_owned_fd(dfd).map(|fd| Self {
            // Captured before `dfd` is consumed below; the fd value itself never changes afterwards.
            // SAFETY: valid until S is dropped.
            meta: Metadata::new(dir, unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) }),
            fd,
            _marker: PhantomData, // avoids public construction
        })
    }

    /**
    Opens `dir` and wraps it in an iterator, like [`Self::new`], but reuses `storage` for the
    bookmarked base-path buffer instead of allocating a new one.

    `storage` is typically a buffer reclaimed from a previous, now-exhausted iterator via
    [`Self::to_raw_storage`] — see that method's docs for a worked example. This is what backs
    [`DirEntryLike::readdir_with_storage`](fs::DirEntryLike::readdir_with_storage) and
    [`DirEntryLike::getdents_with_storage`](fs::DirEntryLike::getdents_with_storage).

    # Errors
    Returns `Err` under the same conditions as [`Self::new`].
    */
    #[inline]
    pub(crate) fn new_with_storage<T: DirEntryLike>(
        dir: &T,
        storage: Vec<MaybeUninit<u8>>,
    ) -> Result<Self> {
        Self::from_fd_with_storage(dir.open()?, dir, storage)
    }

    /// Constructs a `DirIter` from a pre-opened file descriptor and a reused base-path buffer.
    ///
    /// Combines [`Self::from_fd`] (skip the `open()` call) with [`Self::new_with_storage`]
    /// (skip the buffer allocation); see both for details.
    #[inline]
    pub(crate) fn from_fd_with_storage<T: DirEntryLike>(
        dfd: OwnedFd,
        dir: &T,
        storage: Vec<MaybeUninit<u8>>,
    ) -> Result<Self> {
        S::from_owned_fd(dfd).map(|fd| Self {
            // SAFETY: valid until S is dropped, same as `from_fd`.
            meta: Metadata::new_with(
                dir,
                unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) },
                storage,
            ),
            fd,
            _marker: PhantomData, // avoids public construction
        })
    }
}

impl<S: DirStream> Iterator for DirIter<'_, S> {
    type Item = DirEntry;
    /**
    Returns the next [`DirEntry`] in the directory, skipping the "." and ".." entries.

    Returns `None` once the directory is exhausted or if reading the stream fails.

    Each call reads one raw entry via [`DirIter::get_next_entry`] (skipping `.`/`..`) and then
    hands it to [`Metadata::construct_direntry`] to build an owned [`DirEntry`]. Because the
    result is owned, unlike the raw stream it does *not* borrow from `self`, so (unlike
    `get_next_entry`) it can be freely stored, collected, or sent across threads between calls
    to `next`.

    # Examples

    Basic usage, matching a single created file:

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _};
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_dir_iter_next");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    // lazy test intended for CI target
    #[cfg(not(target_os="linux"))]
    let mut iter = dir.readdir().unwrap();
    #[cfg(target_os="linux")] // works on mac/bsds/etc
    let mut iter=dir.getdents().unwrap();

    // "." and ".." are skipped, so the only entry is the file we created.
    let entry = iter.next().unwrap();
    assert_eq!(entry.file_name(), b"file1.txt");
    assert!(iter.next().is_none());
    fs::remove_dir_all(&temp_dir).unwrap();
    ```

    Because items are owned [`DirEntry`]s, standard [`Iterator`] adapters work directly,
    including collecting entries for both a file and a subdirectory into a `Vec`:

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _, FileType};
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_dir_iter_next_collect");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();
    fs::create_dir(temp_dir.join("subdir")).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    #[cfg(not(target_os="linux"))]
    let iter = dir.readdir().unwrap();
    #[cfg(target_os="linux")]
    let iter = dir.getdents().unwrap();

    // `collect` works because each yielded `DirEntry` is owned, not borrowed from `iter`.
    let mut entries: Vec<DirEntry> = iter.collect();
    entries.sort_by(|a, b| a.file_name().cmp(b.file_name()));

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].file_name(), b"file1.txt");
    assert!(entries[0].is_regular_file());
    assert_eq!(entries[1].file_name(), b"subdir");
    assert!(entries[1].is_dir());
    // Children are one level deeper than the directory they were read from.
    assert_eq!(entries[0].depth(), dir.depth() + 1);
    fs::remove_dir_all(&temp_dir).unwrap();
    ```
    */
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        //split into disjoint mutable borrows as self.
        while let Some(drnt) = self.fd.next_pointer() {
            // avoids using strlen/strcmp on the pointer (avoids unnecessary non inlineable function calls)
            skip_dot_or_dot_dot_entries!(drnt, continue);
            return Some(self.meta.construct_direntry(drnt));
        }
        None
    }
}
