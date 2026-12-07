//! Turns a board's ordinary Linux disk image into the files that boot Linux
//! entirely from RAM: the kernel (`Image.gz`), the board's device tree
//! (`board.dtb`), an initramfs (`initramfs.cpio.gz`) and the kernel command
//! line (`cmdline.txt`). The initramfs carries a shell, everyday tools,
//! Wi-Fi and Bluetooth tools and the board's radio modules and firmware.
//!
//! The image is read in place, with no mount, no root and no Linux host: an
//! `.img.xz` is decompressed once, then the ext4 root filesystem (and, where
//! a board keeps its kernel there, the FAT boot partition) is read
//! directly. Which files to take, and what `/init` runs, comes from a board
//! profile (`profiles/`).
//!
//! Loading the files over USB is each HAL's job (`sunxi-run`,
//! `rockchip-run`, `rpiboot`); see the README.

mod cpio;
mod elf;
mod fat;
mod image;
mod profile;
mod select;
mod tree;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use image::Image;
use profile::{BASE_BINARIES, BASE_FILES, BUILT_IN, Profile};
use select::Selection;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};
use tree::{Node, Tree, resolve};

#[derive(Parser)]
#[command(version = env!("RAMROOT_VERSION"), about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Builds the kernel, device tree, initramfs and command line from an
    /// image.
    Build {
        /// A built-in board profile (see `ramroot boards`).
        #[arg(long, conflicts_with = "profile", required_unless_present = "profile")]
        board: Option<String>,
        /// A board profile from a TOML file.
        #[arg(long)]
        profile: Option<PathBuf>,
        /// Where an .img.xz is decompressed to, once. Defaults to OUT.
        #[arg(long)]
        cache: Option<PathBuf>,
        /// The board's disk image, .img.xz or .img.
        image: PathBuf,
        /// The output folder.
        out: PathBuf,
    },
    /// Lists an image's partitions and kernels, or the entries at a path in
    /// it (`boot:/path` for the FAT boot partition): for writing a profile.
    Inspect {
        /// Where an .img.xz is decompressed to, once. Defaults to the
        /// image's folder.
        #[arg(long)]
        cache: Option<PathBuf>,
        image: PathBuf,
        path: Option<String>,
    },
    /// Lists the built-in board profiles.
    Boards,
    /// Prints a built-in profile, as a start for your own.
    PrintProfile { board: String },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ramroot: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Build {
            board,
            profile,
            cache,
            image,
            out,
        } => {
            let profile = match (board, profile) {
                (Some(b), _) => Profile::built_in(&b)?,
                (None, Some(p)) => Profile::from_file(&p)?,
                (None, None) => bail!("give --board or --profile"),
            };
            fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
            let raw = image::raw_image(&image, cache.as_deref().unwrap_or(&out))?;
            build(&profile, &Image::open(&raw)?, &out)
        }
        Command::Inspect { cache, image, path } => {
            let dir = match cache {
                Some(c) => c,
                None => image.parent().map(Path::to_owned).unwrap_or_default(),
            };
            let raw = image::raw_image(&image, &dir)?;
            inspect(&Image::open(&raw)?, path.as_deref())
        }
        Command::Boards => {
            for (name, _) in BUILT_IN {
                println!("{name:18} {}", Profile::built_in(name)?.description);
            }
            Ok(())
        }
        Command::PrintProfile { board } => {
            let (_, text) = BUILT_IN
                .iter()
                .find(|(n, _)| *n == board)
                .with_context(|| format!("no board {board}"))?;
            print!("{text}");
            Ok(())
        }
    }
}

/// The image's two filesystems, the boot one opened only when asked for.
struct Filesystems<'a> {
    image: &'a Image,
    root: Box<dyn Tree>,
    boot: Option<Box<dyn Tree>>,
}

impl<'a> Filesystems<'a> {
    fn new(image: &'a Image) -> Result<Self> {
        Ok(Self {
            image,
            root: Box::new(image.root()?),
            boot: None,
        })
    }

    /// The file at `spec`: a root filesystem path, or `boot:/path`.
    fn read(&mut self, spec: &str) -> Result<Vec<u8>> {
        if let Some(path) = spec.strip_prefix("boot:") {
            if self.boot.is_none() {
                self.boot = Some(Box::new(self.image.boot()?));
            }
            let boot = self.boot.as_deref().expect("just opened");
            return boot.read(path);
        }
        let real = resolve(self.root.as_ref(), spec, &mut BTreeMap::new())?;
        self.root
            .read(&real)
            .with_context(|| format!("{spec}: not in the image"))
    }
}

/// The kernel versions with modules in the image, from `/lib/modules`.
fn kernel_versions(root: &dyn Tree) -> Result<Vec<String>> {
    let dir = resolve(root, "/lib/modules", &mut BTreeMap::new())?;
    Ok(root
        .list(&dir)?
        .into_iter()
        .filter(|v| root.exists(&format!("{dir}/{v}/modules.dep")))
        .collect())
}

fn build(profile: &Profile, image: &Image, out: &Path) -> Result<()> {
    let mut fs = Filesystems::new(image)?;
    let versions = kernel_versions(fs.root.as_ref())?;
    let matching: Vec<&String> = versions
        .iter()
        .filter(|v| v.ends_with(&profile.kernel_suffix))
        .collect();
    let [version] = matching.as_slice() else {
        bail!(
            "expected one kernel in /lib/modules ending in {:?}, found {versions:?}",
            profile.kernel_suffix
        );
    };
    println!("{}: kernel {version}", profile.name);

    let kernel = fs.read(&profile.expand(&profile.kernel, version))?;
    write_kernel(&kernel, &out.join("Image.gz"))?;
    fs::write(
        out.join("board.dtb"),
        fs.read(&profile.expand(&profile.dtb, version))?,
    )?;
    fs::write(
        out.join("cmdline.txt"),
        profile.expand("{cmdline}\n", version),
    )?;

    let mut set = Selection::new(fs.root.as_ref());
    for b in BASE_BINARIES
        .iter()
        .copied()
        .chain(profile.binaries.iter().map(String::as_str))
    {
        set.add_program(b, &profile.lib_dirs)?;
    }
    let modules = set.add_modules(version, &profile.modules)?;
    for f in BASE_FILES
        .iter()
        .copied()
        .chain(profile.files.iter().map(String::as_str))
    {
        set.add_if_present(&profile.expand(f, version))?;
    }
    let gz = flate2::write::GzEncoder::new(
        BufWriter::new(File::create(out.join("initramfs.cpio.gz"))?),
        flate2::Compression::best(),
    );
    let (gz, entries, bytes) = set.write_cpio(gz, profile)?;
    gz.finish()?.flush()?;
    let warnings = set.warnings.len();
    drop(set);

    for c in &profile.copy {
        let data = fs.read(&profile.expand(&c.from, version))?;
        fs::write(out.join(&c.to), data)?;
    }
    for w in &profile.write {
        fs::write(out.join(&w.to), profile.expand(&w.text, version))?;
    }

    println!(
        "initramfs: {entries} entries, {:.1} MB of files, {modules} modules, {warnings} warnings",
        mb(bytes)
    );
    let mut names = vec!["Image.gz", "board.dtb", "initramfs.cpio.gz", "cmdline.txt"];
    names.extend(profile.copy.iter().map(|c| c.to.as_str()));
    names.extend(profile.write.iter().map(|w| w.to.as_str()));
    for f in names {
        println!("{f}: {:.2} MB", mb(fs::metadata(out.join(f))?.len()));
    }
    Ok(())
}

/// Writes an arm64 kernel gzipped: an `Image` is compressed, one that is
/// already gzipped is copied.
fn write_kernel(kernel: &[u8], path: &Path) -> Result<()> {
    if kernel.starts_with(&[0x1F, 0x8B]) {
        fs::write(path, kernel)?;
        return Ok(());
    }
    // The arm64 Image header's magic, "ARM\x64", at 0x38.
    if kernel.get(0x38..0x3C) != Some(b"ARM\x64") {
        bail!("the kernel is neither an arm64 Image nor gzipped");
    }
    let mut gz = flate2::write::GzEncoder::new(
        BufWriter::new(File::create(path)?),
        flate2::Compression::best(),
    );
    gz.write_all(kernel)?;
    gz.finish()?.flush()?;
    Ok(())
}

fn inspect(image: &Image, path: Option<&str>) -> Result<()> {
    let Some(path) = path else {
        println!("{}", image.path.display());
        for p in &image.partitions {
            println!(
                "  partition {}: {} at {} MiB, {} MiB",
                p.number,
                p.kind,
                p.offset >> 20,
                p.size >> 20
            );
        }
        let fs = Filesystems::new(image)?;
        println!("kernels: {:?}", kernel_versions(fs.root.as_ref())?);
        return Ok(());
    };
    let (tree, path): (Box<dyn Tree>, &str) = match path.strip_prefix("boot:") {
        Some(p) => (Box::new(image.boot()?), p),
        None => (Box::new(image.root()?), path),
    };
    let tree = tree.as_ref();
    match tree
        .node(path)
        .with_context(|| format!("{path}: not found"))?
    {
        Node::Dir => {
            let mut names = tree.list(path)?;
            names.sort();
            for name in names {
                let full = format!("{}/{name}", path.trim_end_matches('/'));
                match tree.node(&full) {
                    Some(Node::Dir) => println!("{name}/"),
                    Some(Node::Link(t)) => println!("{name} -> {t}"),
                    Some(Node::File(_)) => println!("{name}"),
                    None => println!("{name} ?"),
                }
            }
        }
        Node::Link(t) => println!("{path} -> {t}"),
        Node::File(mode) => {
            let data = tree.read(path)?;
            println!("{path}: {} bytes, mode {mode:o}", data.len());
            // Text files are shown, for reading configs and scripts.
            if data.len() < 1 << 20
                && let Ok(text) = std::str::from_utf8(&data)
            {
                print!("{text}");
            }
        }
    }
    Ok(())
}

#[expect(clippy::cast_precision_loss, reason = "a size for people to read")]
fn mb(n: u64) -> f64 {
    n as f64 / 1e6
}
