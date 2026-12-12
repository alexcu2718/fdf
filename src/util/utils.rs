#![allow(clippy::integer_division, clippy::integer_division_remainder_used)]
use crate::dirent64;
use core::ffi::{CStr, c_char};

// https://users.rust-lang.org/t/compiler-hint-for-unlikely-likely-for-if-branches/62102/4
// copied from hashbrown
#[inline]
#[cold]
const fn cold() {}

#[inline]
pub(crate) const fn unlikely(b: bool) -> bool {
    if b {
        cold()
    }
    b
}

#[inline]
#[must_use]
/**
 Returns the length of `dirent64` / `dirent` `d_name` without the trailing null byte.

 On supported Unix targets this delegates to `dirent_const_time_strlen` for
 constant-time length detection; on other targets it falls back to
 `libc::strlen` on `d_name`. This will *always* take the most optimal route.

 # Safety
 - `drnt` must be a valid, aligned, non-null pointer to a `dirent` / `dirent64` whose `d_name`
   field is properly null-terminated within the record.
 - The pointer must remain valid for the duration of the call.
 - dirent64 must be kernel provided, so from 'readdir(64)' or appropriate `syscall`
*/
pub const unsafe fn dirent_name_length(drnt: *const dirent64) -> usize {
    debug_assert!(!drnt.is_null(), "dirent is null in name length calculation");
    #[cfg(any(target_os = "linux", target_os = "android", has_d_namlen))]
    // SAFETY: `dirent` must be checked before hand to not be null
    let ret = unsafe { dirent_const_time_strlen(drnt) };
    #[cfg(not(any(target_os = "linux", target_os = "android", has_d_namlen)))]
    // The above has the same assembly as below but the below is allowed in const context.
    // SAFETY: `dirent` must be checked before hand to not be null
    let ret = unsafe { strlen((&raw const (*drnt).d_name).cast()) };
    //Use raw const to take a pointer because the `d_name` isn't guaranteed to be [c_char;256] (variable length/unsized array)
    // EG for NTFS it can be up to 512 bytes
    ret
}

/**
A convenience const function which is *just* a fancy call to your libc's strlen.

Same requirements as [`CStr::from_ptr`]
*/
#[inline(always)]
#[track_caller]
#[allow(unused)]
#[expect(clippy::inline_always, reason = "Allow codegen to see strlen")]
pub(crate) const unsafe fn strlen(x: *const c_char) -> usize {
    // SAFETY: user has to check whether pointer is null
    unsafe { CStr::from_ptr(x).count_bytes() }
    // equivalent assembly to
    // unsafe{libc::strlen(x)}
}

// this only fails on solaris/illumos when going from root, WHY???? that makes no sense. I had to remove solaris/illumos support for this function.
// I never came across the issue simply because I never tried searching from root on my VM, until today...
// FOUND OUT WHY: d_reclen is 32 in /proc for illumos/solaris for small files. WHY? this will never work on these systems due to this reason
// leaving this here as a warning to all, don't assume too much, test! (IT )
// such a weird weird anomaly... (It probably holds kernel metadata or something, not booting up my solaris VM to test as all CI tests pass.)

/*
Const-time `strlen` for `dirent64's d_name` using SWAR bit tricks.
 (c) Alexander Curtis .
My Cat Diavolo is cute.
*/

/**
 Returns the length of a `dirent64' /`dirent`  d_name` string in constant time using
 SWAR (SIMD within a register) bit tricks (equivalent to `libc::strlen`, does NOT include the null terminator)

 This function avoids branching and SIMD instructions, achieving O(1) time (Well, nearly, slight cache effects but mostly unmeasurable)
 by reading the final 8 bytes of the structure and applying bit-masking
 operations to locate the null terminator.

 # Safety
 The caller must ensure:
 `dirent` is a valid, aligned,non-null pointer to a `libc::dirent64/libc::dirent`.
 The minimum reclen is 24, which on a non-corrupted filesystem is perfectly reasonable, if you have a corrupted filesystem, good luck!

 # Performance
 This is almost always faster(by a significant amount) than strlen for dirents, I have benchmarked it and it's in the cargo bench.
 Mostly because strlen requires a non inlineable function call to libc so even for trivial lengths, the call overhead will dominate.

 # Example
 ```

 #[cfg(any(target_os = "linux", target_os = "android"))]
 use libc::{dirent64,readdir64};

 #[cfg(not(any(target_os = "linux", target_os = "android")))]
 use libc::{readdir as readdir64,dirent as dirent64};


 use std::env::temp_dir;
 use std::fs;
 use std::os::unix::ffi::OsStrExt;
 use fdf::util::dirent_const_time_strlen;

 let tmp = temp_dir();
 let target_path = tmp.join("dirent_const_time_test");
 fs::create_dir_all(&target_path).ok();

 // Create a test file
 let test_file = target_path.join("test_file.txt");
 fs::File::create(&test_file).ok();

 // Open directory and read entries
 let path_cstr = std::ffi::CString::new(target_path.as_os_str().as_bytes()).unwrap();
 let dir_fd = unsafe { libc::opendir(path_cstr.as_ptr()) };
 if !dir_fd.is_null() {
    let mut entry = unsafe { readdir64(dir_fd) };
    while !entry.is_null() {
        let name_len = unsafe {
            dirent_const_time_strlen(entry as *const dirent64)
        };

        let actual_len = unsafe {
            libc::strlen((&raw const (*entry).d_name).cast())
        };
        assert_eq!(name_len, actual_len, "Const-time strlen matches libc strlen {name_len} {actual_len}");
        entry = unsafe { readdir64(dir_fd) };
    }
    unsafe { libc::closedir(dir_fd) };
 }

 fs::remove_dir_all(&target_path).ok();
 ```

 Notes: If using this on 32 bit, use `readdir64`/`getdents64`

 # References
 - [Stanford Bit Twiddling Hacks find 0 byte ](http://www.icodeguru.com/Embedded/Hacker%27s-Delight/043.htm)
 - [find crate `dirent.rs`](https://github.com/Soveu/find/blob/master/src/dirent.rs)
 - [Wojciech Muła ] (<http://0x80.pl/notesen/2016-11-28-simd-strfind.html#algorithm-1-generic-simd>)

*/
#[inline]
#[cfg(any(target_os = "linux", target_os = "android", has_d_namlen))]
#[track_caller]
// we can add more systems here but they're obscure, ie hermit/fuschia etc
// given I lack tests for these, I will only add if needed. Fuschia/Hermit/bunch of others will likely work
// but it's a pain to make a VM, they probably don't support rust 2024 either...
#[must_use]
pub const unsafe fn dirent_const_time_strlen(drnt: *const dirent64) -> usize {
    debug_assert!(!drnt.is_null(), "dirent is null in name length calculation");

    #[cfg(has_d_namlen)] //Generated by cc build script.
    // SAFETY: `dirent` must be validated ( it was required to not give an invalid pointer)
    return unsafe { (*drnt).d_namlen as usize }; //trivial operation for systems with d_namlen field
    #[cfg(not(has_d_namlen))]
    // On these systems where we need a bit of 'black magic' (no d_namlen field)
    {
        use core::{mem::offset_of, num::NonZero};
        const DNAME_START: usize = offset_of!(dirent64, d_name);
        // The amount of bits(out of 64) we consider valid, need to write this up more
        const PADDING_SHIFT: usize = 64 - (DNAME_START - offset_of!(dirent64, d_reclen)) * 8;

        // Access the last field and then round up to find the minimum struct size
        const MIN_DIRENT_SIZE: usize = DNAME_START.next_multiple_of(8);
        // Compile time assert to immediately cancel the build if invalidated
        const {
            assert!(MIN_DIRENT_SIZE == 24, "dirent min size must be 24!");
            assert!(PADDING_SHIFT >= 40, "Should never happen");
            assert!(PADDING_SHIFT != 64, "Should never happen");
            assert!(align_of::<dirent64>() == align_of::<u64>(), " not aligned!")
        };
        const LO: u64 = !0 / 0xFF;
        const HI: u64 = LO * 0x80;

        /*  SAFETY: `dirent` is valid by precondition */
        let reclen = unsafe { (*drnt).d_reclen } as usize;

        debug_assert!(reclen.is_multiple_of(8), "reclen not % 8==0");
        debug_assert!(reclen >= 24, "reclen must be >=24, likely a corrupted fs");

        /*
          Read the last 8 bytes of the struct as a u64.
        This works because dirents are always 8-byte aligned. (it is guaranteed aligned by the kernel) */

        // SAFETY: We're indexing in bounds within the pointer. Since the reclen is size of the struct in bytes.
        // and above.
        let mut last_word: u64 = unsafe { drnt.byte_add(reclen - 8).cast::<u64>().read() };

        // Create a mask for the first 3 bytes in the case where reclen==24, this handles the big endian case too.
        /* When the record length is 24/`MIN_DIRENT_SIZE`, the kernel may insert nulls before d_name.
        Which will exist on index's 16/17/18  the d_name starts at 19, so anything before is invalid anyway.
        The index 16/17 will contain the reclen, eg, for 24 it will simply be [24,0], (2nd bit will be non 0 for >255 )
        the index 18 will contain the d_type, if it's unknown, then it'll be 0

        Mask them out to avoid false detection of a terminator.*/

        /*
            This hacky expression generates a 16/24-bit mask without using a comparison or branch.

            For the minimum valid directory-entry size(24), subtracting 25 underflows by one.
            Because the subtraction is wrapping and performed as a u64, the result becomes u64::MAX:
            (as noted above, reclen is ALWAYS multiple of 8, so the only wrapping will occur for size 24)

            shifting this right by 40/48 bits (dependent) bits leaves exactly the low 16/24 bits set:
        */
        #[cfg(target_endian = "little")]
        let mask = (reclen as u64).wrapping_sub(25) >> PADDING_SHIFT;

        // Big endian has an issue where because we want them on the 1-2-3 MSB bytes.
        // Use a mask  to work around this
        #[cfg(target_endian = "big")]
        let mask = (reclen as u64).wrapping_sub(25) & const { u64::MAX << PADDING_SHIFT }; // should be 2 instructions on BE, sub+rdclir (or something along those lines)

        #[rustfmt::skip]
        debug_assert!(
            (reclen == 24
                && mask == u64::from_ne_bytes([ 0xFF,0xFF*((PADDING_SHIFT<=48) as u8),0xFF * ((PADDING_SHIFT<= 40) as u8),0,0,0,0,0])
                )
                || (mask == 0 && reclen != 24),
            "Checking condition holds"
        );

        /*
         Apply the mask to ignore non-name bytes while preserving name bytes.
         Result:
         - Name bytes remain unchanged
         - Non-name bytes become 0xFF (guaranteed non-zero)
         - Any null terminator in the name remains detectable
        */
        last_word |= mask;

        /*
          SWAR null detection algorithm:
         Convert each zero byte to 0x80 and non-zero bytes to 0x00 using bit tricks.
         This allows us to identify the position of the first null terminator in parallel.

         The formula: (candidate - 0x010101...) & ~candidate & 0x808080...
          - candidate - 0x01...: Creates 0xFF in bytes where candidate was 0x00
         - & ~candidate: Ensures we only mark bytes that were originally zero
          - & 0x80...: Isolates the high bit of each byte for null detection

           Check hackers delight reference above for better explanation.

          Then use a niche optimisation, because the last word will ALWAYS contain a null terminator,
          so we can use `NonZeroU64`!,
          This has the benefit of using a smarter intrinsic
          https://doc.rust-lang.org/src/core/num/nonzero.rs.html#599
        https://doc.rust-lang.org/beta/std/intrinsics/fn.ctlz_nonzero.html
        https://doc.rust-lang.org/beta/std/intrinsics/fn.cttz_nonzero.html

        This allows us to skip a 0 check which then allows us to use tzcnt/lzcnt on x86_64 (most platforms using this are probably x86_65)
        because although rep bsf is microcoded to tzcnt (if supported), it still has to do an unnecessary 0 check here
         */

        //SAFETY: The u64 can never be all 0's post-mask because the last word ALWAYS contains at least one NUL, which become 0x80
        #[cfg(target_endian = "little")]
        let masked_word =
            unsafe { NonZero::new_unchecked(last_word.wrapping_sub(LO) & !last_word & HI) };

        //http://0x80.pl/notesen/2016-11-28-simd-strfind.html#algorithm-1-generic-simd
        // ^ Reference for the BE algorithm
        // Use a borrow free algorithm to do this on BE safely(2 more instruction than LE)
        // This is overly precautious, mostly because we can't use the typical `HASZERO` due to the possible
        // present of 0x01 bytes in a filename, given POSIX paths are raw bytes
        // and the POSIX standard only dictates 1. a filename cannot contain a slash and 2. cannot be empty.
        #[cfg(target_endian = "big")]
        //SAFETY: as in LE version.
        let masked_word = unsafe {
            NonZero::new_unchecked((!last_word & !HI).wrapping_add(LO) & !last_word & HI)
        };

        // Find the position of the null terminator
        #[cfg(target_endian = "little")]
        let byte_pos = (masked_word.trailing_zeros() >> 3) as usize;
        #[cfg(target_endian = "big")]
        let byte_pos = (masked_word.leading_zeros() >> 3) as usize;

        //check final calculation
        /*
         Final calculation:
         reclen - DIRENT_HEADER_START = total space available for name
        + byte_pos = position of null within the final 8-byte word
        - 8 = adjust because we started counting from the last 8-byte word
        Example: If null is at position 2 in the last word, we only count those 2 bytes
        from that word toward the total string length.
        */

        let namlen = reclen - DNAME_START + byte_pos - 8;
        debug_assert!(
            //SAFETY: should never matter because debug assert checks pointer validity above.
            namlen == unsafe { strlen((&raw const (*drnt).d_name).cast()) },
            "const swar dirent length calculation failed!"
        );
        namlen
    }
}

/*
     assembly output: x86_64 with BMI/other optimisations


fdf::util::utils::dirent_const_time_strlen:
        movzx eax, word ptr [rdi + 16]
        lea rcx, [rax - 25]
        shr rcx, 40
        or rcx, qword ptr [rdi + rax - 8]
        movabs rdx, -72340172838076673  ;Loading this constant with be amortised due to inlining (havent checked for stack spillage, eh, unavoidable if so anyways.)
        add rdx, rcx
        andn rcx, rcx, rdx
        movabs rdx, -9187201950435737472
        and rdx, rcx
        tzcnt rcx, rdx
        shr ecx, 3
        lea rax, [rax + rcx - 27]
        ret


Without BMI

       movzx eax, word ptr [rdi + 16]
        lea rcx, [rax - 25]
        shr rcx, 40
        or rcx, qword ptr [rdi + rax - 8]
        movabs rdx, -72340172838076673
        add rdx, rcx
        not rcx
        and rdx, rcx
        movabs rcx, -9187201950435737472
        and rcx, rdx
        rep bsf rcx, rcx
        shr ecx, 3
        add rax, rcx
        add rax, -27
        ret


*/
