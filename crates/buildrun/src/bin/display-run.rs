//! Connects standard input and output to the session's display in the build container.

fn main() -> std::process::ExitCode {
    buildrun::bridge::main(buildrun::Bridge::Display)
}
