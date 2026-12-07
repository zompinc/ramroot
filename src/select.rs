//! Choosing the initramfs's files from the root filesystem, and writing
//! them out with `/init`.

use crate::cpio::{CHAR_DEV, Cpio, DIR, FILE, LINK};
use crate::elf;
use crate::profile::Profile;
use crate::tree::{Node, Tree, resolve};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write;

/// The files chosen for the initramfs.
pub struct Selection<'a> {
    root: &'a dyn Tree,
    /// Regular files and directories, by resolved path.
    nodes: BTreeMap<String, Node>,
    /// Symlinks met on the way, with their targets as stored.
    links: BTreeMap<String, String>,
    pub warnings: Vec<String>,
}

impl<'a> Selection<'a> {
    pub fn new(root: &'a dyn Tree) -> Self {
        let mut links = BTreeMap::new();
        // The usr merge: /bin, /sbin and /lib point into /usr.
        for top in ["/bin", "/sbin", "/lib", "/lib64"] {
            if let Some(Node::Link(t)) = root.node(top) {
                links.insert(top.to_owned(), t);
            }
        }
        Self {
            root,
            nodes: BTreeMap::new(),
            links,
            warnings: Vec::new(),
        }
    }

    fn warn(&mut self, w: String) {
        println!("warning: {w}");
        self.warnings.push(w);
    }

    /// Adds `path`, the links on the way to it and, for a directory,
    /// everything in it. Returns the resolved path.
    pub fn add(&mut self, path: &str) -> Result<String> {
        let real = resolve(self.root, path, &mut self.links)?;
        let node = self
            .root
            .node(&real)
            .with_context(|| format!("{path}: missing in the image"))?;
        if node == Node::Dir {
            if !self.nodes.contains_key(&real) {
                self.nodes.insert(real.clone(), Node::Dir);
                for name in self.root.list(&real)? {
                    self.add(&format!("{real}/{name}"))?;
                }
            }
        } else {
            self.nodes.insert(real.clone(), node);
        }
        Ok(real)
    }

    /// Adds `path` if the image has it, and warns otherwise. A `*` in the
    /// last component matches any run of characters there.
    pub fn add_if_present(&mut self, path: &str) -> Result<()> {
        let (dir, pattern) = path.rsplit_once('/').unwrap_or(("", path));
        if pattern.contains('*') {
            let real = resolve(self.root, dir, &mut self.links)?;
            let matches: Vec<String> = match self.root.node(&real) {
                Some(Node::Dir) => self
                    .root
                    .list(&real)?
                    .into_iter()
                    .filter(|n| wildcard(pattern, n))
                    .collect(),
                _ => Vec::new(),
            };
            if matches.is_empty() {
                self.warn(format!("nothing matches {path}"));
            }
            for name in matches {
                self.add(&format!("{dir}/{name}"))?;
            }
        } else if self.root.exists(path) {
            self.add(path)?;
        } else {
            self.warn(format!("no {path}"));
        }
        Ok(())
    }

    /// Adds a program from `/usr/bin` or `/usr/sbin`, with its interpreter
    /// and every shared library it needs, transitively.
    pub fn add_program(&mut self, name: &str, lib_dirs: &[String]) -> Result<()> {
        let Some(path) = ["/usr/bin", "/usr/sbin", "/bin", "/sbin"]
            .iter()
            .map(|d| format!("{d}/{name}"))
            .find(|p| self.root.exists(p))
        else {
            self.warn(format!("no program {name}"));
            return Ok(());
        };
        let mut todo = vec![path.clone()];
        let mut seen = BTreeSet::new();
        while let Some(p) = todo.pop() {
            let real = self.add(&p)?;
            if !seen.insert(real.clone()) {
                continue;
            }
            let data = self.root.read(&real)?;
            let Some((interp, needed)) = elf::deps(&data) else {
                continue;
            };
            todo.extend(interp);
            for lib in needed {
                match lib_dirs
                    .iter()
                    .map(|d| format!("{d}/{lib}"))
                    .find(|p| self.root.exists(p))
                {
                    Some(p) => todo.push(p),
                    None => self.warn(format!("{lib}, which {path} needs, is not in the image")),
                }
            }
        }
        Ok(())
    }

    /// Adds `names`, the modules they depend on, and the module indexes
    /// `modprobe` reads. Returns how many modules.
    pub fn add_modules(&mut self, version: &str, names: &[String]) -> Result<usize> {
        let dir = resolve(
            self.root,
            &format!("/lib/modules/{version}"),
            &mut self.links,
        )?;
        let dep = String::from_utf8(self.root.read(&format!("{dir}/modules.dep"))?)
            .context("modules.dep is not text")?;
        let deps: BTreeMap<&str, Vec<&str>> = dep
            .lines()
            .filter_map(|l| l.split_once(':'))
            .map(|(m, rest)| (m, rest.split_whitespace().collect()))
            .collect();
        let by_name: BTreeMap<String, &str> = deps.keys().map(|m| (module_name(m), *m)).collect();
        let mut todo = Vec::new();
        for m in names {
            match by_name.get(&m.replace('-', "_")) {
                Some(p) => todo.push(*p),
                None => self.warn(format!("no module {m} (built into the kernel?)")),
            }
        }
        let mut chosen = BTreeSet::new();
        while let Some(m) = todo.pop() {
            if chosen.insert(m) {
                todo.extend(deps.get(m).into_iter().flatten());
            }
        }
        for m in &chosen {
            self.add(&format!("{dir}/{m}"))?;
        }
        for name in self.root.list(&dir)? {
            if name.starts_with("modules.") {
                self.add(&format!("{dir}/{name}"))?;
            }
        }
        Ok(chosen.len())
    }

    /// Writes the selection as a newc cpio archive with `/init`, `/dev/console`
    /// and the mount points. Returns the stream, the entry count and the
    /// bytes of file data.
    pub fn write_cpio<W: Write>(&self, out: W, profile: &Profile) -> Result<(W, usize, u64)> {
        let mut dirs: BTreeSet<String> = ["dev", "proc", "sys", "tmp", "run", "root", "etc"]
            .iter()
            .map(|d| (*d).to_owned())
            .collect();
        for p in self.nodes.keys().chain(self.links.keys()) {
            let mut d = p.trim_start_matches('/');
            while let Some(i) = d.rfind('/') {
                d = &d[..i];
                dirs.insert(d.to_owned());
            }
        }
        for (p, n) in &self.nodes {
            if *n == Node::Dir {
                dirs.insert(p.trim_start_matches('/').to_owned());
            }
        }
        for l in self.links.keys() {
            dirs.remove(l.trim_start_matches('/'));
        }

        let mut cpio = Cpio::new(out);
        // BTreeSet order puts a parent before its children.
        for d in &dirs {
            cpio.entry(d, DIR | 0o755, &[], (0, 0))?;
        }
        // The kernel opens it for init's output before devtmpfs is mounted.
        cpio.entry("dev/console", CHAR_DEV | 0o600, &[], (5, 1))?;
        for (l, target) in &self.links {
            cpio.entry(
                l.trim_start_matches('/'),
                LINK | 0o777,
                target.as_bytes(),
                (0, 0),
            )?;
        }
        let mut bytes = 0;
        for (p, n) in &self.nodes {
            if let Node::File(mode) = n {
                let data = self.root.read(p)?;
                bytes += data.len() as u64;
                cpio.entry(
                    p.trim_start_matches('/'),
                    FILE | u32::from(*mode),
                    &data,
                    (0, 0),
                )?;
            }
        }
        cpio.entry(
            "init",
            FILE | 0o755,
            init_script(profile).as_bytes(),
            (0, 0),
        )?;
        cpio.entry(
            "etc/hostname",
            FILE | 0o644,
            format!("{}\n", profile.name).as_bytes(),
            (0, 0),
        )?;
        let count = cpio.count;
        Ok((cpio.finish()?, count, bytes))
    }
}

/// Whether `name` matches `pattern`, where `*` matches any run of
/// characters.
fn wildcard(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for p in middle {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

/// `kernel/net/wireless/cfg80211.ko.xz` -> `cfg80211`, with dashes as
/// underscores, as `modprobe` matches names.
fn module_name(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.split(".ko").next().unwrap_or(base).replace('-', "_")
}

/// The initramfs's `/init`: mounts the kernel's filesystems, runs the
/// profile's lines, prints the ready line and keeps a root shell on the
/// serial console.
pub fn init_script(profile: &Profile) -> String {
    let mut s = String::from(
        "#!/bin/sh
# Written by ramroot.
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
mkdir -p /dev/pts && mount -t devpts devpts /dev/pts
mount -t tmpfs tmp /tmp
mount -t tmpfs run /run
export PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root TERM=vt100
",
    );
    // Writing to a String cannot fail.
    let _ = writeln!(s, "hostname {}", profile.name);
    for line in &profile.init {
        s += line;
        s.push('\n');
    }
    let _ = write!(
        s,
        "echo \"RAMROOT ready: {}, Linux $(uname -r), CPUs $(cat /sys/devices/system/cpu/online)\"
shell=bash
command -v bash >/dev/null || shell=sh
while true; do
  setsid -c $shell -l <>/dev/{} >&0 2>&1
done
",
        profile.name, profile.console
    );
    s
}

#[cfg(test)]
mod tests {
    use super::{Selection, module_name};
    use crate::profile::Profile;
    use crate::tree::mem::MemTree;

    fn profile() -> Profile {
        Profile::parse(
            "name='t'\ndescription=''\nkernel=''\ndtb=''\nconsole='ttyS0'\nbaud=115200\ninit=['modprobe a']",
            "t",
        )
        .unwrap()
    }

    #[test]
    fn wildcards() {
        use super::wildcard;
        assert!(wildcard(
            "*zero-2-w*",
            "brcmfmac43436-sdio.raspberrypi,model-zero-2-w.bin"
        ));
        assert!(wildcard("brcmfmac43436*", "brcmfmac43436-sdio.txt"));
        assert!(wildcard("a*b*c", "aXbYc"));
        assert!(!wildcard("a*b*c", "aXcYb"));
        assert!(!wildcard("ab*ba", "aba"));
        assert!(wildcard("exact", "exact"));
        assert!(!wildcard("exact", "exactly"));
    }

    #[test]
    fn wildcard_files_follow_their_links() {
        let tree = MemTree::default()
            .link("/fw/brcm/x.model-zero-2-w.hcd", "../synaptics/S.hcd")
            .file("/fw/synaptics/S.hcd", b"h")
            .file("/fw/brcm/other.hcd", b"o");
        let mut s = Selection::new(&tree);
        s.add_if_present("/fw/brcm/*zero-2-w*").unwrap();
        assert!(s.nodes.contains_key("/fw/synaptics/S.hcd"));
        assert!(!s.nodes.contains_key("/fw/brcm/other.hcd"));
        s.add_if_present("/fw/brcm/*nothing*").unwrap();
        assert_eq!(s.warnings.len(), 1);
    }

    #[test]
    fn module_names() {
        assert_eq!(
            module_name("kernel/net/wireless/cfg80211.ko.xz"),
            "cfg80211"
        );
        assert_eq!(module_name("updates/dkms/aic8800-fdrv.ko"), "aic8800_fdrv");
    }

    #[test]
    fn modules_bring_their_dependencies_and_indexes() {
        let tree = MemTree::default()
            .link("/lib", "usr/lib")
            .file(
                "/usr/lib/modules/6.1/modules.dep",
                b"kernel/a.ko.xz: kernel/b.ko.xz\nkernel/b.ko.xz: kernel/c.ko.xz\nkernel/c.ko.xz:\nkernel/d.ko.xz:\n",
            )
            .file("/usr/lib/modules/6.1/modules.alias", b"")
            .file("/usr/lib/modules/6.1/kernel/a.ko.xz", b"a")
            .file("/usr/lib/modules/6.1/kernel/b.ko.xz", b"b")
            .file("/usr/lib/modules/6.1/kernel/c.ko.xz", b"c")
            .file("/usr/lib/modules/6.1/kernel/d.ko.xz", b"d");
        let mut s = Selection::new(&tree);
        assert_eq!(s.add_modules("6.1", &["a".to_owned()]).unwrap(), 3);
        assert!(s.nodes.contains_key("/usr/lib/modules/6.1/modules.alias"));
        assert!(!s.nodes.contains_key("/usr/lib/modules/6.1/kernel/d.ko.xz"));
        assert!(s.links.contains_key("/lib"));
    }

    #[test]
    fn archive_has_init_console_and_links() {
        let tree = MemTree::default()
            .link("/usr/bin/sh", "dash")
            .file("/usr/bin/dash", b"#!");
        let mut s = Selection::new(&tree);
        s.add_program("sh", &[]).unwrap();
        let (out, count, bytes) = s.write_cpio(Vec::new(), &profile()).unwrap();
        let text = String::from_utf8_lossy(&out);
        for name in ["usr/bin/sh\0", "usr/bin/dash\0", "dev/console\0", "init\0"] {
            assert!(text.contains(name), "{name} missing");
        }
        assert!(text.contains("modprobe a\n"));
        assert!(text.contains("RAMROOT ready: t"));
        assert!(text.contains("/dev/ttyS0"));
        assert_eq!(bytes, 2);
        assert!(count > 5);
    }
}
