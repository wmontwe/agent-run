//! Connects standard input and output to the session's browser in the build container.

fn main() -> std::process::ExitCode {
    buildrun::bridge::main(buildrun::Bridge::Browser)
}
