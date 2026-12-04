//! A project's engram service in a real session: the checkout's
//! links resolve read-only, and the session commits a requested save on the host while it runs.
//! The service and its tools on their own: `crates/engram/tests/podman.rs`. On a scratch engram repository with a copy of engram-core and its built
//! jars (`AGENT_RUN_TEST_ENGRAM_CORE`, default `~/Projects/MZLA/engram-work/engram-core`).
//! Needs the Podman machine. Run with `cargo test -p agent --test engram -- --ignored`.

mod common;

use agent::session;
use common::write;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Output};

fn run(program: &str, args: &[&str], cwd: &Path) -> Output {
    // Fixture commands get none of the developer's Git configuration, templates or hooks.
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn exec(container: &str, cwd: &Path, script: &str) -> Output {
    Command::new("podman")
        .args(["exec", "-w"])
        .arg(cwd)
        .args([container, "sh", "-c", script])
        .output()
        .unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// MCP over the bridge, as the agent's CLI talks to it: newline-delimited JSON-RPC on stdio.
/// `via` is the command that connects to the server, as an agent's MCP configuration has it.
fn mcp(container: &str, via: &str, calls: &[(&str, &str)]) -> String {
    let mut lines = vec![
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#.to_owned(),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
    ];
    for (i, (tool, arguments)) in calls.iter().enumerate() {
        lines.push(format!(r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#, i + 2));
    }
    // The requests on stdin, not in the shell command: no quoting to get wrong.
    let mut child = Command::new("podman")
        .args([
            "exec",
            "-i",
            container,
            "sh",
            "-c",
            &format!("(cat; sleep 10) | {via}"),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(
        &mut child.stdin.take().unwrap(),
        (lines.join("\n") + "\n").as_bytes(),
    )
    .unwrap();
    text(&child.wait_with_output().unwrap())
}

/// A scratch engram repository with project `app` (a copy of engram-core and its built jars)
/// and a checkout linked to it the way engram links one, locked. Returns base, repository,
/// checkout and package.
fn fixture(
    name: &str,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let home = std::env::var("HOME").unwrap();
    let core = std::env::var("AGENT_RUN_TEST_ENGRAM_CORE")
        .unwrap_or(format!("{home}/Projects/MZLA/engram-work/engram-core"));
    let base = common::temp(name);
    // A scratch engram repository with one project.
    let repo = base.join("engram-work");
    fs::create_dir_all(&repo).unwrap();
    run(
        "cp",
        &["-Rpc", &core, repo.join("engram-core").to_str().unwrap()],
        &base,
    );
    let _ = fs::remove_dir_all(repo.join("engram-core/.git"));
    let _ = fs::remove_file(repo.join("engram-core/.git"));
    write(&repo.join("AGENTS.md"), "# engram\n");
    let package = repo.join("projects/app");
    write(&package.join("AGENTS.md"), "# app's engram context\n");
    write(&package.join(".memory/active-context.md"), "first state\n");
    // The package's MCP configuration as engram writes it, for agents on the host.
    write(
        &package.join(".mcp.json"),
        &format!(
            r#"{{"mcpServers":{{"engram":{{"command":"{}","args":["mcp","--package","{}"],"env":{{"ENGRAM_ROOT":"{}"}}}}}}}}"#,
            repo.join("engram-core/bin/engram").display(),
            package.display(),
            repo.display()
        ),
    );
    write(
        &package.join(".claude/skills/demo/SKILL.md"),
        "---\nname: demo\n---\nA demo skill.\n",
    );
    run("git", &["init", "-q"], &repo);
    for (key, value) in [
        ("user.name", "test"),
        ("user.email", "test@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        run("git", &["config", key, value], &repo);
    }
    run("git", &["add", "projects"], &repo);
    run("git", &["commit", "-qm", "initial"], &repo);
    // A checkout connected to it the way engram connects one: its three root entries locked,
    // a skill linked into the project's own (real) .claude folder.
    let checkout = base.join("app");
    fs::create_dir_all(checkout.join(".claude/skills")).unwrap();
    run("git", &["init", "-q"], &checkout);
    write(
        &checkout.join("AGENTS.override.md"),
        "<!-- engram:generated package=app source=AGENTS.md sha256= -->\n# app's engram context\n",
    );
    for (name, target) in [
        ("CLAUDE.local.md", "../engram-work/projects/app/AGENTS.md"),
        (".mcp.json", "../engram-work/projects/app/.mcp.json"),
        (
            ".claude/skills/demo",
            "../../../engram-work/projects/app/.claude/skills/demo",
        ),
    ] {
        symlink(target, checkout.join(name)).unwrap();
    }
    for name in ROOT_ENTRIES {
        run("chflags", &["-h", "uchg", name], &checkout);
    }

    (base, repo, checkout, package)
}

/// engram's locked entries in the fixture's checkout.
const ROOT_ENTRIES: [&str; 3] = ["AGENTS.override.md", "CLAUDE.local.md", ".mcp.json"];

fn unlock(checkout: &Path) {
    for name in ROOT_ENTRIES {
        let _ = Command::new("chflags")
            .args(["-h", "nouchg", name])
            .current_dir(checkout)
            .status();
    }
}

#[test]
#[ignore = "needs the Podman machine and engram-core's built jars"]
fn engram_reads_and_writes_through_its_service_and_saves_on_the_host() {
    let (base, repo, checkout, package) = fixture("engram");
    let scratch = common::Scratch::new("engram");
    scratch.policy(&format!(
        "version = 1\n[projects.\"{}\"]\nengram = \"{}\"\n",
        checkout.display(),
        package.display()
    ));
    let session = session::start(
        "claude",
        &checkout,
        Some(&["sleep".into(), "600".into()]),
        scratch.paths(),
    )
    .expect("session starts");
    let agent = session.name.clone();
    let service = session.project.engram_container();
    let mut failures = Vec::new();
    let mut check = |name: &str, ok: bool, detail: String| {
        if !ok {
            failures.push(format!("{name}: {detail}"));
        }
    };

    let read = exec(
        &agent,
        &checkout,
        "cat AGENTS.override.md CLAUDE.local.md .claude/skills/demo/SKILL.md",
    );
    let shown = text(&read);
    check(
        "the engram entries resolve in the container",
        read.status.success()
            && shown.contains("app's engram context")
            && shown.contains("A demo skill"),
        shown,
    );
    // Builds read the checkout too: a dangling link fails Gradle's input snapshots.
    let build = exec(
        &session.project.build_container(),
        &checkout,
        "cat CLAUDE.local.md .claude/skills/demo/SKILL.md && ! touch CLAUDE.local.md",
    );
    check(
        "the engram entries resolve read-only in the build container",
        build.status.success() && text(&build).contains("app's engram context"),
        text(&build),
    );
    for script in [
        "rm -f AGENTS.override.md",
        "rm -f CLAUDE.local.md && echo planted > CLAUDE.local.md",
        "rm -f claude.local.md",
        "echo {} > .mcp.json",
        "echo x >> CLAUDE.local.md",
        "touch .claude/skills/planted",
    ] {
        check(
            "engram's entries can't be changed",
            !exec(&agent, &checkout, script).status.success(),
            script.to_owned(),
        );
    }
    // The package's MCP configuration works in the container too: its command reaches the
    // session's engram service; engram's CLI doesn't run here.
    let cli = repo.join("engram-core/bin/engram");
    let config = text(&exec(&agent, &checkout, "cat .mcp.json"));
    check(
        "the package's MCP configuration resolves",
        config.contains(&format!("\"command\":\"{}\"", cli.display())),
        config,
    );
    let listed = mcp(
        &agent,
        &format!("{} mcp --package {}", cli.display(), package.display()),
        &[],
    );
    check(
        "the package's engram server answers in the container",
        listed.contains("\"result\"") && listed.contains("\"id\":1"),
        listed,
    );
    let save = exec(
        &agent,
        &checkout,
        &format!(
            "{} save --package {} --message x",
            cli.display(),
            package.display()
        ),
    );
    check(
        "engram's CLI doesn't run in the container",
        save.status.code() == Some(1) && text(&save).contains("runs on the host"),
        text(&save),
    );
    // engram's own test covers the tools; here a note and its save go through a session.
    mcp(
        &agent,
        "socat - UNIX-CONNECT:/run/engram/mcp.sock",
        &[
            (
                "write_memory",
                r#"{"path":".memory/active-context.md","content":"written by the agent\n"}"#,
            ),
            (
                "save_memory",
                r#"{"message":"record the agent's state\n\nBecause the test says so."}"#,
            ),
        ],
    );

    // Committed during the session, within seconds, with the agent's body.
    let mut log = String::new();
    for _ in 0..30 {
        log = text(&run("git", &["log", "--format=%B", "-1"], &repo));
        if log.contains("record the agent's state") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    check(
        "the save is committed during the session",
        log.trim() == "context(app): record the agent's state\n\nBecause the test says so.",
        log,
    );
    session.end();
    let count = text(&run("git", &["rev-list", "--count", "HEAD"], &repo));
    check("nothing is committed twice", count.trim() == "2", count);
    let gone = Command::new("podman")
        .args(["container", "exists", &service])
        .status()
        .unwrap();
    check(
        "the service goes with the pod",
        !gone.success(),
        String::new(),
    );

    unlock(&checkout);
    let _ = fs::remove_dir_all(&base);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "needs the Podman machine and engram-core's built jars"]
fn a_slow_save_at_the_end_doesnt_block_session_starts() {
    let (base, repo, checkout, package) = fixture("engram-slow");
    // A save that hangs, as one waiting for a passphrase would; engram's other commands run.
    let save = repo.join("engram-core/bin/engram");
    let real = repo.join("engram-core/bin/engram-real");
    fs::rename(&save, &real).unwrap();
    fs::write(
        &save,
        format!(
            "#!/bin/sh\n[ \"$1\" = save ] && exec sleep 20\nexec bash {} \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&save, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let scratch = common::Scratch::new("engram-slow");
    scratch.policy(&format!(
        "version = 1\n[projects.\"{}\"]\nengram = \"{}\"\n",
        checkout.display(),
        package.display()
    ));
    let session = session::start(
        "claude",
        &checkout,
        Some(&["sleep".into(), "600".into()]),
        scratch.paths(),
    )
    .expect("session starts");
    // A recorded request, so the end saves.
    let requests = scratch.base.join("state/engram").join(&session.project.id);
    fs::create_dir_all(&requests).unwrap();
    fs::write(requests.join("requests"), "record\n").unwrap();
    let ending = std::thread::spawn(move || session.end());
    // Past the container's removal (up to 5 s), into the save.
    std::thread::sleep(std::time::Duration::from_secs(8));
    let lock = fs::File::create(scratch.base.join("state/start.lock")).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut locked = false;
    while std::time::Instant::now() < deadline {
        if lock.try_lock().is_ok() {
            locked = true;
            let _ = lock.unlock();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    ending.join().unwrap();
    unlock(&checkout);
    let _ = fs::remove_dir_all(&base);
    assert!(
        locked,
        "a session start would wait for the save at another session's end"
    );
}
