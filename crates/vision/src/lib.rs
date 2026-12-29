//! A session's display and browser in the build container: Xvfb, numbered among all of the
//! namespace's sessions (the build container serves every project), started and stopped with
//! the session (`agent-run-display` in the build image), and a Playwright MCP server the build
//! server starts for each `browser-run` connection. Agents reach both through the build socket,
//! by their session's token.

use pod::Project;
use podman::{Object, Podman};

/// The label with a session's display number, on its container.
pub const DISPLAY_LABEL: &str = "agent-run.display";

/// The smallest display number no session of the namespace uses, running or stopped (its launcher
/// still collects its status and cleans up). Called under the start lock, so two sessions never
/// pick the same one.
pub fn free_display(podman: &Podman, project: &Project) -> Result<u32, String> {
    let err = |e: podman::PodmanError| e.to_string();
    let names = podman
        .run(&[
            "ps",
            "--all",
            "--filter",
            &format!("label={}", project.namespace.label()),
            "--format",
            "{{.Names}}",
        ])
        .map_err(err)?;
    let mut used = Vec::new();
    for name in names.lines().filter(|n| !n.is_empty()) {
        // `ps` can't index labels in its template; `inspect` can.
        if let Some(n) = podman
            .labels(Object::Container, name)
            .map_err(err)?
            .get(DISPLAY_LABEL)
            .and_then(|n| n.parse::<u32>().ok())
        {
            used.push(n);
        }
    }
    Ok((1..).find(|n| !used.contains(n)).unwrap_or(1))
}

/// What the session's container gets: its display as a label (for [`free_display`]) and as
/// `DISPLAY`.
pub fn container_args(display: u32) -> Vec<String> {
    vec![
        "--label".into(),
        format!("{DISPLAY_LABEL}={display}"),
        "-e".into(),
        format!("DISPLAY=:{display}"),
    ]
}

/// The browser's MCP server for the agent's configuration: `browser-run` over standard input
/// and output, which the build server connects to a browser of the session's own (by its token).
pub fn browser_server() -> (String, Vec<String>) {
    ("browser-run".into(), vec![])
}

/// Starts the session's display in its build container.
pub fn start(podman: &Podman, container: &str, display: u32) -> Result<(), String> {
    podman
        .run(&[
            "exec",
            "-d",
            container,
            "agent-run-display",
            "start",
            &display.to_string(),
        ])
        .map(|_| ())
        .map_err(|e| format!("starting the session's display: {e}"))
}

/// Makes `DISPLAY` work in the session's container: X clients connect to a socket there, and
/// each connection goes through `display-run` to the session's display in the build container.
/// The containers share no network, so X's own sockets don't reach.
pub fn connect(podman: &Podman, session: &str, display: u32) -> Result<(), String> {
    let script = format!(
        "mkdir -p /tmp/.X11-unix && exec socat UNIX-LISTEN:/tmp/.X11-unix/X{display},fork,mode=0700,unlink-early EXEC:display-run"
    );
    podman
        .run(&["exec", "-d", session, "sh", "-c", &script])
        .map(|_| ())
        .map_err(|e| format!("connecting the session's display: {e}"))
}

/// Stops the session's display.
pub fn stop(podman: &Podman, container: &str, display: u32) -> Result<(), String> {
    podman
        .run(&[
            "exec",
            container,
            "agent-run-display",
            "stop",
            &display.to_string(),
        ])
        .map(|_| ())
        .map_err(|e| format!("stopping the session's display: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_display_has_its_own_browser() {
        assert_eq!(
            container_args(2),
            ["--label", "agent-run.display=2", "-e", "DISPLAY=:2"]
        );
        assert_eq!(browser_server(), ("browser-run".to_owned(), vec![]));
    }
}
