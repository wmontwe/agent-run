//! A session's display and browser on their own: the display started in a build container
//! running the build server, used from an agent's container that shares no network with it,
//! through `display-run` and `browser-run` with the session's token, stopped again. Needs the
//! Podman machine, `localhost/agent-run-build` and an agent image (`AGENT_RUN_TEST_IMAGE`,
//! default `localhost/agent-run-claude`).
//! Run with `cargo test -p vision -- --ignored`.

use pod::Project;
use podman::{Namespace, Podman};
use std::path::Path;
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::Duration;

/// The session's token, as the launcher would make it.
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn exec(container: &str, env: &[&str], script: &str) -> Output {
    let mut command = Command::new("podman");
    command.arg("exec");
    for value in env {
        command.args(["-e", value]);
    }
    command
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

/// MCP over `browser-run`, as the agent's CLI talks to it: input stays open long enough for
/// the answers.
fn browser(client: &str, calls: &[(&str, &str)]) -> String {
    let mut lines = vec![
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#.to_owned(),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
    ];
    for (i, (tool, arguments)) in calls.iter().enumerate() {
        lines.push(format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#,
            i + 2
        ));
    }
    let script = format!(
        "{{ printf '%s\\n' {}; sleep {}; }} | browser-run",
        lines
            .iter()
            .map(|l| format!("'{l}'"))
            .collect::<Vec<_>>()
            .join(" "),
        10 + 20 * calls.len()
    );
    text(&exec(client, &[], &script))
}

const WINDOW: &str = "import javax.swing.*; public class Window { public static void main(String[] a) throws Exception { \
    SwingUtilities.invokeLater(() -> { JFrame f = new JFrame(\"agent-run-window\"); f.setSize(400, 300); f.setVisible(true); }); Thread.sleep(120000); } }";

/// Removes the test's namespace when the test ends, also when it fails.
struct Cleanup(Namespace);

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.0.remove_all(&Podman::default(), &[]);
    }
}

#[test]
#[ignore = "needs the Podman machine and the images"]
fn a_display_and_browser_start_serve_and_stop() {
    let podman = Podman::default();
    let ns = Namespace::new(&format!("vision-test-{}", std::process::id()));
    let _cleanup = Cleanup(ns.clone());
    let project = Project::new(&ns, Path::new("/x/app"));
    let build = builds::container(&ns, 1);
    let client = ns.name("client");
    let sockets = ns.name("sockets");
    let agent_image = std::env::var("AGENT_RUN_TEST_IMAGE")
        .unwrap_or_else(|_| "localhost/agent-run-claude".to_owned());
    podman
        .run(&["volume", "create", "--label", &ns.label(), &sockets])
        .unwrap();
    let socket_mount = format!("{sockets}:/run/agent-run-build");
    // The build server, with what it needs to start; /build-state is a tmpfs here.
    podman
        .run(&[
            "run",
            "-d",
            "--name",
            &build,
            "--label",
            &ns.label(),
            "--read-only",
            "--tmpfs",
            "/build-state",
            "-v",
            &socket_mount,
            "-e",
            "GRADLE_USER_HOME=/tmp/gradle",
            "-e",
            "AGENT_RUN_MIRROR=http://mirror:8080",
            "-e",
            "AGENT_RUN_JDKS=/opt/jdk/21",
            "-e",
            "AGENT_RUN_INIT_SCRIPTS=/etc/agent-run",
            "-e",
            "AGENT_RUN_MAX_CONCURRENT=1",
            "-e",
            "AGENT_RUN_REGISTRY=/tmp/agent-run-builds",
            "--entrypoint",
            "/usr/local/bin/gradle-run-server",
            "localhost/agent-run-build",
        ])
        .unwrap();
    // No network at all: the socket is its only way to the build container.
    podman
        .run(&[
            "run",
            "-d",
            "--name",
            &client,
            "--label",
            &ns.label(),
            "--network",
            "none",
            "-v",
            &format!("{socket_mount}:ro"),
            "-e",
            &format!("AGENT_RUN_BUILD_TOKEN={TOKEN}"),
            "--entrypoint",
            "sleep",
            &agent_image,
            "600",
        ])
        .unwrap();
    sleep(Duration::from_secs(1));
    let display = 2;
    let state = builds::build_state(&project);
    for args in [
        vec!["project", "add", &project.id, "/x/app", &state, "/tmp/home"],
        vec!["session", "add", TOKEN, &project.id, ":2"],
    ] {
        let mut command = vec!["exec", &build, "gradle-run-server"];
        command.extend(args);
        podman.run(&command).unwrap();
    }
    let mut failures = Vec::new();
    let mut check = |name: &str, ok: bool, detail: String| {
        if !ok {
            failures.push(format!("{name}: {detail}"));
        }
    };

    vision::start(&podman, &build, display).unwrap();
    vision::connect(&podman, &client, display).unwrap();
    exec(
        &build,
        &[],
        "mkdir -p /tmp/site && echo '<title>agent-run-page</title>' > /tmp/site/index.html",
    );
    Command::new("podman")
        .args([
            "exec",
            "-d",
            &build,
            "/opt/jdk/21/bin/jwebserver",
            "-b",
            "127.0.0.1",
            "-p",
            "8800",
            "-d",
            "/tmp/site",
        ])
        .output()
        .unwrap();
    exec(&build, &[], &format!("echo '{WINDOW}' > /tmp/Window.java"));
    Command::new("podman")
        .args([
            "exec",
            "-d",
            "-e",
            "DISPLAY=:2",
            &build,
            "/opt/jdk/21/bin/java",
            "/tmp/Window.java",
        ])
        .output()
        .unwrap();
    sleep(Duration::from_secs(8));

    let page = browser(
        &client,
        &[
            ("browser_navigate", r#"{"url":"http://localhost:8800/"}"#),
            ("browser_take_screenshot", "{}"),
        ],
    );
    check(
        "the browser opens a page on the build container's localhost",
        page.contains("agent-run-page"),
        page.chars().take(400).collect(),
    );
    check(
        "the screenshot comes back as an image",
        page.contains("image/png") || page.contains("image/jpeg"),
        String::new(),
    );
    let shots = exec(
        &build,
        &[],
        &format!(
            "ls -R {state}/screenshots; find {state}/screenshots/display-2 -name '*.png' -size +0 | grep -q ."
        ),
    );
    check(
        "screenshots land in the project's build state",
        shots.status.success(),
        text(&shots),
    );
    let windows = text(&exec(&client, &["DISPLAY=:2"], "xwininfo -root -tree"));
    check(
        "the window shows on the display",
        windows.contains("agent-run-window"),
        windows.chars().take(300).collect(),
    );
    let shot = exec(
        &client,
        &["DISPLAY=:2"],
        "scrot /tmp/screen.png && test -s /tmp/screen.png",
    );
    check(
        "scrot captures the display",
        shot.status.success(),
        text(&shot),
    );
    for bridge in ["display-run", "browser-run"] {
        let refused = exec(
            &client,
            &[&format!("AGENT_RUN_BUILD_TOKEN={}", "f".repeat(32))],
            &format!("echo | {bridge}"),
        );
        check(
            &format!("{bridge} with another token reaches nothing"),
            !refused.status.success() && text(&refused).contains("isn't registered"),
            text(&refused),
        );
    }
    let tcp = exec(&build, &[], "bash -c 'echo > /dev/tcp/127.0.0.1/6002'");
    check(
        "the display doesn't listen on TCP",
        !tcp.status.success(),
        String::new(),
    );

    vision::stop(&podman, &build, display).unwrap();
    sleep(Duration::from_secs(1));
    let display_gone = exec(&client, &["DISPLAY=:2"], "xwininfo -root");
    check(
        "stop ends the display",
        !display_gone.status.success(),
        String::new(),
    );

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
