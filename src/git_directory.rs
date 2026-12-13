//! Read Git changes for directory listings.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result};

pub(crate) fn git(root: &Path, args: &[impl AsRef<OsStr>], paths: &[PathBuf]) -> Result<Vec<u8>> {
    git_with_pathspecs(root, args, paths, true)
}

pub(crate) fn command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .args(["--no-pager", "-C"])
        .arg(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    command
}

pub(crate) fn git_with_pathspecs(
    root: &Path,
    args: &[impl AsRef<OsStr>],
    paths: &[PathBuf],
    literal: bool,
) -> Result<Vec<u8>> {
    let mut git = command(root);
    if literal {
        git.arg("--literal-pathspecs");
    }
    let out = git
        .args(args)
        .arg("--")
        .args(paths)
        .output()
        .context("Could not run Git directory command")?;
    anyhow::ensure!(
        out.status.success(),
        "Git directory: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}
