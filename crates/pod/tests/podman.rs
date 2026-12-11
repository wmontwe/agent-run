//! The pod lifecycle against real Podman. Needs the Podman machine and an image with
//! `mkdir` (`AGENT_RUN_TEST_IMAGE`, default `localhost/agent-run-claude`).
//! Run with `cargo test -p pod -- --ignored`.

use mountplan::Plan;
use pod::{PodError, Project, Ready, Setup, ensure, remove, remove_if_idle, remove_network};
use podman::{Object, Podman};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use workspace::Rules;

/// Rootless Podman can fail containers with keep-id that start at the same moment
/// (`crun: fchownat ...` or `mount devpts ...: Invalid argument`), so tests take turns.
fn turn() -> std::sync::MutexGuard<'static, ()> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn unique(prefix: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn image() -> String {
    std::env::var("AGENT_RUN_TEST_IMAGE")
        .unwrap_or_else(|_| "localhost/agent-run-claude".to_owned())
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| (*s).to_owned()).collect()
}

fn checkout() -> PathBuf {
    let root = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(unique("pod-test"))
        .join("checkout");
    for dir in [".git", "gradle/wrapper", "app/build"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    fs::write(root.join("settings.gradle.kts"), "").unwrap();
    root
}

fn fresh_plan(root: &Path, project: &Project) -> Plan {
    let (mask, read_only) = (strings(&[".idea"]), strings(&[".git", "gradle/wrapper"]));
    let inspection = workspace::inspect(
        root,
        &Rules {
            mask: &mask,
            read_only: &read_only,
            private: &[],
        },
    )
    .unwrap();
    mountplan::plan(root, &inspection, &project.state_volume()).unwrap()
}

fn committed_git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.templateDir=",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
#[ignore = "needs the Podman machine"]
fn committed_views_are_reused_refreshed_and_cleaned_with_the_pod() {
    let _turn = turn();
    let podman = Podman::default();
    let root = checkout();
    fs::remove_dir(root.join(".git")).unwrap();
    committed_git(&root, &["init", "-q"]);
    fs::create_dir(root.join(".idea")).unwrap();
    fs::write(root.join(".idea/shared.xml"), "first").unwrap();
    committed_git(&root, &["add", "--", ".idea"]);
    committed_git(&root, &["commit", "-qm", "first"]);
    let project = Project::new(&podman::Namespace::new("pod-committed-test"), &root);
    let state_dir = root.parent().unwrap().join("state");
    let image = image();
    let setup = Setup {
        state_dir: &state_dir,
        helper_image: &image,
    };
    let folders = strings(&[".idea"]);
    let (first, ready) = pod::ensure_committed(
        &podman,
        &project,
        fresh_plan(&root, &project),
        "committed-rules",
        &setup,
        &folders,
    )
    .unwrap();
    assert_eq!(ready, Ready::Created);
    let source = |plan: &Plan| {
        let mount = plan.mounts.iter().find(|m| m.relative == ".idea").unwrap();
        let mountplan::Kind::Committed { source, .. } = &mount.kind else {
            panic!("committed view")
        };
        source.clone()
    };
    let original = source(&first);
    fs::write(root.join(".idea/shared.xml"), "local secret").unwrap();
    fs::write(root.join(".idea/local.xml"), "private").unwrap();
    let (reused, ready) = pod::ensure_committed(
        &podman,
        &project,
        fresh_plan(&root, &project),
        "committed-rules",
        &setup,
        &folders,
    )
    .unwrap();
    assert_eq!(reused, first);
    assert_eq!(
        ready,
        Ready::Reused {
            unprotected: vec![],
            changed: vec![],
        }
    );
    let exports = state_dir.join(format!("{}.committed", project.id));
    assert_eq!(
        fs::read_dir(&exports).unwrap().count(),
        1,
        "temporary reuse export must be discarded"
    );
    assert_eq!(
        fs::read_to_string(original.join("shared.xml")).unwrap(),
        "first"
    );
    assert!(!original.join("local.xml").exists());

    // A commit that leaves the view's files alone: other sessions join as before.
    fs::write(root.join("source.txt"), "work").unwrap();
    committed_git(&root, &["add", "--", "source.txt"]);
    committed_git(&root, &["commit", "-qm", "work"]);
    let join = || {
        pod::ensure_committed(
            &podman,
            &project,
            fresh_plan(&root, &project),
            "committed-rules",
            &setup,
            &folders,
        )
        .unwrap()
    };
    let (reused, ready) = join();
    assert_eq!(reused, first);
    assert_eq!(
        ready,
        Ready::Reused {
            unprotected: vec![],
            changed: vec![],
        }
    );

    // One that changes them: they join too, told the view shows the pod's files.
    fs::write(root.join(".idea/shared.xml"), "second").unwrap();
    committed_git(&root, &["add", "--", ".idea/shared.xml"]);
    committed_git(&root, &["commit", "-qm", "second"]);
    let (reused, ready) = join();
    assert_eq!(reused, first);
    assert_eq!(
        ready,
        Ready::Reused {
            unprotected: vec![],
            changed: strings(&[".idea"]),
        }
    );
    assert_eq!(fs::read_dir(&exports).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(original.join("shared.xml")).unwrap(),
        "first"
    );
    remove(&podman, &project, &setup).unwrap();
    assert!(!exports.exists());
    let (next, ready) = pod::ensure_committed(
        &podman,
        &project,
        fresh_plan(&root, &project),
        "committed-rules",
        &setup,
        &folders,
    )
    .unwrap();
    assert_eq!(ready, Ready::Created);
    assert_eq!(
        fs::read_to_string(source(&next).join("shared.xml")).unwrap(),
        "second"
    );
    assert!(remove_if_idle(&podman, &project, &setup).unwrap());
    assert!(!exports.exists());
    podman
        .run(&["volume", "rm", &project.state_volume()])
        .unwrap();
    remove_network(&podman, &project).unwrap();
    fs::remove_dir_all(root.parent().unwrap()).unwrap();
}

#[test]
#[ignore = "needs the Podman machine"]
fn creates_reuses_refuses_and_removes_a_pod() {
    let _turn = turn();
    let podman = Podman::default();
    let root = checkout();
    let project = Project::new(&podman::Namespace::new("pod-test"), &root);
    let state_dir = root.parent().unwrap().join("state");
    let image = image();
    let setup = Setup {
        state_dir: &state_dir,
        helper_image: &image,
    };

    // First session: everything is created, and the plan stored.
    let (plan, ready) = ensure(
        &podman,
        &project,
        fresh_plan(&root, &project),
        "rules-1",
        &setup,
    )
    .unwrap();
    assert_eq!(ready, Ready::Created);
    assert!(podman.exists(Object::Pod, &project.pod()).unwrap());
    assert!(podman.exists(Object::Network, &project.network()).unwrap());
    assert!(
        podman
            .exists(Object::Volume, &project.state_volume())
            .unwrap()
    );
    let labels = podman.labels(Object::Pod, &project.pod()).unwrap();
    assert_eq!(labels["agent-run.plan-hash"], plan.hash());
    assert!(
        podman
            .run(&[
                "network",
                "inspect",
                "--format",
                "{{.Internal}}",
                &project.network()
            ])
            .unwrap()
            .trim()
            == "true"
    );

    // A later session gets the stored plan; a folder that appeared since stays unprotected.
    fs::create_dir(root.join(".idea")).unwrap();
    let (reused, ready) = ensure(
        &podman,
        &project,
        fresh_plan(&root, &project),
        "rules-1",
        &setup,
    )
    .unwrap();
    assert_eq!(reused, plan);
    assert_eq!(
        ready,
        Ready::Reused {
            unprotected: strings(&[".idea"]),
            changed: vec![],
        }
    );

    // Changed rules and a lost plan are refused.
    assert!(matches!(
        ensure(
            &podman,
            &project,
            fresh_plan(&root, &project),
            "rules-2",
            &setup
        ),
        Err(PodError::RulesChanged)
    ));
    fs::write(
        state_dir.join(format!("{}.plan", project.id)),
        "checkout\t/elsewhere\nvolume\tv\n",
    )
    .unwrap();
    assert!(matches!(
        ensure(
            &podman,
            &project,
            fresh_plan(&root, &project),
            "rules-1",
            &setup
        ),
        Err(PodError::PlanLost)
    ));

    // Without sessions the pod goes; its volume stays for the next one.
    assert!(remove_if_idle(&podman, &project, &setup).unwrap());
    assert!(!podman.exists(Object::Pod, &project.pod()).unwrap());
    assert!(!state_dir.join(format!("{}.plan", project.id)).exists());
    assert!(
        podman
            .exists(Object::Volume, &project.state_volume())
            .unwrap()
    );

    // The next session plans anew, now covering .idea.
    let (replanned, ready) = ensure(
        &podman,
        &project,
        fresh_plan(&root, &project),
        "rules-2",
        &setup,
    )
    .unwrap();
    assert_eq!(ready, Ready::Created);
    assert!(replanned.mounts.iter().any(|m| m.relative == ".idea"));

    remove(&podman, &project, &setup).unwrap();
    podman
        .run(&["volume", "rm", &project.state_volume()])
        .unwrap();
    remove_network(&podman, &project).unwrap();
    assert!(!podman.exists(Object::Network, &project.network()).unwrap());
}

#[test]
#[ignore = "needs the Podman machine"]
fn keeps_a_pod_with_a_running_session() {
    let _turn = turn();
    let podman = Podman::default();
    let root = checkout();
    let project = Project::new(&podman::Namespace::new("pod-test"), &root);
    let state_dir = root.parent().unwrap().join("state");
    let image = image();
    let setup = Setup {
        state_dir: &state_dir,
        helper_image: &image,
    };
    ensure(
        &podman,
        &project,
        fresh_plan(&root, &project),
        "rules",
        &setup,
    )
    .unwrap();
    podman
        .run(&[
            "run",
            "-d",
            "--pod",
            &project.pod(),
            "--name",
            &unique("pod-test-session"),
            "--entrypoint",
            "sleep",
            &image,
            "300",
        ])
        .unwrap();

    assert!(!remove_if_idle(&podman, &project, &setup).unwrap());

    remove(&podman, &project, &setup).unwrap();
    podman
        .run(&["volume", "rm", &project.state_volume()])
        .unwrap();
    remove_network(&podman, &project).unwrap();
    assert!(!podman.exists(Object::Network, &project.network()).unwrap());
}
