//! Minimal Linux inotify wrapper over libc (non-blocking, CLOEXEC).

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::FromRawFd;
use std::path::Path;

pub const IN_MODIFY: u32 = libc::IN_MODIFY;
pub const IN_ATTRIB: u32 = libc::IN_ATTRIB;
pub const IN_CLOSE_WRITE: u32 = libc::IN_CLOSE_WRITE;
pub const IN_MOVED_FROM: u32 = libc::IN_MOVED_FROM;
pub const IN_MOVED_TO: u32 = libc::IN_MOVED_TO;
pub const IN_CREATE: u32 = libc::IN_CREATE;
pub const IN_DELETE: u32 = libc::IN_DELETE;
pub const IN_DELETE_SELF: u32 = libc::IN_DELETE_SELF;
pub const IN_MOVE_SELF: u32 = libc::IN_MOVE_SELF;
pub const IN_UNMOUNT: u32 = libc::IN_UNMOUNT;
pub const IN_Q_OVERFLOW: u32 = libc::IN_Q_OVERFLOW;
pub const IN_IGNORED: u32 = libc::IN_IGNORED;
pub const IN_ONLYDIR: u32 = libc::IN_ONLYDIR;
pub const IN_DONT_FOLLOW: u32 = libc::IN_DONT_FOLLOW;
pub const IN_EXCL_UNLINK: u32 = libc::IN_EXCL_UNLINK;
pub const IN_ISDIR: u32 = libc::IN_ISDIR;

pub const WATCH_MASK: u32 = IN_CLOSE_WRITE
    | IN_ATTRIB
    | IN_MOVED_FROM
    | IN_MOVED_TO
    | IN_CREATE
    | IN_DELETE
    | IN_DELETE_SELF
    | IN_MOVE_SELF
    | IN_ONLYDIR
    | IN_DONT_FOLLOW
    | IN_EXCL_UNLINK;

#[derive(Debug, Clone)]
pub struct Event {
    pub wd: i32,
    pub mask: u32,
    #[allow(dead_code)]
    pub cookie: u32,
    pub name: String,
}

pub struct Inotify {
    fd: OwnedFd,
}

impl Inotify {
    pub fn new() -> io::Result<Self> {
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    pub fn add_watch(&self, path: &str, mask: u32) -> io::Result<i32> {
        let c = CString::new(Path::new(path).as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), mask) };
        if wd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(wd)
        }
    }

    pub fn rm_watch(&self, wd: i32) -> io::Result<()> {
        let rc = unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn read(&self) -> io::Result<Vec<Event>> {
        let mut events = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        let header_size = std::mem::size_of::<libc::inotify_event>();

        loop {
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(err);
            }
            if n == 0 {
                break;
            }
            let total = n as usize;
            let mut pos = 0usize;
            while pos + header_size <= total {
                let ev = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(pos) as *const libc::inotify_event)
                };
                pos += header_size;
                let len = ev.len as usize;
                let end = (pos + len).min(total);
                let name_slice = &buf[pos..end];
                let nul = name_slice
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(name_slice.len());
                let name = String::from_utf8_lossy(&name_slice[..nul]).into_owned();
                pos = end;
                events.push(Event {
                    wd: ev.wd,
                    mask: ev.mask,
                    cookie: ev.cookie,
                    name,
                });
            }
        }
        Ok(events)
    }
}

impl AsRawFd for Inotify {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl AsFd for Inotify {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}
