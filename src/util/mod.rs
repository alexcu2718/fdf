mod glob;
mod memchr_derivations;
mod printer;
mod unique;
mod utils;
pub use glob::{Error, glob_to_regex};
pub use memchr_derivations::memrchr;
pub use unique::Unique;
#[cfg(any(target_os = "linux", target_os = "android", has_d_namlen))]
pub use utils::dirent_const_time_strlen;

pub use utils::dirent_name_length;
pub(crate) use utils::unlikely;

pub use printer::PrinterBuilder;

#[inline]
#[must_use]
/// stupid internal helper with few use cases.
pub(crate) fn _file_name_index(path: &[u8]) -> usize {
    // the entries going into this are filepaths, therefore they must have length 1
    if unlikely(path.len() == 1) {
        return 0;
    }
    debug_assert!(!path.is_empty(), "should never be empty");
    debug_assert!(!path.ends_with(b"/"), "file path ends with a slash!"); //debug asserts for development
    memrchr(b'/', path).map_or(1, |pos| pos + 1)
}
