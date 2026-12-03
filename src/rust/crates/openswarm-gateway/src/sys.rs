//! The two syscalls `std` has no safe wrapper for: `openat` (a no-follow walk from a directory
//! descriptor) and `fstatfs` (the filesystem type under a descriptor). Nothing else in the crate is
//! `unsafe`.
#![allow(unsafe_code)]

use std::{
    ffi::{CString, OsStr},
    fs::File,
    io,
    os::unix::{
        ffi::OsStrExt,
        io::{AsRawFd, FromRawFd},
    },
};

fn cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in a path component"))
}

/// `openat(dir, name, flags | O_NOFOLLOW | O_CLOEXEC, mode)`: `name` is one component, never
/// followed as a symlink.
pub fn openat(
    dir: &File,
    name: &OsStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<File> {
    let c = cstr(name)?;
    // SAFETY: `c` is a valid NUL-terminated string and `dir` a live descriptor; the returned
    // descriptor is owned by exactly the `File` built from it.
    let fd = unsafe {
        libc::openat(dir.as_raw_fd(), c.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, mode)
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Zero a buffer with volatile writes the optimiser cannot elide (a dropped secret).
pub fn zeroize(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, exclusively borrowed byte.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// This host's name (`gethostname`), or `localhost`.
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; `gethostname` writes at most that many bytes.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if r != 0 {
        return "localhost".into();
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).to_string()
}

/// The effective uid of this process.
pub fn euid() -> u32 {
    // SAFETY: no arguments, no failure mode.
    unsafe { libc::geteuid() }
}

/// Open `/` as the start of a walk.
pub fn open_root() -> io::Result<File> {
    std::fs::File::open("/")
}

/// `(dev, ino)` of `name` under `dir` without following a symlink; the pair a descriptor must still
/// match.
pub fn stat_at(dir: &File, name: &OsStr) -> io::Result<(u64, u64)> {
    let c = cstr(name)?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid pointers for the call's duration; `st` is initialised by a successful
    // `fstatat`.
    let r = unsafe {
        libc::fstatat(dir.as_raw_fd(), c.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW)
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    let st = unsafe { st.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    Ok((st.st_dev as u64, st.st_ino as u64))
}

/// The filesystem type name under `f`, as `mount` prints it (`apfs`, `ext4`, `tmpfs`, `overlay`,
/// `nfs`, ...).
pub fn fstatfs_name(f: &File) -> io::Result<String> {
    let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `st` is initialised by a successful `fstatfs`.
    let r = unsafe { libc::fstatfs(f.as_raw_fd(), st.as_mut_ptr()) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    let st = unsafe { st.assume_init() };
    Ok(fs_name(&st))
}

#[cfg(target_os = "macos")]
fn fs_name(st: &libc::statfs) -> String {
    let bytes: Vec<u8> =
        st.f_fstypename.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).to_ascii_lowercase()
}

#[cfg(target_os = "linux")]
fn fs_name(st: &libc::statfs) -> String {
    // Magic numbers from `include/uapi/linux/magic.h`.
    #[allow(clippy::unnecessary_cast)]
    let t = st.f_type as i64;
    match t {
        0xEF53 => "ext4",
        0x5846_5342 => "xfs",
        0x9123_683E => "btrfs",
        0x794C_7630 => "overlay",
        0x0102_1994 => "tmpfs",
        0x6969 => "nfs",
        0x6573_5546 => "fuse",
        0x0102_1997 => "9p",
        0x517B | 0xFF53_4D42 | 0xFE53_4D42 => "smb",
        0x5A3C_69F0 => "aufs",
        0x0187 => "autofs",
        0x4D44 => "vfat",
        _ => return format!("unknown(0x{t:x})"),
    }
    .to_string()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn fs_name(_: &libc::statfs) -> String {
    "unknown".to_string()
}
