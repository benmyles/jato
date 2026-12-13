//! The byte layout shared by stored records and by the messages between
//! a build's supervisor and the compiler wrappers it serves.
use crate::scan::Digest;
use anyhow::{Context, Result, bail, ensure};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Jato writes one sized zstd frame per record. Several candidates may
/// stay live at once, so reserve the frame size within the caller's cap.
/// For streams with no size or multiple frames, keep the full bound.
pub fn decompress_record(stored: &[u8], limit: usize) -> io::Result<Vec<u8>> {
    let capacity = match zstd::zstd_safe::get_frame_content_size(stored) {
        Ok(Some(size)) if size > limit as u64 => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized record",
            ));
        }
        Ok(Some(size))
            if zstd::zstd_safe::find_frame_compressed_size(stored) == Ok(stored.len()) =>
        {
            size as usize
        }
        _ => limit,
    };
    zstd::bulk::decompress(stored, capacity)
}

pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn number(&mut self, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                return self.0.push(byte);
            }
            self.0.push(byte | 0x80);
        }
    }
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.number(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
    }
    pub fn path(&mut self, root: u8, path: &Path) {
        self.0.push(root);
        self.bytes(path.as_os_str().as_bytes());
    }
    pub fn optional(&mut self, bytes: Option<&[u8]>) {
        match bytes {
            Some(bytes) => {
                self.0.push(1);
                self.bytes(bytes)
            }
            None => self.0.push(0),
        }
    }
}

pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    pub fn byte(&mut self) -> Result<u8> {
        let (first, rest) = self.0.split_first().context("truncated record")?;
        self.0 = rest;
        Ok(*first)
    }
    pub fn number(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            ensure!(shift != 63 || byte <= 1, "number exceeds u64");
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        bail!("malformed number")
    }
    pub fn count(&mut self) -> Result<usize> {
        let n = usize::try_from(self.number()?)?;
        // Every item takes at least a byte.
        ensure!(n <= self.0.len(), "malformed count");
        Ok(n)
    }
    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = usize::try_from(self.number()?)?;
        ensure!(len <= self.0.len(), "truncated record");
        let (bytes, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(bytes)
    }
    pub fn path(&mut self) -> Result<(u8, PathBuf)> {
        let root = self.byte()?;
        ensure!(root <= crate::roots::TARGET, "unknown root");
        Ok((root, PathBuf::from(OsStr::from_bytes(self.bytes()?))))
    }
    pub fn optional(&mut self) -> Result<Option<&'a [u8]>> {
        Ok(match self.byte()? {
            0 => None,
            1 => Some(self.bytes()?),
            _ => bail!("malformed optional field"),
        })
    }
    pub fn digest(&mut self) -> Result<Digest> {
        ensure!(self.0.len() >= 32, "truncated record");
        let (digest, rest) = self.0.split_at(32);
        self.0 = rest;
        Ok(digest.try_into().unwrap())
    }
}

/// The largest message either side accepts.
const MAX_MESSAGE: u32 = 256 << 20;

pub fn send(stream: &mut impl Write, message: &[u8]) -> io::Result<()> {
    let len = u32::try_from(message.len())
        .ok()
        .filter(|len| *len <= MAX_MESSAGE)
        .ok_or_else(|| io::Error::other("message too large"))?;
    stream.write_all(&len.to_le_bytes())?;
    stream.write_all(message)?;
    stream.flush()
}

pub fn receive(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len);
    if len > MAX_MESSAGE {
        return Err(io::Error::other("message too large"));
    }
    let mut message = vec![0u8; len as usize];
    stream.read_exact(&mut message)?;
    Ok(message)
}

/// Whether the peer connected on `stream` runs as the same effective user as
/// this process. Abstract Linux Unix sockets have no filesystem permissions,
/// so supervisors verify peer credentials before accepting any request.
#[cfg(target_os = "linux")]
pub fn same_user(stream: &std::os::unix::net::UnixStream) -> bool {
    same_user_pid(stream).is_some()
}

#[cfg(target_os = "linux")]
pub fn same_user_pid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    (ok == 0
        && len as usize == std::mem::size_of::<libc::ucred>()
        && cred.uid == unsafe { libc::geteuid() })
    .then_some(cred.pid as u32)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn sized_records_use_the_frame_size_and_keep_the_decode_limit() {
        let mut packer = zstd::bulk::Compressor::new(1).unwrap();
        packer.include_checksum(true).unwrap();
        for input in [b"".as_slice(), b"plan"] {
            let mut frame = packer.compress(input).unwrap();
            let raw = decompress_record(&frame, 16 << 20).unwrap();
            assert_eq!(raw, input);
            assert_eq!(raw.capacity(), input.len());
            assert_eq!(decompress_record(&frame, input.len()).unwrap(), input);
            if !input.is_empty() {
                assert!(decompress_record(&frame, input.len() - 1).is_err());
            }
            *frame.last_mut().unwrap() ^= 1;
            assert!(decompress_record(&frame, 256).is_err());
            assert!(decompress_record(&frame[..frame.len() - 1], 256).is_err());
        }
    }

    #[test]
    fn sizes_of_streams_and_concatenated_frames_are_bounded_as_a_whole() {
        let stream = zstd::encode_all(b"plan".as_slice(), 1).unwrap();
        assert_eq!(
            zstd::zstd_safe::get_frame_content_size(&stream).unwrap(),
            None
        );
        let mut pair = zstd::bulk::compress(b"pl", 1).unwrap();
        pair.extend(zstd::bulk::compress(b"an", 1).unwrap());
        for bytes in [stream, pair] {
            assert_eq!(decompress_record(&bytes, 4).unwrap(), b"plan");
            assert!(decompress_record(&bytes, 3).is_err());
            assert!(decompress_record(&bytes[..bytes.len() - 1], 8).is_err());
        }
    }

    #[test]
    fn number_accepts_the_full_u64_range_and_rejects_overflow() {
        let mut bytes = Writer(Vec::new());
        bytes.number(u64::MAX);
        assert_eq!(Reader(&bytes.0).number().unwrap(), u64::MAX);
        *bytes.0.last_mut().unwrap() = 2;
        assert!(Reader(&bytes.0).number().is_err());
    }

    #[test]
    fn socketpair_peer_is_same_user() {
        let (a, b) = UnixStream::pair().unwrap();
        assert!(same_user(&a));
        assert!(same_user(&b));
    }
}
