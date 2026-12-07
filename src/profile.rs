//! Board profiles: what to take from a board's image and how `/init`
//! brings the board up.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{fs, path::Path};

/// The built-in profiles, by name, from `profiles/`.
pub const BUILT_IN: &[(&str, &str)] = &[
    (
        "orangepi-zero2w",
        include_str!("../profiles/orangepi-zero2w.toml"),
    ),
    ("radxa-zero3", include_str!("../profiles/radxa-zero3.toml")),
    ("rpi-zero2w", include_str!("../profiles/rpi-zero2w.toml")),
];

/// Programs every initramfs carries, looked up in `/usr/bin` and
/// `/usr/sbin`; a profile adds its own. A missing one is a warning.
pub const BASE_BINARIES: &[&str] = &[
    // Shell and everyday tools.
    "bash",
    "dash",
    "sh",
    "ls",
    "cat",
    "cp",
    "mv",
    "rm",
    "mkdir",
    "rmdir",
    "ln",
    "ps",
    "grep",
    "sed",
    "mawk",
    "awk",
    "head",
    "tail",
    "sleep",
    "mount",
    "umount",
    "dmesg",
    "cut",
    "tr",
    "wc",
    "find",
    "xargs",
    "env",
    "uname",
    "date",
    "free",
    "stty",
    "setsid",
    "chroot",
    "dd",
    "hexdump",
    "od",
    "md5sum",
    "sha256sum",
    "tee",
    "kill",
    "true",
    "false",
    "test",
    "which",
    "timeout",
    "sort",
    "uniq",
    "stat",
    "touch",
    "chmod",
    "readlink",
    "realpath",
    "basename",
    "dirname",
    "printf",
    "echo",
    "less",
    "pidof",
    "pgrep",
    "top",
    "cmp",
    "diff",
    "hostname",
    "sync",
    // Modules.
    "kmod",
    "modprobe",
    "insmod",
    "lsmod",
    "rmmod",
    "modinfo",
    // Networking and Wi-Fi.
    "ip",
    "iw",
    "ping",
    "ss",
    "ethtool",
    "wpa_supplicant",
    "wpa_cli",
    "rfkill",
    // Bluetooth.
    "hciattach",
    "hciconfig",
    "hcitool",
    "btmgmt",
    "btmon",
];

/// Files every initramfs carries when the image has them.
pub const BASE_FILES: &[&str] = &[
    "/usr/lib/firmware/regulatory.db",
    "/usr/lib/firmware/regulatory.db.p7s",
    "/etc/wpa_supplicant",
    "/etc/modprobe.d",
    "/etc/nsswitch.conf",
    "/etc/passwd",
    "/etc/group",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/ld.so.cache",
];

/// A board profile, as TOML. `ramroot --print-profile <board>` shows a
/// built-in one to start from.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Profile {
    pub name: String,
    pub description: String,
    /// Picks the kernel when the image has several: the directory under
    /// `/usr/lib/modules` whose name ends with this. Empty: the only one.
    #[serde(default)]
    pub kernel_suffix: String,
    /// The kernel, an arm64 `Image`, plain or gzipped. A path in the root
    /// filesystem or, with `boot:`, in the first FAT partition. `{version}`
    /// is the kernel's version.
    pub kernel: String,
    /// The board's device tree, a path as for `kernel`.
    pub dtb: String,
    /// The serial console's device, without `/dev/`.
    pub console: String,
    pub baud: u32,
    /// The kernel command line, written to `cmdline.txt`.
    #[serde(default = "default_cmdline")]
    pub cmdline: String,
    /// Where `DT_NEEDED` libraries are looked up, in order.
    #[serde(default = "default_lib_dirs")]
    pub lib_dirs: Vec<String>,
    /// Programs on top of the base list.
    #[serde(default)]
    pub binaries: Vec<String>,
    /// Kernel modules, by name; what they depend on comes along.
    #[serde(default)]
    pub modules: Vec<String>,
    /// Files and directories from the root filesystem, such as firmware.
    #[serde(default)]
    pub files: Vec<String>,
    /// Shell lines `/init` runs once the filesystems are up, before it
    /// prints the ready line: loading drivers, say.
    #[serde(default)]
    pub init: Vec<String>,
    /// Files copied into the output as they are, for a loader that wants
    /// them (the Pi's `rpiboot` wants the GPU firmware).
    #[serde(default)]
    pub copy: Vec<CopyFile>,
    /// Text files written into the output, after placeholders.
    #[serde(default)]
    pub write: Vec<WriteFile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyFile {
    /// A path as for `kernel`.
    pub from: String,
    /// The name in the output folder.
    pub to: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteFile {
    pub to: String,
    pub text: String,
}

fn default_cmdline() -> String {
    "console={console},{baud} rdinit=/init loglevel=7".to_owned()
}

fn default_lib_dirs() -> Vec<String> {
    vec![
        "/usr/lib/aarch64-linux-gnu".to_owned(),
        "/usr/lib".to_owned(),
    ]
}

impl Profile {
    pub fn parse(text: &str, origin: &str) -> Result<Self> {
        let p: Self = toml::from_str(text).with_context(|| format!("{origin}: bad profile"))?;
        if p.console.is_empty() || p.console.contains('/') {
            bail!("{origin}: console is a device name such as ttyS0");
        }
        Ok(p)
    }

    pub fn built_in(name: &str) -> Result<Self> {
        let (_, text) = BUILT_IN.iter().find(|(n, _)| *n == name).with_context(|| {
            let names: Vec<_> = BUILT_IN.iter().map(|(n, _)| *n).collect();
            format!("no board {name}; built in: {}", names.join(", "))
        })?;
        Self::parse(text, name)
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text, &path.display().to_string())
    }

    /// `text` with `{version}`, `{console}`, `{baud}`, `{cmdline}` and
    /// `{name}` filled in.
    pub fn expand(&self, text: &str, version: &str) -> String {
        let cmdline = self.cmdline.replace("{console}", &self.console);
        text.replace("{cmdline}", &cmdline)
            .replace("{version}", version)
            .replace("{console}", &self.console)
            .replace("{baud}", &self.baud.to_string())
            .replace("{name}", &self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::{BUILT_IN, Profile};

    #[test]
    fn built_in_profiles_parse_and_are_named_for_their_key() {
        for (name, _) in BUILT_IN {
            let p = Profile::built_in(name).unwrap();
            assert_eq!(p.name, *name);
            assert!(!p.modules.is_empty(), "{name}: no modules");
        }
    }

    #[test]
    fn unknown_keys_are_errors() {
        let text =
            "name='x'\ndescription=''\nkernel=''\ndtb=''\nconsole='ttyS0'\nbaud=1\nmodule=[]";
        assert!(Profile::parse(text, "t").is_err());
    }

    #[test]
    fn placeholders() {
        let text = "name='b'\ndescription=''\nkernel='/boot/vmlinuz-{version}'\ndtb=''\nconsole='ttyS2'\nbaud=1500000";
        let p = Profile::parse(text, "t").unwrap();
        assert_eq!(p.expand(&p.kernel, "6.1"), "/boot/vmlinuz-6.1");
        assert_eq!(
            p.expand("{cmdline}", "6.1"),
            "console=ttyS2,1500000 rdinit=/init loglevel=7"
        );
    }
}
