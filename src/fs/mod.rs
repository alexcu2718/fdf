mod dir_entry;
mod dir_entry_like;
mod file_type;
mod iter;
mod owned_dir;
mod rawdirentry;
mod types;
mod unique_dirent;
pub(crate) mod unix;
pub use dir_entry_like::DirEntryLike;
pub(crate) use dir_entry_like::{modified_time_from_stat, sealed};
pub use owned_dir::{DirStream, OwnedDir};
pub use rawdirentry::RawDirEntry;
#[cfg(has_faster_readdir)]
pub use {iter::GetDents, iter::Metadata, owned_dir::OwnedFdDir, types::BUFFER_SIZE};

#[cfg(target_os = "android")]
pub(crate) const AT_EACCESS: libc::c_int = 0; // android being weird, again....
#[cfg(not(target_os = "android"))]
pub(crate) use libc::AT_EACCESS;

pub use dir_entry::DirEntry;
pub use file_type::FileType;
pub use iter::{DirIter, ReadDir};
pub use types::Result;
