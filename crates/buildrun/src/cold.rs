//! A build container's clean cold start, before its server serves: builds of every project share
//! the Gradle home and the build user's home, so nothing a build left there lasts past it, except
//! downloaded artifacts that still match their checksums. Gone are the hook points every build
//! runs (init scripts, `gradle.properties`), everything derived (the build cache, transforms,
//! compiled scripts, unpacked distributions, provisioned JDKs, daemons' state, dependency
//! metadata) and the build user's home outside the Gradle home. A build machine of its own can
//! run it before every build: `gradle-run-server cold-start`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What stays of the Gradle home: downloaded artifacts, each in a folder named by its SHA-1.
const ARTIFACTS: [&str; 3] = ["caches", "modules-2", "files-2.1"];

/// Cleans `home` and `gradle_home` (inside it or not). Returns what it did, for the log.
pub fn start(home: &Path, gradle_home: &Path) -> Result<String, String> {
    let io = |path: &Path, e: io::Error| format!("cold start: {}: {e}", path.display());
    // The build user's home, but for the Gradle home inside it.
    let keep_in_home = gradle_home
        .strip_prefix(home)
        .ok()
        .and_then(|rest| rest.components().next())
        .map(|first| home.join(first));
    clear(home, |path| Some(path) == keep_in_home.as_deref()).map_err(|e| io(home, e))?;
    // The Gradle home, down to the artifacts.
    let mut folder = gradle_home.to_path_buf();
    for keep in ARTIFACTS {
        fs::create_dir_all(&folder).map_err(|e| io(&folder, e))?;
        let kept = folder.join(keep);
        clear(&folder, |path| path == kept).map_err(|e| io(&folder, e))?;
        folder = kept;
    }
    let removed = verify(&folder)?;
    Ok(format!(
        "cold start: hook points and derived caches removed; {removed} downloaded artifact(s) didn't match their SHA-1 and were removed"
    ))
}

/// Removes everything in `folder` but what `keep` names; links are removed, never followed.
fn clear(folder: &Path, keep: impl Fn(&Path) -> bool) -> io::Result<()> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let path = entry?.path();
        if keep(&path) && fs::symlink_metadata(&path)?.is_dir() {
            continue;
        }
        remove(&path)?;
    }
    Ok(())
}

fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Checks `files-2.1/<group>/<module>/<version>/<sha1>/<file>`: what isn't laid out so, or
/// doesn't match its folder's SHA-1, goes. Returns how many artifacts went.
fn verify(files: &Path) -> Result<usize, String> {
    let io = |path: &Path, e: io::Error| format!("cold start: {}: {e}", path.display());
    let mut artifacts: Vec<PathBuf> = Vec::new();
    let mut removed = 0;
    walk(files, 0, &mut artifacts, &mut removed).map_err(|e| io(files, e))?;
    for chunk in artifacts.chunks(500) {
        let output = Command::new("sha1sum")
            .arg("--")
            .args(chunk)
            .output()
            .map_err(|e| format!("cold start: sha1sum: {e}"))?;
        let sums = String::from_utf8_lossy(&output.stdout);
        let matching: Vec<&Path> = sums
            .lines()
            .filter_map(|line| line.split_once("  "))
            .filter_map(|(sum, path)| {
                let path = Path::new(path);
                let folder = path.parent()?.file_name()?.to_str()?;
                folder.eq_ignore_ascii_case(sum).then_some(path)
            })
            .collect();
        for artifact in chunk {
            if !matching.contains(&artifact.as_path()) {
                let folder = artifact.parent().unwrap_or(artifact);
                if folder.exists() {
                    remove(folder).map_err(|e| io(folder, e))?;
                    removed += 1;
                }
            }
        }
    }
    Ok(removed)
}

/// Collects files at the artifacts' depth; removes links, and files or folders elsewhere.
fn walk(
    folder: &Path,
    depth: usize,
    artifacts: &mut Vec<PathBuf>,
    removed: &mut usize,
) -> io::Result<()> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let path = entry?.path();
        let kind = fs::symlink_metadata(&path)?.file_type();
        match (depth, kind.is_dir(), kind.is_file()) {
            (0..4, true, _) => walk(&path, depth + 1, artifacts, removed)?,
            (4, false, true) => artifacts.push(path),
            _ => {
                remove(&path)?;
                *removed += 1;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn keeps_only_artifacts_that_match_their_sha1() {
        let base = std::env::temp_dir().join(format!("buildrun-cold-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (home, gradle) = (base.join("home"), base.join("home/.gradle"));
        let files = gradle.join("caches/modules-2/files-2.1");
        let good = files.join("g/m/1.0");
        fs::create_dir_all(&good).unwrap();
        fs::write(base.join("artifact"), "artifact").unwrap();
        let sum = String::from_utf8(
            Command::new("sha1sum")
                .arg(base.join("artifact"))
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let sum = sum.split_whitespace().next().unwrap().to_owned();
        write(&good.join(&sum).join("m-1.0.jar"), "artifact");
        // A jar whose content changed since it was downloaded, and one in the wrong place.
        write(
            &files.join("g/m/1.1").join(&sum).join("m-1.1.jar"),
            "planted",
        );
        write(
            &files.join("g/x/2.0/0000000000000000000000000000000000000000/x.jar"),
            "planted",
        );
        write(&files.join("g/stray.jar"), "planted");
        for hook in [
            "init.d/evil.gradle",
            "init.gradle.kts",
            "gradle.properties",
            "caches/build-cache-1/entry",
            "caches/transforms-4/x",
            "caches/modules-2/metadata-2.107/descriptors",
            "wrapper/dists/gradle-9.7.0-bin/x/gradle-9.7.0/lib/gradle.jar",
            "daemon/9.7.0/registry.bin",
            "jdks/jdk-21/bin/java",
        ] {
            write(&gradle.join(hook), "planted");
        }
        write(&home.join(".bashrc"), "planted");
        write(&home.join(".config/tool/hook"), "planted");
        std::os::unix::fs::symlink("/etc", files.join("g/link")).unwrap();

        let report = start(&home, &gradle).unwrap();

        let left: Vec<String> = walkdir(&home);
        let _ = fs::remove_dir_all(&base);
        assert!(report.contains("didn't match"), "{report}");
        assert_eq!(
            left,
            [format!(
                ".gradle/caches/modules-2/files-2.1/g/m/1.0/{sum}/m-1.0.jar"
            )],
            "{report}"
        );
    }

    /// Every file under `root`, relative.
    fn walkdir(root: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(folder) = stack.pop() {
            for entry in fs::read_dir(&folder).unwrap().flatten() {
                let path = entry.path();
                if fs::symlink_metadata(&path).unwrap().is_dir() {
                    stack.push(path);
                } else {
                    found.push(path.strip_prefix(root).unwrap().display().to_string());
                }
            }
        }
        found.sort();
        found
    }
}
