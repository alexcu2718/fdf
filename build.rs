#![allow(clippy::undocumented_unsafe_blocks)]

// Create a purposefully empty directory and test if the EOF trick is used by the kernel

#[cfg(target_family = "unix")]
fn flag_for_faster_readdir() {
    println!("cargo:rustc-check-cfg=cfg(has_faster_readdir)");
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "illumos",
        target_os = "solaris",
        target_os = "freebsd",
        target_os = "macos"
    ))]
    println!("cargo:rustc-cfg=has_faster_readdir")
}

#[cfg(not(all(target_os = "macos", target_pointer_width = "64")))]
fn test_eof() {
    // Tell cargo about the cfg we intend to use so `check-cfg` won't warn.
    println!("cargo:rustc-check-cfg=cfg(has_eof_trick)");
}

#[cfg(all(target_os = "macos", target_pointer_width = "64"))]
#[allow(clippy::expect_used, clippy::let_underscore_must_use)]
fn test_eof() {
    use std::os::unix::ffi::OsStrExt as _;
    println!("cargo:rustc-check-cfg=cfg(has_eof_trick)");
    /*
    https://github.com/apple-oss-distributions/Libc/blob/899a3b2d52d95d75e05fb286a5e64975ec3de757/gen/FreeBSD/opendir.c#L373-L392
    #if __DARWIN_64_BIT_INO_T
            /*
             * sufficiently recent kernels when the buffer is large enough,
             * will use the last bytes of the buffer to return status.
             *
             * To support older kernels:
             * - make sure it's 0 initialized
             * - make sure it's past `dd_size` before reading it
             */
            getdirentries64_flags_t *gdeflags =
                (getdirentries64_flags_t *)(dirp->dd_buf + dirp->dd_len -
                sizeof(getdirentries64_flags_t));
            *gdeflags = 0;
            dirp->dd_size = (long)__getdirentries64(dirp->dd_fd,
                dirp->dd_buf, dirp->dd_len, &dirp->dd_td->seekoff);
            if (dirp->dd_size >= 0 &&
                dirp->dd_size <= dirp->dd_len - sizeof(getdirentries64_flags_t)) {
                if (*gdeflags & GETDIRENTRIES64_EOF) {
                    dirp->dd_flags |= __DTF_ATEND;
                }
            }

     */

    // link to libc (as done it in main crate)
    unsafe extern "C" {
        fn __getdirentries64(
            fd: libc::c_int,
            buf: *mut libc::c_void,
            nbytes: libc::size_t,
            basep: *mut libc::off_t,
        ) -> libc::ssize_t;
    } // Compile error if this doesn't link.

    let tmp = std::env::temp_dir();

    let empty = tmp.join("_________________MACOSEOFTESTINGDIR");
    assert!(!empty.exists(), "shouldnt exist");
    let _ = std::fs::remove_dir_all(&empty); //paranoid
    std::fs::create_dir_all(&empty).expect("MACOS empty dir not created!");

    assert!(
        std::fs::read_dir(&empty)
            .expect("impossible")
            .next()
            .is_none(),
        "Testing dir is not empty" // this should never happen
    );
    // Guaranteed null terminated
    let empty_cstring = std::ffi::CString::new(empty.as_os_str().as_bytes())
        .expect("temporary dir Cstring not created!");

    const FLAGS: i32 = libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NONBLOCK | libc::O_RDONLY;
    // SAFETY: guaranteed null terminated
    let get_fd = unsafe { libc::open(empty_cstring.as_ptr(), FLAGS) };

    //#[repr(align(8))]
    // struct AlignedBuffer<const N: usize>([u8; N]);

    assert!(get_fd >= 0, "Unexpected error in opening  directory!");
    #[repr(C, align(8))]
    struct AlignedBuf([u8; BUFFER_SIZE]);

    const BUFFER_SIZE: usize = 4096;
    let mut buf = AlignedBuf([0u8; BUFFER_SIZE]);
    let mut base_pointer: libc::off_t = 0;

    // SAFETY: valid buffer + size + pointer
    unsafe {
        __getdirentries64(
            get_fd,
            (&raw mut buf.0).cast(),
            BUFFER_SIZE,
            &raw mut base_pointer,
        )
    };

    let has_eof =
        u32::from_ne_bytes(buf.0[BUFFER_SIZE - 4..].try_into().expect("impossible")) & 1 == 1;
    // If the last 4 bytes & 1 == 1 then it has the EOF trick

    if has_eof {
        println!("cargo:rustc-cfg=has_eof_trick")
    }
    // SAFETY: trivial.
    unsafe { libc::close(get_fd) };
    let _ = std::fs::remove_dir_all(&empty);
}

#[allow(clippy::unwrap_used)]
#[cfg(unix)]
fn check_dirent_has_field(cfg_name: &str) {
    // Tell cargo about the cfg we intend to use so `check-cfg` won't warn.
    println!("cargo:rustc-check-cfg=cfg({cfg_name})");
    let out = std::env::var("OUT_DIR").unwrap();

    let c_file = format!("check_{cfg_name}.c");

    let src = std::path::PathBuf::from(&out).join(&c_file);

    // This C source fails to compile if the struct field is not present.
    // We derive the field name from the `cfg_name`, which is of the form `has_<field>`.
    let field_name = cfg_name.strip_prefix("has_").unwrap_or(cfg_name).to_owned();
    assert!(
        field_name.starts_with("d_"),
        "Field name must start with d_"
    );

    let code = format!(
        // use stddef.h to get offsetof
        "#include <dirent.h>\n#include <stddef.h>\nstatic const size_t off = offsetof(struct dirent, {field_name});\nint main(void) {{ (void)off; return 0; }}\n",
    );
    std::fs::write(&src, code).unwrap();

    let mut build = cc::Build::new();
    build.file(&src).cargo_warnings(false).cargo_output(true);

    if build.try_compile(&c_file).is_ok() {
        // Enable the flag
        println!("cargo:rustc-cfg={cfg_name}")
    }
}

fn main() {
    #[cfg(unix)]
    {
        test_eof();
        flag_for_faster_readdir();

        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        println!("cargo:rustc-env=FDF_PAGE_SIZE={page_size}");

        check_dirent_has_field("has_d_type");

        check_dirent_has_field("has_d_reclen");

        check_dirent_has_field("has_d_namlen");

        check_dirent_has_field("has_d_off");

        check_dirent_has_field("has_d_seekoff");

        check_dirent_has_field("has_d_ino");
    }
}
