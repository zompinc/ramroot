//! Stamps the tool's version from git before the crate compiles: the analog
//! of the `MSBuild` target that `Nerdbank.GitVersioning` runs before a .NET
//! build, reading `version.json`. `env!("RAMROOT_VERSION")` reads it.

use std::process::Command;

use nerdbank_gitversioning::{GitContext, GitEngine, VersionOracle};

fn main() {
    let version = nbgv_version().unwrap_or_else(|reason| {
        // Not worth failing a build over, but worth saying why it looks odd.
        // `cargo install --git` builds from a shallow checkout, for one.
        println!("cargo:warning=falling back to git describe: {reason}");
        git(&["describe", "--tags", "--always", "--dirty"])
            .unwrap_or_else(|| "0.0.0-unknown".to_owned())
    });
    println!("cargo:rustc-env=RAMROOT_VERSION={version}");

    println!("cargo:rerun-if-changed=version.json");
    // Rerun on a commit or checkout. In a worktree `.git` is a file, so ask
    // git where HEAD, its log and the index are rather than naming `.git/HEAD`.
    for path in ["HEAD", "logs/HEAD", "index"] {
        if let Some(p) = git(&["rev-parse", "--git-path", path]) {
            println!("cargo:rerun-if-changed={p}");
        }
    }
}

/// The version Nerdbank.GitVersioning calculates from `version.json` and the
/// number of commits since it last changed.
fn nbgv_version() -> Result<String, String> {
    let context = GitContext::create(".", None, GitEngine::ReadOnly)
        .map_err(|e| format!("opening the repository: {e}"))?;
    let oracle =
        VersionOracle::new(&context, None).map_err(|e| format!("calculating the version: {e}"))?;
    Ok(oracle.assembly_informational_version())
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
