#[allow(unused)]
use crate::{
    Unique, dirent64, fs,
    fs::{DirEntry, DirStream, FileType, OwnedDir, Result},
    util,
};
use core::{cell::Cell, ffi::CStr, hint::assert_unchecked, mem::MaybeUninit, slice};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

/**
 Bookmarked path-construction state shared by every directory iterator.

 Combines the base-path buffer with the index marking where filenames start,
 so the two always stay in sync.
*/
#[derive(Debug)]
struct Metadata<'dir> {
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
    #[inline]
    #[expect(clippy::indexing_slicing, reason = "panic free")]
    fn new(path: &DirEntry, fd: BorrowedFd) -> Self {
        let needs_slash = usize::from(path != b"/");
        /*
        Fast-path filename capacity (+NUL is included in the filename during append).
        Longer names take the cold slow-path reserve in `reserve_for_long_name`.
        Most filepaths will never be longer than this. In the odd-case they are, it's really rare
        with no negligible affect otherwise
        */
        let len = path.len();
        const FAST_PATH_DIRENT_LENGTH: usize = 256;
        let total_capacity = len + FAST_PATH_DIRENT_LENGTH + needs_slash;

        let mut buffer: Vec<MaybeUninit<u8>> = Vec::with_capacity(total_capacity);
        // SAFETY: we immediately write the bytes we read from and later overwrite filename bytes.
        // The memory remains uninitialised though but we track capacity via its len, as len==capacity.
        unsafe { buffer.set_len(total_capacity) };

        //SAFETY: always true, allow compiler to elide panics
        unsafe { assert_unchecked(buffer.len() > len) };

        // (this is internally a `memcpy`)
        buffer[..len].write_copy_of_slice(path);

        // In-bounds always
        buffer[len].write(b'/');

        Self {
            buffer,
            file_index: len + needs_slash,
            depth: path.depth,
            // SAFETY: It is always a valid fd and this struct is ONLY EVER DROPPED when the main struct its part of is dropped.
            fd: unsafe { BorrowedFd::borrow_raw(fd.as_raw_fd()) },
        }
        // for 'len' we only read up to len bytes, so inc the ase it's not a directory, we intentionally omit the last slash by truncation.
    }

    #[inline]
    /// Total allocated size of the internal vector that holds the path buffer
    const fn allocated_size(&self) -> usize {
        self.buffer.len()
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
    fn copy_dname(&mut self, drnt: &Unique<dirent64>) -> &CStr {
        // SAFETY: just obtained, pointer is aligned, alive etc.
        let d_name_cstr = unsafe { drnt.d_name_cstr().to_bytes_with_nul() };
        let base_len = self.file_index;
        let name_len = d_name_cstr.len(); //technically should be a u16 but we need it for indexing :( // we need +1 bc this strlen omits null terminator
        let required_len = base_len + name_len;
        //SAFETY: trivial, name_len=>1 (POSIX standard) ; ALLOWS US TO ELIDE BOUNDS CHECKS
        // rustc knows this but it's unsigned overflow conditions being annoying.
        unsafe { assert_unchecked(required_len > base_len) };

        // Ensure the buffer can hold `required_len` bytes, growing it (cold path) if necessary.
        if util::unlikely(required_len > self.allocated_size()) {
            self.reserve_for_long_name(required_len);
        }
        // SAFETY: the branch above guarantees `buffer.len() >= required_len`.
        unsafe { assert_unchecked(required_len <= self.buffer.len()) }
        // Get the amount of the buffer we wish to initialise, truncated to the required length.
        let buffer = &mut self.buffer[..required_len];

        // Get the portion of the buffer that goes past the last slash, up to the name+NUL
        let name_portion = &mut buffer[base_len..];

        // Copy name into the uninit memory.
        name_portion.write_copy_of_slice(d_name_cstr);
        //^this is a memcpy.
        // SAFETY: the buffer is guaranteed null terminated(copying a null terminated string)
        // &CStr is a &[u8]/&[i8] underneath.
        let bytes: &[u8] = unsafe { slice::from_raw_parts(buffer.as_ptr().cast(), required_len) };
        // SAFETY: guraranteed to have no interior nulls, length is suited etc etc.
        unsafe { CStr::from_bytes_with_nul_unchecked(bytes) }
    }
}

/**
 POSIX-compliant directory iterator using libc's readdir

 This iterator traverses directory entries using the standard POSIX directory
 reading API. It automatically skips "." and ".." entries and provides
 a safe Rust interface over the underlying C library functions.

*/
pub type ReadDir<'dir> = DirIter<'dir, OwnedDir>;

/**
High-throughput directory iterator backed by `getdents` or `getdirentries`,
 depending on the target platform.

 This implementation reads directory entries in batches directly from the kernel,
 which reduces libc overhead and is typically faster than `readdir` when walking
 large directories.

 It also avoids implicit `stat` calls for each entry and only falls back to
 metadata lookups when the filesystem does not provide a usable entry type.
*/
#[cfg(has_faster_readdir)]
pub type GetDents<'dir, const BUFFER_SIZE: usize = { fs::BUFFER_SIZE }> =
    DirIter<'dir, fs::OwnedFdDir<BUFFER_SIZE>>;

/// Directory iterator shared by [`ReadDir`] and [`GetDents`]: a raw entry stream plus the
/// bookmarked base path used to build each entry's full path.
#[derive(Debug)]
pub struct DirIter<'dir, S: DirStream> {
    /// The owned directory stream, closed when the iterator is dropped.
    fd: S,
    /// Bookmarked base-path state (buffer + filename index + depth+static fd), reused for every entry
    /// (only constructed once per dir).
    meta: Metadata<'dir>,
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

    This was *MAINLY* implemented to give a lower level interface so that one can use `std::iter::from_fn`
    It's not meant to be used without explicit reason.

    IMPORTANT: This function returns ALL directory entries, including "." and ".." entries.
    Filtering of these entries should be handled by the caller if desired.

    # Returns
    - `Some(&Unique<dirent64>)` when a directory entry is successfully read
    - `None` when the end of directory is reached or if an error occurs

    # Safety
    The directory stream is always valid and open for the lifetime of `self` (the destructor closes it).
    The returned pointer is only valid until the next call to `get_next_entry`; it must be
    consumed before advancing the stream again.

    # Examples

    ```
    use fdf::fs::DirEntry;
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_get_next_entry");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    let mut iter = dir.readdir().unwrap();

    // The returned reference borrows the stream, so copy the name out before advancing.
    // SAFETY: each name is copied before the next call to `get_next_entry`.
    let mut names: Vec<_> = std::iter::from_fn(|| unsafe {
        iter.get_next_entry().map(|entry| entry.d_name_cstr().to_owned())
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
    */
    #[inline]
    pub unsafe fn get_next_entry(&mut self) -> Option<&Unique<dirent64>> {
        self.fd.next_pointer()
    }

    /// Opens `dir` and wraps it in an iterator.
    #[inline]
    pub(crate) fn new(dir: &DirEntry) -> Result<Self> {
        Self::from_fd(dir.open()?, dir)
    }

    /// Constructs a `DirIter` from a pre-opened file descriptor, skipping the `open()` call.
    ///
    /// Used when the caller already holds an fd obtained via `openat`, avoiding a second
    /// full-path resolution for the child directory.
    #[inline]
    pub(crate) fn from_fd(dfd: OwnedFd, dir: &DirEntry) -> Result<Self> {
        // Captured before `dfd` is consumed below; the fd value itself never changes afterwards.
        // SAFETY: valid until S is dropped.
        let borrowed = unsafe { BorrowedFd::borrow_raw(dfd.as_raw_fd()) };
        S::from_owned_fd(dfd).map(|fd| Self {
            fd,
            meta: Metadata::new(dir, borrowed),
        })
    }

    /// Constructs a `DirEntry` from a directory entry pointer, combining the entry's metadata
    /// with the parent directory's path stored in the path buffer.
    ///
    /// `drnt` must be a valid pointer freshly obtained from the directory stream behind `dirfd`.
    #[inline]
    fn construct_direntry(meta: &mut Metadata, drnt: &Unique<dirent64>) -> DirEntry {
        // Only fall back to an `fstatat` when the filesystem doesn't supply `d_type`
        // (skipping the syscall is a massive perf win).
        #[cfg(has_d_type)]
        // SAFETY: we just obtained this pointer and it hasn't been invalidated by advancing the stream
        let file_type = match FileType::from_dtype(unsafe { drnt.d_type() }) {
            FileType::Unknown => FileType::from_fd_dirent(meta.as_fd(), drnt),
            known => known,
        };
        #[cfg(not(has_d_type))]
        let file_type = FileType::from_fd_dirent(meta.as_fd(), drnt);

        DirEntry {
            path: meta.copy_dname(drnt).into(),
            // SAFETY: as above
            inode: unsafe { drnt.d_ino() },
            file_type,
            depth: meta.depth + 1,
            file_name_index: meta.file_index,
            is_cached_traversable: Cell::new(None), // Lazy cache for traversal checks
        }
    }
}

impl<S: DirStream> Iterator for DirIter<'_, S> {
    type Item = DirEntry;
    /**
    Returns the next [`DirEntry`] in the directory, skipping the "." and ".." entries.

    Returns `None` once the directory is exhausted or if reading the stream fails.

    # Examples

    ```
    use fdf::fs::DirEntry;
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
    */
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        while let Some(drnt) = self.fd.next_pointer() {
            // avoids using strlen/strcmp on the pointer (avoids unnecessary non inlineable function calls)
            skip_dot_or_dot_dot_entries!(drnt, continue);
            return Some(Self::construct_direntry(&mut self.meta, drnt));
        }
        None
    }
}
