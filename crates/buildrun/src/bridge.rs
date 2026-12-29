//! A session's browser and display, through the build socket. The session's token names it: the
//! server connects the stream to that session's X display, or starts a browser MCP server for
//! it, answers `ok` (or `error\t<message>`), then copies bytes both ways until either side ends.
//! Agents' containers don't share the build container's network, so this is their only way to
//! them, and a token reaches only its own session's.

use crate::registry::Registry;
use crate::{Bridge, DEFAULT_SOCKET, write_bridge};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Playwright's MCP server over stdio (`build-image/browser-mcp`); `AGENT_RUN_BROWSER` in tests.
const BROWSER: &str = "/usr/local/bin/browser-mcp";
/// Where Xvfb listens for display `:n`; `AGENT_RUN_X_SOCKETS` in tests.
const X_SOCKETS: &str = "/tmp/.X11-unix";

fn setting(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

/// Names each browser's scratch home.
static BROWSERS: AtomicU64 = AtomicU64::new(0);

/// Serves a bridge whose request was read through `reader`, which may hold bytes already sent.
pub fn serve(
    mut stream: UnixStream,
    reader: BufReader<UnixStream>,
    bridge: Bridge,
    token: &str,
    registry: &Registry,
) {
    let target = registry.session(token).and_then(|(session, project)| {
        let display = session.display.ok_or_else(|| {
            "this session has no display; end the session and start it again".to_owned()
        })?;
        match bridge {
            Bridge::Display => connect_display(&display).map(Target::Display),
            Bridge::Browser => start_browser(&display, &project.build_state).map(Target::Browser),
        }
    });
    let target = match target {
        Ok(target) => target,
        Err(e) => {
            let _ = stream.write_all(format!("error\t{}\n", e.replace('\n', " ")).as_bytes());
            return;
        }
    };
    if stream.write_all(b"ok\n").is_err() {
        return;
    }
    match target {
        Target::Display(x) => {
            let (Ok(to_x), Ok(from_x)) = (x.try_clone(), stream.try_clone()) else {
                return;
            };
            let up = thread::spawn(move || {
                copy(reader, &to_x);
                let _ = to_x.shutdown(Shutdown::Write);
            });
            copy(&x, &from_x);
            let _ = from_x.shutdown(Shutdown::Both);
            let _ = x.shutdown(Shutdown::Both);
            let _ = up.join();
        }
        Target::Browser(mut browser) => {
            let (Some(stdin), Some(stdout)) =
                (browser.child.stdin.take(), browser.child.stdout.take())
            else {
                return;
            };
            let browser = Arc::new(Mutex::new(browser));
            let up = {
                let browser = browser.clone();
                thread::spawn(move || {
                    let mut stdin = stdin;
                    copy(reader, &mut stdin);
                    drop(stdin);
                    // The agent went: its browser answers what it has and ends, or is stopped.
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline {
                        let mut browser = browser.lock().unwrap_or_else(|e| e.into_inner());
                        if !matches!(browser.child.try_wait(), Ok(None)) {
                            break;
                        }
                        drop(browser);
                        thread::sleep(Duration::from_millis(100));
                    }
                    // Chromium's processes hold the browser's output open after it ends: the
                    // whole group goes, so the stream ends too.
                    browser.lock().unwrap_or_else(|e| e.into_inner()).stop();
                })
            };
            copy(stdout, &stream);
            let _ = stream.shutdown(Shutdown::Both);
            let _ = up.join();
        }
    }
}

enum Target {
    Display(UnixStream),
    Browser(Browser),
}

/// A browser started for one connection, stopped and its scratch home removed with it.
struct Browser {
    child: Child,
    home: PathBuf,
}

impl Browser {
    /// Stops the browser and everything it started: it leads its own process group.
    fn stop(&mut self) {
        if let Some(group) = rustix::process::Pid::from_raw(self.child.id() as i32) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = self.child.wait();
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// `:n` as the session has it, checked.
fn display_number(display: &str) -> Result<u32, String> {
    display
        .strip_prefix(':')
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("the session's display {display:?} isn't :<number>"))
}

fn connect_display(display: &str) -> Result<UnixStream, String> {
    let socket = format!(
        "{}/X{}",
        setting("AGENT_RUN_X_SOCKETS", X_SOCKETS),
        display_number(display)?
    );
    UnixStream::connect(&socket).map_err(|e| {
        format!(
            "the session's display {display} doesn't answer ({socket}: {e}); end the session and start it again"
        )
    })
}

/// Screenshots go to the project's build state, which its agents read.
fn start_browser(display: &str, build_state: &Path) -> Result<Browser, String> {
    let number = display_number(display)?;
    let screenshots = build_state
        .join("screenshots")
        .join(format!("display-{number}"));
    // Chromium needs a writable home; the container's root is read-only.
    let home = PathBuf::from(format!(
        "/tmp/agent-run-browser-{}-{}",
        std::process::id(),
        BROWSERS.fetch_add(1, Ordering::SeqCst)
    ));
    for dir in [&screenshots, &home] {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let child = Command::new(setting("AGENT_RUN_BROWSER", BROWSER))
        .arg(&screenshots)
        .env("HOME", &home)
        .env("DISPLAY", display)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("starting the browser: {e}"))?;
    Ok(Browser { child, home })
}

/// Copies until either side ends, flushing as bytes arrive: MCP and X both wait for answers.
fn copy(mut from: impl Read, mut to: impl Write) {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if to
                    .write_all(&buffer[..n])
                    .and_then(|()| to.flush())
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

/// `browser-run` and `display-run`: connect standard input and output to the session's browser
/// or display.
pub fn main(bridge: Bridge) -> ExitCode {
    match run(bridge) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{}: {message}", bridge.client());
            ExitCode::FAILURE
        }
    }
}

fn run(bridge: Bridge) -> Result<(), String> {
    let socket = std::env::var("AGENT_RUN_BUILD_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET.into());
    let token = std::env::var("AGENT_RUN_BUILD_TOKEN")
        .map_err(|_| "AGENT_RUN_BUILD_TOKEN is not set; run it from an agent-run session")?;
    let mut stream = UnixStream::connect(&socket)
        .map_err(|e| format!("the build container doesn't answer on {socket}: {e}"))?;
    write_bridge(&mut stream, bridge, &token).map_err(|e| format!("sending the request: {e}"))?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut answer = String::new();
    reader
        .read_line(&mut answer)
        .map_err(|e| format!("reading the answer: {e}"))?;
    match answer.trim_end_matches('\n').split_once('\t') {
        _ if answer == "ok\n" => {}
        Some(("error", message)) => return Err(message.to_owned()),
        // A build server that doesn't know bridges answers as to a build: say what it said.
        _ if answer.starts_with("err ") => {
            let length: usize = answer[4..].trim().parse().unwrap_or(0);
            let mut text = vec![0u8; length.min(4096)];
            let _ = reader.read_exact(&mut text);
            return Err(format!(
                "{}; the build image is probably older than this client: rebuild it, then `agent shutdown` and start the session again",
                String::from_utf8_lossy(&text).trim()
            ));
        }
        _ => {
            return Err(
                "the build container closed the connection; if its image is outdated, run `agent shutdown` and start the session again".into(),
            );
        }
    }
    let up = stream.try_clone().map_err(|e| e.to_string())?;
    thread::spawn(move || {
        copy(io::stdin().lock(), &up);
        let _ = up.shutdown(Shutdown::Write);
    });
    copy(reader, io::stdout().lock());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_are_numbers() {
        assert_eq!(display_number(":7"), Ok(7));
        assert!(display_number("7").is_err());
        assert!(display_number(":7/../x").is_err());
    }
}
