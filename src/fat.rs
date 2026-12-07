//! A read-only FAT12/16/32 reader with long file names: enough to take the
//! kernel, device trees and firmware off a boot partition. The `fatfs` crate
//! wants a writable device even to read, and this needs far less.

use crate::tree::{Node, Tree};
use anyhow::{Context, Result, bail};
use std::{
    cell::RefCell,
    io::{Read, Seek, SeekFrom},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Fat12,
    Fat16,
    Fat32,
}

/// Where a directory's entries are: FAT12/16 keep the root in a fixed area.
#[derive(Clone, Copy)]
enum Dir {
    Fixed { offset: u64, len: u64 },
    Chain(u32),
}

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    dir: bool,
    cluster: u32,
    size: u32,
}

/// A FAT filesystem at `offset` in `dev`.
pub struct Fat<R> {
    // A RefCell so lookups can take `&self`, as the `Tree` interface does:
    // the .NET analog is a private stream behind a read-only facade.
    dev: RefCell<R>,
    kind: Kind,
    cluster_bytes: u64,
    /// Where the first allocation table starts.
    table: u64,
    data: u64,
    clusters: u32,
    root: Dir,
}

impl<R: Read + Seek> Fat<R> {
    pub fn new(mut dev: R, offset: u64) -> Result<Self> {
        let mut bs = [0u8; 512];
        dev.seek(SeekFrom::Start(offset))?;
        dev.read_exact(&mut bs)?;
        let u16_at = |a: usize| u16::from_le_bytes([bs[a], bs[a + 1]]);
        let u32_at = |a: usize| u32::from_le_bytes(bs[a..a + 4].try_into().expect("4 bytes"));
        let sector = u64::from(u16_at(11));
        let per_cluster = u64::from(bs[13]);
        let reserved = u64::from(u16_at(14));
        let fats = u64::from(bs[16]);
        let root_entries = u64::from(u16_at(17));
        let total = match u16_at(19) {
            0 => u64::from(u32_at(32)),
            n => u64::from(n),
        };
        let fat_sectors = match u16_at(22) {
            0 => u64::from(u32_at(36)),
            n => u64::from(n),
        };
        if !matches!(sector, 512 | 1024 | 2048 | 4096) || per_cluster == 0 || fats == 0 {
            bail!("not a FAT boot sector");
        }
        let root_sectors = (root_entries * 32).div_ceil(sector);
        let data_sector = reserved + fats * fat_sectors + root_sectors;
        let clusters = u32::try_from(total.saturating_sub(data_sector) / per_cluster)?;
        let kind = match clusters {
            0..4085 => Kind::Fat12,
            4085..65525 => Kind::Fat16,
            _ => Kind::Fat32,
        };
        let root = if kind == Kind::Fat32 {
            Dir::Chain(u32_at(44))
        } else {
            Dir::Fixed {
                offset: offset + (reserved + fats * fat_sectors) * sector,
                len: root_entries * 32,
            }
        };
        Ok(Self {
            dev: RefCell::new(dev),
            kind,
            cluster_bytes: per_cluster * sector,
            table: offset + reserved * sector,
            data: offset + data_sector * sector,
            clusters,
            root,
        })
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let mut dev = self.dev.borrow_mut();
        dev.seek(SeekFrom::Start(offset))?;
        dev.read_exact(buf)?;
        Ok(())
    }

    /// The cluster after `c`, or `None` at the end of the chain.
    fn next(&self, c: u32) -> Result<Option<u32>> {
        let (next, end) = match self.kind {
            Kind::Fat32 => {
                let mut b = [0u8; 4];
                self.read_at(self.table + u64::from(c) * 4, &mut b)?;
                (u32::from_le_bytes(b) & 0x0FFF_FFFF, 0x0FFF_FFF8)
            }
            Kind::Fat16 => {
                let mut b = [0u8; 2];
                self.read_at(self.table + u64::from(c) * 2, &mut b)?;
                (u32::from(u16::from_le_bytes(b)), 0xFFF8)
            }
            Kind::Fat12 => {
                let mut b = [0u8; 2];
                self.read_at(self.table + u64::from(c + c / 2), &mut b)?;
                let v = u16::from_le_bytes(b);
                (
                    u32::from(if c % 2 == 1 { v >> 4 } else { v & 0xFFF }),
                    0xFF8,
                )
            }
        };
        Ok((next < end).then_some(next))
    }

    /// The bytes of a cluster chain, `len` of them or, for `None`, all.
    fn chain(&self, first: u32, len: Option<u64>) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut c = Some(first);
        let mut hops = 0;
        while let Some(cur) = c {
            if len.is_some_and(|l| out.len() as u64 >= l) {
                break;
            }
            if cur < 2 || cur >= self.clusters + 2 || hops > self.clusters {
                bail!("broken cluster chain at {cur}");
            }
            let at = out.len();
            out.resize(at + usize::try_from(self.cluster_bytes)?, 0);
            self.read_at(
                self.data + u64::from(cur - 2) * self.cluster_bytes,
                &mut out[at..],
            )?;
            c = self.next(cur)?;
            hops += 1;
        }
        if let Some(l) = len {
            if (out.len() as u64) < l {
                bail!("cluster chain shorter than the file");
            }
            out.truncate(usize::try_from(l)?);
        }
        Ok(out)
    }

    fn entries(&self, dir: Dir) -> Result<Vec<Entry>> {
        let raw = match dir {
            Dir::Fixed { offset, len } => {
                let mut b = vec![0u8; usize::try_from(len)?];
                self.read_at(offset, &mut b)?;
                b
            }
            Dir::Chain(c) => self.chain(c, None)?,
        };
        Ok(parse_dir(&raw))
    }

    fn lookup(&self, path: &str) -> Result<Option<Entry>> {
        let mut dir = self.root;
        let mut found = Entry {
            name: String::new(),
            dir: true,
            cluster: 0,
            size: 0,
        };
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if !found.dir {
                return Ok(None);
            }
            let Some(e) = self
                .entries(dir)?
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(part))
            else {
                return Ok(None);
            };
            // A ".." entry pointing at the root says cluster 0.
            dir = if e.cluster == 0 {
                self.root
            } else {
                Dir::Chain(e.cluster)
            };
            found = e;
        }
        Ok(Some(found))
    }
}

/// The entries of a directory, long names assembled, without `.`, `..`,
/// deleted entries and volume labels.
fn parse_dir(raw: &[u8]) -> Vec<Entry> {
    let mut out = Vec::new();
    // Long-name pieces, by sequence number, since the last short entry.
    let mut long: Vec<(u8, Vec<u16>)> = Vec::new();
    for e in raw.as_chunks::<32>().0 {
        match e[0] {
            0 => break,
            0xE5 => {
                long.clear();
                continue;
            }
            _ => {}
        }
        let attr = e[11];
        if attr & 0x3F == 0x0F {
            let units = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                .iter()
                .map(|&i| u16::from_le_bytes([e[i], e[i + 1]]))
                .collect();
            long.push((e[0] & 0x1F, units));
            continue;
        }
        if attr & 0x08 != 0 {
            long.clear();
            continue;
        }
        let name = if long.is_empty() {
            short_name(e)
        } else {
            long.sort_by_key(|(seq, _)| *seq);
            let units: Vec<u16> = long
                .iter()
                .flat_map(|(_, u)| u.iter().copied())
                .take_while(|u| *u != 0)
                .collect();
            String::from_utf16_lossy(&units)
        };
        long.clear();
        if name == "." || name == ".." {
            continue;
        }
        let hi = u32::from(u16::from_le_bytes([e[20], e[21]]));
        let lo = u32::from(u16::from_le_bytes([e[26], e[27]]));
        out.push(Entry {
            name,
            dir: attr & 0x10 != 0,
            cluster: hi << 16 | lo,
            size: u32::from_le_bytes([e[28], e[29], e[30], e[31]]),
        });
    }
    out
}

/// An 8.3 name, lower-cased where the entry's case flags say so.
fn short_name(e: &[u8]) -> String {
    let part = |b: &[u8], lower: bool| {
        let s = String::from_utf8_lossy(b).trim_end().to_owned();
        if lower { s.to_ascii_lowercase() } else { s }
    };
    let base = part(&e[..8], e[12] & 0x08 != 0).replacen('\u{5}', "\u{E5}", 1);
    let ext = part(&e[8..11], e[12] & 0x10 != 0);
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

impl<R: Read + Seek> Tree for Fat<R> {
    fn node(&self, path: &str) -> Option<Node> {
        let e = self.lookup(path).ok()??;
        Some(if e.dir { Node::Dir } else { Node::File(0o644) })
    }

    fn read(&self, path: &str) -> Result<Vec<u8>> {
        let e = self
            .lookup(path)?
            .with_context(|| format!("boot:{path}: not found"))?;
        if e.dir {
            bail!("boot:{path}: a directory");
        }
        if e.size == 0 {
            return Ok(Vec::new());
        }
        self.chain(e.cluster, Some(u64::from(e.size)))
    }

    fn list(&self, path: &str) -> Result<Vec<String>> {
        let e = self
            .lookup(path)?
            .with_context(|| format!("boot:{path}: not found"))?;
        let dir = if e.cluster == 0 {
            self.root
        } else {
            Dir::Chain(e.cluster)
        };
        Ok(self.entries(dir)?.into_iter().map(|e| e.name).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::Fat;
    use crate::tree::{Node, Tree};
    use std::io::Cursor;

    /// A tiny FAT16 volume: 512-byte sectors, one sector per cluster, one
    /// FAT, a 16-entry root directory.
    fn volume() -> Vec<u8> {
        let mut v = vec![0u8; 512 * 4200];
        let bs = &mut v[..512];
        bs[11..13].copy_from_slice(&512u16.to_le_bytes());
        bs[13] = 1;
        bs[14..16].copy_from_slice(&1u16.to_le_bytes());
        bs[16] = 1;
        bs[17..19].copy_from_slice(&16u16.to_le_bytes());
        bs[19..21].copy_from_slice(&4200u16.to_le_bytes());
        bs[22..24].copy_from_slice(&17u16.to_le_bytes());
        bs[510..512].copy_from_slice(&[0x55, 0xAA]);
        // FAT at sector 1: cluster 2 -> 3 -> end; cluster 4 end (a directory).
        let fat = 512;
        v[fat + 4..fat + 6].copy_from_slice(&3u16.to_le_bytes());
        v[fat + 6..fat + 8].copy_from_slice(&0xFFFFu16.to_le_bytes());
        v[fat + 8..fat + 10].copy_from_slice(&0xFFFFu16.to_le_bytes());
        // Root directory at sector 18, data from sector 19 (cluster 2).
        let root = 18 * 512;
        let lfn = |seq: u8, chars: &str| {
            let mut e = [0xFFu8; 32];
            e[0] = seq;
            e[11] = 0x0F;
            e[12] = 0;
            e[26] = 0;
            e[27] = 0;
            let units: Vec<u16> = chars.encode_utf16().chain([0]).collect();
            for (i, &at) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                .iter()
                .enumerate()
            {
                if let Some(u) = units.get(i) {
                    e[at..at + 2].copy_from_slice(&u.to_le_bytes());
                }
            }
            e
        };
        // "bcm2710-rpi-zero-2-w.dtb", two long-name entries, then the 8.3 one.
        v[root..root + 32].copy_from_slice(&lfn(0x42, "ero-2-w.dtb"));
        v[root + 32..root + 64].copy_from_slice(&lfn(0x01, "bcm2710-rpi-z"));
        let s = &mut v[root + 64..root + 96];
        s[..11].copy_from_slice(b"BCM271~1DTB");
        s[26..28].copy_from_slice(&2u16.to_le_bytes());
        s[28..32].copy_from_slice(&600u32.to_le_bytes());
        // A directory "overlays" with lower-case flags, at cluster 4.
        let d = &mut v[root + 96..root + 128];
        d[..11].copy_from_slice(b"OVERLAYS   ");
        d[11] = 0x10;
        d[12] = 0x08;
        d[26..28].copy_from_slice(&4u16.to_le_bytes());
        // File data: 600 bytes over clusters 2 and 3.
        let data = 19 * 512;
        for i in 0..600 {
            v[data + i] = u8::try_from(i % 251).unwrap();
        }
        // In overlays/: README (8.3, upper case).
        let sub = data + 2 * 512;
        v[sub..sub + 11].copy_from_slice(b"README     ");
        v[sub + 26..sub + 28].copy_from_slice(&0u16.to_le_bytes());
        v
    }

    #[test]
    fn reads_long_names_and_cluster_chains() {
        let fat = Fat::new(Cursor::new(volume()), 0).unwrap();
        assert_eq!(
            fat.list("/").unwrap(),
            ["bcm2710-rpi-zero-2-w.dtb", "overlays"]
        );
        let data = fat.read("/bcm2710-rpi-zero-2-w.dtb").unwrap();
        assert_eq!(data.len(), 600);
        assert!(
            data.iter()
                .enumerate()
                .all(|(i, b)| usize::from(*b) == i % 251)
        );
        assert_eq!(fat.node("/overlays"), Some(Node::Dir));
        assert_eq!(fat.list("/overlays").unwrap(), ["README"]);
        assert_eq!(fat.node("/Overlays/readme"), Some(Node::File(0o644)));
        assert_eq!(fat.node("/missing"), None);
    }
}
