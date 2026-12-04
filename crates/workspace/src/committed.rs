//! A committed-only view, never a copy of the working tree or index.

use crate::{WorkspaceError, error};
use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Exports `folder` from a pinned HEAD into a new directory outside the checkout.
/// The checkout and destination's parent must be canonical, absolute directories.
/// The caller must own the parent and keep it inaccessible to untrusted writers, including
/// during export and cleanup. Existing destinations are never reused or modified.
///
/// Only regular committed files are accepted. Missing committed folders, and repositories
/// without commits ([`UNBORN`]), produce an empty view. No checkout filters are applied; local
/// files and the index are never read.
/// Returns the commit exported. A read-only directory mount must enforce container protection:
/// file permissions alone do not stop the owner changing a file's mode.
pub fn export_committed(
    checkout: &Path,
    folder: &str,
    destination: &Path,
) -> Result<String, WorkspaceError> {
    safe_relative(folder)?;
    if !checkout.is_absolute() || fs::canonicalize(checkout).ok().as_deref() != Some(checkout) {
        return Err(error(format!(
            "{}: committed export requires a canonical checkout",
            checkout.display()
        )));
    }
    let git = checkout.join(".git");
    if !fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir()) {
        return Err(error(format!(
            "{}: committed export requires a real .git directory",
            git.display()
        )));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| error(format!("{}: export needs a parent", destination.display())))?;
    if !destination.is_absolute()
        || destination.file_name().is_none()
        || fs::canonicalize(parent).ok().as_deref() != Some(parent)
        || parent.starts_with(checkout)
        || destination.components().any(|c| {
            matches!(
                c,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        })
    {
        return Err(error(format!(
            "{}: export needs a canonical parent outside {}; use a fresh launcher-owned folder",
            destination.display(),
            checkout.display()
        )));
    }

    let (commit, entries) = match head_commit(checkout)? {
        Some(commit) => {
            let listing = git_bytes(
                checkout,
                &["ls-tree", "-r", "-z", "--full-tree", &commit, "--", folder],
            )?;
            // Validate every entry before creating anything. ls-tree -z leaves names unquoted.
            let entries = entries(&listing, folder)?;
            (commit, entries)
        }
        None => (UNBORN.to_owned(), Vec::new()),
    };
    make_dir(destination)?;
    let mut directories = BTreeSet::new();
    let result = materialize(checkout, destination, &entries, &mut directories);
    if let Err(failure) = result {
        // Only directories we created under this new, private root can be present.
        for path in std::iter::once(destination.to_path_buf()).chain(directories) {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        }
        if let Err(cleanup) = fs::remove_dir_all(destination) {
            return Err(error(format!(
                "{failure}; couldn't remove partial export {}: {cleanup}",
                destination.display()
            )));
        }
        return Err(failure);
    }
    Ok(commit)
}

/// The commit an export of a repository without commits reports: Git's null object ID, never a
/// real commit, so the first commit changes it.
const UNBORN: &str = "0000000000000000000000000000000000000000";

/// HEAD's commit, or `None` while HEAD's branch has no commit yet (a fresh `git init`):
/// nothing is committed. Any other failure, such as a HEAD naming a missing object, is an error.
fn head_commit(checkout: &Path) -> Result<Option<String>, WorkspaceError> {
    let failure = match git_bytes(checkout, &["rev-parse", "--verify", "HEAD^{commit}"]) {
        Ok(head) => {
            let commit = String::from_utf8_lossy(&head).trim().to_owned();
            if !object_id(&commit) {
                return Err(error("git returned an invalid HEAD commit ID"));
            }
            return Ok(Some(commit));
        }
        Err(failure) => failure,
    };
    let Ok(branch) = git_bytes(checkout, &["symbolic-ref", "-q", "HEAD"]) else {
        return Err(failure);
    };
    let branch = String::from_utf8_lossy(&branch).trim().to_owned();
    let unborn = branch.starts_with("refs/heads/")
        && git_bytes(checkout, &["show-ref", "--verify", "-q", &branch]).is_err();
    if unborn { Ok(None) } else { Err(failure) }
}

struct Entry {
    relative: PathBuf,
    object: String,
    executable: bool,
}

fn entries(listing: &[u8], folder: &str) -> Result<Vec<Entry>, WorkspaceError> {
    let mut entries = Vec::new();
    let prefix = format!("{folder}/");
    for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let record = std::str::from_utf8(record)
            .map_err(|_| error(format!("{folder}: committed names must be UTF-8")))?;
        let (header, name) = record
            .split_once('\t')
            .ok_or_else(|| error("git returned an invalid tree entry"))?;
        safe_relative(name)?;
        let relative = name
            .strip_prefix(&prefix)
            .ok_or_else(|| error(format!("{name}: committed export requires a folder")))?;
        let fields: Vec<_> = header.split_whitespace().collect();
        if fields.len() != 3
            || !matches!(fields[0], "100644" | "100755")
            || fields[1] != "blob"
            || !object_id(fields[2])
        {
            return Err(error(format!(
                "{name}: committed export accepts regular files only, not symlinks or submodules"
            )));
        }
        entries.push(Entry {
            relative: PathBuf::from(relative),
            object: fields[2].to_owned(),
            executable: fields[0] == "100755",
        });
    }
    Ok(entries)
}

fn safe_relative(path: &str) -> Result<(), WorkspaceError> {
    if path.is_empty()
        || path
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':' | ','))
        || path
            .split('/')
            .any(|c| c.is_empty() || matches!(c, "." | "..") || c.eq_ignore_ascii_case(".git"))
    {
        return Err(error(format!(
            "{path:?}: committed export needs safe relative paths without .git, traversal or mount-argument characters"
        )));
    }
    Ok(())
}

fn object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|c| c.is_ascii_hexdigit())
}

fn make_dir(path: &Path) -> Result<(), WorkspaceError> {
    DirBuilder::new().mode(0o700).create(path).map_err(|e| {
        error(format!(
            "{}: can't create committed export: {e}",
            path.display()
        ))
    })
}

fn materialize(
    checkout: &Path,
    destination: &Path,
    entries: &[Entry],
    directories: &mut BTreeSet<PathBuf>,
) -> Result<(), WorkspaceError> {
    for entry in entries {
        let target = destination.join(&entry.relative);
        let mut parents: Vec<_> = target
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .take_while(|p| *p != destination)
            .collect();
        parents.reverse();
        for parent in parents {
            if !directories.contains(parent) {
                // Do not merge distinct committed directory names on a case-insensitive FS.
                make_dir(parent)?;
                directories.insert(parent.to_path_buf());
            }
        }
        let bytes = git_bytes(checkout, &["cat-file", "blob", &entry.object])?;
        let mode = if entry.executable { 0o555 } else { 0o444 };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&target)
            .map_err(|e| {
                error(format!(
                    "{}: can't create committed file: {e}",
                    target.display()
                ))
            })?;
        file.write_all(&bytes)
            .and_then(|()| file.set_permissions(fs::Permissions::from_mode(mode)))
            .map_err(|e| {
                error(format!(
                    "{}: can't write committed file: {e}",
                    target.display()
                ))
            })?;
    }
    for directory in directories
        .iter()
        .rev()
        .map(PathBuf::as_path)
        .chain([destination])
    {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o555)).map_err(|e| {
            error(format!(
                "{}: can't protect committed export: {e}",
                directory.display()
            ))
        })?;
    }
    Ok(())
}

fn git_bytes(checkout: &Path, args: &[&str]) -> Result<Vec<u8>, WorkspaceError> {
    let mut command = Command::new("git");
    // Ignore inherited repository/index/object overrides and command-scope configuration.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let output = command
        .args(["--no-pager", "--no-replace-objects", "--literal-pathspecs"])
        .arg("--git-dir")
        .arg(checkout.join(".git"))
        .arg("--work-tree")
        .arg(checkout)
        .args(["-c", "protocol.allow=never"])
        .args(args)
        .current_dir(checkout)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .output()
        .map_err(|e| {
            error(format!(
                "{}: git {}: {e}",
                checkout.display(),
                args.join(" ")
            ))
        })?;
    if !output.status.success() {
        return Err(error(format!(
            "{}: git {}: {}",
            checkout.display(),
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}
