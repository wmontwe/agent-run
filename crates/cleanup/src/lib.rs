//! What `agent cleanup` removes, decided from what exists: the namespace's volumes, the
//! recorded checkouts, the running pods and pending engram saves. A project's volumes name only
//! its ID, so a project is gone only when its record names a checkout that no longer exists;
//! one without a record is unknown, and removed only when the user names it. No Podman calls
//! here: the launcher lists and removes.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// What exists, as the launcher found it.
pub struct Inventory<'a> {
    /// The namespace's project volumes: name and project ID.
    pub volumes: &'a [(String, String)],
    /// The recorded projects: ID and checkout.
    pub records: &'a [(String, PathBuf)],
    /// Projects whose pod exists.
    pub running: &'a BTreeSet<String>,
    /// Projects with engram save requests not yet committed.
    pub pending: &'a BTreeSet<String>,
    /// Volume sizes in bytes, where Podman reported them.
    pub sizes: &'a BTreeMap<String, u64>,
}

/// A project cleanup may remove: its volumes and its state files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    /// The recorded checkout, which no longer exists; none for an unknown project.
    pub checkout: Option<PathBuf>,
    pub volumes: Vec<String>,
    /// The volumes' size, if Podman reported any of them.
    pub size: Option<u64>,
}

/// A project kept although it would be removed, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub id: String,
    pub why: &'static str,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// Recorded projects whose checkout is gone: removed after confirmation.
    pub gone: Vec<Project>,
    /// Projects with volumes but no record (from before records): removed only when named.
    pub unknown: Vec<Project>,
    pub kept: Vec<Kept>,
}

/// Sorts every project in the inventory; `exists` says whether a checkout still exists.
pub fn find(inventory: &Inventory, exists: impl Fn(&Path) -> bool) -> Found {
    let records: BTreeMap<&str, &PathBuf> = inventory
        .records
        .iter()
        .map(|(id, checkout)| (id.as_str(), checkout))
        .collect();
    let ids: BTreeSet<&str> = records
        .keys()
        .copied()
        .chain(inventory.volumes.iter().map(|(_, id)| id.as_str()))
        .collect();
    let mut found = Found::default();
    for id in ids {
        let checkout = records.get(id).copied();
        if checkout.is_some_and(|c| exists(c)) {
            continue;
        }
        if inventory.running.contains(id) {
            found.kept.push(Kept {
                id: id.to_owned(),
                why: "its pod runs",
            });
            continue;
        }
        if inventory.pending.contains(id) {
            found.kept.push(Kept {
                id: id.to_owned(),
                why: "it has engram saves that aren't committed",
            });
            continue;
        }
        let volumes: Vec<String> = inventory
            .volumes
            .iter()
            .filter(|(_, owner)| owner == id)
            .map(|(name, _)| name.clone())
            .collect();
        let sizes: Vec<u64> = volumes
            .iter()
            .filter_map(|v| inventory.sizes.get(v).copied())
            .collect();
        let project = Project {
            id: id.to_owned(),
            checkout: checkout.cloned(),
            size: (!sizes.is_empty()).then(|| sizes.iter().sum()),
            volumes,
        };
        if project.checkout.is_some() {
            found.gone.push(project);
        } else {
            found.unknown.push(project);
        }
    }
    found
}

/// Volume and image sizes from `podman system df --verbose --format json`: by volume name and
/// by image ID. Missing or unexpected fields leave sizes out rather than fail.
pub fn sizes(json: &str) -> (BTreeMap<String, u64>, BTreeMap<String, u64>) {
    let report: Value = serde_json::from_str(json).unwrap_or(Value::Null);
    let entries = |list: &str, key: &str| -> BTreeMap<String, u64> {
        report[list]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| Some((entry[key].as_str()?.to_owned(), entry["Size"].as_u64()?)))
            .collect()
    };
    (
        entries("Volumes", "VolumeName"),
        entries("Images", "ImageID"),
    )
}

/// A size as people read it: `512 B`, `3.4 MB`, `1.2 GB` (powers of 1000, as Podman shows them).
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// One line for a project in the list.
pub fn describe(project: &Project) -> String {
    let size = project
        .size
        .map(human)
        .unwrap_or_else(|| "size unknown".into());
    let volumes = match project.volumes.len() {
        0 => "no volumes".to_owned(),
        1 => "1 volume".to_owned(),
        n => format!("{n} volumes"),
    };
    match &project.checkout {
        Some(checkout) => format!(
            "{} (was {}): {volumes}, {size}",
            project.id,
            checkout.display()
        ),
        None => format!("{}: {volumes}, {size}", project.id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volumes(id: &str) -> Vec<(String, String)> {
        ["state", "gradle"]
            .map(|s| (format!("agent-run-{id}-{s}"), id.to_owned()))
            .into()
    }

    #[test]
    fn only_recorded_projects_whose_checkout_is_gone_are_removed() {
        let mut all = volumes("live-11111111");
        all.extend(volumes("gone-22222222"));
        all.extend(volumes("old-33333333"));
        all.extend(volumes("busy-44444444"));
        all.extend(volumes("saving-55555555"));
        let records = [
            ("live-11111111", "/work/live"),
            ("gone-22222222", "/work/gone"),
            ("busy-44444444", "/work/busy"),
            ("saving-55555555", "/work/saving"),
            ("empty-66666666", "/work/empty"),
        ]
        .map(|(id, c)| (id.to_owned(), PathBuf::from(c)));
        let running = BTreeSet::from(["busy-44444444".to_owned()]);
        let pending = BTreeSet::from(["saving-55555555".to_owned()]);
        let sizes = BTreeMap::from([
            ("agent-run-gone-22222222-state".to_owned(), 1_000),
            ("agent-run-gone-22222222-gradle".to_owned(), 2_500),
        ]);
        let found = find(
            &Inventory {
                volumes: &all,
                records: &records,
                running: &running,
                pending: &pending,
                sizes: &sizes,
            },
            |checkout| checkout == Path::new("/work/live"),
        );
        let ids = |list: &[Project]| list.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&found.gone), ["empty-66666666", "gone-22222222"]);
        assert_eq!(ids(&found.unknown), ["old-33333333"]);
        assert_eq!(
            found.kept.iter().map(|k| k.id.as_str()).collect::<Vec<_>>(),
            ["busy-44444444", "saving-55555555"]
        );
        let gone = &found.gone[1];
        assert_eq!(gone.size, Some(3_500));
        assert_eq!(gone.volumes.len(), 2);
        assert_eq!(
            describe(gone),
            "gone-22222222 (was /work/gone): 2 volumes, 3.5 kB"
        );
        assert_eq!(
            describe(&found.gone[0]),
            "empty-66666666 (was /work/empty): no volumes, size unknown"
        );
        assert_eq!(
            describe(&found.unknown[0]),
            "old-33333333: 2 volumes, size unknown"
        );
    }

    #[test]
    fn sizes_come_from_podmans_report_and_tolerate_its_absence() {
        let (volumes, images) = sizes(
            r#"{"Images":[{"ImageID":"abc","Size":42}],
                "Volumes":[{"VolumeName":"v1","Size":7},{"VolumeName":"v2"}]}"#,
        );
        assert_eq!(volumes, BTreeMap::from([("v1".to_owned(), 7)]));
        assert_eq!(images, BTreeMap::from([("abc".to_owned(), 42)]));
        assert_eq!(sizes("not json"), (BTreeMap::new(), BTreeMap::new()));
    }

    #[test]
    fn sizes_read_like_podmans() {
        assert_eq!(human(512), "512 B");
        assert_eq!(human(3_400_000), "3.4 MB");
        assert_eq!(human(1_234_000_000), "1.2 GB");
    }
}
