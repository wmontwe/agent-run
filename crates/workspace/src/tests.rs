use super::*;
use std::os::unix::fs::symlink;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

/// A fresh folder under the system's temp folder, canonical like a real checkout.
fn scratch() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "workspace-test-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(dir).unwrap()
}

fn checkout() -> PathBuf {
    let root = scratch().join("checkout");
    for dir in [
        ".git",
        "app/src",
        "build",
        ".gradle",
        "app/build",
        "build-logic/build",
        "build-logic/.kotlin",
        "lib/nested/build",
        "gradle/wrapper",
        ".signing",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("settings.gradle.kts"), "").unwrap();
    fs::write(root.join("build-logic/settings.gradle.kts"), "").unwrap();
    root
}

fn rules<'a>(mask: &'a [String], read_only: &'a [String], private: &'a [String]) -> Rules<'a> {
    Rules {
        mask,
        read_only,
        private,
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| (*s).to_owned()).collect()
}

fn lock(path: &Path) {
    assert!(
        Command::new("chflags")
            .args(["-h", "uchg"])
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}

/// Locked links block removing their folder; unlock them first.
fn unlock_all(dir: &Path) {
    let _ = Command::new("chflags")
        .args(["-R", "-h", "nouchg"])
        .arg(dir)
        .status();
}

/// Git writes below are confined to disposable repositories, never the source checkout.
fn committed_git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = fixture_git()
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=Export test",
            "-c",
            "user.email=export@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn committed_checkout() -> PathBuf {
    let root = git_checkout();
    fs::create_dir_all(root.join(".idea/nested")).unwrap();
    fs::write(root.join(".idea/shared.xml"), b"committed\r\n\0").unwrap();
    fs::write(root.join(".idea/deleted.xml"), "keep this").unwrap();
    fs::write(root.join(".idea/nested/space name.xml"), "nested").unwrap();
    fs::write(root.join(".idea/tool"), "#!/bin/sh\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(root.join(".idea/tool"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join(".gitattributes"), ".idea/* filter=export-test\n").unwrap();
    committed_git(&root, &["add", "--", ".idea", ".gitattributes"]);
    committed_git(&root, &["commit", "-qm", "fixture"]);
    root
}

fn remove_committed_view(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            remove_committed_view(&entry.path());
        }
    }
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn committed_export_uses_head_not_local_files_index_or_filters() {
    use std::os::unix::fs::PermissionsExt;
    let root = committed_checkout();
    let base = scratch();
    let destination = base.join("view");
    let head = String::from_utf8(committed_git(&root, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    fs::write(root.join(".idea/shared.xml"), "local secret").unwrap();
    fs::remove_file(root.join(".idea/deleted.xml")).unwrap();
    fs::write(root.join(".idea/private.xml"), "untracked secret").unwrap();
    committed_git(&root, &["add", "-u", "--", ".idea"]);
    git_config(&root, "core.autocrlf", "true");
    git_config(
        &root,
        "filter.export-test.smudge",
        "touch filter-was-run; cat",
    );
    assert_eq!(
        export_committed(&root, ".idea", &destination).unwrap(),
        head
    );
    assert_eq!(
        fs::read(destination.join("shared.xml")).unwrap(),
        b"committed\r\n\0"
    );
    assert_eq!(
        fs::read_to_string(destination.join("deleted.xml")).unwrap(),
        "keep this"
    );
    assert_eq!(
        fs::read_to_string(destination.join("nested/space name.xml")).unwrap(),
        "nested"
    );
    assert!(!destination.join("private.xml").exists());
    assert!(!root.join("filter-was-run").exists());
    assert_eq!(
        fs::read_to_string(root.join(".idea/shared.xml")).unwrap(),
        "local secret"
    );
    assert!(!root.join(".idea/deleted.xml").exists());
    for name in ["", "nested", "shared.xml", "tool"] {
        let mode = fs::metadata(destination.join(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o222, 0, "{name} must not be writable");
    }
    assert_ne!(
        fs::metadata(destination.join("tool"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    remove_committed_view(&destination);
    fs::remove_dir_all(base).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn committed_export_ignores_working_tree_symlinks_and_absent_committed_folders() {
    let root = committed_checkout();
    let base = scratch();
    fs::remove_dir_all(root.join(".idea")).unwrap();
    symlink(&base, root.join(".idea")).unwrap();
    let view = base.join("view");
    export_committed(&root, ".idea", &view).unwrap();
    assert!(view.join("shared.xml").is_file());
    let empty = base.join("empty");
    export_committed(&root, "local-only", &empty).unwrap();
    assert_eq!(fs::read_dir(&empty).unwrap().count(), 0);
    remove_committed_view(&view);
    remove_committed_view(&empty);
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn committed_export_of_a_repository_without_commits_is_empty() {
    let root = git_checkout();
    let base = scratch();
    fs::create_dir_all(root.join(".idea")).unwrap();
    fs::write(root.join(".idea/shared.xml"), "not committed").unwrap();
    committed_git(&root, &["add", "--", ".idea"]);
    let view = base.join("view");
    assert_eq!(
        export_committed(&root, ".idea", &view).unwrap(),
        "0000000000000000000000000000000000000000"
    );
    assert_eq!(fs::read_dir(&view).unwrap().count(), 0);
    remove_committed_view(&view);

    // A HEAD naming a missing commit is still refused.
    fs::write(
        root.join(".git/HEAD"),
        "1111111111111111111111111111111111111111\n",
    )
    .unwrap();
    assert!(export_committed(&root, ".idea", &base.join("broken")).is_err());
    assert!(!base.join("broken").exists());
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn committed_export_refuses_committed_symlinks_without_publishing_a_view() {
    let root = committed_checkout();
    let base = scratch();
    symlink("../../outside", root.join(".idea/link")).unwrap();
    committed_git(&root, &["add", "--", ".idea/link"]);
    committed_git(&root, &["commit", "-qm", "link"]);
    let destination = base.join("view");
    let message = export_committed(&root, ".idea", &destination)
        .unwrap_err()
        .0;
    assert!(message.contains(".idea/link"), "{message}");
    assert!(!destination.exists());
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn committed_export_refuses_submodules_without_publishing_a_view() {
    let root = committed_checkout();
    let base = scratch();
    let head = String::from_utf8(committed_git(&root, &["rev-parse", "HEAD"])).unwrap();
    committed_git(
        &root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            head.trim(),
            ".idea/submodule",
        ],
    );
    committed_git(&root, &["commit", "-qm", "submodule"]);
    let destination = base.join("view");
    let message = export_committed(&root, ".idea", &destination)
        .unwrap_err()
        .0;
    assert!(message.contains(".idea/submodule"), "{message}");
    assert!(!destination.exists());
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn committed_export_refreshes_head_only_into_a_fresh_view() {
    let root = committed_checkout();
    let base = scratch();
    let first = base.join("first");
    let old = export_committed(&root, ".idea", &first).unwrap();
    fs::write(root.join(".idea/shared.xml"), "next commit").unwrap();
    committed_git(&root, &["add", "--", ".idea"]);
    committed_git(&root, &["commit", "-qm", "next"]);
    assert!(export_committed(&root, ".idea", &first).is_err());
    assert_eq!(
        fs::read(first.join("shared.xml")).unwrap(),
        b"committed\r\n\0"
    );
    let second = base.join("second");
    let new = export_committed(&root, ".idea", &second).unwrap();
    assert_ne!(old, new);
    assert_eq!(
        fs::read_to_string(second.join("shared.xml")).unwrap(),
        "next commit"
    );
    remove_committed_view(&first);
    remove_committed_view(&second);
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn committed_export_refuses_unsafe_folders_and_destinations() {
    let root = committed_checkout();
    let base = scratch();
    for folder in [
        "",
        ".",
        "..",
        "../.idea",
        "/.idea",
        ".idea/../other",
        ".idea//nested",
        ".idea\\nested",
        ".GIT",
        ".idea\nother",
    ] {
        let destination = base.join("unsafe");
        assert!(
            export_committed(&root, folder, &destination).is_err(),
            "{folder:?}"
        );
        assert!(!destination.exists());
    }
    assert!(export_committed(&root, ".idea", &root.join("export")).is_err());
    let existing = base.join("existing");
    fs::create_dir(&existing).unwrap();
    fs::write(existing.join("keep"), "untouched").unwrap();
    assert!(export_committed(&root, ".idea", &existing).is_err());
    assert_eq!(
        fs::read_to_string(existing.join("keep")).unwrap(),
        "untouched"
    );
    let link = base.join("link");
    symlink(&existing, &link).unwrap();
    assert!(export_committed(&root, ".idea", &link).is_err());
    assert!(export_committed(&root, ".idea", &link.join("view")).is_err());
    assert!(!existing.join("view").exists());
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn committed_export_rejects_unsafe_committed_names_and_non_directory_rules() {
    let root = committed_checkout();
    let base = scratch();
    fs::write(root.join(".idea/bad\nname"), "bad").unwrap();
    committed_git(&root, &["add", "--", ".idea"]);
    committed_git(&root, &["commit", "-qm", "unsafe name"]);
    let destination = base.join("view");
    assert!(export_committed(&root, ".idea", &destination).is_err());
    assert!(!destination.exists());
    assert!(export_committed(&root, ".gitattributes", &destination).is_err());
    assert!(!destination.exists());
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn committed_export_requires_a_commit_and_never_uses_an_existing_view() {
    let root = git_checkout();
    let base = scratch();
    let destination = base.join("view");
    let message = export_committed(&root, ".idea", &destination)
        .unwrap_err()
        .0;
    assert!(message.contains("HEAD"), "{message}");
    assert!(!destination.exists());
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn finds_settings_roots_host_state_and_safety_nets() {
    let root = checkout();
    let inspection = inspect(&root, &Rules::default()).unwrap();
    assert_eq!(inspection.settings_roots, ["", "build-logic"]);
    assert_eq!(inspection.safety_net, ["build", "build-logic/build"]);
    assert_eq!(
        inspection.host_state,
        [
            ".gradle",
            "app/build",
            "build-logic/.kotlin",
            "lib/nested/build"
        ]
    );
}

#[test]
fn kotlin_manifests_get_build_safety_nets_without_gradle_settings() {
    let root = scratch();
    for folder in [".git", "app/src", "BUILD", "tools/Build"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    fs::write(root.join("project.yaml"), "modules: [app]\n").unwrap();
    fs::write(root.join("app/module.yaml"), "product: jvm/app\n").unwrap();
    fs::write(root.join("tools/module.yaml"), "product: jvm/app\n").unwrap();
    let inspection = inspect(&root, &Rules::default()).unwrap();
    assert_eq!(inspection.settings_roots, ["", "app", "tools"]);
    assert_eq!(inspection.safety_net, ["BUILD", "app/build", "tools/Build"]);
    assert!(inspection.host_state.is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_build_folder_rules_do_not_conflict_with_automatic_safety_nets() {
    let root = scratch();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join("build")).unwrap();
    fs::write(root.join("module.yaml"), "product: jvm/app\n").unwrap();
    let folders = strings(&["build"]);
    for rules in [
        Rules {
            mask: &folders,
            ..Rules::default()
        },
        Rules {
            read_only: &folders,
            ..Rules::default()
        },
        Rules {
            private: &folders,
            ..Rules::default()
        },
    ] {
        let inspection = inspect(&root, &rules).unwrap();
        assert!(inspection.safety_net.is_empty());
        assert!(inspection.host_state.is_empty());
    }
    // When this filesystem aliases names, a differently spelled rule is the same target.
    if root.join("BUILD").exists() {
        let aliases = strings(&["BUILD"]);
        let inspection = inspect(&root, &rules(&aliases, &[], &[])).unwrap();
        assert!(inspection.safety_net.is_empty());
        assert!(inspection.host_state.is_empty());
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn sorts_rule_folders_and_skips_them_in_the_walk() {
    let root = checkout();
    fs::create_dir_all(root.join("target/debug/build")).unwrap();
    let (mask, read_only, private) = (
        strings(&[".signing", "target", ".idea"]),
        strings(&[".git", "gradle/wrapper"]),
        strings(&["kotlin-js-store"]),
    );
    let inspection = inspect(&root, &rules(&mask, &read_only, &private)).unwrap();
    assert_eq!(inspection.mask, [".signing", "target"]);
    assert_eq!(inspection.read_only, [".git", "gradle/wrapper"]);
    assert_eq!(inspection.absent, [".idea", "kotlin-js-store"]);
    // Inside a masked folder there's nothing to mask separately.
    assert!(
        !inspection
            .host_state
            .iter()
            .any(|s| s.starts_with("target"))
    );
}

#[test]
fn refuses_links_and_files_where_folders_are_protected() {
    let root = checkout();
    let elsewhere = scratch();
    fs::rename(root.join("gradle"), elsewhere.join("gradle")).unwrap();
    symlink(elsewhere.join("gradle"), root.join("gradle")).unwrap();
    let read_only = strings(&["gradle/wrapper"]);
    let e = inspect(&root, &rules(&[], &read_only, &[])).unwrap_err();
    assert!(e.0.contains("gradle is a symlink"), "{e}");

    let root = checkout();
    fs::write(root.join(".idea"), "").unwrap();
    let mask = strings(&[".idea"]);
    assert!(
        inspect(&root, &rules(&mask, &[], &[]))
            .unwrap_err()
            .0
            .contains("not a folder")
    );
}

#[test]
fn refuses_gradle_state_that_is_a_link_or_file() {
    let root = checkout();
    fs::remove_dir(root.join("app/build")).unwrap();
    symlink(scratch(), root.join("app/build")).unwrap();
    assert!(
        inspect(&root, &Rules::default())
            .unwrap_err()
            .0
            .contains("app/build must be a folder")
    );

    let root = checkout();
    fs::write(root.join("lib/.kotlin"), "").unwrap();
    assert!(
        inspect(&root, &Rules::default())
            .unwrap_err()
            .0
            .contains("lib/.kotlin")
    );
}

#[test]
fn protects_rust_targets_in_any_spelling_without_walking_their_contents() {
    let root = checkout();
    fs::create_dir_all(root.join("Target/debug/build")).unwrap();
    fs::create_dir_all(root.join("tools/helper/target/debug")).unwrap();
    let inspection = inspect(&root, &Rules::default()).unwrap();
    assert!(inspection.host_state.contains(&"Target".to_owned()));
    assert!(
        inspection
            .host_state
            .contains(&"tools/helper/target".to_owned())
    );
    assert!(
        !inspection
            .host_state
            .iter()
            .any(|p| p.starts_with("Target/"))
    );

    let mask = strings(&["Target"]);
    let inspection = inspect(&root, &rules(&mask, &[], &[])).unwrap();
    assert_eq!(inspection.mask, ["Target"]);
    assert!(!inspection.host_state.contains(&"Target".to_owned()));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn refuses_rust_targets_that_cannot_be_protected() {
    let root = checkout();
    symlink(scratch(), root.join("target")).unwrap();
    assert!(
        inspect(&root, &Rules::default())
            .unwrap_err()
            .0
            .contains("target must be a folder")
    );
    fs::remove_file(root.join("target")).unwrap();
    fs::write(root.join("target"), "").unwrap();
    assert!(
        inspect(&root, &Rules::default())
            .unwrap_err()
            .0
            .contains("target must be a folder")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn does_not_follow_symlinked_folders() {
    let root = checkout();
    let outside = scratch();
    fs::create_dir_all(outside.join("build")).unwrap();
    symlink(&outside, root.join("linked")).unwrap();
    assert!(
        !inspect(&root, &Rules::default())
            .unwrap()
            .host_state
            .iter()
            .any(|s| s.starts_with("linked"))
    );
}

#[test]
fn requires_a_real_git_folder() {
    let root = checkout();
    fs::remove_dir(root.join(".git")).unwrap();
    fs::write(root.join(".git"), "gitdir: elsewhere").unwrap();
    assert!(
        inspect(&root, &Rules::default())
            .unwrap_err()
            .0
            .contains("not a folder")
    );
}

#[test]
fn checks_intellij_reload_setting() {
    let root = checkout();
    assert!(check_ide(&root).is_ok(), "no .idea, nothing to check");
    fs::create_dir(root.join(".idea")).unwrap();
    assert!(
        check_ide(&root).is_err(),
        "default reloads on external changes"
    );
    let xml = |value: &str| {
        format!(
            "<project><component name=\"AutoImportSettings\">\n<option name=\"autoReloadType\" value=\"{value}\" />\n</component></project>"
        )
    };
    fs::write(root.join(".idea/workspace.xml"), xml("SELECTIVE")).unwrap();
    assert!(check_ide(&root).unwrap_err().0.contains("SELECTIVE"));
    fs::write(root.join(".idea/workspace.xml"), xml("NONE")).unwrap();
    assert!(check_ide(&root).is_ok());
    // Turned off on the user's yes, the rest of the file kept.
    fs::write(root.join(".idea/workspace.xml"), xml("SELECTIVE")).unwrap();
    disable_ide_reload(&root).unwrap();
    assert_eq!(
        fs::read_to_string(root.join(".idea/workspace.xml")).unwrap(),
        xml("NONE")
    );
    fs::remove_file(root.join(".idea/workspace.xml")).unwrap();
    disable_ide_reload(&root).unwrap();
    assert!(check_ide(&root).is_ok());
}

#[test]
fn checks_engrams_root_entries_are_locked_and_the_packages() {
    let base = scratch();
    let root = checkout();
    let package = base.join("engram/projects/p");
    fs::create_dir_all(package.join(".claude/skills/engram-project")).unwrap();
    fs::write(package.join("AGENTS.md"), "").unwrap();
    fs::write(package.join(".mcp.json"), "{}").unwrap();
    symlink(package.join("AGENTS.md"), root.join("CLAUDE.local.md")).unwrap();
    symlink(package.join(".mcp.json"), root.join(".mcp.json")).unwrap();
    fs::write(
        root.join("AGENTS.override.md"),
        "<!-- engram:generated package=p source=AGENTS.md sha256=00 -->\n# Project\n",
    )
    .unwrap();
    // Links inside the project's own agent folder: read-only in containers, no lock needed.
    fs::create_dir_all(root.join(".claude/skills")).unwrap();
    symlink(
        package.join(".claude/skills/engram-project"),
        root.join(".claude/skills/engram-project"),
    )
    .unwrap();

    let e = check_engram(&root, &package).unwrap_err().0;
    for entry in ["CLAUDE.local.md", ".mcp.json", "AGENTS.override.md"] {
        assert!(e.contains(&format!("{entry}: isn't locked")), "{e}");
    }
    assert!(!e.contains(".claude"), "{e}");
    let package_real = fs::canonicalize(&package).unwrap();
    let engram = package_real
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("engram-core/bin/engram");
    assert!(
        e.contains(&format!(
            "cd {} && {} sync",
            root.display(),
            engram.display()
        )),
        "{e}"
    );
    for entry in ["CLAUDE.local.md", ".mcp.json", "AGENTS.override.md"] {
        lock(&root.join(entry));
    }
    assert!(
        check_engram(&root, &package).is_ok(),
        "{:?}",
        check_engram(&root, &package)
    );

    // Only the override: still connected. Neither: not.
    unlock_all(&root);
    fs::remove_file(root.join("CLAUDE.local.md")).unwrap();
    for entry in [".mcp.json", "AGENTS.override.md"] {
        lock(&root.join(entry));
    }
    assert!(
        check_engram(&root, &package).is_ok(),
        "{:?}",
        check_engram(&root, &package)
    );
    unlock_all(&root);
    fs::remove_file(root.join("AGENTS.override.md")).unwrap();
    assert!(
        check_engram(&root, &package)
            .unwrap_err()
            .0
            .contains("neither")
    );

    // The project's own files are its own, unlocked.
    fs::write(root.join("CLAUDE.local.md"), "mine").unwrap();
    fs::write(root.join("AGENTS.override.md"), "mine").unwrap();
    assert!(
        check_engram(&root, &package)
            .unwrap_err()
            .0
            .contains("neither")
    );
    unlock_all(&root);
}

#[test]
fn refuses_another_packages_entries_and_the_old_layout() {
    let base = scratch();
    let root = checkout();
    let package = base.join("engram/projects/p");
    let other = base.join("engram/projects/q");
    for dir in [&package, &other] {
        fs::create_dir_all(dir.join(".memory")).unwrap();
        fs::write(dir.join("AGENTS.md"), "").unwrap();
    }
    symlink(other.join("AGENTS.md"), root.join("CLAUDE.local.md")).unwrap();
    fs::write(
        root.join("AGENTS.override.md"),
        "<!-- engram:generated package=q source=AGENTS.md sha256=00 -->\n",
    )
    .unwrap();
    let e = check_engram(&root, &package).unwrap_err().0;
    assert!(
        e.contains("CLAUDE.local.md: links into another package"),
        "{e}"
    );
    assert!(
        e.contains("AGENTS.override.md: generated for the package q"),
        "{e}"
    );

    fs::remove_file(root.join("CLAUDE.local.md")).unwrap();
    fs::remove_file(root.join("AGENTS.override.md")).unwrap();
    symlink(package.join("AGENTS.md"), root.join("CLAUDE.local.md")).unwrap();
    lock(&root.join("CLAUDE.local.md"));
    symlink(package.join("AGENTS.md"), root.join("AGENTS.local.md")).unwrap();
    symlink(package.join(".memory"), root.join(".memory")).unwrap();
    fs::create_dir_all(package.join(".pi")).unwrap();
    symlink(package.join(".pi"), root.join(".pi")).unwrap();
    let e = check_engram(&root, &package).unwrap_err().0;
    for old in ["AGENTS.local.md", ".memory", ".pi"] {
        assert!(e.contains(&format!("{old}: engram's old layout")), "{e}");
    }
    unlock_all(&root);
}

/// Git for fixtures: none of the developer's configuration, templates or hooks. The guard
/// itself still reads the real configuration.
fn fixture_git() -> Command {
    let mut git = Command::new("git");
    git.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    git
}

fn git_checkout() -> PathBuf {
    let root = checkout();
    fs::remove_dir(root.join(".git")).unwrap();
    assert!(
        fixture_git()
            .args(["init", "-q"])
            .arg(&root)
            .status()
            .unwrap()
            .success()
    );
    root
}

fn git_config(root: &Path, key: &str, value: &str) {
    assert!(
        fixture_git()
            .arg("-C")
            .arg(root)
            .args(["config", key, value])
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn the_git_guard_reads_real_configuration() {
    let root = git_checkout();
    let home = scratch();
    let inspection = inspect(&root, &Rules::default()).unwrap();
    assert!(check_git(&root, &inspection, &home).is_ok());
    git_config(&root, "core.hooksPath", "tools/hooks");
    assert!(
        check_git(&root, &inspection, &home)
            .unwrap_err()
            .0
            .contains("tools/hooks")
    );
    git_config(&root, "core.hooksPath", ".git/hooks");
    assert!(check_git(&root, &inspection, &home).is_ok());
}

#[test]
fn nested_git_files_must_point_into_the_checkouts_git() {
    let root = git_checkout();
    let home = scratch();
    fs::create_dir_all(root.join("lib/sub")).unwrap();
    fs::write(
        root.join("lib/sub/.git"),
        "gitdir: ../../.git/modules/sub\n",
    )
    .unwrap();
    let inspection = inspect(&root, &Rules::default()).unwrap();
    assert_eq!(inspection.gitfiles, ["lib/sub/.git"]);
    assert!(check_git(&root, &inspection, &home).is_ok());
    fs::write(
        root.join("lib/sub/.git"),
        format!("gitdir: {}\n", scratch().display()),
    )
    .unwrap();
    assert!(
        check_git(&root, &inspection, &home)
            .unwrap_err()
            .0
            .contains("outside the checkout's .git")
    );
}

#[test]
fn a_projects_own_agent_configuration_is_read_only() {
    let root = std::env::temp_dir().join(format!("agent-config-{}", std::process::id()));
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join(".claude/hooks")).unwrap();
    fs::create_dir_all(root.join("elsewhere")).unwrap();
    std::os::unix::fs::symlink("elsewhere", root.join(".pi")).unwrap();
    let mask = vec![".codex".to_owned()];
    fs::create_dir_all(root.join(".codex")).unwrap();
    let inspection = inspect(
        &root,
        &Rules {
            mask: &mask,
            read_only: &[],
            private: &[],
        },
    )
    .unwrap();
    assert!(
        inspection.read_only.contains(&".claude".to_owned()),
        "{:?}",
        inspection.read_only
    );
    assert!(
        !inspection.read_only.contains(&".pi".to_owned()),
        "a link isn't: its target is outside the checkout"
    );
    assert!(
        !inspection.read_only.contains(&".codex".to_owned())
            && inspection.mask.contains(&".codex".to_owned()),
        "the policy's rule wins"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn gradle_state_is_found_in_any_spelling() {
    let root = std::env::temp_dir().join(format!("state-case-{}", std::process::id()));
    for dir in [".git", ".GRADLE", "BUILD", "app/Build", "lib/.Kotlin"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("SETTINGS.GRADLE.KTS"), "").unwrap();
    let inspection = inspect(
        &root,
        &Rules {
            mask: &[],
            read_only: &[],
            private: &[],
        },
    )
    .unwrap();
    assert_eq!(inspection.settings_roots, [""]);
    for state in [".GRADLE", "app/Build", "lib/.Kotlin"] {
        assert!(
            inspection.host_state.contains(&state.to_owned()),
            "{state}: {:?}",
            inspection.host_state
        );
    }
    assert_eq!(
        inspection.safety_net,
        ["BUILD"],
        "the root's build, as it's spelled"
    );
    assert!(
        !inspection.host_state.contains(&"BUILD".to_owned()),
        "not also masked"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn git_metadata_is_read_only_whatever_the_policy_says() {
    let root = std::env::temp_dir().join(format!("git-mandatory-{}", std::process::id()));
    fs::create_dir_all(root.join(".git/hooks")).unwrap();
    let inspection = inspect(
        &root,
        &Rules {
            mask: &[],
            read_only: &[],
            private: &[],
        },
    )
    .unwrap();
    assert!(
        inspection.read_only.contains(&".git".to_owned()),
        "a minimal policy: {:?}",
        inspection.read_only
    );
    let listed = vec![".git".to_owned()];
    let inspection = inspect(
        &root,
        &Rules {
            mask: &[],
            read_only: &listed,
            private: &[],
        },
    )
    .unwrap();
    assert_eq!(
        inspection.read_only.iter().filter(|f| *f == ".git").count(),
        1,
        "listed once"
    );
    fs::remove_dir_all(root).unwrap();
}
