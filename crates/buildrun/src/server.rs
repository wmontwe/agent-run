//! The build container's side: one server for the projects the container serves, at most
//! `max_concurrent` builds at once, each with the container's fixed settings, its project's
//! (from the registry, by the session's token) and the request's arguments.

use crate::registry::{self, Registry};
use crate::{
    Frame, Incoming, Request, Tool, cargo, kotlin, mise, read_incoming, wrapper, write_frame,
};
use std::io::{BufReader, Read};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// The build container's fixed layout and settings, from the environment the launcher gives
/// the container, and for a request its project's ([`Config::for_project`]).
#[derive(Debug, Clone)]
pub struct Config {
    /// The checkout, at its host path (the request's project).
    pub workspace: PathBuf,
    pub gradle_home: PathBuf,
    /// The project's build state: build folders, project cache, Kotlin's state.
    pub build_state: PathBuf,
    /// The project's own home for its builds (`~/.android`, Maven local, tools' caches);
    /// `None` before a project is chosen.
    pub home: Option<PathBuf>,
    /// Base URL of the mirror, such as `https://mirror:8443`.
    pub mirror: String,
    /// The image's JDKs, for `org.gradle.java.installations.paths`.
    pub jdks: Vec<PathBuf>,
    /// Folder of the init scripts.
    pub init_scripts: PathBuf,
    pub max_concurrent: usize,
    /// agent-run's authority for the mirror's HTTPS ([`crate::trust::CA`]); absent in tests.
    pub mirror_ca: Option<PathBuf>,
    /// The mirror's remotes, `(id, upstream URL)`, from the policy.
    pub mirror_remotes: Vec<(String, String)>,
    /// The checkout's private folders, relative: container storage at their checkout paths.
    pub private: Vec<String>,
    /// Kotlin Toolchain's JDK list on the mirror, rewritten to download every JDK through it.
    pub jdk_list: Option<String>,
    /// Runs instead of Gradle/Cargo (tests); Kotlin fixtures supply their project wrapper.
    pub command: Option<PathBuf>,
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let var = |key: &str| std::env::var(key).map_err(|_| format!("{key} is not set"));
        Ok(Config {
            // Each request's project sets these (`for_project`).
            workspace: PathBuf::new(),
            build_state: PathBuf::new(),
            home: None,
            private: Vec::new(),
            gradle_home: PathBuf::from(var("GRADLE_USER_HOME")?),
            mirror: var("AGENT_RUN_MIRROR")?,
            jdks: var("AGENT_RUN_JDKS")?
                .split(',')
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect(),
            init_scripts: PathBuf::from(var("AGENT_RUN_INIT_SCRIPTS")?),
            max_concurrent: var("AGENT_RUN_MAX_CONCURRENT")?
                .parse()
                .map_err(|_| "AGENT_RUN_MAX_CONCURRENT: not a number".to_owned())?,
            command: std::env::var_os("AGENT_RUN_BUILD_COMMAND").map(PathBuf::from),
            mirror_ca: std::env::var_os("AGENT_RUN_MIRROR_CA").map(PathBuf::from),
            mirror_remotes: remotes(&std::env::var("AGENT_RUN_MIRROR_REMOTES").unwrap_or_default()),
            jdk_list: std::env::var("AGENT_RUN_JDK_LIST")
                .ok()
                .filter(|s| !s.is_empty()),
        })
    }

    /// The settings for a build of `project`: the container's, with the project's checkout,
    /// build state, home and private folders.
    pub fn for_project(&self, project: &registry::Project) -> Config {
        Config {
            workspace: project.workspace.clone(),
            build_state: project.build_state.clone(),
            home: Some(project.home.clone()),
            private: project.private.clone(),
            ..self.clone()
        }
    }

    /// The options every build gets before the agent's own.
    pub fn options(&self) -> Vec<String> {
        let state = |rel: &str| self.build_state.join(rel).display().to_string();
        let jdks: Vec<String> = self.jdks.iter().map(|j| j.display().to_string()).collect();
        let mut options = vec![
            "--no-problems-report".into(),
            "--init-script".into(),
            self.init_scripts
                .join("redirect.init.gradle.kts")
                .display()
                .to_string(),
            "--init-script".into(),
            self.init_scripts
                .join("mirror.init.gradle.kts")
                .display()
                .to_string(),
            "--project-cache-dir".into(),
            state("project-cache"),
            format!("-Pkotlin.project.persistent.dir={}", state("kotlin")),
            format!("-Porg.gradle.java.installations.paths={}", jdks.join(",")),
        ];
        // Projects share daemons, whose `user.home` is the first build's: Maven local follows
        // the project's own home instead, a build-specific property that doesn't split them.
        if let Some(home) = &self.home {
            options.push(format!(
                "-Dmaven.repo.local={}",
                home.join(".m2/repository").display()
            ));
        }
        options
    }

    /// The environment every Gradle build gets, besides the container's: the project's
    /// checkout and build state for the redirect init script (the container serves every
    /// project; a shared daemon takes each build's environment). Android's user folder is the
    /// project's own (`~/.android` would be the shared daemon's).
    pub fn environment(&self) -> Vec<(String, String)> {
        let mut env = vec![
            (
                "SDK_TEST_BASE_URL".into(),
                format!("{}/android-sdk/", self.mirror.trim_end_matches('/')),
            ),
            (
                "AGENT_RUN_WORKSPACE".into(),
                self.workspace.display().to_string(),
            ),
            (
                "AGENT_RUN_BUILD_STATE".into(),
                self.build_state.display().to_string(),
            ),
        ];
        if let Some(home) = &self.home {
            env.push((
                "ANDROID_USER_HOME".into(),
                home.join(".android").display().to_string(),
            ));
        }
        env
    }
}

/// `id=url,id=url`, as the launcher passes the policy's mirror remotes.
fn remotes(text: &str) -> Vec<(String, String)> {
    text.split(',')
        .filter_map(|entry| entry.split_once('='))
        .map(|(id, url)| (id.to_owned(), url.to_owned()))
        .collect()
}

/// At most `max` builds at once; the others wait.
pub struct Queue {
    running: Mutex<usize>,
    freed: Condvar,
    max: usize,
}

impl Queue {
    pub fn new(max: usize) -> Queue {
        Queue {
            running: Mutex::new(0),
            freed: Condvar::new(),
            max: max.max(1),
        }
    }

    /// Takes a slot; `waiting` is called once if the build has to wait. `None` if `cancelled`
    /// became true while waiting.
    pub fn enter(&self, cancelled: &AtomicBool, waiting: impl FnOnce(usize)) -> Option<Slot<'_>> {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        let mut waiting = Some(waiting);
        while *running >= self.max {
            if let Some(tell) = waiting.take() {
                tell(*running);
            }
            if cancelled.load(Ordering::SeqCst) {
                return None;
            }
            running = self
                .freed
                .wait_timeout(running, Duration::from_millis(200))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *running += 1;
        Some(Slot(self))
    }
}

pub struct Slot<'a>(&'a Queue);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.0.freed.notify_one();
    }
}

/// The folder with the wrapper for a build started in `cwd`: the nearest one up to the
/// checkout's root, as running `gradlew` from a subfolder would find.
pub fn wrapper_root(workspace: &Path, cwd: &Path) -> Result<PathBuf, String> {
    let (workspace, cwd) = checked_cwd(workspace, cwd)?;
    let mut folder = cwd.as_path();
    loop {
        if folder.join("gradlew").is_file() {
            return Ok(folder.to_path_buf());
        }
        if folder == workspace {
            return Err(format!(
                "no gradlew in {} or above it in the checkout",
                cwd.display()
            ));
        }
        folder = folder.parent().unwrap_or(&workspace);
    }
}

pub(crate) fn checked_cwd(workspace: &Path, cwd: &Path) -> Result<(PathBuf, PathBuf), String> {
    let cwd = cwd
        .canonicalize()
        .map_err(|e| format!("{}: {e}", cwd.display()))?;
    let workspace = workspace
        .canonicalize()
        .map_err(|e| format!("{}: {e}", workspace.display()))?;
    if !cwd.starts_with(&workspace) {
        return Err(format!(
            "{} is outside the checkout {}",
            cwd.display(),
            workspace.display()
        ));
    }
    Ok((workspace, cwd))
}

/// Serves one connection: reads the request, runs the build, streams it back.
pub fn handle(
    stream: UnixStream,
    config: &Config,
    registry: &Registry,
    queue: &Queue,
    installs: &Mutex<()>,
) {
    let Ok(reader) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader);
    let incoming = read_incoming(&mut reader);
    // A browser or display stream: no build, no queue.
    if let Ok(Incoming::Bridge(bridge, token)) = &incoming {
        crate::bridge::serve(stream, reader, *bridge, token, registry);
        return;
    }
    let writer = Arc::new(Mutex::new(stream));
    let send = |frame: Frame| {
        let mut out = writer.lock().unwrap_or_else(|e| e.into_inner());
        let _ = write_frame(&mut *out, &frame);
    };
    let request = match incoming {
        Ok(Incoming::Build(request)) => request,
        Ok(Incoming::Bridge(..)) => unreachable!("served above"),
        Err(e) => {
            send(Frame::Err(
                format!("build server: bad request: {e}; restart the project if its build image is outdated\n")
                    .into_bytes(),
            ));
            send(Frame::Exit(1));
            return;
        }
    };
    let say = |text: String| {
        send(Frame::Err(
            format!("{}: {text}\n", request.tool.client()).into_bytes(),
        ));
    };
    // The client disconnecting (Ctrl+C) cancels: nothing else arrives after the request.
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let cancelled = cancelled.clone();
        thread::spawn(move || {
            let mut byte = [0u8; 1];
            while matches!(reader.read(&mut byte), Ok(n) if n > 0) {}
            cancelled.store(true, Ordering::SeqCst);
        });
    }
    // The project and the display are the session's, by its token: never the request's.
    let result = registry
        .session(&request.token)
        .and_then(|(session, project)| {
            let build = Build {
                request: &request,
                config: &config.for_project(&project),
                display: session.display.as_deref(),
            };
            run(&build, registry, queue, installs, &cancelled, &send, &say)
        });
    let code = match result {
        Ok(code) => code,
        Err(e) => {
            say(e);
            1
        }
    };
    send(Frame::Exit(code));
}

/// One build: the request, with its project's settings and its session's display.
struct Build<'a> {
    request: &'a Request,
    config: &'a Config,
    display: Option<&'a str>,
}

/// Names each running build's marker in the registry.
static BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn run(
    build: &Build,
    registry: &Registry,
    queue: &Queue,
    installs: &Mutex<()>,
    cancelled: &AtomicBool,
    send: &(dyn Fn(Frame) + Sync),
    say: &(dyn Fn(String) + Sync),
) -> Result<i32, String> {
    let (request, config) = (build.request, build.config);
    let (workspace, cwd) = checked_cwd(&config.workspace, Path::new(&request.cwd))?;
    let root = match request.tool {
        Tool::Gradle => wrapper_root(&workspace, &cwd)?,
        Tool::Cargo | Tool::Mise => workspace.clone(),
        Tool::Kotlin => kotlin::wrapper_root(&workspace, &cwd)?,
    };
    let Some(_slot) = queue.enter(cancelled, |running| {
        say(format!(
            "waiting: {running} build(s) running in this build container (builds.max-concurrent = {})",
            queue.max
        ))
    }) else {
        return Ok(130);
    };
    // While it holds a slot: the launcher recreates the container only when none runs.
    let _running = registry.running(&format!("{}", BUILDS.fetch_add(1, Ordering::SeqCst)));
    if request.tool == Tool::Gradle && config.command.is_none() {
        // One install at a time; a cancelled request stops waiting, and stops installing.
        let mut told = false;
        let _one = loop {
            match installs.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) if cancelled.load(Ordering::SeqCst) => {
                    return Ok(130);
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if !told {
                        say("waiting for another build's Gradle installation".into());
                        told = true;
                    }
                    thread::sleep(Duration::from_millis(50))
                }
            }
        };
        if let Some(message) =
            wrapper::install(&root, &config.gradle_home, &config.mirror, cancelled, say)?
        {
            say(message);
        }
    }
    if cancelled.load(Ordering::SeqCst) {
        return Ok(130);
    }
    let mut command = if request.tool == Tool::Kotlin {
        let (mut downloads, missing) = kotlin::downloads(&config.mirror, &config.mirror_remotes);
        if let Some(list) = &config.jdk_list {
            kotlin::use_jdk_list(&mut downloads, list);
        }
        for upstream in missing {
            say(format!(
                "no mirror remote for {upstream} in the policy's mirror.remotes: Kotlin Toolchain can't download from it"
            ));
        }
        kotlin::command(
            &workspace,
            &config.build_state,
            &cwd,
            &[],
            &downloads,
            &config.private,
        )?
    } else {
        match &config.command {
            Some(stand_in) => Command::new(stand_in),
            None => match request.tool {
                Tool::Gradle => {
                    let mut c = Command::new(root.join("gradlew"));
                    c.args(config.options());
                    c
                }
                Tool::Cargo => Command::new("/opt/cargo/bin/cargo"),
                Tool::Mise => Command::new(mise::MISE),
                Tool::Kotlin => unreachable!("Kotlin command prepared above"),
            },
        }
    };
    match request.tool {
        Tool::Gradle => {
            command.envs(config.environment());
        }
        Tool::Cargo => cargo::configure(&mut command, &workspace, &config.build_state, &cwd),
        Tool::Mise => mise::configure(
            &mut command,
            &workspace,
            &config.build_state,
            &config.mirror,
            &config.mirror_remotes,
            config.mirror_ca.as_deref(),
        ),
        Tool::Kotlin => {}
    }
    command
        .args(&request.args)
        .current_dir(&cwd)
        .stdin(Stdio::null());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    match build.display {
        Some(display) => command.env("DISPLAY", display),
        None => command.env_remove("DISPLAY"),
    };
    // The project's own home: tools' caches and settings under `~` stay the project's.
    if let Some(home) = &config.home {
        command.env("HOME", home);
    }
    // Its own process group: what the build starts goes with it. Gradle's daemons leave the
    // group (they detach), so the container's shared daemons stay.
    command.process_group(0);
    let mut child = command.spawn().map_err(|e| {
        format!(
            "starting {}: {e}; if the build image is outdated, run `agent restart`",
            request.tool.client()
        )
    })?;
    let group = child.id() as i32;
    let (output, received) = mpsc::channel();
    for (pipe, is_out) in [
        (
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
            true,
        ),
        (
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
            false,
        ),
    ] {
        let Some(mut pipe) = pipe else { continue };
        let output = output.clone();
        thread::spawn(move || {
            let mut buffer = vec![0; 1 << 14];
            while let Ok(n) = pipe.read(&mut buffer) {
                if n == 0
                    || output
                        .send(if is_out {
                            Frame::Out(buffer[..n].to_vec())
                        } else {
                            Frame::Err(buffer[..n].to_vec())
                        })
                        .is_err()
                {
                    break;
                }
            }
        });
    }
    drop(output);
    let status = loop {
        forward_for(&received, Duration::from_millis(50), send);
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => break Err(format!("waiting for the build: {e}")),
        }
        if cancelled.load(Ordering::SeqCst) {
            // Gradle's daemon cancels the build when its client goes.
            group::kill(group);
        }
    };
    // What the build left running goes too; its output is forwarded until the pipes close,
    // for a bounded time: a process that left the group mustn't hold the slot.
    group::kill(group);
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Ok(frame) = received.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        send(frame);
    }
    group::reap(group);
    Ok(status?.code().unwrap_or(130))
}

// A busy output stream must not postpone cancellation until it becomes quiet.
fn forward_for(received: &mpsc::Receiver<Frame>, until: Duration, send: &(dyn Fn(Frame) + Sync)) {
    let deadline = Instant::now() + until;
    while Instant::now() < deadline {
        match received.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(frame) => send(frame),
            Err(_) => break,
        }
    }
}

/// A build's process group.
mod group {
    use rustix::process::{Pid, Signal, WaitOptions, kill_process_group, waitpgid};

    pub fn kill(group: i32) {
        if let Some(group) = Pid::from_raw(group) {
            let _ = kill_process_group(group, Signal::KILL);
        }
    }

    /// Collects the group's processes that became the server's (it's the container's first
    /// process), so they don't stay as zombies. Nothing to collect elsewhere.
    pub fn reap(group: i32) {
        let Some(group) = Pid::from_raw(group) else {
            return;
        };
        for _ in 0..20 {
            match waitpgid(group, WaitOptions::NOHANG) {
                Ok(Some(_)) => continue,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn continuous_output_yields_to_status_and_cancellation_checks() {
        let (output, received) = mpsc::channel();
        for _ in 0..30 {
            output.send(Frame::Out(vec![b'x'])).unwrap();
        }
        forward_for(&received, Duration::from_millis(10), &|_| {
            thread::sleep(Duration::from_millis(2));
        });
        assert!(
            received.try_recv().is_ok(),
            "forwarding drained a busy stream without yielding"
        );
    }

    #[test]
    fn finds_the_nearest_wrapper_inside_the_checkout() {
        let root = std::env::temp_dir().join(format!("buildrun-root-{}", std::process::id()));
        fs::create_dir_all(root.join("app/src")).unwrap();
        fs::create_dir_all(root.join("tools/build-logic")).unwrap();
        fs::write(root.join("gradlew"), "").unwrap();
        fs::write(root.join("tools/build-logic/gradlew"), "").unwrap();
        let root = root.canonicalize().unwrap();
        assert_eq!(wrapper_root(&root, &root.join("app/src")).unwrap(), root);
        assert_eq!(
            wrapper_root(&root, &root.join("tools/build-logic")).unwrap(),
            root.join("tools/build-logic")
        );
        assert!(
            wrapper_root(&root.join("app"), &root.join("app/src"))
                .unwrap_err()
                .contains("no gradlew")
        );
        assert!(
            wrapper_root(&root.join("app"), &root)
                .unwrap_err()
                .contains("outside the checkout")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_queue_lets_max_builds_run_and_tells_the_others() {
        let queue = Arc::new(Queue::new(1));
        let told = Arc::new(AtomicUsize::new(0));
        let first = queue
            .enter(&AtomicBool::new(false), |_| {
                panic!("the first build doesn't wait")
            })
            .unwrap();
        let waiter = {
            let (queue, told) = (queue.clone(), told.clone());
            thread::spawn(move || {
                let slot = queue.enter(&AtomicBool::new(false), |running| {
                    assert_eq!(running, 1);
                    told.fetch_add(1, Ordering::SeqCst);
                });
                slot.is_some()
            })
        };
        thread::sleep(Duration::from_millis(300));
        assert_eq!(told.load(Ordering::SeqCst), 1);
        drop(first);
        assert!(waiter.join().unwrap());
        let cancelled = AtomicBool::new(true);
        let held = queue.enter(&AtomicBool::new(false), |_| {}).unwrap();
        assert!(
            queue.enter(&cancelled, |_| {}).is_none(),
            "a cancelled build leaves the queue"
        );
        drop(held);
    }

    #[test]
    fn every_build_gets_the_fixed_settings() {
        let config = Config {
            workspace: "/w".into(),
            gradle_home: "/gradle".into(),
            build_state: "/build-state".into(),
            home: None,
            mirror: "https://mirror:8443".into(),
            jdks: vec!["/opt/jdk/17".into(), "/opt/jdk/21".into()],
            init_scripts: "/etc/agent-run".into(),
            max_concurrent: 1,
            command: None,
            mirror_ca: None,
            mirror_remotes: remotes("central=https://repo.maven.apache.org/maven2"),
            private: Vec::new(),
            jdk_list: None,
        };
        let options = config.options().join(" ");
        assert!(options.contains("--no-problems-report"));
        assert!(options.contains("--init-script /etc/agent-run/redirect.init.gradle.kts --init-script /etc/agent-run/mirror.init.gradle.kts"));
        assert!(options.contains("--project-cache-dir /build-state/project-cache"));
        assert!(options.contains("-Pkotlin.project.persistent.dir=/build-state/kotlin"));
        assert!(options.contains("-Porg.gradle.java.installations.paths=/opt/jdk/17,/opt/jdk/21"));
        let env = config.environment();
        assert!(env.contains(&(
            "SDK_TEST_BASE_URL".into(),
            "https://mirror:8443/android-sdk/".into()
        )));
        assert!(!env.iter().any(|(key, _)| key == "ANDROID_USER_HOME"));
        // The redirect init script's: the container has no project of its own.
        assert!(env.contains(&("AGENT_RUN_WORKSPACE".into(), "/w".into())));
        assert!(env.contains(&("AGENT_RUN_BUILD_STATE".into(), "/build-state".into())));
    }
}
