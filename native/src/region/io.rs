#[allow(unused_imports)]
use crate::{CS_OK, CS_ERR_CORRUPT, CS_ERR_INTERNAL,
    CS_ERR_INVALID_ARG, CS_ERR_IO, CS_ERR_NOT_FOUND, CS_ERR_TOO_LARGE};
use super::*;

pub(crate) fn region_index(x: i32, z: i32) -> u32 {
    ((x & 31) + (z & 31) * 32) as u32
}

pub(crate) fn le32(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

pub(crate) fn le64(buf: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        buf[at],
        buf[at + 1],
        buf[at + 2],
        buf[at + 3],
        buf[at + 4],
        buf[at + 5],
        buf[at + 6],
        buf[at + 7],
    ])
}

pub(crate) fn put_le32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_le64(buf: &mut [u8], at: usize, v: u64) {
    buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/* ----------------------------- std::fs file helpers ----------------------------- */

pub(crate) fn open_region_file(path: &str, sync: bool) -> Option<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    if sync {
        opts.custom_flags(O_DSYNC_VALUE);
    }
    loop {
        match opts.open(path) {
            Ok(f) => return Some(f),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

pub(crate) fn fsync_file(file: &File) -> bool {
    loop {
        match file.sync_all() {
            Ok(()) => return true,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

pub(crate) fn ftruncate_file(file: &File, length: u64) -> bool {
    loop {
        match file.set_len(length) {
            Ok(()) => return true,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

pub(crate) fn file_size(file: &File) -> Option<u64> {
    file.metadata().ok().map(|m| m.len())
}

pub(crate) fn regular_file_size(path: &str) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

pub(crate) fn unlink_quiet(path: &str) {
    let _ = std::fs::remove_file(path);
}

pub(crate) fn rename_path(from: &str, to: &str) -> bool {
    std::fs::rename(from, to).is_ok()
}

/// fsync the parent directory of `path` (or `.` when there is none) so a preceding
/// rename/unlink in that directory is durable. Best-effort: returns success.
pub(crate) fn fsync_parent_dir(path: &str) -> bool {
    let parent = std::path::Path::new(path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    match OpenOptions::new().read(true).open(&parent) {
        Ok(dir) => fsync_file(&dir),
        Err(_) => false,
    }
}

pub(crate) fn pread_slice(file: &File, buf: &mut [u8], off: u64) -> Result<u64, ()> {
    let total = buf.len();
    let mut done: usize = 0;
    while done < total {
        match file.read_at(&mut buf[done..], off + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(()),
        }
    }
    Ok(done as u64)
}

/// `pread` directly into a caller-owned raw buffer (no zero-fill, no temporary slice
/// over possibly-uninitialized memory). Loops on EINTR and short reads.
pub(crate) fn pread_into_ptr(file: &File, out: *mut u8, len: usize, off: u64) -> Result<u64, ()> {
    let mut done: usize = 0;
    while done < len {
        // SAFETY: Caller guarantees `out` is valid for writing `len` bytes.
        let rc = unsafe {
            libc::pread(
                file.as_raw_fd(),
                out.add(done) as *mut c_void,
                len - done,
                (off + done as u64) as libc::off_t,
            )
        };
        if rc > 0 {
            done += rc as usize;
        } else if rc == 0 {
            break;
        } else {
            match std::io::Error::last_os_error().kind() {
                ErrorKind::Interrupted => continue,
                _ => return Err(()),
            }
        }
    }
    Ok(done as u64)
}

pub(crate) fn pwrite_slice(file: &File, buf: &[u8], off: u64) -> Result<(), ()> {
    let total = buf.len();
    let mut done: usize = 0;
    while done < total {
        match file.write_at(&buf[done..], off + done as u64) {
            Ok(0) => return Err(()),
            Ok(n) => done += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(()),
        }
    }
    Ok(())
}


/// Vectored `pwritev` over contiguous parts (skips short writes / EINTR retries).
/// Used by the journal append so header+payload cost a single syscall.
pub(crate) fn pwritev_parts(file: &File, parts: &[&[u8]], off: u64) -> Result<(), ()> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    if total == 0 {
        return Ok(());
    }
    let mut done: usize = 0;
    while done < total {
        // Build iovecs for the not-yet-written suffix.
        let mut iovs: Vec<libc::iovec> = Vec::with_capacity(parts.len());
        let mut skip = done;
        for part in parts {
            if skip >= part.len() {
                skip -= part.len();
                continue;
            }
            let slice = &part[skip..];
            if !slice.is_empty() {
                iovs.push(libc::iovec {
                    iov_base: slice.as_ptr() as *mut c_void,
                    iov_len: slice.len(),
                });
            }
            skip = 0;
        }
        if iovs.is_empty() {
            return Ok(());
        }
        // SAFETY: Caller guarantees `parts` are valid for reading and non-overlapping
        // with the destination file region.
        let rc = unsafe {
            libc::pwritev(
                file.as_raw_fd(),
                iovs.as_ptr(),
                iovs.len() as c_int,
                (off + done as u64) as libc::off_t,
            )
        };
        if rc > 0 {
            done += rc as usize;
        } else if rc == 0 {
            return Err(());
        } else {
            match std::io::Error::last_os_error().kind() {
                ErrorKind::Interrupted => continue,
                _ => return Err(()),
            }
        }
    }
    Ok(())
}
