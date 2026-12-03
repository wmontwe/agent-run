//! Host-owned committed views live as long as their pod, never in the writable checkout.

use crate::{PodError, io};
use mountplan::{Kind, Mount, Plan};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Prepared {
    pub plan: Plan,
    root: Option<PathBuf>,
}

impl Prepared {
    pub fn new(plan: Plan, folders: &[String], state: &Path, id: &str) -> Result<Self, PodError> {
        // Like ordinary masks, rules for absent host folders do not create mount targets.
        let folders: Vec<_> = folders
            .iter()
            .filter(|folder| {
                plan.mounts
                    .iter()
                    .any(|m| m.relative.as_str() == folder.as_str())
            })
            .collect();
        let mut prepared = Self { plan, root: None };
        if folders.is_empty() {
            return Ok(prepared);
        }
        fs::create_dir_all(state).map_err(|e| io(state, e))?;
        let state = fs::canonicalize(state).map_err(|e| io(state, e))?;
        let base = root(&state, id)?;
        match DirBuilder::new().mode(0o700).create(&base) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&base).is_ok_and(|m| m.is_dir()) {
                    return Err(PodError::Io(format!(
                        "{}: committed-view state is not a real directory",
                        base.display()
                    )));
                }
            }
            Err(e) => return Err(io(&base, e)),
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = loop {
            let candidate = base.join(format!(
                "{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match DirBuilder::new().mode(0o700).create(&candidate) {
                Ok(()) => break candidate,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io(&candidate, e)),
            }
        };
        prepared.root = Some(directory.clone());
        let mut revision = None;
        for (index, folder) in folders.iter().enumerate() {
            prepared
                .plan
                .export_committed(folder, &directory.join(index.to_string()))
                .map_err(|e| PodError::Io(e.to_string()))?;
            let mount = prepared
                .plan
                .mounts
                .iter()
                .find(|m| m.relative.as_str() == folder.as_str())
                .expect("exported mask");
            let Kind::Committed { commit, .. } = &mount.kind else {
                unreachable!()
            };
            if revision.as_ref().is_some_and(|previous| previous != commit) {
                return Err(PodError::Io(
                    "HEAD changed while exporting committed masks; retry with a stable checkout"
                        .into(),
                ));
            }
            revision = Some(commit.clone());
        }
        Ok(prepared)
    }

    pub fn retain(mut self) {
        self.root = None;
    }

    pub fn discard(mut self) -> Result<(), PodError> {
        if let Some(path) = &self.root {
            remove_tree(path)?;
            if let Some(parent) = path.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
        self.root = None;
        Ok(())
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if let Some(path) = &self.root {
            let _ = remove_tree(path);
            if let Some(parent) = path.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
    }
}

pub(super) fn same_mount(a: &Mount, b: &Mount) -> bool {
    a.relative == b.relative
        && match (&a.kind, &b.kind) {
            (Kind::Committed { commit: a, .. }, Kind::Committed { commit: b, .. }) => a == b,
            _ => a.kind == b.kind,
        }
}

pub(super) fn same_revisions(a: &Plan, b: &Plan) -> bool {
    let revisions = |plan: &Plan| {
        plan.mounts
            .iter()
            .filter_map(|m| match &m.kind {
                Kind::Committed { commit, .. } => Some((m.relative.clone(), commit.clone())),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    revisions(a) == revisions(b)
}

fn root(state: &Path, id: &str) -> Result<PathBuf, PodError> {
    if id.is_empty() || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
        return Err(PodError::Io(format!(
            "{id:?}: invalid committed-view project identity"
        )));
    }
    Ok(state.join(format!("{id}.committed")))
}

pub(super) fn remove(state: &Path, id: &str) -> Result<(), PodError> {
    remove_tree(&root(state, id)?)
}

fn remove_tree(path: &Path) -> Result<(), PodError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io(path, e)),
    };
    if !metadata.is_dir() {
        return fs::remove_file(path).map_err(|e| io(path, e));
    }
    // Exports are read-only; only these launcher-owned directories are made writable.
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| io(path, e))?;
    for entry in fs::read_dir(path).map_err(|e| io(path, e))? {
        let entry = entry.map_err(|e| io(path, e))?;
        remove_tree(&entry.path())?;
    }
    fs::remove_dir(path).map_err(|e| io(path, e))
}
