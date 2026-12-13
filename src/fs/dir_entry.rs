/*!
 A high-performance, parallel directory traversal and file search library.

 This library provides efficient file system traversal with features including:
 - Parallel directory processing using A custom work stealing algorithm (crossbeam)
 - Low-level system calls for optimal performance on supported platforms
 - Flexible filtering by name, size, type, and custom criteria
 - Symbolic link handling with cycle detection
 - Cross-platform support with platform-specific optimisations
 - Provides easy access to `CStr` for FFI use.

 # Examples
 Simple file search example
 ```no_run
 use fdf::{walk::Finder, SearchConfig};
 use std::error::Error;
 use std::sync::Arc;

fn main() -> Result<(), Box<dyn Error>> {
    let finder = Finder::init("/some/path")
        .pattern("*.txt")
        .build()
        .expect("Failed to build finder");

    let entries = finder
        .traverse()
        .expect("Failed to start traversal");

    let mut file_count = 0;

    for entry in entries {
        file_count += 1;
        println!("Found: {}", String::from_utf8_lossy(&entry));
    }

    println!("Discovered {file_count} files");

    Ok(())
}

 ```

 Advanced file search example
 ```no_run
use fdf::{walk::Finder, filters::{SizeFilter, FileTypeFilter}};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let finder = Finder::init("/some/path")
        .pattern("*.txt")
        .keep_hidden(false)
        .case_insensitive(true)
        .max_depth(Some(5))
        .respect_gitignore(false)
        .follow_symlinks(false)
        .filter_by_size(Some(SizeFilter::Min(1024)))
        .type_filter(Some(FileTypeFilter::File))
        .collect_errors(true) // Gather the errors from iteration, this has some performance cost.
        .build()
        .map_err(|e| format!("Failed to build finder: {e}"))?;

    let entries = finder
        .traverse()
        .map_err(|e| format!("Failed to start traversal: {e}"))?;

    let mut file_count = 0;

    for entry in entries {
        file_count += 1;
        println!("{}",String::from_utf8_lossy(&entry));
    }

    println!("Search completed! Found {file_count} files");

    Ok(())
}
```

*/

use crate::fs::{DirEntryLike, FileType, RawDirEntry, Result};
use crate::{DirEntryError, util};
use core::cell::Cell;
use core::ffi::CStr;
use core::fmt;
use core::ops::Deref;
use libc::{lstat, stat};
#[allow(unused)]
use std::os::fd::{AsFd as _, AsRawFd, FromRawFd as _, OwnedFd};
use std::{
    ffi::{CString, OsStr},
    os::unix::ffi::OsStrExt as _,
    path::Path,
};

//TODO, test #[align(64)] to check for presence of false sharing/perf improvements
// If so, add extra relevant metadata to the struct...

/**
  A struct representing a directory entry with minimal memory overhead.

  This struct is designed for high-performance file system traversal and analysis.
  It holds metadata and a path to a file or directory, optimised for size
  and efficient access to its components.

  The struct's memory footprint is:
  - **Path**: 16 bytes, `Box<CStr>`, retaining compatibility for use in libc but converting to `&[u8]` trivially(as deref)
  - **File type**:  1-byte enum representing the entry's type (file, directory, etc.).
  - **Inode**:  8-byte integer for the file's unique inode number.
  - **Depth**:  4-byte integer indicating the entry's depth from the root.
  - **File name index**:  8-byte integer pointing to the start of the file name within the path buffer.
  - **is traversible cache**:  1 byte `Cell<Option<bool>>` an Implementation detail that avoids recalling stat on symlinks

  # Examples

    ```
    use fdf::fs::{DirEntry, DirEntryLike as _};
    use std::path::Path;
    use std::fs::File;
    use std::io::Write;
    use std::sync::Arc;



    // Create a temporary directory for the test
    let temp_dir = std::env::temp_dir();


    let file_path = temp_dir.join("test_file.txt");

    // Create a file inside the temporary directory

    let mut file = File::create(&file_path).expect("Failed to create file");
    writeln!(file, "Hello, world!").expect("Failed to write to file");


    // Create a DirEntry from the temporary file path
    let entry = DirEntry::new(&file_path).unwrap();
    assert!(entry.is_regular_file());
    assert_eq!(entry.file_name(), b"test_file.txt");
    ```
*/
#[derive(Clone)] //could probably implement a more specialised clone.
#[repr(C)] // 0 cost to use this but helps FFI
pub struct DirEntry {
    /// Path to the entry, stored as a Boxed `CStr`
    /// This allows easy C ffi by just calling `.as_ptr()`
    //(to avoid storing the capacity, since the path is immutable once set)
    pub(crate) path: Box<CStr>, //16 bytes
    //TODO rewrite CStr manually  due to this FIXME
    /* https://doc.rust-lang.org/src/core/ffi/c_str.rs.html#103
    // FIXME: this should not be represented with a DST slice but rather with
    //        just a raw `c_char` along with some form of marker to make
    //        this an unsized type. Essentially `sizeof(&CStr)` should be the
    //        same as `sizeof(&c_char)` but `CStr` should be an unsized type.
     */
    /// Inode number of the file.
    pub(crate) inode: u64, //8 bytes
    /// Depth of the directory entry relative to the root.
    pub(crate) depth: u32, //4bytes
    /// File type (file, directory, symlink, etc.).
    pub(crate) file_type: FileType, //1 byte
    /// `None` means not computed yet, `Some(bool)` means cached result.
    pub(crate) is_cached_traversable: Cell<Option<bool>>, //1byte

    /// Offset in the path buffer where the file name starts.
    ///
    /// This helps quickly extract the file name from the full path.
    pub(crate) file_name_index: usize, //8 bytes
} //38 bytes, rounded to 40

// TODO add extra metadata from stat calls if available to avoid doing, ie like st_mode etc.

impl Deref for DirEntry {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_bytes()
    }
}

impl PartialEq<Path> for DirEntry {
    #[inline]
    fn eq(&self, other: &Path) -> bool {
        self.as_path() == other
    }
}

impl PartialEq<CStr> for DirEntry {
    #[inline]
    fn eq(&self, other: &CStr) -> bool {
        self.as_cstr() == other
    }
}

impl AsRef<[u8]> for DirEntry {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl AsRef<CStr> for DirEntry {
    #[inline]
    fn as_ref(&self) -> &CStr {
        self.as_cstr()
    }
}

impl AsRef<OsStr> for DirEntry {
    #[inline]
    fn as_ref(&self) -> &OsStr {
        self.as_os_str()
    }
}

impl<'drnt> From<&'drnt DirEntry> for &'drnt CStr {
    #[inline]
    fn from(entry: &'drnt DirEntry) -> Self {
        entry.as_cstr()
    }
}

impl<'drnt> From<&'drnt DirEntry> for RawDirEntry<'drnt> {
    #[inline]
    fn from(entry: &'drnt DirEntry) -> Self {
        Self {
            path: entry.as_cstr(),
            depth: entry.depth,
            inode: entry.inode,
            file_type: entry.file_type(),
            is_cached_traversable: entry.is_cached_traversable.clone(),
            file_name_index: entry.file_name_index,
        }
    }
}

impl fmt::Display for DirEntry {
    // TODO: I might need to change this to show other metadata.
    #[allow(clippy::missing_inline_in_public_items)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_string_lossy())
    }
}

impl From<DirEntry> for std::path::PathBuf {
    #[inline]
    fn from(entry: DirEntry) -> Self {
        entry.as_os_str().into()
    }
}
impl TryFrom<&[u8]> for DirEntry {
    type Error = DirEntryError;

    #[inline]
    fn try_from(path: &[u8]) -> Result<Self> {
        Self::new(OsStr::from_bytes(path))
    }
}

impl PartialEq<[u8]> for DirEntry {
    #[inline]
    fn eq(&self, other: &[u8]) -> bool {
        self.as_bytes() == other
    }
}

impl<const N: usize> PartialEq<[u8; N]> for DirEntry {
    #[inline]
    fn eq(&self, other: &[u8; N]) -> bool {
        self.as_bytes() == other
    }
}

impl PartialEq<OsStr> for DirEntry {
    #[inline]
    fn eq(&self, other: &OsStr) -> bool {
        self.as_os_str() == other
    }
}

impl TryFrom<&OsStr> for DirEntry {
    type Error = DirEntryError;

    #[inline]
    fn try_from(path: &OsStr) -> Result<Self> {
        Self::new(path)
    }
}

impl AsRef<Path> for DirEntry {
    #[inline]
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

impl fmt::Debug for DirEntry {
    #[allow(clippy::missing_inline_in_public_items)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirEntry")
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

impl DirEntry {
    /// Takes the value of the path and gives the raw representation as a boxed Cstr
    #[inline]
    pub fn to_inner(self) -> Box<CStr> {
        self.path
    }

    /**
    Creates a new [`DirEntry`] from the given path.

    This constructor attempts to resolve metadata for the provided path using
    a `lstat` call. If successful, it initialises a `DirEntry` with the path,
    file type, inode, and some derived metadata such as depth and file name index.



    # Examples
    ```
    use fdf::fs::{DirEntry, DirEntryLike as _};
    use std::env;

    # fn main() -> Result<(), fdf::DirEntryError> {
       // Use the system temporary directory
       let tmp = env::temp_dir();

       // Create a DirEntry from the temporary directory path
       let entry = DirEntry::new(tmp)?;

       println!("inode: {}", entry.ino());
       Ok(())
       }
    ```



    # Errors

    The following returns an `DirEntryError::IOError` error when the file doesn't exist:

    ```
    use fdf::{fs::DirEntry, DirEntryError};
    use std::fs;

    // Verify the path doesn't exist first
    let nonexistent_path = "/definitely/not/a/real/file/lalalalalalalalalalalal";
    assert!(!fs::metadata(nonexistent_path).is_ok());

       // This will return an DirEntry::IOError because the file does not exist
    let result = DirEntry::new(nonexistent_path);
    match result {
           Ok(_) => panic!("this should never happen!"),
           Err(DirEntryError::IOError(_)) => {}, // Expected error
           Err(_) => panic!("Expected  error, got different error"),
           }

    ```
    */
    #[inline]
    pub fn new<T>(path: T) -> Result<Self>
    where
        T: AsRef<OsStr>,
    {
        // It doesn't really matter if this constructor is 'expensive' mostly because the iterator constructs
        // this without lstat.
        let mut path_ref = path.as_ref().as_bytes();
        // Strip trailing slash

        if path_ref != b"/"
            && let Some(stripped) = path_ref.strip_suffix(b"/")
        {
            path_ref = stripped;
        }

        let cstr = CString::new(path_ref)?;

        let file_name_index = util::_file_name_index(path_ref);
        // extract information from successful stat call
        let get_stat: stat = stat_syscall!(lstat, cstr.as_ptr())?;
        let file_type = FileType::from(&get_stat);
        let inode = access_stat!(get_stat, st_ino);
        Ok(Self {
            path: cstr.into(),
            file_type,
            inode,
            depth: 0,
            file_name_index,
            is_cached_traversable: Cell::new(None), //no need to check(we'd need to call stat instead!)
        })
    }
}

impl DirEntryLike for DirEntry {
    #[inline]
    fn as_cstr(&self) -> &CStr {
        self.path.as_ref()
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
