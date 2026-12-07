//! A read-only view of a filesystem in the image, and symlink resolution
//! over it.

use anyhow::{Result, bail};
use std::collections::BTreeMap;

/// What a filesystem holds at a path, without following a final symlink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Dir,
    /// A regular file, with its permission bits.
    File(u16),
    /// A symlink, with its target as stored.
    Link(String),
}

/// A filesystem read in place. The ext4 root and the FAT boot partition
/// both implement it; an interface in .NET terms.
pub trait Tree {
    /// What is at `path`, or `None` when nothing is.
    fn node(&self, path: &str) -> Option<Node>;
    /// A regular file's contents.
    fn read(&self, path: &str) -> Result<Vec<u8>>;
    /// The names in a directory, without `.` and `..`.
    fn list(&self, path: &str) -> Result<Vec<String>>;

    fn exists(&self, path: &str) -> bool {
        self.node(path).is_some()
    }
}

/// Resolves every symlink along `path`, component by component, and adds
/// each one met to `links`. Returns the path with no links left in it.
///
/// A link can point at another link and anywhere along a path (Debian's
/// `/etc/alternatives`, the usr merge), so this walks rather than following
/// only the final component.
pub fn resolve(
    tree: &dyn Tree,
    path: &str,
    links: &mut BTreeMap<String, String>,
) -> Result<String> {
    let mut path = path.to_owned();
    for _ in 0..40 {
        match resolve_once(tree, &path, links) {
            Step::Done(p) => return Ok(p),
            Step::Again(p) => path = p,
        }
    }
    bail!("{path}: too many symlinks")
}

enum Step {
    Done(String),
    Again(String),
}

/// Walks `path` up to its first symlink and returns the path with that
/// link replaced by its target.
fn resolve_once(tree: &dyn Tree, path: &str, links: &mut BTreeMap<String, String>) -> Step {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let mut cur = String::new();
    for (i, part) in parts.iter().enumerate() {
        if *part == ".." {
            cur.truncate(cur.rfind('/').unwrap_or(0));
            continue;
        }
        let next = format!("{cur}/{part}");
        if let Some(Node::Link(target)) = tree.node(&next) {
            links.insert(next, target.clone());
            let base = if target.starts_with('/') {
                target
            } else {
                format!("{cur}/{target}")
            };
            let rest = parts[i + 1..].join("/");
            return Step::Again(if rest.is_empty() {
                base
            } else {
                format!("{base}/{rest}")
            });
        }
        cur = next;
    }
    Step::Done(if cur.is_empty() { "/".into() } else { cur })
}

#[cfg(test)]
pub mod mem {
    //! An in-memory tree for tests.

    use super::{Node, Tree};
    use anyhow::{Context, Result};
    use std::collections::BTreeMap;

    #[derive(Default)]
    pub struct MemTree {
        nodes: BTreeMap<String, (Node, Vec<u8>)>,
    }

    impl MemTree {
        fn parents(&mut self, path: &str) {
            let mut p = path;
            while let Some(i) = p.rfind('/') {
                p = &p[..i];
                if !p.is_empty() {
                    self.nodes
                        .entry(p.to_owned())
                        .or_insert((Node::Dir, Vec::new()));
                }
            }
        }

        pub fn file(mut self, path: &str, data: &[u8]) -> Self {
            self.parents(path);
            self.nodes
                .insert(path.to_owned(), (Node::File(0o644), data.to_vec()));
            self
        }

        pub fn link(mut self, path: &str, target: &str) -> Self {
            self.parents(path);
            self.nodes
                .insert(path.to_owned(), (Node::Link(target.to_owned()), Vec::new()));
            self
        }
    }

    impl Tree for MemTree {
        fn node(&self, path: &str) -> Option<Node> {
            if path == "/" {
                return Some(Node::Dir);
            }
            self.nodes.get(path).map(|(n, _)| n.clone())
        }

        fn read(&self, path: &str) -> Result<Vec<u8>> {
            Ok(self.nodes.get(path).context("missing")?.1.clone())
        }

        fn list(&self, path: &str) -> Result<Vec<String>> {
            let prefix = format!("{}/", path.trim_end_matches('/'));
            Ok(self
                .nodes
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .filter(|rest| !rest.contains('/'))
                .map(str::to_owned)
                .collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{mem::MemTree, resolve};
    use std::collections::BTreeMap;

    #[test]
    fn follows_links_along_the_path_and_through_chains() {
        // Debian's regulatory.db: firmware -> /etc/alternatives -> the file,
        // under a usr-merged /lib.
        let tree = MemTree::default()
            .link("/lib", "usr/lib")
            .link(
                "/usr/lib/firmware/regulatory.db",
                "/etc/alternatives/regulatory.db",
            )
            .link(
                "/etc/alternatives/regulatory.db",
                "/lib/firmware/regulatory.db-debian",
            )
            .file("/usr/lib/firmware/regulatory.db-debian", b"db");
        let mut links = BTreeMap::new();
        let real = resolve(&tree, "/lib/firmware/regulatory.db", &mut links).unwrap();
        assert_eq!(real, "/usr/lib/firmware/regulatory.db-debian");
        assert_eq!(
            links.keys().collect::<Vec<_>>(),
            [
                "/etc/alternatives/regulatory.db",
                "/lib",
                "/usr/lib/firmware/regulatory.db"
            ]
        );
    }

    #[test]
    fn relative_targets_and_dot_dot() {
        let tree = MemTree::default()
            .link("/usr/bin/awk", "../../etc/alternatives/awk")
            .link("/etc/alternatives/awk", "/usr/bin/mawk")
            .file("/usr/bin/mawk", b"");
        let mut links = BTreeMap::new();
        assert_eq!(
            resolve(&tree, "/usr/bin/awk", &mut links).unwrap(),
            "/usr/bin/mawk"
        );
    }

    #[test]
    fn a_link_loop_is_an_error() {
        let tree = MemTree::default().link("/a", "/b").link("/b", "/a");
        assert!(resolve(&tree, "/a", &mut BTreeMap::new()).is_err());
    }
}
