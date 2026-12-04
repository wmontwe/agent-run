//! Inspects a checkout before mount planning: which folders the rules name, where host build state is, and
//! whether anything on the host would act on agent edits by itself.
//!
//! Nothing here changes the checkout, except [`disable_ide_reload`] on the user's yes. Paths in
//! results are relative to the checkout root, joined with `/`; the root itself is the empty string.

mod android;
mod committed;
mod git;
mod ide;
mod location;

pub use android::sdk_dir;
pub use committed::export_committed;
pub use git::{check_config, check_git};
pub use ide::{check_ide, disable_ide_reload};
pub use location::check_location;

use std::fmt;
use std::fs;
use std::os::macos::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The rule folders from the policy, as exact relative paths.
#[derive(Debug, Clone, Default)]
pub struct Rules<'a> {
    pub mask: &'a [String],
    pub read_only: &'a [String],
    pub private: &'a [String],
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inspection {
    /// Folders holding Gradle settings or a Kotlin Toolchain project/module manifest.
    pub settings_roots: Vec<String>,
    /// The host's build state to mask: every `build`, `.gradle`, `.kotlin` and `target` folder,
    /// except the `build` of a build root (see `safety_net`).
    pub host_state: Vec<String>,
    /// The `build` folder of each build root, mounted private whether it exists or
    /// not, so a build failing before its redirection applies can't write the checkout.
    pub safety_net: Vec<String>,
    /// Rule folders that exist, by kind.
    pub mask: Vec<String>,
    pub read_only: Vec<String>,
    pub private: Vec<String>,
    /// Rule folders that don't exist; nothing is mounted or created for them.
    pub absent: Vec<String>,
    /// `.git` files below the root (submodules, worktrees), checked by [`check_git`].
    pub gitfiles: Vec<String>,
    /// Single files containers read but can't change: `local.properties`, whose `sdk.dir` host
    /// tools run the SDK from. A mount over a file is bypassed through another spelling on a
    /// case-insensitive checkout, so it may only hold what isn't secret (see [`android`]).
    pub read_only_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceError(pub String);

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WorkspaceError {}

fn error(message: impl Into<String>) -> WorkspaceError {
    WorkspaceError(message.into())
}

const STATE_NAMES: [&str; 4] = ["build", ".gradle", ".kotlin", "target"];
const BUILD_ROOT_FILES: [&str; 4] = [
    "settings.gradle.kts",
    "settings.gradle",
    "project.yaml",
    "module.yaml",
];

/// Inspects `checkout`, which must be canonical.
/// Agent tools' project configuration (hooks, MCP servers, skills): host agents act on it, so a
/// real folder of these at the root is read-only in containers, whatever the policy lists.
/// A link there isn't (its target is outside the checkout); engram's old links to whole folders
/// are refused by [`check_engram`].
pub const AGENT_CONFIG: [&str; 8] = [
    ".agents", ".air", ".claude", ".codex", ".cursor", ".gemini", ".junie", ".pi",
];

pub fn inspect(checkout: &Path, rules: &Rules) -> Result<Inspection, WorkspaceError> {
    let git = fs::symlink_metadata(checkout.join(".git"))
        .map_err(|_| error("the checkout has no .git folder"))?;
    if !git.is_dir() {
        return Err(error(
            ".git is not a folder (worktrees and submodule checkouts aren't supported)",
        ));
    }

    let mut inspection = Inspection::default();
    if android::check_local_properties(checkout)? {
        inspection
            .read_only_files
            .push("local.properties".to_owned());
    }
    for (kind, folders) in [
        ("mask", rules.mask),
        ("read-only", rules.read_only),
        ("private", rules.private),
    ] {
        for folder in folders {
            match rule_folder(checkout, folder)
                .map_err(|e| error(format!("workspace.{kind} \"{folder}\": {e}")))?
            {
                false => inspection.absent.push(folder.clone()),
                true => match kind {
                    "mask" => inspection.mask.push(folder.clone()),
                    "read-only" => inspection.read_only.push(folder.clone()),
                    _ => inspection.private.push(folder.clone()),
                },
            }
        }
    }
    // Git's metadata holds hooks and configuration host Git runs: read-only whatever the
    // policy lists, as the Git guard assumes (check_git).
    if ![&inspection.mask, &inspection.read_only, &inspection.private]
        .iter()
        .any(|l| l.iter().any(|f| f == ".git"))
    {
        inspection.read_only.push(".git".to_owned());
    }
    for name in AGENT_CONFIG {
        let is_real_folder = fs::symlink_metadata(checkout.join(name)).is_ok_and(|m| m.is_dir());
        let listed = [&inspection.mask, &inspection.read_only, &inspection.private]
            .iter()
            .any(|l| l.iter().any(|f| f == name));
        if is_real_folder && !listed {
            inspection.read_only.push(name.to_owned());
        }
    }

    let skip: Vec<&str> = rules
        .mask
        .iter()
        .chain(rules.read_only)
        .chain(rules.private)
        .map(String::as_str)
        .collect();
    let mut state = Vec::new();
    walk(
        checkout,
        "",
        &skip,
        &mut state,
        &mut inspection.settings_roots,
        &mut inspection.gitfiles,
    )?;
    inspection.settings_roots.sort();
    let protected: Vec<PathBuf> = inspection
        .mask
        .iter()
        .chain(&inspection.read_only)
        .chain(&inspection.private)
        .map(|folder| {
            checkout
                .join(folder)
                .canonicalize()
                .map_err(|e| error(format!("{}: {e}", checkout.join(folder).display())))
        })
        .collect::<Result<_, _>>()?;
    for root in &inspection.settings_roots {
        // The root's build folder as it's spelled, if it exists: one folder, one mount.
        let spelled = state
            .iter()
            .find(|f| f.eq_ignore_ascii_case(&join(root, "build")))
            .cloned();
        let target = spelled.unwrap_or_else(|| join(root, "build"));
        let already_protected = checkout
            .join(&target)
            .canonicalize()
            .is_ok_and(|path| protected.contains(&path));
        if !already_protected {
            inspection.safety_net.push(target);
        }
    }
    state.retain(|folder| {
        !inspection.safety_net.contains(folder)
            && !checkout
                .join(folder)
                .canonicalize()
                .is_ok_and(|path| protected.contains(&path))
    });
    state.sort();
    inspection.host_state = state;
    Ok(inspection)
}

/// Whether a rule's folder exists. It must be a real folder, with no symlink anywhere
/// in its path: a mount would land where a link points.
fn rule_folder(checkout: &Path, folder: &str) -> Result<bool, String> {
    let mut path = checkout.to_path_buf();
    for segment in folder.split('/') {
        path.push(segment);
        match fs::symlink_metadata(&path) {
            Err(_) => return Ok(false),
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("{} is a symlink", relative(checkout, &path)));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(format!("{} is not a folder", relative(checkout, &path)));
            }
            Ok(_) => {}
        }
    }
    Ok(true)
}

/// Collects state folders and settings roots below `relative_dir`, without following
/// symlinks and without entering `.git`, `node_modules`, rule folders or state folders.
fn walk(
    checkout: &Path,
    relative_dir: &str,
    skip: &[&str],
    state: &mut Vec<String>,
    settings_roots: &mut Vec<String>,
    gitfiles: &mut Vec<String>,
) -> Result<(), WorkspaceError> {
    let dir = checkout.join(relative_dir);
    let entries = fs::read_dir(&dir).map_err(|e| error(format!("{}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| error(format!("{}: {e}", dir.display())))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = join(relative_dir, &name);
        let kind = entry
            .file_type()
            .map_err(|e| error(format!("{child}: {e}")))?;
        // Any spelling: on a case-insensitive checkout, host Gradle's `build` is a `BUILD` too.
        let lower = name.to_lowercase();
        if skip.contains(&child.as_str()) {
            continue;
        }
        if STATE_NAMES.contains(&lower.as_str()) {
            if kind.is_symlink() || !kind.is_dir() {
                return Err(error(format!(
                    "{child} must be a folder or absent: build state can't be protected through a link or file"
                )));
            }
            state.push(child);
        } else if name == ".git" && kind.is_file() && !relative_dir.is_empty() {
            gitfiles.push(child);
        } else if BUILD_ROOT_FILES.contains(&lower.as_str())
            && (kind.is_file() || kind.is_symlink())
        {
            if !settings_roots.contains(&relative_dir.to_owned()) {
                settings_roots.push(relative_dir.to_owned());
            }
        } else if kind.is_dir()
            && !matches!(name.as_str(), ".git" | "node_modules")
            && !skip.contains(&child.as_str())
        {
            walk(checkout, &child, skip, state, settings_roots, gitfiles)?;
        }
    }
    Ok(())
}

/// Engram's single-file entries at the checkout root. Host agents act on each (instructions,
/// MCP servers), and a read-only mount can't protect a single file on a case-insensitive
/// checkout, so engram locks them. Its other entries are links inside agent folders, which are
/// read-only in containers as a project's agent configuration ([`AGENT_CONFIG`]).
pub const ENGRAM_ROOT_ENTRIES: [&str; 3] = ["AGENTS.override.md", "CLAUDE.local.md", ".mcp.json"];
/// What only engram's old layout put in a checkout; `engram sync` removes it.
const ENGRAM_OLD_ENTRIES: [&str; 2] = ["AGENTS.local.md", ".memory"];
/// The first line of engram's generated `AGENTS.override.md`.
const ENGRAM_MARKER: &str = "<!-- engram:generated package=";

/// The package a generated `AGENTS.override.md` names, if engram generated it.
fn override_package(path: &Path) -> Option<String> {
    // A link is never engram's override (engram writes a file).
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let rest = text.lines().next()?.strip_prefix(ENGRAM_MARKER)?;
    Some(rest.split(' ').next()?.to_owned())
}

/// Refuses an engram project whose root entries a container could replace: each of
/// [`ENGRAM_ROOT_ENTRIES`] that is engram's (a link into the package, the override with its
/// marker) must carry the immutable flag. Also refuses engram's old layout, entries of another
/// package, and a checkout without any entry of this one. The project's own files are its
/// own. `package` is the project's engram package.
pub fn check_engram(checkout: &Path, package: &Path) -> Result<(), WorkspaceError> {
    let package = fs::canonicalize(package)
        .map_err(|e| error(format!("engram package {}: {e}", package.display())))?;
    let name = package
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let projects = package.parent().unwrap_or(&package);
    // Every problem at once: one `engram sync` fixes them all.
    let mut problems = Vec::new();
    // The old layout: links into the packages, for whole agent folders too.
    for old in ENGRAM_OLD_ENTRIES.into_iter().chain(AGENT_CONFIG) {
        let path = checkout.join(old);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink())
            && fs::canonicalize(&path).is_ok_and(|t| t.starts_with(projects))
        {
            problems.push(format!("{old}: engram's old layout"));
        }
    }
    let mut connected = false;
    for entry in ENGRAM_ROOT_ENTRIES {
        let path = checkout.join(entry);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let owned = if entry == "AGENTS.override.md" {
            match override_package(&path) {
                Some(p) if p == name => true,
                Some(other) => {
                    problems.push(format!("{entry}: generated for the package {other}"));
                    continue;
                }
                None => false,
            }
        } else if meta.file_type().is_symlink() {
            match fs::canonicalize(&path) {
                Ok(target) if target.starts_with(&package) => true,
                Ok(target) if target.starts_with(projects) => {
                    problems.push(format!(
                        "{entry}: links into another package ({})",
                        target.display()
                    ));
                    continue;
                }
                _ => false,
            }
        } else {
            false
        };
        if !owned {
            continue;
        }
        if entry != ".mcp.json" {
            connected = true;
        }
        if meta.st_flags() & UF_IMMUTABLE == 0 {
            problems.push(format!("{entry}: isn't locked"));
        }
    }
    if !connected {
        problems.push("neither CLAUDE.local.md nor AGENTS.override.md is the package's".to_owned());
    }
    if problems.is_empty() {
        return Ok(());
    }
    // engram's own command, from its repository: <repository>/projects/<package>.
    let engram = projects
        .parent()
        .map(|repo| repo.join("engram-core/bin/engram"))
        .unwrap_or_else(|| PathBuf::from("engram"));
    Err(error(format!(
        "{} isn't connected to its engram package {} the way engram connects it:\n  {}\n\
         Let engram add and lock its entries, on this Mac:\n  cd {} && {} sync",
        checkout.display(),
        package.display(),
        problems.join("\n  "),
        checkout.display(),
        engram.display()
    )))
}

const UF_IMMUTABLE: u32 = 0x2;

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn relative(checkout: &Path, path: &Path) -> String {
    path.strip_prefix(checkout)
        .map(PathBuf::from)
        .unwrap_or_default()
        .display()
        .to_string()
}

#[cfg(test)]
mod tests;
