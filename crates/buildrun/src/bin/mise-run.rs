//! Run the project's locked mise tools in its build container.

fn main() -> std::process::ExitCode {
    buildrun::client::main(buildrun::Tool::Mise)
}
