//! Builds through `gradle-run` in a real session: a
//! minimal Java project that needs Central and JDK 17, built from the agent's container. Needs
//! the Podman machine and the internet; the Gradle wrapper comes from `tests/fixtures`. The
//! tests share a namespace whose mirror volume is kept between runs, so the distribution
//! downloads once, and run one at a time.
//! Run with `cargo test -p agent --test builds -- --ignored --test-threads=1`.

mod common;

use agent::session;
use common::write;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// A Java project with one dependency from Central and a JDK 17 toolchain.
fn project() -> PathBuf {
    project_in("builds")
}

/// The SHA-256 Gradle publishes for the fixture's `gradle-wrapper.jar`
/// (`https://services.gradle.org/distributions/gradle-<version>-wrapper.jar.sha256`). After
/// `gradle wrapper --gradle-version <version>` in `tests/fixtures/gradle-wrapper`, set the new
/// version's.
const WRAPPER_JAR_SHA256: &str = "621008afc4f5d59357fcf06ffa644dd5aade5e091bdc363742710445f73cdaf8";

/// A Gradle build in `tests/fixtures/gradle-wrapper`, kept so `gradle wrapper` updates it;
/// the tests take its wrapper.
fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gradle-wrapper")
}

/// The distribution the fixture's wrapper downloads, such as `gradle-9.9.4-bin.zip`.
fn distribution() -> String {
    let properties =
        fs::read_to_string(fixture().join("gradle/wrapper/gradle-wrapper.properties")).unwrap();
    properties
        .lines()
        .find_map(|line| line.strip_prefix("distributionUrl="))
        .and_then(|url| url.rsplit('/').next())
        .expect("distributionUrl in the fixture's gradle-wrapper.properties")
        .to_owned()
}

fn project_in(name: &str) -> PathBuf {
    let from = fixture();
    // The jar runs on the host's behalf in every build: only the one Gradle published.
    let sum = Command::new("shasum")
        .args(["-a", "256"])
        .arg(from.join("gradle/wrapper/gradle-wrapper.jar"))
        .output()
        .expect("shasum");
    assert!(
        String::from_utf8_lossy(&sum.stdout).starts_with(WRAPPER_JAR_SHA256),
        "tests/fixtures/gradle-wrapper/gradle/wrapper/gradle-wrapper.jar doesn't match \
         WRAPPER_JAR_SHA256 (after `gradle wrapper`, set the SHA-256 Gradle publishes for it): {}",
        String::from_utf8_lossy(&sum.stdout)
    );
    let root = common::checkout(name);
    for file in [
        "gradlew",
        "gradle/wrapper/gradle-wrapper.jar",
        "gradle/wrapper/gradle-wrapper.properties",
    ] {
        fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        fs::copy(from.join(file), root.join(file)).unwrap();
    }
    write(
        &root.join("settings.gradle.kts"),
        "rootProject.name = \"mini\"\n",
    );
    write(
        &root.join("build.gradle.kts"),
        "plugins { java }\nrepositories { mavenCentral() }\n\
         java { toolchain { languageVersion = JavaLanguageVersion.of(17) } }\n\
         dependencies { implementation(\"junit:junit:4.13.2\") }\n\
         // A build that runs until it is cancelled, for the cancel test.\n\
         tasks.register(\"slow\") { doLast { Thread.sleep(120_000) } }\n",
    );
    write(
        &root.join("src/main/java/mini/A.java"),
        "package mini;\npublic class A { org.junit.Assert unused; }\n",
    );
    root
}

fn exec(container: &str, cwd: &Path, script: &str) -> Output {
    Command::new("podman")
        .args(["exec", "-w"])
        .arg(cwd)
        .args([container, "sh", "-c", script])
        .output()
        .unwrap()
}

#[test]
#[ignore = "needs the Podman machine and the internet"]
fn gradle_run_builds_through_the_mirror_with_state_outside_the_checkout() {
    let root = project();
    // A fixed namespace keeps the mirror's volume between runs: the distribution downloads once.
    let mut scratch = common::Scratch::fixed("builds");
    scratch.keep.push("mirror-data");
    scratch.policy(
        "version = 1\n[mirror.remotes]\ncentral = \"https://repo.maven.apache.org/maven2\"\n\
         gradle-distributions = \"https://services.gradle.org/distributions\"\n",
    );
    let paths = scratch.paths();
    let mirror = scratch.namespace.name("mirror");

    let session = session::start(
        "claude",
        &root,
        Some(&["sleep".into(), "900".into()]),
        paths,
    )
    .expect("session starts");
    let agent = session.name.clone();
    let mut failures = Vec::new();

    let started = Instant::now();
    let build = exec(&agent, &root, "gradle-run build --console=plain");
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    eprintln!("first build: {} s", started.elapsed().as_secs());
    if !build.status.success() || !output.contains("BUILD SUCCESSFUL") {
        failures.push(format!("the build failed:\n{output}"));
    }

    // Two builds at once: one waits for the other and says so.
    let spawn = || {
        Command::new("podman")
            .args(["exec", "-w"])
            .arg(&root)
            .args([&agent, "gradle-run", "build", "--rerun-tasks"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (first, second) = (spawn(), spawn());
    let told: String = [first, second]
        .into_iter()
        .map(|c| String::from_utf8_lossy(&c.wait_with_output().unwrap().stderr).into_owned())
        .collect();
    if !told.contains("waiting: 1 build(s) running in this build container") {
        failures.push(format!("neither build waited: {told}"));
    }

    let checks = [
        (
            "the agent reads the build's jar",
            exec(
                &agent,
                &root,
                "test -f /build-state/*/projects/build/libs/mini.jar",
            )
            .status
            .success(),
        ),
        (
            "the dependency came through the mirror",
            exec(
                &mirror,
                Path::new("/"),
                "test -d /app/data/repositories/central/junit/junit/4.13.2",
            )
            .status
            .success(),
        ),
        (
            "the distribution came through the mirror",
            exec(
                &mirror,
                Path::new("/"),
                &format!(
                    "test -f /app/data/repositories/gradle-distributions/{}",
                    distribution()
                ),
            )
            .status
            .success(),
        ),
        (
            // Tools that write under ~ (~/.android, ~/.m2, the JVM's user.home) work.
            "the build container's home is writable",
            exec(
                &session.build_container,
                Path::new("/"),
                "touch ~/.agent-run-check && test -d ~/.gradle",
            )
            .status
            .success(),
        ),
        (
            "agents don't see the build container's home",
            !exec(
                &agent,
                &root,
                "test -e /build-state/*/.agent-run-check || test -e /build-home",
            )
            .status
            .success(),
        ),
    ];
    for (name, ok) in checks {
        if !ok {
            failures.push(name.to_owned());
        }
    }
    // The root build folder is the private safety net's mount point: it may exist, empty.
    if fs::read_dir(root.join("build"))
        .map(|mut d| d.next().is_some())
        .unwrap_or(false)
    {
        failures.push("files in the checkout's build folder".into());
    }
    for state in [".gradle", ".kotlin"] {
        if root.join(state).exists() {
            failures.push(format!("{state} in the checkout"));
        }
    }

    session.end();
    let _ = fs::remove_dir_all(&root);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Gradle daemons' process IDs in the build container.
fn daemons(build: &str) -> Vec<String> {
    // `[G]` keeps the pipeline's own grep from matching itself.
    let script = "for p in /proc/[0-9]*; do tr '\\0' ' ' < $p/cmdline 2>/dev/null | grep -q '[G]radleDaemon' && basename $p; done";
    let out = exec(build, Path::new("/"), script);
    let mut pids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    pids.sort();
    pids
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
#[ignore = "needs the Podman machine and the internet"]
fn two_projects_share_one_build_container_and_its_daemon_but_nothing_else() {
    let (a_root, b_root) = (project_in("shared-a"), project_in("shared-b"));
    let mut scratch = common::Scratch::fixed("builds");
    scratch.keep.push("mirror-data");
    scratch.policy(
        "version = 1\n[mirror.remotes]\ncentral = \"https://repo.maven.apache.org/maven2\"\n\
         gradle-distributions = \"https://services.gradle.org/distributions\"\n",
    );
    let sleep = ["sleep".to_owned(), "900".to_owned()];
    let a = session::start("claude", &a_root, Some(&sleep), scratch.paths()).expect("A starts");
    let b = session::start("claude", &b_root, Some(&sleep), scratch.paths()).expect("B starts");
    assert_eq!(
        a.build_container, b.build_container,
        "one build container serves both"
    );
    let build = a.build_container.clone();
    let mut failures = Vec::new();

    // One build container for both projects.
    let listing = Command::new("podman")
        .args(["ps", "--all", "--filter"])
        .arg(format!("label={}", scratch.namespace.label()))
        .args([
            "--filter",
            "ancestor=localhost/agent-run-build",
            "--format",
            "{{.Names}}",
        ])
        .output()
        .unwrap();
    let containers = String::from_utf8_lossy(&listing.stdout).trim().to_owned();
    eprintln!("build containers: {containers}");
    if containers != build {
        failures.push(format!(
            "build containers: {containers:?}, expected only {build}"
        ));
    }

    // Both build, in turn, with the same daemon.
    let built = exec(&a.name, &a_root, "gradle-run build --console=plain");
    if !text(&built).contains("BUILD SUCCESSFUL") {
        failures.push(format!("A's build failed:\n{}", text(&built)));
    }
    let after_a = daemons(&build);
    let built = exec(&b.name, &b_root, "gradle-run build --console=plain");
    if !text(&built).contains("BUILD SUCCESSFUL") {
        failures.push(format!("B's build failed:\n{}", text(&built)));
    }
    let after_b = daemons(&build);
    eprintln!("Gradle daemons after A: {after_a:?}, after B: {after_b:?}");
    if after_a.len() != 1 || after_a != after_b {
        failures.push(format!(
            "the projects don't share one daemon: after A {after_a:?}, after B {after_b:?}"
        ));
    }

    // Each agent sees only its own project.
    let b_state = format!("/build-state/{}", b.project.id);
    let a_state = format!("/build-state/{}", a.project.id);
    for (name, refused) in [
        (
            "A reads B's checkout",
            exec(&a.name, &a_root, &format!("ls {}", b_root.display())),
        ),
        (
            "A reads B's build state",
            exec(&a.name, &a_root, &format!("ls {b_state}")),
        ),
        (
            "B reads A's build state",
            exec(&b.name, &b_root, &format!("ls {a_state}")),
        ),
        (
            "A reads build homes",
            exec(&a.name, &a_root, "ls /build-home"),
        ),
        (
            "A builds with a token it guessed",
            exec(
                &a.name,
                &a_root,
                "AGENT_RUN_BUILD_TOKEN=$(printf '%064d' 0) gradle-run help",
            ),
        ),
        (
            "A builds outside its checkout",
            exec(&a.name, Path::new("/tmp"), "gradle-run help"),
        ),
    ] {
        if refused.status.success() {
            failures.push(format!(
                "allowed, should be refused: {name}\n{}",
                text(&refused)
            ));
        }
    }
    let listed = exec(&a.name, &a_root, "ls /build-state");
    if String::from_utf8_lossy(&listed.stdout).trim() != a.project.id {
        failures.push(format!("A's /build-state: {}", text(&listed)));
    }
    if a.display == b.display {
        failures.push(format!("both sessions have display {}", a.display));
    }

    // Cancelling A's build leaves B's alone: A's runs until cancelled (`slow`), B's waits
    // behind it (one build at a time) and runs once A's is gone.
    let spawn = |session: &session::Session, root: &Path, task: &str| {
        Command::new("podman")
            .args(["exec", "-w"])
            .arg(root)
            .args([&session.name, "gradle-run", task, "--console=plain"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let a_build = spawn(&a, &a_root, "slow");
    std::thread::sleep(Duration::from_secs(10));
    let b_build = spawn(&b, &b_root, "build");
    std::thread::sleep(Duration::from_secs(2));
    // The agent's client goes, as when the agent interrupts it.
    let killed = Instant::now();
    exec(
        &a.name,
        Path::new("/"),
        "for p in /proc/[0-9]*; do tr '\\0' ' ' < $p/cmdline 2>/dev/null | grep -q '[g]radle-run slow' && kill $(basename $p); done",
    );
    let a_out = a_build.wait_with_output().unwrap();
    let b_out = b_build.wait_with_output().unwrap();
    let after = killed.elapsed();
    eprintln!(
        "A's build cancelled, then B's done after {} s",
        after.as_secs()
    );
    if a_out.status.success() {
        failures.push(format!("A's cancelled build succeeded:\n{}", text(&a_out)));
    }
    // `slow` sleeps two minutes: B ran without waiting for it.
    if after > Duration::from_secs(60) {
        failures.push(format!(
            "B's build was done only {} s after A's was cancelled",
            after.as_secs()
        ));
    }
    if !b_out.status.success() || !text(&b_out).contains("BUILD SUCCESSFUL") {
        failures.push(format!(
            "B's build failed after A's was cancelled:\n{}",
            text(&b_out)
        ));
    }

    a.end();
    b.end();
    let _ = fs::remove_dir_all(&a_root);
    let _ = fs::remove_dir_all(&b_root);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The namespace's build containers, by name.
fn build_containers(scratch: &common::Scratch) -> Vec<String> {
    let listing = Command::new("podman")
        .args(["ps", "--all", "--filter"])
        .arg(format!("label={}", scratch.namespace.label()))
        .args([
            "--filter",
            "ancestor=localhost/agent-run-build",
            "--format",
            "{{.Names}}",
        ])
        .output()
        .unwrap();
    let mut names: Vec<String> = String::from_utf8_lossy(&listing.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    names.sort();
    names
}

#[test]
#[ignore = "needs the Podman machine and the internet"]
fn build_containers_never_outnumber_the_setting_and_restart_between_builds() {
    let roots = [
        project_in("limit-a"),
        project_in("limit-b"),
        project_in("limit-c"),
    ];
    let mut scratch = common::Scratch::fixed("builds");
    scratch.keep.push("mirror-data");
    let policy = |containers: u32| {
        format!(
            "version = 1\n[mirror.remotes]\ncentral = \"https://repo.maven.apache.org/maven2\"\n\
             gradle-distributions = \"https://services.gradle.org/distributions\"\n\
             [builds]\ncontainers = {containers}\n"
        )
    };
    let sleep = ["sleep".to_owned(), "900".to_owned()];
    let start_all = || -> Vec<session::Session> {
        roots
            .iter()
            .map(|root| {
                session::start("claude", root, Some(&sleep), scratch.paths()).expect("starts")
            })
            .collect()
    };
    let builds = |sessions: &[session::Session], when: &str, failures: &mut Vec<String>| {
        for (session, root) in sessions.iter().zip(&roots) {
            let built = exec(&session.name, root, "gradle-run help --console=plain");
            if !text(&built).contains("BUILD SUCCESSFUL") {
                failures.push(format!(
                    "{when}: {} didn't build in {}:\n{}",
                    session.project.id,
                    session.build_container,
                    text(&built)
                ));
            }
        }
    };
    let mut failures = Vec::new();

    // One container: three projects, one build container.
    scratch.policy(&policy(1));
    let sessions = start_all();
    let containers = build_containers(&scratch);
    eprintln!("containers = 1, three projects: {containers:?}");
    if containers.len() != 1 {
        failures.push(format!("containers = 1 shows {containers:?}"));
    }
    builds(&sessions, "containers = 1", &mut failures);
    sessions.into_iter().for_each(session::Session::end);
    // No session uses it anymore: removed.
    session::restart_builds(&scratch.paths()).expect("restart --builds");
    if !build_containers(&scratch).is_empty() {
        failures.push(format!(
            "after restart --builds without sessions: {:?}",
            build_containers(&scratch)
        ));
    }

    // Two containers: the third project joins one of them, whose session keeps building.
    scratch.policy(&policy(2));
    let sessions = start_all();
    let containers = build_containers(&scratch);
    eprintln!(
        "containers = 2, three projects: {containers:?}; sessions in {:?}",
        sessions
            .iter()
            .map(|s| &s.build_container)
            .collect::<Vec<_>>()
    );
    if containers.len() != 2 {
        failures.push(format!("containers = 2 shows {containers:?}"));
    }
    builds(&sessions, "containers = 2", &mut failures);

    // Started anew between builds: the sessions keep running and building.
    let started: Vec<String> = containers
        .iter()
        .map(|c| {
            String::from_utf8_lossy(
                &Command::new("podman")
                    .args(["inspect", "--format", "{{.Id}}", c])
                    .output()
                    .unwrap()
                    .stdout,
            )
            .trim()
            .to_owned()
        })
        .collect();
    session::restart_builds(&scratch.paths()).expect("restart --builds");
    let after = build_containers(&scratch);
    for (name, id) in containers.iter().zip(&started) {
        let now = Command::new("podman")
            .args(["inspect", "--format", "{{.Id}}", name])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&now.stdout).trim() == id {
            failures.push(format!("{name} wasn't started anew"));
        }
    }
    if after != containers {
        failures.push(format!(
            "after restart --builds: {after:?}, before {containers:?}"
        ));
    }
    builds(&sessions, "after restart --builds", &mut failures);
    sessions.into_iter().for_each(session::Session::end);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
