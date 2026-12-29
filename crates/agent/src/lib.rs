//! agent-run's launcher as a library: the steps the `agent` command runs, in order, usable by
//! the integration tests without a terminal. Each step's logic lives in its own crate.

pub mod approve;
pub mod cleanup;
pub mod images;
pub mod init;
pub mod knowledge;
pub mod moved;
pub mod services;
pub mod session;
pub mod signals;

use podman::Namespace;
use policy::Policy;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Where agent-run's configuration and state live, and the namespace of its Podman objects.
pub struct Paths {
    /// The user's configuration: the policy, the global instructions.
    pub config: PathBuf,
    /// What agent-run keeps: the agents' homes (logins).
    pub data: PathBuf,
    pub policy: PathBuf,
    pub state: PathBuf,
    /// What it downloads again when lost: the knowledge folder's checkouts.
    pub cache: PathBuf,
    pub agent_home: PathBuf,
    pub instructions: PathBuf,
    pub knowledge: PathBuf,
    /// What `agent knowledge` keeps in the knowledge folder (`knowledge.toml`).
    pub knowledge_list: PathBuf,
    pub namespace: Namespace,
}

impl Paths {
    /// Everything in one folder: `$AGENT_RUN_HOME` (tests, scratch setups).
    pub fn new(base: &Path, agent: &str) -> Paths {
        Paths::split(base, base, &base.join("state"), &base.join("cache"), agent)
    }

    /// The XDG layout: what the user writes in `config`, what agent-run keeps (agent homes) in
    /// `data`, what it can recreate in `state`, what it downloads again (knowledge) in `cache`.
    fn split(config: &Path, data: &Path, state: &Path, cache: &Path, agent: &str) -> Paths {
        Paths {
            config: config.to_path_buf(),
            data: data.to_path_buf(),
            policy: config.join("policy.toml"),
            instructions: config.join("instructions.md"),
            agent_home: data.join(agent).join("home"),
            knowledge: cache.join("knowledge"),
            knowledge_list: config.join("knowledge.toml"),
            state: state.to_path_buf(),
            cache: cache.to_path_buf(),
            namespace: Namespace::default(),
        }
    }

    /// The XDG base directories' `agent-run` folders, or everything in `$AGENT_RUN_HOME`;
    /// Podman objects in `$AGENT_RUN_NAMESPACE` if set (tests of the public command).
    pub fn from_env(agent: &str) -> Result<Paths, String> {
        let mut paths = match std::env::var_os("AGENT_RUN_HOME") {
            Some(base) => Paths::new(&PathBuf::from(base), agent),
            None => {
                let home = home_dir()?;
                let dir = |variable: &str, default: &str| {
                    xdg_dir(std::env::var_os(variable), &home, default).join("agent-run")
                };
                let (config, data, state, cache) = (
                    dir("XDG_CONFIG_HOME", ".config"),
                    dir("XDG_DATA_HOME", ".local/share"),
                    dir("XDG_STATE_HOME", ".local/state"),
                    dir("XDG_CACHE_HOME", ".cache"),
                );
                Paths::split(&config, &data, &state, &cache, agent)
            }
        };
        if let Ok(namespace) = std::env::var("AGENT_RUN_NAMESPACE") {
            paths.namespace = podman::Namespace::new(&namespace);
        }
        Ok(paths)
    }

    pub fn load_policy(&self) -> Result<Policy, String> {
        if !self.policy.exists() {
            return Err(format!(
                "no policy at {}; create it with `agent init AGENT`, such as `agent init claude`, or using docs/configuration.md",
                self.policy.display()
            ));
        }
        policy::load(&self.policy, &home_dir()?).map_err(|e| e.to_string())
    }

    /// A project's engram save requests, committed on the host when a session ends.
    pub fn engram_requests(&self, id: &str) -> PathBuf {
        self.state.join("engram").join(id)
    }

    /// The command agents find at engram's path in a project's containers.
    pub fn engram_command(&self, id: &str) -> PathBuf {
        self.state.join("engram-command").join(id)
    }

    /// Each ended session's peak memory use, one line each (`agent memory`).
    pub fn memory_log(&self) -> PathBuf {
        self.state.join("memory.tsv")
    }

    /// Which of the host's Android SDK licenses a project's SDK volume has.
    pub fn licenses(&self, id: &str) -> PathBuf {
        self.state.join(format!("{id}.licenses"))
    }
}

/// An XDG base directory: the variable when it holds an absolute path (the specification has
/// relative ones ignored), else its default under the home.
fn xdg_dir(value: Option<std::ffi::OsString>, home: &Path, default: &str) -> PathBuf {
    value
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(default))
}

/// Prints each step with its duration, so a slow start is visible.
pub struct Progress {
    started: Instant,
}

impl Progress {
    pub fn start() -> Progress {
        Progress {
            started: Instant::now(),
        }
    }

    pub fn step<T>(
        &mut self,
        name: &str,
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let started = Instant::now();
        // Nothing more is acquired once the launcher was told to stop.
        if crate::signals::stopped() {
            return Err(format!(
                "stopped before {name}: the launcher was told to stop"
            ));
        }
        let mut result = f();
        // For tests of failed starts: fail right after the named step succeeded.
        if result.is_ok() && std::env::var("AGENT_RUN_FAIL_AFTER").as_deref() == Ok(name) {
            result = Err(format!("failure injected after {name}"));
        }
        let status = if result.is_ok() { "" } else { " failed" };
        eprintln!(
            "agent-run: {name}{status} ({} ms)",
            started.elapsed().as_millis()
        );
        result
    }

    pub fn total(&self) -> u128 {
        self.started.elapsed().as_millis()
    }
}

/// Asks a yes/no question at the terminal; `None` without one (scripts, tests), so the caller
/// decides what that means. Ctrl-C ends the wait: the launcher records it instead of dying, and
/// a read restarted after the signal would wait for Enter, so the answer is read on a thread.
pub fn ask(question: &str) -> Result<Option<bool>, String> {
    use std::io::{IsTerminal, Write};
    use std::sync::mpsc;
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Ok(None);
    }
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let (sender, answers) = mpsc::channel();
    std::thread::spawn(move || {
        let mut answer = String::new();
        let _ = sender.send(std::io::stdin().read_line(&mut answer).map(|_| answer));
    });
    let answer = loop {
        if signals::stopped() {
            eprintln!();
            return Err(
                "stopped while waiting for an answer: the launcher was told to stop".into(),
            );
        }
        match answers.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(answer) => break answer.map_err(|e| format!("reading the answer: {e}"))?,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break String::new(),
        }
    };
    Ok(Some(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes")))
}

/// `agent memory`: the recorded sessions' peak memory use against the policy's limit.
pub fn memory(paths: &Paths) -> Result<(), String> {
    let limit = paths.load_policy()?.agent_memory;
    print!("{}", sessions::memory::summary(&paths.memory_log(), limit)?);
    Ok(())
}

pub fn home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_owned())
}

/// The repository this launcher was built from: the image sources live there.
pub fn repository() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

#[cfg(test)]
mod paths_tests {
    use super::*;

    #[test]
    fn xdg_directories_take_absolute_variables_only() {
        let home = Path::new("/Users/me");
        assert_eq!(xdg_dir(None, home, ".config"), home.join(".config"));
        assert_eq!(
            xdg_dir(Some("/elsewhere".into()), home, ".config"),
            PathBuf::from("/elsewhere")
        );
        assert_eq!(
            xdg_dir(Some("relative".into()), home, ".local/state"),
            home.join(".local/state")
        );
    }

    #[test]
    fn layouts_put_config_data_and_state_apart() {
        let paths = Paths::split(
            Path::new("/c"),
            Path::new("/d"),
            Path::new("/s"),
            Path::new("/k"),
            "pi",
        );
        assert_eq!(paths.policy, PathBuf::from("/c/policy.toml"));
        assert_eq!(paths.instructions, PathBuf::from("/c/instructions.md"));
        assert_eq!(paths.agent_home, PathBuf::from("/d/pi/home"));
        // Downloaded again when lost: the cache, not the data agent-run keeps.
        assert_eq!(paths.knowledge, PathBuf::from("/k/knowledge"));
        assert_eq!(paths.knowledge_list, PathBuf::from("/c/knowledge.toml"));
        assert_eq!(paths.state, PathBuf::from("/s"));
        assert_eq!(paths.cache, PathBuf::from("/k"));
        // One folder, as before: tests and scratch setups.
        let one = Paths::new(Path::new("/b"), "pi");
        assert_eq!(
            (one.policy, one.agent_home, one.state, one.knowledge),
            (
                "/b/policy.toml".into(),
                "/b/pi/home".into(),
                "/b/state".into(),
                "/b/cache/knowledge".into()
            )
        );
    }
}
