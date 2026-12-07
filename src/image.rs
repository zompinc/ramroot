//! The disk image: decompressing it, its partition table and the
//! filesystems in it.

use crate::fat::Fat;
use crate::tree::{Node, Tree};
use anyhow::{Context, Result, bail};
use ext4_view::{Ext4, Ext4Read};
use std::{
    error::Error,
    fmt,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

/// The image decompressed: an `.img` as it is, an `.img.xz` decompressed
/// into `cache` once and reused after that.
pub fn raw_image(image: &Path, cache: &Path) -> Result<PathBuf> {
    let name = image
        .file_name()
        .with_context(|| format!("{}: not a file", image.display()))?
        .to_string_lossy();
    let Some(stem) = name.strip_suffix(".xz") else {
        return Ok(image.to_owned());
    };
    let raw = cache.join(stem);
    if raw.exists() {
        return Ok(raw);
    }
    println!("decompressing {name} into {}", cache.display());
    let part = raw.with_extension("part");
    let mut reader = lzma_rust2::XzReader::new(
        BufReader::new(File::open(image).with_context(|| format!("opening {}", image.display()))?),
        true,
    );
    let mut writer = BufWriter::new(File::create(&part)?);
    io::copy(&mut reader, &mut writer)
        .with_context(|| format!("decompressing {}", image.display()))?;
    writer.flush()?;
    drop(writer);
    fs::rename(&part, &raw)?;
    Ok(raw)
}

/// What a partition holds, from its first sectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    Ext4,
    Fat,
    Other,
}

impl fmt::Display for FsKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ext4 => "ext4",
            Self::Fat => "FAT",
            Self::Other => "other",
        })
    }
}

#[derive(Clone, Debug)]
pub struct Partition {
    /// 1-based, as Linux numbers them.
    pub number: usize,
    pub offset: u64,
    pub size: u64,
    pub kind: FsKind,
}

/// A raw disk image and its partitions.
pub struct Image {
    pub path: PathBuf,
    pub partitions: Vec<Partition>,
}

impl Image {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut partitions = partition_table(&mut file)
            .with_context(|| format!("{}: reading the partition table", path.display()))?;
        for p in &mut partitions {
            p.kind = probe(&mut file, p.offset);
        }
        Ok(Self {
            path: path.to_owned(),
            partitions,
        })
    }

    /// The root filesystem: the first ext4 partition.
    pub fn root(&self) -> Result<Ext4Tree> {
        let p = self
            .partitions
            .iter()
            .find(|p| p.kind == FsKind::Ext4)
            .with_context(|| format!("{}: no ext4 partition", self.path.display()))?;
        let fs = Ext4::load(Box::new(Slice {
            file: File::open(&self.path)?,
            offset: p.offset,
        }))
        .with_context(|| {
            format!(
                "{}: partition {}: reading ext4",
                self.path.display(),
                p.number
            )
        })?;
        Ok(Ext4Tree(fs))
    }

    /// The boot partition: the first FAT one.
    pub fn boot(&self) -> Result<Fat<File>> {
        let p = self
            .partitions
            .iter()
            .find(|p| p.kind == FsKind::Fat)
            .with_context(|| format!("{}: no FAT partition", self.path.display()))?;
        Fat::new(File::open(&self.path)?, p.offset).with_context(|| {
            format!(
                "{}: partition {}: reading FAT",
                self.path.display(),
                p.number
            )
        })
    }
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

fn read_at(file: &mut (impl Read + Seek), offset: u64, buf: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

/// The partitions in an MBR or, behind a protective MBR, a GPT. Assumes
/// 512-byte sectors, as every SD card image does.
fn partition_table(file: &mut (impl Read + Seek)) -> Result<Vec<Partition>> {
    let mut mbr = [0u8; 512];
    read_at(file, 0, &mut mbr)?;
    if mbr[510..] != [0x55, 0xAA] {
        bail!("no MBR");
    }
    let entries: Vec<&[u8]> = (0..4).map(|i| &mbr[446 + 16 * i..462 + 16 * i]).collect();
    if entries.iter().any(|e| e[4] == 0xEE) {
        return gpt(file);
    }
    Ok(entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e[4] != 0 && le32(e, 12) != 0)
        .map(|(i, e)| Partition {
            number: i + 1,
            offset: u64::from(le32(e, 8)) * 512,
            size: u64::from(le32(e, 12)) * 512,
            kind: FsKind::Other,
        })
        .collect())
}

fn gpt(file: &mut (impl Read + Seek)) -> Result<Vec<Partition>> {
    let mut header = [0u8; 92];
    read_at(file, 512, &mut header)?;
    if &header[..8] != b"EFI PART" {
        bail!("protective MBR but no GPT header");
    }
    let (start, count, size) = (le64(&header, 72), le32(&header, 80), le32(&header, 84));
    if !(128..=4096).contains(&size) || count > 1024 {
        bail!("GPT: {count} entries of {size} bytes");
    }
    let mut table = vec![0u8; count as usize * size as usize];
    read_at(file, start * 512, &mut table)?;
    Ok(table
        .chunks(size as usize)
        .enumerate()
        .filter(|(_, e)| e[..16].iter().any(|b| *b != 0))
        .map(|(i, e)| {
            let (first, last) = (le64(e, 32), le64(e, 40));
            Partition {
                number: i + 1,
                offset: first * 512,
                size: (last + 1).saturating_sub(first) * 512,
                kind: FsKind::Other,
            }
        })
        .collect())
}

/// Tells ext4 and FAT apart by their superblock and boot sector.
fn probe(file: &mut (impl Read + Seek), offset: u64) -> FsKind {
    let mut sb = [0u8; 2048];
    if read_at(file, offset, &mut sb).is_err() {
        return FsKind::Other;
    }
    if le16(&sb, 1024 + 0x38) == 0xEF53 {
        return FsKind::Ext4;
    }
    let fat_label = |at: usize| sb[at..at + 3] == *b"FAT";
    if sb[510..512] == [0x55, 0xAA] && (fat_label(54) || fat_label(82)) {
        return FsKind::Fat;
    }
    FsKind::Other
}

/// One partition of the image file, as ext4-view reads it.
struct Slice {
    file: File,
    offset: u64,
}

impl Ext4Read for Slice {
    fn read(
        &mut self,
        start_byte: u64,
        dst: &mut [u8],
    ) -> std::result::Result<(), Box<dyn Error + Send + Sync + 'static>> {
        read_at(&mut self.file, self.offset + start_byte, dst)?;
        Ok(())
    }
}

/// The ext4 root filesystem.
pub struct Ext4Tree(Ext4);

impl Tree for Ext4Tree {
    fn node(&self, path: &str) -> Option<Node> {
        let m = self.0.symlink_metadata(path).ok()?;
        Some(if m.is_symlink() {
            let target = self.0.read_link(path).ok()?;
            Node::Link(target.to_str().ok()?.to_owned())
        } else if m.is_dir() {
            Node::Dir
        } else {
            Node::File(m.mode() & 0o7777)
        })
    }

    fn read(&self, path: &str) -> Result<Vec<u8>> {
        self.0.read(path).with_context(|| format!("reading {path}"))
    }

    fn list(&self, path: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in self
            .0
            .read_dir(path)
            .with_context(|| format!("listing {path}"))?
        {
            let name = entry?.file_name().as_str()?.to_owned();
            if name != "." && name != ".." {
                names.push(name);
            }
        }
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::{FsKind, partition_table, probe};
    use std::io::Cursor;

    #[test]
    fn mbr_partitions() {
        let mut disk = vec![0u8; 4096];
        disk[510..512].copy_from_slice(&[0x55, 0xAA]);
        // A FAT32 partition at sector 8192 and a Linux one after it.
        let e1 = &mut disk[446..462];
        e1[4] = 0x0C;
        e1[8..12].copy_from_slice(&8192u32.to_le_bytes());
        e1[12..16].copy_from_slice(&1024u32.to_le_bytes());
        let e2 = &mut disk[462..478];
        e2[4] = 0x83;
        e2[8..12].copy_from_slice(&9216u32.to_le_bytes());
        e2[12..16].copy_from_slice(&2048u32.to_le_bytes());
        let parts = partition_table(&mut Cursor::new(disk)).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!((parts[1].number, parts[1].offset), (2, 9216 * 512));
    }

    #[test]
    fn gpt_partitions() {
        let mut disk = vec![0u8; 512 * 40];
        disk[510..512].copy_from_slice(&[0x55, 0xAA]);
        disk[446 + 4] = 0xEE;
        let h = &mut disk[512..1024];
        h[..8].copy_from_slice(b"EFI PART");
        h[72..80].copy_from_slice(&2u64.to_le_bytes());
        h[80..84].copy_from_slice(&4u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        // Entry 3 only, as if 1 and 2 were unused.
        let e = &mut disk[1024 + 2 * 128..1024 + 3 * 128];
        e[0] = 1;
        e[32..40].copy_from_slice(&32768u64.to_le_bytes());
        e[40..48].copy_from_slice(&65535u64.to_le_bytes());
        let parts = partition_table(&mut Cursor::new(disk)).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(
            (parts[0].number, parts[0].offset, parts[0].size),
            (3, 32768 * 512, 32768 * 512)
        );
    }

    #[test]
    fn probes_ext4() {
        let mut part = vec![0u8; 2048];
        part[1024 + 0x38..1024 + 0x3A].copy_from_slice(&0xEF53u16.to_le_bytes());
        assert_eq!(probe(&mut Cursor::new(part), 0), FsKind::Ext4);
        assert_eq!(probe(&mut Cursor::new(vec![0u8; 2048]), 0), FsKind::Other);
    }
}
