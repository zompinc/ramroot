//! A newc cpio archive, the format the kernel unpacks an initramfs from.

use anyhow::Result;
use std::io::{self, Write};

pub const DIR: u32 = 0o040_000;
pub const FILE: u32 = 0o100_000;
pub const LINK: u32 = 0o120_000;
pub const CHAR_DEV: u32 = 0o020_000;

/// Writes entries to `out` (a gzip stream, in use) as they come.
pub struct Cpio<W: Write> {
    out: W,
    pos: usize,
    ino: u32,
    pub count: usize,
}

impl<W: Write> Cpio<W> {
    pub fn new(out: W) -> Self {
        Self {
            out,
            pos: 0,
            ino: 1000,
            count: 0,
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.pos += bytes.len();
        Ok(())
    }

    fn pad(&mut self) -> io::Result<()> {
        let n = (4 - self.pos % 4) % 4;
        self.write(&[0; 3][..n])
    }

    /// One entry, owned by root. `rdev` is a device's (major, minor).
    pub fn entry(&mut self, name: &str, mode: u32, data: &[u8], rdev: (u32, u32)) -> Result<()> {
        self.ino += 1;
        self.count += 1;
        let fields = [
            self.ino,
            mode,
            0, // uid
            0, // gid
            1, // nlink
            0, // mtime
            u32::try_from(data.len())?,
            0, // dev major
            0, // dev minor
            rdev.0,
            rdev.1,
            u32::try_from(name.len() + 1)?,
            0, // checksum
        ];
        let header: String = std::iter::once("070701".to_owned())
            .chain(fields.iter().map(|f| format!("{f:08X}")))
            .collect();
        self.write(header.as_bytes())?;
        self.write(name.as_bytes())?;
        self.write(&[0])?;
        self.pad()?;
        self.write(data)?;
        self.pad()?;
        Ok(())
    }

    /// Writes the trailer and returns the stream.
    pub fn finish(mut self) -> Result<W> {
        self.entry("TRAILER!!!", 0, &[], (0, 0))?;
        Ok(self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::{Cpio, FILE};

    #[test]
    fn entries_are_aligned_and_end_with_a_trailer() {
        let mut c = Cpio::new(Vec::new());
        c.entry("init", FILE | 0o755, b"#!/bin/sh\n", (0, 0))
            .unwrap();
        let out = c.finish().unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.starts_with("070701"));
        // Header 110 bytes, "init\0" padded to 116, ten data bytes padded to 128.
        assert_eq!(&out[110..115], b"init\0");
        assert_eq!(&out[116..126], b"#!/bin/sh\n");
        assert_eq!(&out[128..134], b"070701");
        assert!(text.contains("TRAILER!!!"));
        assert_eq!(out.len() % 4, 0);
    }
}
