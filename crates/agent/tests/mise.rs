//! mise through `mise-run` in a real session: a project's locked tool (ripgrep, from its GitHub
//! releases) installed in the build container through the mirror, never from GitHub, checked
//! against the locked checksum, and run. Needs the Podman machine and the internet. The mirror's
//! volume is kept between runs. Run with `cargo test -p agent --test mise -- --ignored`.

mod common;

use agent::session;
use common::write;
use std::path::Path;
use std::process::{Command, Output};

/// ripgrep's Linux arm64 release, as `mise lock --platform linux-arm64` locks it.
const LOCK: &str = r#"lockfile_version = 5

[[tools."github:BurntSushi/ripgrep"]]
version = "14.1.1"
backend = "github:BurntSushi/ripgrep"
specifiers = ["14.1.1"]

[tools."github:BurntSushi/ripgrep"."platforms.linux-arm64"]
checksum = "sha256:c827481c4ff4ea10c9dc7a4022c8de5db34a5737cb74484d62eb94a95841ab2f"
checksum_source = "mise-versions"
url = "https://github.com/BurntSushi/ripgrep/releases/download/14.1.1/ripgrep-14.1.1-aarch64-unknown-linux-gnu.tar.gz"
url_api = "https://api.github.com/repos/BurntSushi/ripgrep/releases/assets/191354198"
"#;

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

#[test]
#[ignore = "needs the Podman machine and the internet"]
fn mise_run_installs_locked_tools_through_the_mirror() {
    let root = common::checkout("mise");
    write(
        &root.join("mise.toml"),
        "[tools]\n\"github:BurntSushi/ripgrep\" = \"14.1.1\"\n",
    );
    write(&root.join("mise.lock"), LOCK);
    let mut scratch = common::Scratch::fixed("mise");
    scratch.keep.push("mirror-data");
    scratch.policy(
        "version = 1\n[mirror.remotes]\n\
         ripgrep = \"https://github.com/BurntSushi/ripgrep/releases/download\"\n",
    );
    let mirror = scratch.namespace.name("mirror");
    let session = session::start(
        "claude",
        &root,
        Some(&["sleep".into(), "1800".into()]),
        scratch.paths(),
    )
    .expect("session starts");
    let agent = session.name.clone();
    let mut failures = Vec::new();

    let install = exec(&agent, &root, "mise-run install");
    if !install.status.success() {
        failures.push(format!("mise-run install failed:\n{}", text(&install)));
    }
    let run = exec(&agent, &root, "mise-run exec -- rg --version");
    if !text(&run).contains("ripgrep 14.1.1") {
        failures.push(format!("the tool doesn't run:\n{}", text(&run)));
    }
    let stored = exec(
        &mirror,
        Path::new("/"),
        "ls /app/data/repositories/ripgrep/14.1.1/ripgrep-14.1.1-aarch64-unknown-linux-gnu.tar.gz",
    );
    if !stored.status.success() {
        failures.push("the download didn't come through the mirror".into());
    }
    // A download that doesn't match the lock fails, mirror or not.
    write(
        &root.join("mise.lock"),
        &LOCK.replace(
            "c827481c4ff4ea10c9dc7a4022c8de5db34a5737cb74484d62eb94a95841ab2f",
            &"0".repeat(64),
        ),
    );
    let tampered = exec(
        &agent,
        &root,
        "mise-run install --force github:BurntSushi/ripgrep",
    );
    if tampered.status.success() || !text(&tampered).contains("Checksum mismatch") {
        failures.push(format!(
            "a checksum mismatch wasn't refused:\n{}",
            text(&tampered)
        ));
    }

    session.end();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
