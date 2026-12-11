use crate::fs::{DirEntry, DirEntryLike, FileType};
use core::cell::Cell;
use core::ffi::CStr;
use core::fmt;
use core::ops::Deref;
use std::ffi::OsStr;
use std::os::fd::AsRawFd;
use std::path::Path;

/// A borrowed directory entry that doesn't allocate its path.
///
/// Shares the read-only API of [`DirEntry`] through [`DirEntryLike`]; use
/// [`RawDirEntry::to_owned`] to promote it to an owned [`DirEntry`].
pub struct RawDirEntry<'fd> {
    pub(super) path: &'fd CStr,
    pub(super) inode: u64,
    pub(super) depth: u32,
    pub(super) file_type: FileType,
    pub(super) is_cached_traversable: Cell<Option<bool>>,
    pub(super) file_name_index: usize,
}

impl Deref for RawDirEntry<'_> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsRef<[u8]> for RawDirEntry<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}
impl PartialEq<[u8]> for RawDirEntry<'_> {
    #[inline]
    fn eq(&self, other: &[u8]) -> bool {
        self.as_bytes() == other
    }
}

impl<const N: usize> PartialEq<[u8; N]> for RawDirEntry<'_> {
    #[inline]
    fn eq(&self, other: &[u8; N]) -> bool {
        self.as_bytes() == other
    }
}
impl AsRef<CStr> for RawDirEntry<'_> {
    #[inline]
    fn as_ref(&self) -> &CStr {
        self.as_cstr()
    }
}

impl AsRef<OsStr> for RawDirEntry<'_> {
    #[inline]
    fn as_ref(&self) -> &OsStr {
        self.as_os_str()
    }
}

impl From<&RawDirEntry<'_>> for DirEntry {
    #[inline]
    fn from(dirent: &RawDirEntry<'_>) -> Self {
        dirent.to_owned()
    }
}

impl From<RawDirEntry<'_>> for DirEntry {
    #[inline]
    fn from(dirent: RawDirEntry<'_>) -> Self {
        dirent.to_owned()
    }
}

impl AsRef<Path> for RawDirEntry<'_> {
    #[inline]
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

impl fmt::Debug for RawDirEntry<'_> {
    #[allow(clippy::missing_inline_in_public_items)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dirent")
            .field("path", &self.to_string_lossy())
            .field("file_name", &String::from_utf8_lossy(self.file_name()))
            .field("depth", &self.depth)
            .field("file_type", &self.file_type)
            .field("file_name_index", &self.file_name_index)
            .field("inode", &self.inode)
            .field("traversible_cache", &self.is_cached_traversable)
            .finish()
    }
}

impl RawDirEntry<'_> {
    #[inline]
    #[must_use]
    pub fn to_owned(&self) -> DirEntry {
        DirEntry {
            path: self.path.into(),
            inode: self.inode,
            depth: self.depth,
            file_type: self.file_type,
            is_cached_traversable: self.is_cached_traversable.clone(),
            file_name_index: self.file_name_index,
        }
    }
}

impl DirEntryLike for RawDirEntry<'_> {
    #[inline]
    fn as_cstr(&self) -> &CStr {
        self.path
    }

    #[inline]
    fn file_type(&self) -> FileType {
        self.file_type
    }

    #[inline]
    fn depth(&self) -> usize {
        self.depth as _
    }

    #[inline]
    fn ino(&self) -> u64 {
        self.inode
    }

    #[inline]
    fn file_name_index(&self) -> usize {
        self.file_name_index
    }

    #[inline]
    fn check_symlink_traversibility_at<T: AsRawFd>(&self, opt_fd: Option<&T>) -> bool {
        debug_assert!(
            self.file_type().is_symlink(),
            "we only expect symlinks to use this function(hence private)"
        );
        // Return cached result if available
        if let Some(cached) = self.is_cached_traversable.get() {
            return cached;
        }

        // Compute and cache the result
        let is_traversible = opt_fd.map_or_else(
            || self.check_symlink_traversibility_at(opt_fd),
            |fd| {
                self.get_statat(fd)
                    .is_ok_and(|entry| FileType::from(&entry).is_dir())
            },
        );

        self.is_cached_traversable.set(Some(is_traversible));
        is_traversible
    }

    /// Checks if a symlink points to a traversible directory, caching the result.
    #[inline]
    fn check_symlink_traversablility(&self) -> bool {
        debug_assert!(
            self.file_type().is_symlink(),
            "we only expect symlinks to use this function(hence private)"
        );
        // Return cached result if available
        if let Some(cached) = self.is_cached_traversable.get() {
            return cached;
        }

        // Compute and cache the result
        let is_traversible = self
            .get_stat()
            .is_ok_and(|entry| FileType::from(&entry).is_dir());

        self.is_cached_traversable.set(Some(is_traversible));
        is_traversible
    }
}

impl DirEntryLike for DirEntry {
    #[inline]
    fn as_cstr(&self) -> &CStr {
        &self.path
    }

    #[inline]
    fn check_symlink_traversibility_at<T: AsRawFd>(&self, opt_fd: Option<&T>) -> bool {
        // Return cached result if available
        if let Some(cached) = self.is_cached_traversable.get() {
            return cached;
        }

        // Compute and cache the result
        let is_traversible = opt_fd.map_or_else(
            || self.check_symlink_traversibility_at(opt_fd),
            |fd| {
                self.get_statat(fd)
                    .is_ok_and(|entry| FileType::from(&entry).is_dir())
            },
        );

        self.is_cached_traversable.set(Some(is_traversible));
        is_traversible
    }

    /// Checks if a symlink points to a traversible directory, caching the result.
    #[inline]
    fn check_symlink_traversablility(&self) -> bool {
        debug_assert!(
            self.file_type().is_symlink(),
            "we only expect symlinks to use this function(hence private)"
        );
        // Return cached result if available
        if let Some(cached) = self.is_cached_traversable.get() {
            return cached;
        }

        // Compute and cache the result
        let is_traversible = self
            .get_stat()
            .is_ok_and(|entry| FileType::from(&entry).is_dir());

        self.is_cached_traversable.set(Some(is_traversible));
        is_traversible
    }

    #[inline]
    fn file_type(&self) -> FileType {
        self.file_type
    }

    #[inline]
    fn depth(&self) -> usize {
        self.depth as _
    }

    #[inline]
    fn ino(&self) -> u64 {
        self.inode
    }

    #[inline]
    fn file_name_index(&self) -> usize {
        self.file_name_index
    }
}
