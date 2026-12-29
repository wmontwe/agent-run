//! The shared build container's command: serves `gradle-run`, `cargo-run`, `kotlin-run` and
//! `mise-run` on a Unix socket agents' containers mount. With arguments, the launcher's
//! commands through `podman exec`: which projects it serves and which sessions may build
//! (see `buildrun::registry`).

use buildrun::DEFAULT_SOCKET;
use buildrun::registry::{self, Registry};
use buildrun::server::{Config, Queue, handle};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let registry = Registry::new(registry::dir_from_env());
    if args == ["cold-start"] {
        return match cold_start() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("gradle-run-server: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if !args.is_empty() {
        return command(&registry, &args);
    }
    // Before anything runs: nothing an earlier container's builds left lasts.
    if std::env::var("AGENT_RUN_COLD_START").as_deref() == Ok("1")
        && let Err(e) = cold_start()
    {
        eprintln!("gradle-run-server: {e}");
        return ExitCode::FAILURE;
    }
    let config = match Config::from_env() {
        Ok(config) => Arc::new(config),
        Err(e) => {
            eprintln!("gradle-run-server: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Before serving: every build's JVM and curl reach the mirror over HTTPS.
    if let Some(ca) = &config.mirror_ca {
        let Some(jdk) = config.jdks.last() else {
            eprintln!("gradle-run-server: no JDK for the trust store (AGENT_RUN_JDKS is empty)");
            return ExitCode::FAILURE;
        };
        if let Err(e) = buildrun::trust::prepare(jdk, ca) {
            eprintln!("gradle-run-server: {e}");
            return ExitCode::FAILURE;
        }
    }
    let socket = std::env::var("AGENT_RUN_BUILD_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET.into());
    // A socket left by an earlier server in the same volume.
    let _ = std::fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("gradle-run-server: {socket}: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Agents' containers connect as the same user; a token decides what they may build.
    let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
    let registry = Arc::new(registry);
    let queue = Arc::new(Queue::new(config.max_concurrent));
    let installs = Arc::new(Mutex::new(()));
    eprintln!("gradle-run-server: listening on {socket}");
    for stream in listener.incoming().flatten() {
        let (config, registry, queue, installs) = (
            config.clone(),
            registry.clone(),
            queue.clone(),
            installs.clone(),
        );
        std::thread::spawn(move || handle(stream, &config, &registry, &queue, &installs));
    }
    ExitCode::SUCCESS
}

/// The launcher's commands. A new project's Kotlin Toolchain JDK catalog is refreshed as it
/// joins, as it was when its own container started.
fn command(registry: &Registry, args: &[String]) -> ExitCode {
    let status = registry::command(registry, args).and_then(|status| {
        if let [kind, action, id, ..] = args
            && (kind.as_str(), action.as_str()) == ("project", "add")
        {
            refresh_catalog(registry, id)?;
        }
        Ok(status)
    });
    match status {
        Ok(0) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("gradle-run-server: {e}");
            ExitCode::FAILURE
        }
    }
}

fn refresh_catalog(registry: &Registry, id: &str) -> Result<(), String> {
    if std::env::var("AGENT_RUN_JDK_LIST").map_or(true, |s| s.is_empty()) {
        return Ok(());
    }
    let project = registry.project(id).map_err(|e| e.to_string())?;
    buildrun::kotlin::refresh_jdk_catalog_cache(
        &project.workspace,
        &project.build_state,
        &project.private,
    )
    .map_err(|e| format!("refreshing Kotlin Toolchain JDK catalog cache: {e}"))
}

/// A clean cold start of `HOME` and `GRADLE_USER_HOME` (see `buildrun::cold`).
fn cold_start() -> Result<(), String> {
    let var = |key: &str| {
        std::env::var(key)
            .map(std::path::PathBuf::from)
            .map_err(|_| format!("{key} is not set"))
    };
    let report = buildrun::cold::start(&var("HOME")?, &var("GRADLE_USER_HOME")?)?;
    eprintln!("gradle-run-server: {report}");
    Ok(())
}
