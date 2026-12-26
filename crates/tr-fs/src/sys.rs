//! System calls that the standard library does not offer.

#![allow(unsafe_code)]

use std::fs::File;
use std::io;

#[cfg(unix)]
mod unix {
    use super::{File, io};
    use std::os::fd::AsRawFd;

    fn check(result: libc::c_int) -> io::Result<()> {
        if result == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Tells the system to read ahead, and not to keep the data in its cache.
    pub fn expect_single_pass(file: &File) {
        let fd = file.as_raw_fd();
        // SAFETY: `fd` is open for as long as `file` is borrowed. These calls take no pointers.
        // Failure is harmless, so the results are ignored.
        unsafe {
            #[cfg(target_os = "macos")]
            {
                libc::fcntl(fd, libc::F_RDAHEAD, 1);
                libc::fcntl(fd, libc::F_NOCACHE, 1);
            }
            #[cfg(target_os = "linux")]
            libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_SEQUENTIAL);
        }
    }

    /// Sets which permissions new files do not get.
    pub fn set_umask(mask: u32) {
        // Only nine bits are used, so this fits everywhere.
        let mask = libc::mode_t::try_from(mask & 0o777).unwrap_or(0o022);
        // SAFETY: this call takes no pointers and cannot fail.
        unsafe { libc::umask(mask) };
    }

    fn to_offset(size: u64) -> io::Result<libc::off_t> {
        size.try_into().map_err(|_| io::ErrorKind::FileTooLarge.into())
    }

    /// Reserves disk space without writing to it, where the file system can do that quickly.
    #[cfg(target_os = "linux")]
    pub fn preallocate_fast(file: &File, size: u64) -> io::Result<()> {
        // SAFETY: `file` is open and no pointers are passed.
        check(unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, to_offset(size)?) })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn preallocate_fast(_file: &File, _size: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Reserves disk space. This can be slow.
    #[cfg(target_os = "macos")]
    pub fn preallocate_full(file: &File, size: u64) -> io::Result<()> {
        let mut request = libc::fstore_t {
            fst_flags: libc::F_ALLOCATEALL,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: to_offset(size)?,
            fst_bytesalloc: 0,
        };
        // SAFETY: `file` is open and `request` lives until the call returns.
        check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &raw mut request) })?;
        file.set_len(size)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn preallocate_full(file: &File, size: u64) -> io::Result<()> {
        // SAFETY: `file` is open and no pointers are passed.
        match unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, to_offset(size)?) } {
            0 => Ok(()),
            // This function returns the error instead of setting `errno`.
            code => Err(io::Error::from_raw_os_error(code)),
        }
    }

    /// Takes an exclusive lock, or fails if another process has it.
    ///
    /// Linux has several kinds of locks that ignore each other. This is the kind that the C++
    /// version uses there.
    #[cfg(target_os = "linux")]
    pub fn try_lock(file: &File) -> io::Result<()> {
        let request = libc::flock {
            l_type: libc::F_WRLCK as libc::c_short,
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        // SAFETY: `file` is open and `request` lives until the call returns.
        check(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &raw const request) })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn try_lock(file: &File) -> io::Result<()> {
        file.try_lock().map_err(Into::into)
    }
}

#[cfg(windows)]
mod windows {
    use super::{File, io};
    use std::os::windows::io::AsRawHandle;
    use std::ptr;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;

    pub fn expect_single_pass(_file: &File) {}

    /// Marks the file as sparse, so that unwritten parts take no space.
    pub fn preallocate_fast(file: &File, size: u64) -> io::Result<()> {
        let mut len = 0;
        // SAFETY: `file` is open. No input or output buffer is passed, and `len` lives until the
        // call returns.
        let result = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                FSCTL_SET_SPARSE,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &raw mut len,
                ptr::null_mut(),
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        file.set_len(size)
    }

    pub fn preallocate_full(file: &File, size: u64) -> io::Result<()> {
        file.set_len(size)
    }

    pub fn try_lock(file: &File) -> io::Result<()> {
        file.try_lock().map_err(Into::into)
    }
}

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;
