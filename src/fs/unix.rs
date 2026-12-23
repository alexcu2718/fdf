#[allow(unused)]
use core::ffi::{CStr, c_char, c_int, c_void};

use crate::fs;
#[allow(unused)]
use libc::{O_CLOEXEC, O_DIRECTORY, O_NONBLOCK, O_RDONLY, off_t};
use std::os::fd::{AsRawFd, FromRawFd as _, OwnedFd};
unsafe extern "C" {
    #[cfg(all(target_os = "macos", target_pointer_width = "64"))]
    #[link_name = "openat$NOCANCEL"]
    /// Skip cancellation points in multhithreaded code.
    fn openat(dirfd: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
} // dont need variadic signature but API has to meet the same as below.

#[cfg(not(all(target_os = "macos", target_pointer_width = "64")))]
use libc::openat;

/// Opens a child directory by name relative to an already-open parent directory fd.
///
/// Uses `openat(2)/openat_nocancel` to avoid a full path resolution - the kernel resolves the name
/// relative to `parent_fd` directly.  The same flags as [`Self::open`] are used.
#[inline]
pub(crate) fn open_at<T: AsRawFd>(parent_fd: &T, child_name: &CStr) -> fs::Result<OwnedFd> {
    const FLAGS: c_int = O_CLOEXEC | O_DIRECTORY | O_NONBLOCK | O_RDONLY;

    let rawfd = parent_fd.as_raw_fd();
    // SAFETY: child_name is null-terminated; parent_fd is a valid open directory fd.
    let fd = unsafe { openat(rawfd, child_name.as_ptr(), FLAGS) };
    if fd < 0 {
        return Err(os_error!().into());
    }
    // SAFETY: checked for negative ret values
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[inline]
pub(crate) fn open_file_at<T: AsRawFd>(parent_fd: &T, name: &CStr) -> fs::Result<OwnedFd> {
    const FLAGS: c_int = O_CLOEXEC | O_NONBLOCK | O_RDONLY;

    // SAFETY: name is null-terminated; parent_fd is a valid open directory fd.
    let fd = unsafe { openat(parent_fd.as_raw_fd(), name.as_ptr(), FLAGS) };
    if fd < 0 {
        return Err(os_error!().into());
    }
    // SAFETY: checked for negative ret values
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/**
  Wrapper for direct getdents syscalls


 # Arguments
 - `fd`: Open directory file descriptor
 - `bufptr`: Raw pointer to output buffer
 - `bufsize`: Size of output buffer in bytes

 # Safety
 - Requires valid open directory descriptor
 - `bufptr` must be valid for writes of `bufsize` bytes
 - `bufptr` must be aligned to 8 bytes.
 - `bufsize` must be less than `[i32::MAX]`

 # Returns
 - Positive: Number of bytes read
 - 0: End of directory
 - Negative: On failure this returns `-1` and sets the calling thread's `errno`. You can check with  [`std::io::Error::last_os_error`]

 # Platform support

  Only available on Linux, Android, OpenBSD, NetBSD, illumos, and Solaris.
  # References
  * [glibc `getdents64`, source of the `bufsize` limit](https://github.com/bminor/glibc/blob/04e750e75b73957cf1c791535a3f4319534a52fc/sysdeps/unix/sysv/linux/getdents64.c#L30)
  * [NetBSD `getdents(2)`](https://man.netbsd.org/getdents.2)
  * [illumos/Solaris `getdents(2)`](https://docs.oracle.com/cd/E86824_01/html/E54765/getdents-2.html)

*/
#[inline]
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "illumos",
    target_os = "solaris"
))]
pub unsafe fn getdents64(fd: c_int, bufptr: *mut c_void, bufsize: usize) -> isize {
    debug_assert!(!bufptr.is_null(), "Buffer  is null in getdents64");
    debug_assert!(bufptr.cast::<u64>().is_aligned(), "Buf not aligned to 8");
    debug_assert!(bufsize < i32::MAX as _, "bufsize passed to GD64 too big");
    #[cfg(any(
        target_os = "openbsd",
        target_os = "solaris",
        target_os = "illumos",
        target_os = "netbsd"
    ))]
    {
        //Link the function, we can't use the direct syscall because BSD's dont allow it.
        unsafe extern "C" {
            //TODO add dragonfly here(?) TODO once they support Rust 2024
            #[cfg_attr(target_os = "netbsd", link_name = "__getdents30")] //special case for NetBSD
            //#[cfg_attr(any(target_os = "linux", target_os = "android"),link_name = "getdents64")]
            // ^ how to link on Linux, not sure if this works on android though., too lazy to test.
            fn getdents(fd: c_int, dirp: *mut c_void, count: usize) -> c_int;
        }
        // SAFETY: non required except buffer length must not exceed the provided size, then we get accessing out of bounds memory...
        unsafe { getdents(fd, bufptr, bufsize) as _ } //upcast to isize to make the API easier.
    }

    //SAFETY: Syscall has no other implicit safety requirements beyond pointer validity(and precursor conditions met.)
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[expect(clippy::cast_possible_truncation, reason = "clong is isize on Unix")]
    unsafe {
        const { assert!(size_of::<libc::c_long>() == size_of::<isize>(), "trivial") }
        libc::syscall(libc::SYS_getdents64, fd, bufptr, bufsize) as _
    } // We can do similar linking for getdents64 but prefer not to use the indirection if can be avoided.
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
#[inline]
/**
Wrapper for direct getdirentries(64) syscalls

# Arguments
 - `fd`: Open directory file descriptor
 - `bufptr`: Raw pointer to output buffer
 - `nbytes`: Size of output buffer in bytes
 - `basep`: Pointer to location where telldir position is stored

# Safety
 - Requires valid open directory descriptor
 - `bufptr` must be valid for writes of `nbytes` bytes
 - `basep`` must point to valid memory for [off_t] (Can be stack allocated)
 - `bufptr` must be aligned to 8 bytes.

# Returns
 - Positive: Number of bytes read
 - 0: End of directory
 - Negative: On failure this returns `-1` , You can check the variant with  [std::io::Error::last_os_error]

# Platform support

  Only available on macOS and FreeBSD.

# References

  * [Apple Libc `opendir.c` (usage of `__getdirentries64`)](https://github.com/apple-oss-distributions/Libc/blob/899a3b2d52d95d75e05fb286a5e64975ec3de757/gen/FreeBSD/opendir.c#L334)
  * [FreeBSD `getdirentries(2)`](https://man.freebsd.org/cgi/man.cgi?getdirentries(2))
*/
pub unsafe fn getdirentries64(
    fd: c_int,
    bufptr: *mut c_void,
    nbytes: usize,
    basep: *mut off_t,
) -> isize {
    debug_assert!(!bufptr.is_null(), "Buffer  is null in GDE64");
    debug_assert!(bufptr.cast::<u64>().is_aligned(), "Buf not aligned to 8");
    // link to libc
    unsafe extern "C" {
        #[cfg_attr(
            all(target_os = "macos", target_pointer_width = "64"),
            link_name = "__getdirentries64"
        )] //special case for macos
        // Never seen this done, I searched all of github for similar stuff. I love dirty stuff like this.
        fn getdirentries(fd: c_int, buf: *mut c_void, nbytes: usize, basep: *mut off_t) -> isize; //TODO check mac32 bit, probably can ignore for now.
    } // as above
    // By doing this, we avoid fstatf64 calls and a thread mutex enforced by readdir (completely not needed for single thread reading)
    // IT MAKES NO SENSE to parallelise readdir, it's fundamentally a sequential operation unless you're doing some really wacky stuff.
    // https://github.com/apple-oss-distributions/Libc/blob/899a3b2d52d95d75e05fb286a5e64975ec3de757/gen/FreeBSD/opendir.c#L334
    // SAFETY: As specified above
    unsafe { getdirentries(fd, bufptr, nbytes, basep) }
}

/*
For macos you can also do this but linking the symbol is much better/safer
  const SYS_GETDIRENTRIES64: libc::c_int = 344; // Reverse engineered syscall number
    //https://phrack.org/issues/66/16

    unsafe { libc::syscall(SYS_GETDIRENTRIES64, fd, buffer_ptr, nbytes, basep) }
*/
