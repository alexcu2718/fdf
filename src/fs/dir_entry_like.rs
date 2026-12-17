use crate::fs::{
    self, AT_EACCESS, DirEntry, DirStream as _, FileType as FT, RawDirEntry, ReadDir, Result, unix,
};
use crate::{DirEntryError, util};
use chrono::{DateTime, Utc};
use core::cell::Cell;
use core::ffi::{CStr, c_char};
use core::mem::MaybeUninit;
use core::ops::Deref;
use core::slice;
use libc::{
    AT_FDCWD, AT_SYMLINK_NOFOLLOW, F_OK, R_OK, W_OK, X_OK, access, faccessat, free, fstatat, lstat,
    realpath, stat,
};
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::prelude::OsStrExt as _;
use std::path::Path;
pub(crate) mod sealed {
    use crate::fs::{DirEntryLike, FileType as FT};
    use compile_time_ls_colours::file_type_colour;
    use core::cell::Cell;
    pub trait Sealed {
        /// Lazily computed result of "does this symlink point to a directory".
        fn traversable_cache(&self) -> &Cell<Option<bool>>;

        #[inline]
        fn extension_colour(&self) -> &[u8]
        where
            Self: DirEntryLike,
        {
            const RESET: &[u8] = b"\x1b[0m";
            match self.file_type() {
                FT::RegularFile | FT::Unknown => {
                    self.extension().map_or(RESET, |pos| file_type_colour!(pos))
                }
                FT::Directory => file_type_colour!(directory),
                FT::Symlink => match self.traversable_cache().get() {
                    Some(true) => file_type_colour!(directory),
                    _ => file_type_colour!(symlink),
                },
                FT::BlockDevice => file_type_colour!(block_device),
                FT::CharDevice => file_type_colour!(character_device),
                FT::Socket => file_type_colour!(socket),
                FT::Pipe => file_type_colour!(pipe),
            }
        }
    }
}

impl sealed::Sealed for DirEntry {
    #[inline]
    fn traversable_cache(&self) -> &Cell<Option<bool>> {
        &self.is_cached_traversable
    }
}
impl sealed::Sealed for RawDirEntry<'_> {
    #[inline]
    fn traversable_cache(&self) -> &Cell<Option<bool>> {
        &self.is_cached_traversable
    }
}

/// Common interface shared by [`DirEntry`]/[`RawDirEntry`].
///
/// Exposes the raw path bytes (via `Deref`/`AsRef`) plus metadata such as file type and depth,
/// so generic traversal/filtering code can operate over either representation.
pub trait DirEntryLike:
    sealed::Sealed
    + Deref<Target = [u8]>
    + AsRef<[u8]>
    + AsRef<Path>
    + AsRef<CStr>
    + AsRef<OsStr>
    + PartialEq<CStr>
    + PartialEq<[u8]>
    + PartialEq<OsStr>
    + PartialEq<Path>
{
    /// Returns the entry's full path as a NUL-terminated `CStr`.
    /// Used for passing the path directly to libc syscalls (e.g. `stat`, `fstatat`)
    /// without an extra allocation/conversion.
    fn as_cstr(&self) -> &CStr;
    /// Returns the kind of file this entry refers to (regular file, directory, symlink, etc).
    /// Cheap accessor backed by a value computed when the entry was read (e.g. from `d_type`).
    /// Used throughout traversal/filtering to decide how to recurse or whether an entry matches.
    fn file_type(&self) -> FT;
    /// Returns how many directory levels deep this entry is relative to the search root.
    /// The root's direct children are at depth `1` (implementation-dependent base case).
    /// Used to enforce `--max-depth`/`--min-depth` style traversal limits.
    fn depth(&self) -> usize;
    /// Checks if a symlink points to a traversible directory, caching the result.
    #[inline]
    fn check_symlink_traversablility(&self) -> bool {
        self.check_symlink_traversibility_at(None)
    }

    /// As [`Self::check_symlink_traversablility`], resolving relative to `opt_fd` when given
    /// (via `fstatat`), otherwise via `stat` on the full path.
    #[inline]
    fn check_symlink_traversibility_at(&self, opt_fd: Option<BorrowedFd>) -> bool {
        let cache = self.traversable_cache();
        if let Some(cached) = cache.get() {
            return cached;
        }

        let stat_result = opt_fd.map_or_else(|| self.get_stat(), |fd| self.get_statat(&fd));
        let is_traversible = stat_result.is_ok_and(|entry| FT::from(&entry).is_dir());

        cache.set(Some(is_traversible));
        is_traversible
    }

    /**
    Converts a directory entry to a full, canonical path, resolving all symlinks
    stat call to find the realtype, otherwise stat is not called.

    # Errors

    Returns an `Err`

    It can be one of the following, wrapped in [`DirEntryError::IOError`]:

    [`FilesystemIOError::AccessDenied`](crate::FilesystemIOError::AccessDenied) (EACCESS)

    [`FilesystemIOError::TooManySymbolicLinks`](crate::FilesystemIOError::TooManySymbolicLinks) (ELOOP)

    [`FilesystemIOError::InvalidPath`](crate::FilesystemIOError::InvalidPath) (ENOENT)


    # Examples
    these tests are broken on macos because of funky stuff  with mac's privacy/security settings.
    ```no_run

    use fdf::fs::{DirEntry, DirEntryLike as _};
    use std::path::Path;
    use std::fs;
    use std::sync::Arc;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::symlink;
    let temp_dir = std::env::temp_dir();
    let target_path = temp_dir.join("target_file_full_path.txt");
    fs::File::create(&target_path).unwrap();
    let symlink_path = temp_dir.join("link_to_target_full_path.txt");
    symlink(&target_path, &symlink_path).unwrap();

    // Create a DirEntry from the symlink path
    let entry = DirEntry::new(&symlink_path).unwrap();
    assert!(entry.is_symlink());

    // Canonicalise the path
    let full_entry = entry.to_full_path().unwrap();

    // The full path of the canonicalised entry should match the target path.
    assert!(full_entry.as_path()== target_path);

    fs::remove_file(&symlink_path).unwrap();
    fs::remove_file(&target_path).unwrap();

    ```
    */
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn to_full_path(&self) -> fs::Result<DirEntry> {
        self.get_realpath(|full_path| {
            let (file_type, ino) = if self.is_symlink() {
                let statted = self.get_stat()?; // only call stat if it's a symlink, because I don't deduplicate normal files, this works well for symlinks
                (FT::from(&statted), access_stat!(statted, st_ino))
            } else {
                (self.file_type(), self.ino())
            };

            let file_name_index = util::_file_name_index(full_path.to_bytes());

            Ok(DirEntry {
                path: full_path.into(),
                file_type,
                inode: ino,
                depth: self.depth() as u32,
                file_name_index,
                is_cached_traversable: Cell::new(Some(file_type.is_dir())),
            })
        })
    }

    /**
    Checks if the entry is empty.

    For files, it checks if the size is zero. For directories, it checks if there are no entries.
    This is a **costly** operation as it requires system calls (`stat` or `getdents`/`readdir`).

    # Examples

    ```
    use fdf::fs::{DirEntry,DirEntryLike as _};
    use std::fs::{self, File};
    use std::io::Write;
    use std::sync::Arc;
    let temp_dir = std::env::temp_dir();

    // Check an empty file.
    let empty_file_path = temp_dir.join("empty.txt");
    File::create(&empty_file_path).unwrap();
    let empty_entry = DirEntry::new(&empty_file_path).unwrap();
    assert!(empty_entry.is_empty());

    // Check a non-empty file.
    let non_empty_file_path = temp_dir.join("not_empty.txt");
    File::create(&non_empty_file_path).unwrap().write_all(b"Hello").unwrap();
    let non_empty_entry = DirEntry::new(&non_empty_file_path).unwrap();
    assert!(!non_empty_entry.is_empty());

    // Check an empty directory.
    let empty_dir_path = temp_dir.join("empty_dir");
    fs::create_dir(&empty_dir_path).unwrap();
    let empty_dir_entry = DirEntry::new(&empty_dir_path).unwrap();
    assert!(empty_dir_entry.is_empty());

    fs::remove_file(empty_file_path).unwrap();
    fs::remove_file(non_empty_file_path).unwrap();
    fs::remove_dir(empty_dir_path).unwrap();
    ```
    */
    #[inline]
    #[must_use]
    fn is_empty(&self) -> bool {
        // because calling getdents on an empty dir should only return 48 on these platforms, meaning we dont have
        // to allocate the vector in getdents, finding empty files is a good use case so even though it's niche
        // it would have appeal to people. Not too hard to implement.
        // (This code is verbose but it's an essential operation so it makes sense to optimise it)
        match self.file_type() {
            FT::RegularFile => self.file_size().is_ok_and(|size| size == 0),
            FT::Directory => self.open().is_ok_and(Self::is_empty_from_fd),
            _ => false,
        }
    }
    #[inline]
    #[must_use]
    fn is_empty_at<T: AsRawFd>(&self, opt_fd: Option<&T>) -> bool {
        match self.file_type() {
            FT::RegularFile => opt_fd.map_or_else(
                || self.file_size().is_ok_and(|size| size == 0),
                |fd| {
                    self.get_lstatat(fd)
                        .is_ok_and(|statted| statted.st_size == 0)
                },
            ),

            FT::Directory => opt_fd.map_or_else(
                || self.is_empty(),
                |parent_fd| {
                    unix::open_at(parent_fd, self.file_name_cstr())
                        .is_ok_and(Self::is_empty_from_fd)
                },
            ),

            _ => false,
        }
    }

    /**
    Returns the parent path as byte slice, or None if at root.

    # Examples

    Basic usage with a temporary directory and file:

    ```
    use fdf::fs::{DirEntry,DirEntryLike as _};
    use std::fs::File;
    use std::os::unix::ffi::OsStrExt;
    let tmp = std::env::temp_dir().join("fdf_parent_test_dir");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let file_path = tmp.join("file.txt");
    File::create(&file_path).unwrap();

    let entry = DirEntry::new(&file_path).unwrap();
    assert_eq!(entry.parent().unwrap(), tmp.as_os_str().as_bytes());

    std::fs::remove_file(&file_path).unwrap();
    std::fs::remove_dir_all(&tmp).unwrap();
    ```

    Root path yields `None` for parent (guarded to avoid failing on unusual systems):
    dot entries return an empty byte slice, mirroring semantics from stdlib.

    ```
    use fdf::fs::{DirEntry,DirEntryLike as _};

    let root = DirEntry::new("/");
    if let Ok(e) = root {
        assert!(e.parent().is_none());
    }

    let dot=DirEntry::new(".");
    if let Ok(dotentry)=dot{
    let parent=dotentry.parent();
    assert!(dotentry.parent().is_some_and(|x| x.is_empty()));
    }

    ```
    */
    #[inline]
    fn parent(&self) -> Option<&[u8]> {
        self.as_path()
            .parent()
            .map(|path| path.as_os_str().as_bytes())
        // TODO rewrite this eventually
    }

    //TODO add dragonflybsd
    /**
    Returns a [`GetDents`](fs::GetDents) iterator: a low-level, high-throughput directory
    iterator backed by `getdents` or `getdirentries`, depending on the target platform.

    This method exposes the crate's high-throughput kernel-backed directory iteration path. On
    Linux, Android, and several other Unix targets it uses `getdents`, while macOS and FreeBSD
    use `getdirentries`.

    Entries are read in batches directly into an internal buffer, which reduces libc overhead
    compared with [`Self::readdir`]. It also avoids implicit per-entry `stat` calls (see
    [`Metadata::construct_direntry`](fs::Metadata::construct_direntry)) and only falls back to
    metadata lookups when the filesystem does not report a usable entry type.

    On macOS, the iterator also uses the EOF sentinel trick to avoid an extra syscall when
    determining that the directory stream has been exhausted.

    # Platform
    - Linux, Android, OpenBSD, NetBSD, illumos, Solaris, macOS, and FreeBSD
    - `DragonFlyBSD` is not wired up yet

    # Errors
    Returns `Err` when the directory cannot be opened or read, when the target is not a
    directory, or when permissions prevent iteration.

    For examples, see the documentation on [`Self::readdir`].
    */
    #[inline]
    #[cfg(has_faster_readdir)]
    fn getdents(&self) -> Result<fs::GetDents<'_>>
    where
        Self: Sized,
    {
        fs::GetDents::new(self)
    }

    /**
    Like [`Self::getdents`], but reuses `storage` for the bookmarked base-path buffer instead
    of allocating a new one.

    `storage` is typically the [`Vec<MaybeUninit<u8>>`] reclaimed via
    [`DirIter::to_raw_storage`](fs::DirIter::to_raw_storage) from a previous, now-exhausted
    iterator. This is useful when iterating many sibling or child directories in sequence
    (e.g. during a recursive walk): instead of allocating a fresh buffer for every directory,
    the one freed by the last directory is passed straight to the next.

    # Errors
    Returns `Err` under the same conditions as [`Self::getdents`].

    # Examples

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _};
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_getdents_with_storage");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();
    let subdir = temp_dir.join("subdir");
    fs::create_dir(&subdir).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    let subdir_entry = DirEntry::new(&subdir).unwrap();

    let mut iter = dir.getdents().unwrap();
    assert!(iter.next().is_some());
    let storage = iter.to_raw_storage();

    // Reuse the reclaimed buffer for the next directory instead of reallocating.
    let mut next_iter = subdir_entry.getdents_with_storage(storage).unwrap();
    assert!(next_iter.next().is_none()); // `subdir` is empty
    fs::remove_dir_all(&temp_dir).unwrap();
    ```
    */
    #[inline]
    #[cfg(has_faster_readdir)]
    fn getdents_with_storage(&self, storage: Vec<MaybeUninit<u8>>) -> Result<fs::GetDents<'_>>
    where
        Self: Sized,
    {
        fs::GetDents::new_with_storage(self, storage)
    }

    /**
     Returns a [`ReadDir`] iterator over directory entries using the libc `readdir` API.

     This is a higher-level, more portable interface for directory iteration compared to
     [`Self::getdents`] — suitable for most use cases where maximum performance isn't critical.

     # Errors
     Returns `Err` if:
     - the entry is not a directory,
     - permission restrictions prevent reading the directory,
     - the directory has been removed or become inaccessible, or
     - any other system error occurs during directory opening/reading.

     # Examples

     ```
     use fdf::fs::{DirEntry, DirEntryLike as _};
     use std::fs::{self, File};
     use std::io::Write;
     use std::sync::Arc;

     // Create a temporary directory with test files
     let temp_dir = std::env::temp_dir().join("test_readdir");
     fs::create_dir(&temp_dir).unwrap();

     // Create test files
     File::create(temp_dir.join("file1.txt")).unwrap().write_all(b"test").unwrap();
     File::create(temp_dir.join("file2.txt")).unwrap().write_all(b"test").unwrap();
     fs::create_dir(temp_dir.join("subdir")).unwrap();

     // Create DirEntry for the temporary directory
     let entry = DirEntry::new(&temp_dir).unwrap();

     // Use readdir to iterate through directory contents
     let mut entries: Vec<_> = entry.readdir().unwrap().collect();
     entries.sort_by_key(|e| e.file_name().to_vec());

     // Should contain 3 entries: 2 files and 1 directory
     assert_eq!(entries.len(), 3);
     assert!(entries.iter().any(|e| e.file_name() == b"file1.txt"));
     assert!(entries.iter().any(|e| e.file_name() == b"file2.txt"));
     assert!(entries.iter().any(|e| e.file_name() == b"subdir"));
     fs::remove_dir_all(&temp_dir).unwrap();
    ```
    */
    #[inline]
    fn readdir(&self) -> Result<ReadDir<'_>>
    where
        Self: Sized,
    {
        ReadDir::new(self)
    }

    /**
    Like [`Self::readdir`], but reuses `storage` for the bookmarked base-path buffer instead
    of allocating a new one.

    `storage` is typically the [`Vec<MaybeUninit<u8>>`] reclaimed via
    [`DirIter::to_raw_storage`](fs::DirIter::to_raw_storage) from a previous, now-exhausted
    iterator. This is useful when iterating many sibling or child directories in sequence
    (e.g. during a recursive walk): instead of allocating a fresh buffer for every directory,
    the one freed by the last directory is passed straight to the next.

    # Errors
    Returns `Err` under the same conditions as [`Self::readdir`].

    # Examples

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _};
    use std::fs::{self, File};

    let temp_dir = std::env::temp_dir().join("test_readdir_with_storage");
    fs::create_dir(&temp_dir).unwrap();
    File::create(temp_dir.join("file1.txt")).unwrap();
    let subdir = temp_dir.join("subdir");
    fs::create_dir(&subdir).unwrap();

    let dir = DirEntry::new(&temp_dir).unwrap();
    let subdir_entry = DirEntry::new(&subdir).unwrap();

    let mut iter = dir.readdir().unwrap();
    assert!(iter.next().is_some());
    let storage = iter.to_raw_storage();

    // Reuse the reclaimed buffer for the next directory instead of reallocating.
    let mut next_iter = subdir_entry.readdir_with_storage(storage).unwrap();
    assert!(next_iter.next().is_none()); // `subdir` is empty
    fs::remove_dir_all(&temp_dir).unwrap();
    ```
    */
    #[inline]
    fn readdir_with_storage(&self, storage: Vec<MaybeUninit<u8>>) -> Result<ReadDir<'_>>
    where
        Self: Sized,
    {
        ReadDir::new_with_storage(self, storage)
    }

    /// Resolves the entry's path with `realpath(3)` and passes the resulting
    /// null-terminated C string to `f`, freeing the underlying buffer afterwards.
    ///
    /// # Errors
    /// Returns `Err` if `realpath(3)` fails (e.g. the path does not exist or a
    /// component is not a directory), or if `f` itself returns `Err`.
    #[inline]
    fn get_realpath<F, T>(&self, f: F) -> Result<T>
    where
        F: Fn(&CStr) -> Result<T>,
    {
        // SAFETY: realpath mallocs a null-terminated string that must be freed, the pointer is null terminated
        let ptr = unsafe { realpath(self.as_ptr(), core::ptr::null_mut()) };

        if ptr.is_null() {
            return Err(os_error!().into());
        }

        // SAFETY: ptr is valid and points to a null-terminated C string
        let cstr = unsafe { CStr::from_ptr(ptr) };

        // Run supplied closure; allow propagation of Result errors
        let result = f(cstr);

        // SAFETY: ptr was allocated by realpath(), so we must free it explicitly(only after function is run)
        unsafe { free(ptr.cast()) }

        result
    }

    /**
     Returns a raw pointer to the file name within the internal C string.

     The pointer is valid for the lifetime of the `DirEntry` and points to
     the start of the file name (not the full path). It is null-terminated.

     # Examples

     ```no_run
     use fdf::fs::{DirEntry,DirEntryLike as _};
     use std::ffi::CStr;
     use std::fs::File;

     let tmp = std::env::temp_dir().join("file_name_ptr_test.txt");
     File::create(&tmp).unwrap();

     let entry = DirEntry::new(&tmp).unwrap();

     // SAFETY: pointer is valid for the lifetime of `entry`.
     let name = entry.file_name_ptr();
     assert_eq!(unsafe{CStr::from_ptr(name)}, c"file_name_ptr_test.txt");

     let root=DirEntry::new("/");

     if let Ok(root_name)=root{

      assert_eq!(unsafe{CStr::from_ptr(root_name.file_name_ptr())}, c"/");
        }



     std::fs::remove_file(tmp).unwrap();
     ```
    */
    #[inline]
    fn file_name_ptr(&self) -> *const c_char {
        // SAFETY: file name index is always within bounds.
        unsafe { self.as_ptr().add(self.file_name_index()) }
    }

    /**
      Returns the last modification time of the file in UTC.

     This method performs an `lstat` system call to retrieve metadata for the entry.
     Unlike `stat`, it does **not** follow symbolic links. If the entry is a symlink,
     the modification time of the link itself is returned rather than that of its target.

     # Errors

     Returns an [`Err`] if:
     - The `lstat` call fails (for example, due to insufficient permissions or an invalid path).
     - The timestamp retrieved from the OS cannot be represented as a valid [`DateTime<Utc>`].

     # Notes

     The timestamp is constructed using seconds (`st_mtime`) and nanoseconds (`st_mtimensec`)
     from the underlying `stat` structure. These values are cast to `u32` internally
     to match the expected type for [`chrono::DateTime::from_timestamp`].

     # Examples

     ```no_run
     use fdf::fs::{DirEntry,DirEntryLike as _};
     use chrono::Utc;

     let entry = DirEntry::new("/tmp/example.txt").unwrap();
     let modified = entry.modified_time().unwrap();

     println!("Last modified at: {}", modified.with_timezone(&Utc));
     ```
    */
    #[inline]
    #[expect(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        reason = "needs to be in u32 for chrono"
    )]
    fn modified_time(&self) -> fs::Result<DateTime<Utc>> {
        let statted = self.get_lstat()?;

        let modified_nano: u32 = access_stat!(statted, st_mtimensec);
        DateTime::from_timestamp(access_stat!(statted, st_mtime), modified_nano)
            .ok_or(DirEntryError::TimeError)
    }

    /**
    Checks if the file exists.

    This makes a system call to check file existence.
    */
    #[inline]
    fn exists(&self) -> bool {
        // SAFETY: The path is guaranteed to be null terminated
        unsafe { access(self.as_ptr(), F_OK) == 0 }
    }

    /**
    Checks if the file or directory is writable by the current process.

    This uses the `access` system call with `W_OK` to check write permissions
    without actually opening the file. It follows symlinks.


    # Returns

    `true` if the current process has write permission, `false` otherwise.
    `false` if the file doesn't exist or on permission errors.
    */
    #[inline]
    fn is_writable(&self) -> bool {
        //maybe i can automatically exclude certain files from this check to
        //then reduce my syscall total, would need to read into some documentation. zadrot ebaniy
        // SAFETY: The path is guaranteed to be a null terminated
        unsafe { access(self.as_ptr(), W_OK) == 0 }
    }

    /// Returns last modification time in UTC, resolving relative to `opt_fd` when provided.
    ///
    /// # Errors
    ///
    /// Returns an error if the stat call fails or the timestamp is out of range.
    #[inline]
    #[expect(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        reason = "needs to be in u32 for chrono"
    )]
    fn modified_time_at<T: AsRawFd>(&self, opt_fd: Option<&T>) -> fs::Result<DateTime<Utc>> {
        let statted = opt_fd.map_or_else(|| self.get_lstat(), |fd| self.get_lstatat(fd))?;

        DateTime::from_timestamp(
            access_stat!(statted, st_mtime),
            access_stat!(statted, st_mtimensec),
        )
        .ok_or(DirEntryError::TimeError)
    }

    /**
    Returns the underlying bytes as a UTF-8 string slice if valid.
    # Errors
    Returns `Err` if the bytes are not valid UTF-8.
    */
    #[inline]
    fn as_str(&self) -> core::result::Result<&str, core::str::Utf8Error> {
        core::str::from_utf8(self)
    }

    /// Returns the underlying path as a `Path`
    #[inline]
    fn as_path(&self) -> &Path {
        self.as_os_str().as_ref()
    }

    /// Returns the underlying path as an `OsStr`
    #[inline]
    fn as_os_str(&self) -> &OsStr {
        OsStr::from_bytes(self)
    }

    // Converts to a lossy string for ease of use
    #[inline]
    #[must_use]
    fn to_string_lossy(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(self)
    }

    /// Cost free check for block devices
    #[inline]
    #[must_use]
    fn is_block_device(&self) -> bool {
        self.file_type().is_block_device()
    }

    /// Cost free check for character devices
    #[inline]
    #[must_use]
    fn is_char_device(&self) -> bool {
        self.file_type().is_char_device()
    }

    /// Cost free check for pipes (FIFOs)
    #[inline]
    #[must_use]
    fn is_pipe(&self) -> bool {
        self.file_type().is_pipe()
    }

    /// Cost free check for sockets
    #[inline]
    #[must_use]
    fn is_socket(&self) -> bool {
        self.file_type().is_socket()
    }

    /// Cost free check for regular files
    #[inline]
    #[must_use]
    fn is_regular_file(&self) -> bool {
        self.file_type().is_regular_file()
    }

    /// Cost free check for directories
    #[inline]
    #[must_use]
    fn is_dir(&self) -> bool {
        self.file_type().is_dir()
    }

    /// Cost free check for unknown file types
    #[inline]
    #[must_use]
    fn is_unknown(&self) -> bool {
        self.file_type().is_unknown()
    }

    /// Cost free check for symlinks
    #[inline]
    #[must_use]
    fn is_symlink(&self) -> bool {
        self.file_type().is_symlink()
    }

    /// Checks a directory fd for emptiness, consuming it. Returns false if a stream can't be created.
    #[inline]
    #[must_use]
    fn is_empty_from_fd(fd: OwnedFd) -> bool {
        #[cfg(has_faster_readdir)]
        {
            // Use a smaller buffer than needed in getdents(etc), we don't need to request massive amounts
            fs::OwnedFdDir::<1024>::new(fd).is_empty()
        }
        #[cfg(not(has_faster_readdir))]
        {
            fs::OwnedDir::try_from(fd).is_ok_and(|mut dir| dir.is_empty())
        }
    }

    /**
    Gets the file size in bytes.

    This method retrieves the file size by calling `get_lstat()` and extracting
    the `st_size` field from the stat structure. Unlike `get_stat()`, this
    method does not follow symbolic links - it returns the size of the symlink
    itself rather than the target file.

    # Errors

    Returns an error if:
    - The file doesn't exist
    - Permission is denied
    - The path is invalid
    - The lstat system call fails for any other reason

    # Returns

    The size of the file in bytes as an `u64`. For symbolic links, this returns
    the length of the symlink path itself, not the target file size.
    */
    #[inline]
    fn file_size(&self) -> fs::Result<u64> {
        //https://github.com/rust-lang/rust/blob/bbb6f68e2888eea989337d558b47372ecf110e08/library/std/src/sys/fs/unix.rs#L442
        self.get_lstat().map(|s| s.st_size.cast_unsigned() as _) // upcast to u64 incase it's not.
    }

    // no_run because fails in CI ~1/10 (it's annoying at times...)
    /**
    Returns the name of the file (as bytes, no null terminator)
    ( Returns `/` or `.` when they are the entry)

    ```no_run
    use fdf::fs::{DirEntry, DirEntryLike as _};
    use std::fs::File;

    // File name with spaces
    let tmp = std::env::temp_dir().join("some name.txt");
    File::create(&tmp).unwrap();

    let entry = DirEntry::new(&tmp).unwrap();
    let name = entry.file_name();

    assert_eq!(name, b"some name.txt");

    std::fs::remove_file(tmp).unwrap();

    let root_dir=DirEntry::new("/");

    assert!(root_dir.is_err() || root_dir.is_ok_and(|x| x.file_name()==b"/"));
    // if on certain systems, root dir requires permissions, so we have to be careful (esp android)

    let dot_dir=DirEntry::new(".");
    assert!(dot_dir.is_err() ||dot_dir.is_ok_and(|x| x.file_name()==b"."));

    ```
    */
    #[inline]
    #[must_use]
    fn file_name(&self) -> &[u8] {
        debug_assert!(
            self.len() >= self.file_name_index(),
            "this should always be equal or below (equal only when root)"
        );

        let len = self.len() - self.file_name_index();
        /*SAFETY:
        `file_name_index` returns a valid index within `bytes` bounds */
        unsafe { slice::from_raw_parts(self.file_name_ptr().cast(), len) }
    }

    /// Returns a raw pointer to the NUL-terminated path, for passing straight into libc calls.
    #[inline]
    fn as_ptr(&self) -> *const c_char {
        self.as_cstr().as_ptr()
    }

    /// Checks if the file is a directory or symlink (buCt internally a directory)
    #[inline]
    #[must_use]
    fn is_traversable(&self) -> bool {
        match self.file_type() {
            FT::Directory => true,
            FT::Symlink => self.check_symlink_traversablility(), // we essentially use a cache to avoid recalling this for subsequent calls, see below.
            _ => false,
        }
    }

    /// Returns the entry's path as a byte slice, excluding the trailing NUL terminator.
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        self.as_cstr().to_bytes()
    }

    /**
    Gets file status information by following symlinks.

    This performs a `stat` system call to retrieve metadata about the file,
    including type, permissions, size, and timestamps. Unlike `lstat`,
    `stat` follows symbolic links and returns information about the target file
    rather than the link itself.


    # Errors

    Returns an error if:
    - The file doesn't exist
    - Permission is denied
    - The path is invalid
    - A symlink target doesn't exist
    - System call fails for any other reason

    #  Returns `DirEntryError::IOError` if the stat operation fails

    A `stat` structure containing file metadata on success.
    */
    #[inline]
    fn get_stat(&self) -> fs::Result<stat> {
        // Simple wrapper to avoid code duplication so I can use the private method within the crate
        stat_syscall!(stat, self.as_ptr())
    }

    /**
    Gets file metadata using statat for a file relative to a directory file descriptor.

    This function uses `fstatat` with no flags to follow symbolic links,
    similar to `stat` but relative to a directory fd.

    # Arguments
    `fd` - Directory file descriptor to use as the base for relative path resolution

    # Returns
    A `stat` structure containing file metadata on success.

    # Errors
    Returns `DirEntryError::IOError` if the stat operation fails

    */
    #[inline]
    fn get_statat<T: AsRawFd>(&self, fd: &T) -> fs::Result<stat> {
        stat_syscall!(fstatat, fd, self.file_name_ptr(), 0)
    }

    /**
    Gets file metadata using lstatat for a file relative to a directory file descriptor.

    This function uses `fstatat` with `AT_SYMLINK_NOFOLLOW` to get metadata without
    following symbolic links, similar to `lstat` but relative to a directory fd.

    # Arguments
    `fd` - Directory file descriptor to use as the base for relative path resolution

    # Returns
    A `stat` structure containing file metadata on success.

    # Errors
    Returns `DirEntryError::IOError` if the stat operation fails
    */
    #[inline]
    fn get_lstatat<T: AsRawFd>(&self, fd: &T) -> fs::Result<stat> {
        stat_syscall!(fstatat, fd, self.file_name_ptr(), AT_SYMLINK_NOFOLLOW)
    }

    /**

    Gets file status information without following symlinks.

    This performs an `lstat` system call to retrieve metadata about the file,
    including type, permissions, size, and timestamps. Unlike `stat`,
    `lstat` returns information about the symlink itself rather than the target.



    # Errors

    Returns an error if:
    - The file doesn't exist
    - Permission is denied
    - The path is invalid
    - System call fails for any other reason

    Returns `DirEntryError::IOError` if the stat operation fails

    A `stat` structure containing file metadata on success.
    */
    #[inline]
    fn get_lstat(&self) -> fs::Result<stat> {
        stat_syscall!(lstat, self.as_ptr())
    }

    /**
     Opens the directory and returns a file descriptor.

     This is a low-level operation that opens the directory with the following flags:
     - `O_CLOEXEC`: Close the file descriptor on exec
     - `O_DIRECTORY`: Fail if not a directory
     - `O_NONBLOCK`: Open in non-blocking mode
     - `O_RDONLY`: Indicate read only access

     # Errors

     Returns an error if the path cannot be opened as a directory (e.g. it doesn't exist,
     isn't a directory, or permission is denied).
    */
    #[inline]
    fn open(&self) -> fs::Result<OwnedFd> {
        fs::unix::open_at(&AT_FDCWD, self.as_cstr())
    }

    /**
    Checks if the entry is an executable file.

     This is a **costly** operation as it performs an `access` system call.

    # Examples

    ```
      use fdf::fs::{DirEntry,DirEntryLike as _};
      use std::fs::{self, File};
      use std::os::unix::fs::PermissionsExt;
      use std::sync::Arc;

      let temp_dir = std::env::temp_dir();
      let exe_path = temp_dir.join("my_executable");
      File::create(&exe_path).unwrap().set_permissions(fs::Permissions::from_mode(0o755)).unwrap();

      let entry = DirEntry::new(&exe_path).unwrap();
      assert!(entry.is_executable());

      let non_exe_path = temp_dir.join("my_file");
      File::create(&non_exe_path).unwrap();
      let non_exe_entry = DirEntry::new(&non_exe_path).unwrap();
      assert!(!non_exe_entry.is_executable());
      fs::remove_file(exe_path).unwrap();
      fs::remove_file(non_exe_path).unwrap();
      ```
    */
    #[inline]
    fn is_executable(&self) -> bool {
        // X_OK is the execute permission, requires access call
        // SAFETY: We know the path is valid because internally it's a cstr
        self.is_regular_file() && unsafe { access(self.as_ptr(), X_OK) == 0 }
    }

    /**
    Checks if the file or directory is readable by the current process.

    This uses the `access` system call with `R_OK` to check read permissions
    without actually opening the file. It follows symlinks.

    # Returns

    `true` if the current process has read permission, `false` otherwise.

    `false` if the file doesn't exist or on permission errors.
    */
    #[inline]
    fn is_readable(&self) -> bool {
        // SAFETY: The path is guaranteed to be a be null terminated
        unsafe { access(self.as_ptr(), R_OK) == 0 }
    }

    #[inline]
    fn is_executable_at<T: AsRawFd>(&self, opt_fd: Option<&T>) -> bool {
        // X_OK is the execute permission, requires access call
        // SAFETY: All pointers are valid C strings from DirEntry internals.
        self.is_regular_file()
            && unsafe {
                opt_fd.map_or_else(
                    || faccessat(AT_FDCWD, self.as_ptr(), X_OK, AT_EACCESS) == 0,
                    |fd| faccessat(fd.as_raw_fd(), self.file_name_ptr(), X_OK, AT_EACCESS) == 0,
                )
            }
    }

    /** Checks if the file is hidden (e.g., `.gitignore`, `.config`).

    A file is considered hidden if its filename (not the full path)
    starts with a dot ('.') character.

    Useful for filtering out hidden files in directory listings.

    # Examples

    ```
    use fdf::fs::{DirEntry,DirEntryLike as _};
    use std::fs::File;
    use std::io::Write;

    // Create a temporary hidden file
    let tmp = std::env::temp_dir().join(".hidden_file.txt");
    File::create(&tmp).unwrap().write_all(b"content").unwrap();

    // Build DirEntry
    let entry = DirEntry::new(&tmp).unwrap();

    // Check if it's hidden
    assert!(entry.is_hidden());

    std::fs::remove_file(tmp).unwrap();
    ```

    ```
    use fdf::fs::{DirEntry,DirEntryLike as _};
    use std::fs::File;

    // Regular non-hidden file
    let tmp = std::env::temp_dir().join("visible_file.txt");
    File::create(&tmp).unwrap();

    let entry = DirEntry::new(&tmp).unwrap();
    assert!(!entry.is_hidden());

    std::fs::remove_file(tmp).unwrap();
    ```

    ```
    use fdf::fs::{DirEntry,DirEntryLike as _};
    use std::fs::File;

    // File with multiple dots but not hidden
    let tmp = std::env::temp_dir().join("backup.old.txt");
    File::create(&tmp).unwrap();

    let entry = DirEntry::new(&tmp).unwrap();
    assert!(!entry.is_hidden());

    std::fs::remove_file(tmp).unwrap();
    ```

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _};
    use std::fs::File;

    // Edge case: just a dot
    let tmp = std::env::temp_dir().join(".helo");
    File::create(&tmp).unwrap();

    let entry = DirEntry::new(&tmp).unwrap();
    assert!(entry.is_hidden());

    std::fs::remove_file(tmp).unwrap();
    ```
    */
    #[inline]
    #[must_use]
    fn is_hidden(&self) -> bool {
        // SAFETY: file_name_index is guaranteed to be within bounds, no alignmen requirement.
        // and we're using pointer arithmetic which is const-compatible (slight const hack)
        unsafe { self.file_name_ptr().cast::<u8>().read() == b'.' }
        // We need to cast explicitly because pointers are either i8/u8=>we need u8
    }

    /**
    Returns the length of the path string in bytes.

    The length excludes the internal null terminator, so it matches
    what you'd expect from a regular Rust string slice length.

    # Examples
    ```
    use fdf::fs::{DirEntry,DirEntryLike as _};
    use std::fs::File;

    let tmp = std::env::temp_dir().join("test_file.txt");
    File::create(&tmp).unwrap();

    let entry = DirEntry::new(&tmp).unwrap();
    // Length matches the path string without null terminator
    assert_eq!(entry.len(), tmp.as_os_str().len());

    std::fs::remove_file(tmp).unwrap();
    ```
    */
    #[inline]
    fn len(&self) -> usize {
        self.as_cstr().count_bytes()
    }

    // Test inconsistently fails below, pretty weird.
    /**
     Returns the file name component of the entry as a `CStr`.

     This slice is a view into the internal path buffer and includes the null terminator.
     It is guaranteed to be valid UTF-8 if and only if the file name is UTF-8.

    Useful within the openat calls
     # Examples

     ```no_run

     use fdf::fs::{DirEntry,DirEntryLike as _};
     use std::fs::File;
     use std::io::Write;

     // Create a temporary file
     let tmp = std::env::temp_dir().join("file_name_cstr_test.txt");
     File::create(&tmp).unwrap().write_all(b"abc").unwrap();

     // Build DirEntry
    let entry = DirEntry::new(&tmp).unwrap();

    // Extract file name as CStr
    let cstr = entry.file_name_cstr();

    // It should match the file name plus null terminator
    assert_eq!(cstr.to_bytes_with_nul(), b"file_name_cstr_test.txt\0");

    // We can also convert it to a &str
    assert_eq!(cstr.to_str().unwrap(), "file_name_cstr_test.txt");

    std::fs::remove_file(tmp).unwrap();
    ```

    ```
    use fdf::fs::{DirEntry,DirEntryLike as _};
    use std::fs::File;

     // File name with spaces
    let tmp = std::env::temp_dir().join("some name.txt");
    File::create(&tmp).unwrap();



    let entry = DirEntry::new(&tmp).unwrap();
    let name = entry.file_name_cstr();

    assert_eq!(name.to_str().unwrap(), "some name.txt");

    std::fs::remove_file(tmp).unwrap();




    let root_dir=DirEntry::new("/");

    assert!(root_dir.is_err() || root_dir.is_ok_and(|x| x.file_name_cstr()==c"/"));

    ```
    */
    #[inline]
    fn file_name_cstr(&self) -> &CStr {
        let len = self.len() + 1 - self.file_name_index(); // add 1 to include the null terminator

        /*SAFETY:
        `file_name_index` returns a valid index within `bytes` bounds
        The slice from this index includes the terminating null byte
        `bytes` contains no interior null bytes before the terminator*/
        unsafe {
            CStr::from_bytes_with_nul_unchecked(slice::from_raw_parts(
                self.file_name_ptr().cast(),
                len,
            ))
        }
    }

    /// Returns the inode number of this entry.
    /// Populated when the entry was read (e.g. from `d_ino`/`stat`), so this is a cheap accessor
    fn ino(&self) -> u64;

    /**
      Extracts the extension of the file name, if any.

     The extension is defined as the substring after the last dot (`.`) character
     in the file name, excluding cases where the dot is the final character.

     # Examples

     ```
     use std::env::temp_dir;
     use fdf::fs::{DirEntry,DirEntryLike as _};
     let tmp=std::env::temp_dir();
     let file_test=tmp.join("file.txt");
      std::fs::File::create(&file_test).unwrap();

     let path = DirEntry::new(&file_test).unwrap();
     assert_eq!(path.extension(), Some(b"txt".as_ref()));
      std::fs::remove_file(&file_test).unwrap();

     let root_dir=DirEntry::new("/");
     assert!(root_dir.is_err() || root_dir.is_ok_and(|path| path.extension().is_none()));
     ```
    */
    #[inline]
    #[expect(clippy::indexing_slicing, reason = "inbounds")]
    fn extension(&self) -> Option<&[u8]> {
        let filename = self.file_name();
        let len = filename.len();

        // Any extension needs to be at least len 3  EG: "a.a".
        if util::unlikely(len < 3) {
            return None;
        }

        /* Exclude:
         byte 0, so ".foo" does not count
         AND
         the final byte, so "foo." does not count
        */

        util::memrchr(b'.', &filename[1..len - 1]).map(|pos| {
            //bounds elided
            // `pos` is relative to filename[1..], so the actual dot is
            // at pos + 1, and the extension starts at pos + 2.
            //
            // SAFETY: memrchr found the dot before the final byte.
            unsafe { filename.get_unchecked(pos + 2..) }
        })
    }

    /// Returns the length of the base path (eg /home/user/ is 6 '/home/') and '/' is 0
    fn file_name_index(&self) -> usize;
}

impl<T: DirEntryLike> From<&T> for DirEntry {
    #[inline]
    fn from(entry: &T) -> Self {
        Self {
            path: entry.as_cstr().into(),
            inode: entry.ino(),
            #[allow(clippy::cast_possible_truncation, reason = "depth fits in u32")]
            depth: entry.depth() as u32,
            file_type: entry.file_type(),
            is_cached_traversable: Cell::new(entry.traversable_cache().get()),
            file_name_index: entry.file_name_index(),
        }
    }
}

impl<'drnt, T: DirEntryLike> From<&'drnt T> for RawDirEntry<'drnt> {
    #[inline]
    fn from(entry: &'drnt T) -> Self {
        Self {
            path: entry.as_cstr(),
            inode: entry.ino(),
            #[allow(clippy::cast_possible_truncation, reason = "depth fits in u32")]
            depth: entry.depth() as u32,
            file_type: entry.file_type(),
            is_cached_traversable: Cell::new(entry.traversable_cache().get()),
            file_name_index: entry.file_name_index(),
        }
    }
}

// impl<'drnt> From<&'drnt RawDirEntry<'_>> for &'drnt CStr {
//     #[inline]
//     fn from(entry: &'drnt RawDirEntry) -> Self {
//         entry.as_cstr()
//     }
// }
