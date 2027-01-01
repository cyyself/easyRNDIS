//! macOS Berkeley Packet Filter (`/dev/bpf*`) Layer-2 Ethernet socket.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use tracing::debug;

use crate::error::{Error, Result};

// macOS <net/bpf.h> ioctl request codes
const BIOCGBLEN: libc::c_ulong = 0x4004_4266; // _IOR('B', 102, u_int)
const BIOCSBLEN: libc::c_ulong = 0xC004_4266; // _IOWR('B', 102, u_int)
const BIOCPROMISC: libc::c_ulong = 0x2000_4269; // _IO('B', 105)
const BIOCSETIF: libc::c_ulong = 0x8020_426C; // _IOW('B', 108, struct ifreq)
const BIOCIMMEDIATE: libc::c_ulong = 0x8004_4270; // _IOW('B', 112, u_int)
const BIOCSHDRCMPLT: libc::c_ulong = 0x8004_4275; // _IOW('B', 117, u_int)
const BIOCSSEESENT: libc::c_ulong = 0x8004_4277; // _IOW('B', 119, u_int)

const DEFAULT_BPF_BUFFER_LEN: libc::c_uint = 512 * 1024;
const MIN_ETH_FRAME_LEN: usize = 14;

/// Darwin `SIZEOF_BPF_HDR` is 18 bytes (8-byte timeval32 + 4-byte caplen + 4-byte datalen + 2-byte hdrlen).
/// Note: `size_of::<bpf_hdr>()` in C/Rust is 20 due to 2 bytes of tail padding, so Darwin
/// sets `bh_hdrlen = 18` for Ethernet (DLT_EN10MB) captures.
const SIZEOF_BPF_HDR: usize = 18;

#[inline]
const fn bpf_wordalign(x: usize) -> usize {
    (x + 3) & !3
}

pub struct BpfLink {
    fd: OwnedFd,
    buf_len: usize,
}

impl BpfLink {
    /// Open an available `/dev/bpf*` device with `O_CLOEXEC` and bind it to `iface_name`.
    pub fn open(iface_name: &str) -> Result<Self> {
        let owned_fd = open_available_bpf()?;
        let raw_fd = owned_fd.as_raw_fd();

        let mut req_len: libc::c_uint = DEFAULT_BPF_BUFFER_LEN;
        let _ = unsafe { libc::ioctl(raw_fd, BIOCSBLEN, &mut req_len) };

        let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
        let name_bytes = iface_name.as_bytes();
        if name_bytes.len() >= libc::IFNAMSIZ {
            return Err(Error::Net(format!("interface name too long: {iface_name}")));
        }
        for (i, &b) in name_bytes.iter().enumerate() {
            ifr.ifr_name[i] = b as libc::c_char;
        }
        if unsafe { libc::ioctl(raw_fd, BIOCSETIF, &ifr) } < 0 {
            return Err(Error::Net(format!(
                "BIOCSETIF({iface_name}) failed: {}",
                io::Error::last_os_error()
            )));
        }

        let mut buf_len: libc::c_uint = 0;
        if unsafe { libc::ioctl(raw_fd, BIOCGBLEN, &mut buf_len) } < 0 {
            return Err(Error::Io(io::Error::last_os_error()));
        }

        let one: libc::c_uint = 1;
        let zero: libc::c_uint = 0;
        ioctl_u32(raw_fd, BIOCIMMEDIATE, &one, "BIOCIMMEDIATE")?;
        ioctl_u32(raw_fd, BIOCSHDRCMPLT, &one, "BIOCSHDRCMPLT")?;
        ioctl_u32(raw_fd, BIOCSSEESENT, &zero, "BIOCSSEESENT")?;
        if unsafe { libc::ioctl(raw_fd, BIOCPROMISC) } < 0 {
            return Err(Error::Net(format!(
                "BIOCPROMISC failed: {}",
                io::Error::last_os_error()
            )));
        }

        debug!(iface = iface_name, buf_len, "opened BPF link");

        Ok(Self {
            fd: owned_fd,
            buf_len: buf_len as usize,
        })
    }

    pub fn buffer_len(&self) -> usize {
        self.buf_len
    }

    /// Poll for readable BPF data with `timeout_ms` and read one batch into `buf`.
    pub fn poll_read_batch(&self, buf: &mut [u8], timeout_ms: i32) -> Result<usize> {
        let mut pfd = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };

        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(0);
            }
            return Err(Error::Io(err));
        }
        if ready == 0 {
            return Ok(0);
        }

        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            return Err(Error::Net(format!(
                "BPF poll error/hangup (revents={:#x})",
                pfd.revents
            )));
        }
        if (pfd.revents & libc::POLLIN) == 0 {
            return Ok(0);
        }

        let n = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted || err.kind() == io::ErrorKind::WouldBlock {
                return Ok(0);
            }
            return Err(Error::Io(err));
        }
        Ok(n as usize)
    }

    /// Inject a raw Ethernet frame into `driver_if` (delivered to `system_if`).
    pub fn write_frame(&self, frame: &[u8]) -> Result<usize> {
        let n = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                frame.as_ptr().cast::<libc::c_void>(),
                frame.len(),
            )
        };
        if n < 0 {
            Err(Error::Io(io::Error::last_os_error()))
        } else {
            Ok(n as usize)
        }
    }
}

/// Iterator over complete, non-truncated Ethernet frames inside a raw BPF read buffer.
pub struct BpfFrameIter<'a> {
    buf: &'a [u8],
    offset: usize,
}

impl<'a> BpfFrameIter<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, offset: 0 }
    }
}

impl<'a> Iterator for BpfFrameIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        while self.offset + SIZEOF_BPF_HDR <= self.buf.len() {
            let hdr = &self.buf[self.offset..self.offset + SIZEOF_BPF_HDR];
            let caplen = u32::from_ne_bytes(hdr[8..12].try_into().unwrap()) as usize;
            let datalen = u32::from_ne_bytes(hdr[12..16].try_into().unwrap()) as usize;
            let hdrlen = u16::from_ne_bytes(hdr[16..18].try_into().unwrap()) as usize;

            if hdrlen < SIZEOF_BPF_HDR {
                self.offset = self.buf.len();
                return None;
            }
            let Some(frame_start) = self.offset.checked_add(hdrlen) else {
                self.offset = self.buf.len();
                return None;
            };
            let Some(frame_end) = frame_start.checked_add(caplen) else {
                self.offset = self.buf.len();
                return None;
            };
            if frame_end > self.buf.len() {
                self.offset = self.buf.len();
                return None;
            }

            let Some(raw_step) = hdrlen.checked_add(caplen) else {
                self.offset = self.buf.len();
                return None;
            };
            let step = bpf_wordalign(raw_step);
            if step == 0 {
                self.offset = self.buf.len();
                return None;
            }
            self.offset = self.offset.saturating_add(step);

            if caplen != datalen || caplen < MIN_ETH_FRAME_LEN {
                continue;
            }

            return Some(&self.buf[frame_start..frame_end]);
        }
        None
    }
}

fn open_available_bpf() -> Result<OwnedFd> {
    for idx in 0..256 {
        let path = CString::new(format!("/dev/bpf{idx}")).unwrap();
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd >= 0 {
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EBUSY) => continue,
            Some(libc::EACCES) | Some(libc::EPERM) => {
                return Err(Error::Permission(
                    "opening /dev/bpf* requires root privileges (run with sudo)".into(),
                ));
            }
            Some(libc::ENOENT) => break,
            _ => continue,
        }
    }
    Err(Error::Net("no available /dev/bpf* device found".into()))
}

fn ioctl_u32(fd: libc::c_int, req: libc::c_ulong, val: &libc::c_uint, name: &str) -> Result<()> {
    if unsafe { libc::ioctl(fd, req, val) } < 0 {
        return Err(Error::Net(format!(
            "{name} failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_bpf_record(buf: &mut Vec<u8>, caplen: u32, datalen: u32, hdrlen: u16, payload: &[u8]) {
        buf.extend_from_slice(&0i32.to_ne_bytes()); // tv_sec
        buf.extend_from_slice(&0i32.to_ne_bytes()); // tv_usec
        buf.extend_from_slice(&caplen.to_ne_bytes());
        buf.extend_from_slice(&datalen.to_ne_bytes());
        buf.extend_from_slice(&hdrlen.to_ne_bytes());
        let extra_hdr = (hdrlen as usize).saturating_sub(SIZEOF_BPF_HDR);
        buf.resize(buf.len() + extra_hdr, 0);
        buf.extend_from_slice(payload);
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
    }

    #[test]
    fn accepts_darwin_18_byte_bpf_hdr_and_skips_truncated() {
        let mut buf = Vec::new();
        // Truncated 18-byte Darwin BPF header record -> skipped.
        push_bpf_record(&mut buf, 20, 60, 18, &[0xAA; 20]);
        // Valid 18-byte Darwin BPF header record -> yielded.
        push_bpf_record(&mut buf, 24, 24, 18, &[0xBB; 24]);

        let frames: Vec<&[u8]> = BpfFrameIter::new(&buf).collect();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0], &[0xBB; 24]);
    }
}
