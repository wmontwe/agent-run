//! Agents run builds in the shared build container, over a Unix socket.
//!
//! The protocol is line-based. The client sends a versioned `gradle-run`, `cargo-run`,
//! `kotlin-run` or `mise-run` greeting, then `token`, `cwd` and `arg` fields (`key\tvalue`,
//! values escaped), then `run`. The token names the session (see [`registry`]): the server
//! takes the project and the display from it, never from the request. The server answers with frames:
//! `out <n>` or `err <n>` followed by n bytes, and finally `exit <code>`. A client that
//! disconnects cancels its build.

pub mod bridge;
mod cargo;
pub mod client;
pub mod cold;
pub mod kotlin;
mod mise;
pub mod registry;
pub mod server;
pub mod trust;
pub mod wrapper;

use std::io::{self, BufRead, Write};

/// Where the build server listens, in the container, and where agents' containers find it.
pub const DEFAULT_SOCKET: &str = "/run/agent-run-build/build.sock";
/// A build backend, not a caller-supplied executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tool {
    #[default]
    Gradle,
    Cargo,
    Kotlin,
    Mise,
}

impl Tool {
    pub fn client(self) -> &'static str {
        match self {
            Self::Gradle => "gradle-run",
            Self::Cargo => "cargo-run",
            Self::Kotlin => "kotlin-run",
            Self::Mise => "mise-run",
        }
    }

    fn hello(self) -> &'static str {
        match self {
            Self::Gradle => "gradle-run 2",
            Self::Cargo => "cargo-run 2",
            Self::Kotlin => "kotlin-run 2",
            Self::Mise => "mise-run 2",
        }
    }
}

/// A stream to one of the session's own things in the build container, instead of a build: its
/// browser's MCP server (`browser-run`) or its X display (`display-run`). See [`bridge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bridge {
    Browser,
    Display,
}

impl Bridge {
    pub fn client(self) -> &'static str {
        match self {
            Self::Browser => "browser-run",
            Self::Display => "display-run",
        }
    }

    fn hello(self) -> &'static str {
        match self {
            Self::Browser => "browser-run 1",
            Self::Display => "display-run 1",
        }
    }
}

/// What arrives on the socket: a build, or a bridge for the session with this token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    Build(Request),
    Bridge(Bridge, String),
}

/// What a client asks for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Request {
    pub tool: Tool,
    /// The session's token.
    pub token: String,
    pub cwd: String,
    pub args: Vec<String>,
}

fn escape(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('\n', "%0A")
        .replace('\t', "%09")
        .replace('\r', "%0D")
}

fn unescape(value: &str) -> String {
    value
        .replace("%0A", "\n")
        .replace("%09", "\t")
        .replace("%0D", "\r")
        .replace("%25", "%")
}

pub fn write_request(out: &mut impl Write, request: &Request) -> io::Result<()> {
    let mut text = format!(
        "{}\ntoken\t{}\ncwd\t{}\n",
        request.tool.hello(),
        escape(&request.token),
        escape(&request.cwd)
    );
    for arg in &request.args {
        text += &format!("arg\t{}\n", escape(arg));
    }
    text += "run\n";
    out.write_all(text.as_bytes())?;
    out.flush()
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// A bridge's request: its greeting, the session's token, `run`.
pub fn write_bridge(out: &mut impl Write, bridge: Bridge, token: &str) -> io::Result<()> {
    out.write_all(format!("{}\ntoken\t{}\nrun\n", bridge.hello(), escape(token)).as_bytes())?;
    out.flush()
}

pub fn read_request(input: &mut impl BufRead) -> io::Result<Request> {
    match read_incoming(input)? {
        Incoming::Build(request) => Ok(request),
        Incoming::Bridge(bridge, _) => Err(invalid(format!(
            "{} isn't a build request",
            bridge.client()
        ))),
    }
}

/// Reads a build's request or a bridge's.
pub fn read_incoming(input: &mut impl BufRead) -> io::Result<Incoming> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    let tool = match line.trim_end() {
        "gradle-run 2" => Tool::Gradle,
        "cargo-run 2" => Tool::Cargo,
        "kotlin-run 2" => Tool::Kotlin,
        "mise-run 2" => Tool::Mise,
        "browser-run 1" => return read_bridge(input, Bridge::Browser),
        "display-run 1" => return read_bridge(input, Bridge::Display),
        other => return Err(invalid(format!("unsupported build request: {other:?}"))),
    };
    let mut request = Request {
        tool,
        ..Request::default()
    };
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Err(invalid("request ended early"));
        }
        let line = line.trim_end_matches('\n');
        if line == "run" {
            return Ok(Incoming::Build(request));
        }
        let (key, value) = line
            .split_once('\t')
            .ok_or_else(|| invalid(format!("bad field: {line:?}")))?;
        let value = unescape(value);
        match key {
            "token" => request.token = value,
            "cwd" => request.cwd = value,
            "arg" => request.args.push(value),
            _ => return Err(invalid(format!("unknown field: {key}"))),
        }
    }
}

fn read_bridge(input: &mut impl BufRead, bridge: Bridge) -> io::Result<Incoming> {
    let mut token = None;
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Err(invalid("request ended early"));
        }
        match line.trim_end_matches('\n').split_once('\t') {
            None if line == "run\n" => break,
            Some(("token", value)) => token = Some(unescape(value)),
            _ => return Err(invalid(format!("bad field: {line:?}"))),
        }
    }
    let token = token.ok_or_else(|| invalid("no token"))?;
    Ok(Incoming::Bridge(bridge, token))
}

/// One frame of the server's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Out(Vec<u8>),
    Err(Vec<u8>),
    Exit(i32),
}

pub fn write_frame(out: &mut impl Write, frame: &Frame) -> io::Result<()> {
    match frame {
        Frame::Out(bytes) | Frame::Err(bytes) => {
            let kind = if matches!(frame, Frame::Out(_)) {
                "out"
            } else {
                "err"
            };
            out.write_all(format!("{kind} {}\n", bytes.len()).as_bytes())?;
            out.write_all(bytes)?;
        }
        Frame::Exit(code) => out.write_all(format!("exit {code}\n").as_bytes())?,
    }
    out.flush()
}

/// The next frame, or `None` when the server closed the connection.
pub fn read_frame(input: &mut impl BufRead) -> io::Result<Option<Frame>> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let (kind, number) = line
        .trim_end()
        .split_once(' ')
        .ok_or_else(|| invalid(format!("bad frame: {line:?}")))?;
    let number: i64 = number
        .parse()
        .map_err(|_| invalid(format!("bad frame: {line:?}")))?;
    match kind {
        "exit" => Ok(Some(Frame::Exit(number as i32))),
        "out" | "err" => {
            let mut bytes = vec![0; usize::try_from(number).map_err(|_| invalid("bad length"))?];
            input.read_exact(&mut bytes)?;
            Ok(Some(if kind == "out" {
                Frame::Out(bytes)
            } else {
                Frame::Err(bytes)
            }))
        }
        _ => Err(invalid(format!("bad frame: {line:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_survive_any_argument() {
        let request = Request {
            tool: Tool::Gradle,
            cwd: "/work/app\twith tab".into(),
            token: "0123456789abcdef0123456789abcdef".into(),
            args: vec![
                ":app:test".into(),
                "--tests".into(),
                "a%b\nc".into(),
                String::new(),
            ],
        };
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        assert_eq!(read_request(&mut wire.as_slice()).unwrap(), request);
        assert!(read_request(&mut "hello\n".as_bytes()).is_err());
        assert!(
            read_request(&mut "gradle-run 2\ncwd\t/x\n".as_bytes()).is_err(),
            "no run line"
        );
        assert!(
            read_request(&mut "gradle-run 1\ncwd\t/x\nrun\n".as_bytes()).is_err(),
            "version 1 carried the display, not a token: refused"
        );
    }

    #[test]
    fn cargo_has_its_own_protocol_and_preserves_argument_boundaries() {
        let request = Request {
            tool: Tool::Cargo,
            cwd: "/work/λ".into(),
            token: String::new(),
            args: vec![
                "+1.99.1".into(),
                "test".into(),
                "".into(),
                "a\tb\nc%0A".into(),
            ],
        };
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        assert!(wire.starts_with(b"cargo-run 2\n"));
        assert_eq!(read_request(&mut wire.as_slice()).unwrap(), request);
        assert!(read_request(&mut b"cargo-run 3\nrun\n".as_slice()).is_err());
        assert!(read_request(&mut b"sh 1\nrun\n".as_slice()).is_err());
        assert_eq!(
            read_request(&mut b"gradle-run 2\ncwd\t/work\nrun\n".as_slice())
                .unwrap()
                .tool,
            Tool::Gradle
        );
    }

    #[test]
    fn kotlin_requests_are_distinct_and_preserve_plugin_arguments() {
        let request = Request {
            tool: Tool::Kotlin,
            cwd: "/work/project".into(),
            token: "fedcba9876543210fedcba9876543210".into(),
            args: vec![
                "do".into(),
                "custom".into(),
                "--module".into(),
                "a b".into(),
                "".into(),
                "λ\t%".into(),
            ],
        };
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        assert!(wire.starts_with(b"kotlin-run 2\n"));
        assert_eq!(read_request(&mut wire.as_slice()).unwrap(), request);
        assert!(read_request(&mut b"kotlin-run 1\nrun\n".as_slice()).is_err());
    }

    #[test]
    fn mise_requests_are_their_own() {
        let request = Request {
            tool: Tool::Mise,
            cwd: "/work/project".into(),
            token: String::new(),
            args: vec!["exec".into(), "--".into(), "rg".into(), "--version".into()],
        };
        let mut wire = Vec::new();
        write_request(&mut wire, &request).unwrap();
        assert!(wire.starts_with(b"mise-run 2\n"));
        assert_eq!(read_request(&mut wire.as_slice()).unwrap(), request);
    }

    #[test]
    fn frames_carry_bytes_and_the_exit_status() {
        let mut wire = Vec::new();
        for frame in [
            Frame::Out(b"line\n".to_vec()),
            Frame::Err(vec![0, 255, b'\n']),
            Frame::Exit(-1),
        ] {
            write_frame(&mut wire, &frame).unwrap();
        }
        let mut input = wire.as_slice();
        assert_eq!(
            read_frame(&mut input).unwrap(),
            Some(Frame::Out(b"line\n".to_vec()))
        );
        assert_eq!(
            read_frame(&mut input).unwrap(),
            Some(Frame::Err(vec![0, 255, b'\n']))
        );
        assert_eq!(read_frame(&mut input).unwrap(), Some(Frame::Exit(-1)));
        assert_eq!(read_frame(&mut input).unwrap(), None);
    }
}
