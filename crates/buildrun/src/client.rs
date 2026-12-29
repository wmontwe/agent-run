//! Shared command client. Disconnecting the stream cancels the request.

use crate::{DEFAULT_SOCKET, Frame, Request, Tool, read_frame, write_request};
use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;

pub fn main(tool: Tool) -> ExitCode {
    match run(tool) {
        Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
        Err(message) => {
            eprintln!("{}: {message}", tool.client());
            ExitCode::FAILURE
        }
    }
}

fn run(tool: Tool) -> Result<i32, String> {
    let socket = std::env::var("AGENT_RUN_BUILD_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET.into());
    // The session's token: the server knows the project and the display by it.
    let token = std::env::var("AGENT_RUN_BUILD_TOKEN")
        .map_err(|_| "AGENT_RUN_BUILD_TOKEN is not set; run builds from an agent-run session")?;
    let mut stream = UnixStream::connect(&socket)
        .map_err(|e| format!("the build container doesn't answer on {socket}: {e}"))?;
    let cwd = std::env::current_dir().map_err(|e| format!("current folder: {e}"))?;
    let request = Request {
        tool,
        token,
        cwd: cwd
            .to_str()
            .ok_or("the current folder's name isn't UTF-8")?
            .to_owned(),
        args: std::env::args().skip(1).collect(),
    };
    write_request(&mut stream, &request).map_err(|e| format!("sending the request: {e}"))?;
    let mut input = BufReader::new(stream);
    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    loop {
        match read_frame(&mut input).map_err(|e| format!("reading the build's output: {e}"))? {
            Some(Frame::Out(bytes)) => {
                let _ = out.write_all(&bytes).and_then(|()| out.flush());
            }
            Some(Frame::Err(bytes)) => {
                let _ = err.write_all(&bytes);
            }
            Some(Frame::Exit(code)) => return Ok(code),
            None => {
                return Err(
                    "the build container closed the connection before the build ended; if its image is outdated, run `agent restart`".into(),
                );
            }
        }
    }
}
