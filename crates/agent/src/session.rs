//! One agent session: the steps in order, each done by its crate.

use crate::services::{self, Services};
use crate::{Paths, Progress, home_dir, images, repository};
use mountplan::Plan;
use pod::{Project, Ready, Setup};
use podman::Podman;
use policy::Policy;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// A started session: its container runs the agent's command, released by the gate.
pub struct Session {
    pub name: String,
    /// The project's engram setup, if the policy links it, and the thread committing its saves.
    engram: Option<(engram::Engram, Saver)>,
    /// The agent it runs, and the thread sampling its memory use while it runs.
    agent: String,
    meter: Option<Meter>,
    /// Its display (and browser) in the build container.
    pub display: u32,
    /// The build container that runs its builds, display and browser.
    pub build_container: String,
    pub project: Project,
    pub plan: Plan,
    slot: Slot,
    policy: Policy,
    paths: Paths,
    image: String,
    podman: Podman,
}

/// What a session owns beside the pod it shares: its container, whose name (by display number)
/// reserves the slot until it's removed, the display and browser, its proxy identity, its
/// files and secret. Released under the start lock, container last, so a start never picks the
/// slot while parts of it remain.
struct Slot {
    name: String,
    display: u32,
    session_dir: PathBuf,
    /// The session's proxy user, once it has one: what it reaches is its agent's.
    proxy_user: Option<String>,
    /// The session's build container and token, once the container knows it.
    build_token: Option<(String, String)>,
}

impl Slot {
    fn release(&self, podman: &Podman, paths: &Paths) {
        if let Some((container, token)) = &self.build_token {
            let _ = builds::remove_session(podman, container, token);
            let _ = vision::stop(podman, container, self.display);
        }
        if let Some(user) = &self.proxy_user {
            Services::forget(paths, user);
        }
        // The session's root-owned file, if its agent needed one; nothing to do otherwise.
        let _ = podman.run(&["secret", "rm", &self.name]);
        let _ = fs::remove_dir_all(&self.session_dir);
        let _ = podman.run(&["rm", "--force", "--time", "5", &self.name]);
    }
}

/// Starts `agent` (or `command` instead of its CLI) in the checkout's pod: the checks and the
/// plan, the pod, the shared services and the build container, the session's display and
/// browser, then the session's container behind the gate, released only once its mounts match
/// the plan.
pub fn start(
    agent: &str,
    checkout: &Path,
    command: Option<&[String]>,
    paths: Paths,
) -> Result<Session, String> {
    let session = prepare(agent, checkout, command, paths)?;
    if let Err(e) = mountplan::release(&session.podman, &session.name) {
        session.end();
        return Err(e);
    }
    Ok(session)
}

/// Like [`start`], but leaves the command held by the gate: [`Session::run`] attaches the
/// terminal first, then releases it, so nothing it prints or returns is missed.
pub fn prepare(
    agent: &str,
    checkout: &Path,
    command: Option<&[String]>,
    paths: Paths,
) -> Result<Session, String> {
    let cli = agents::Agent::parse(agent).ok_or_else(|| format!("unknown agent {agent}"))?;
    let mut progress = Progress::start();
    let podman = Podman::default();
    // A fresh setup: the defaults, shown, and written after a yes.
    if !paths.policy.exists() {
        crate::init::offer(&paths, cli, crate::ask)?;
    }
    let mut policy = progress.step("policy", || paths.load_policy())?;
    let project = Project::new(&paths.namespace, checkout);
    let home = home_dir()?;
    // Before anything is built: a session that reaches nothing can't even log in.
    if check_network(
        cli,
        &project,
        &paths,
        &policy,
        &home,
        command.is_none(),
        crate::ask,
    )? {
        policy = paths.load_policy()?;
    }
    if policy.for_project(checkout).engram.is_none()
        && let Some(package) = crate::approve::linked_package(checkout)
        && offer_engram(&podman, &project, &package, &paths)?
    {
        policy = paths.load_policy()?;
    }
    offer_ide_fix(checkout)?;

    progress.step("rootless Podman", || match podman.is_rootless() {
        Ok(true) => Ok(()),
        Ok(false) => Err(
            "Podman runs rootful; agent-run needs rootless Podman (--userns keep-id)".to_owned(),
        ),
        Err(e) => Err(e.to_string()),
    })?;
    let fresh = progress.step("checkout and plan", || {
        workspace::check_location(checkout).map_err(|e| e.to_string())?;
        let rules = &policy.workspace;
        let rules = workspace::Rules {
            mask: &rules.mask,
            read_only: &rules.read_only,
            private: &rules.private,
        };
        let inspection = workspace::inspect(checkout, &rules).map_err(|e| e.to_string())?;
        workspace::check_ide(checkout).map_err(|e| e.to_string())?;
        workspace::check_git(checkout, &inspection, &home).map_err(|e| e.to_string())?;
        if let Some(engram) = policy.for_project(checkout).engram {
            workspace::check_engram(checkout, engram).map_err(|e| e.to_string())?;
        }
        mountplan::plan(checkout, &inspection, &project.state_volume()).map_err(|e| e.to_string())
    })?;
    let sdk_dir = workspace::sdk_dir(checkout, &home).map_err(|e| e.to_string())?;
    // What the start acquires stops once the launcher is told to; cleanup doesn't.
    let cleanup = podman;
    let podman = cleanup.cancelled_by(crate::signals::stopped);
    let engram = policy
        .for_project(checkout)
        .engram
        .map(engram::Engram::resolve)
        .transpose()?;
    let save_requests = paths.engram_requests(&project.id);
    let rules_hash = mountplan::rules_hash_with_committed(
        &policy.workspace.mask,
        &policy.workspace.read_only,
        &policy.workspace.private,
        &policy.workspace.committed_mask,
    );
    progress.step("images", || images::ensure(&podman, &repository(), agent))?;

    let image = images::agent(agent);
    let (plan, slot) = {
        // Pod setup and container starts run one at a time (see pod::lock).
        let _lock =
            pod::lock_unless(&paths.state, crate::signals::stopped).map_err(|e| e.to_string())?;
        // From the pod on: if anything fails, the pod goes again, unless another session runs in
        // it (a start that fails must not leave a pod behind).
        let rest = (|| -> Result<_, String> {
            let plan = progress.step("pod", || {
                // Before the pod: once its volumes exist, cleanup must know their checkout.
                pod::record(&paths.state, &project).map_err(|e| e.to_string())?;
                let setup = Setup { state_dir: &paths.state, helper_image: &image };
                let (plan, ready) = pod::ensure_committed(&podman, &project, fresh, &rules_hash, &setup, &policy.workspace.committed_mask).map_err(|e| e.to_string())?;
                if let Ready::Reused { unprotected, changed } = &ready {
                    if !unprotected.is_empty() {
                        eprintln!("agent-run: not protected until `agent restart` (the pod started before they existed): {}", unprotected.join(", "));
                    }
                    if !changed.is_empty() {
                        eprintln!("agent-run: {} show the files committed when the pod started; `agent restart` refreshes them once no session runs", changed.join(", "));
                    }
                }
                Ok(plan)
            })?;
            let build_identity = Services::build_identity(&paths)?;
            progress.step("services", || {
                Services::new(&podman, &paths).start(&policy, &paths, &project.network())
            })?;
            let build_container = progress.step("build container", || {
                let mirror_ca = services::mirror_tls(&paths).ca_cert();
                let licenses = paths.licenses(&project.id);
                let settings = build_settings(
                    &policy,
                    &build_identity,
                    &mirror_ca,
                    sdk_dir.clone(),
                    &home,
                    &licenses,
                );
                let running = build_sessions(&podman, &paths, policy.build_containers);
                let joining = builds::Member {
                    project: &project,
                    plan: &plan,
                    sdk_dir: sdk_dir.clone(),
                    link_mounts: engram
                        .as_ref()
                        .map(engram::Engram::link_mounts)
                        .unwrap_or_default(),
                    container: container_of(&running, &project),
                };
                let others = build_members(&podman, &paths, &policy, &home)?;
                let others: Vec<builds::Member> = others
                    .iter()
                    .filter(|(other, ..)| other.id != project.id)
                    .map(|(project, plan, sdk_dir, link_mounts)| builds::Member {
                        project,
                        plan,
                        sdk_dir: sdk_dir.clone(),
                        link_mounts: link_mounts.clone(),
                        container: container_of(&running, project),
                    })
                    .collect();
                let ready = builds::ensure(
                    &podman,
                    &joining,
                    &others,
                    &settings,
                    false,
                    crate::signals::stopped,
                )?;
                if ready.created {
                    restore_sessions(&podman, &paths, &running, &ready.container);
                }
                Ok(ready.container)
            })?;
            if let Some(engram) = &engram {
                progress.step("engram", || {
                    engram.ensure(&podman, &project, images::BUILD, &save_requests)
                })?;
            }
            // The display number is unique among the namespace's sessions: it names the session.
            let display = vision::free_display(&podman, &project)?;
            let name = project.session_container(agent, display);
            let mut slot = Slot {
                session_dir: paths.state.join("sessions").join(&name),
                name: name.clone(),
                display,
                proxy_user: None,
                build_token: None,
            };
            let started = (|| -> Result<(), String> {
                let (proxy_user, proxy_url) = Services::identity(&paths, agent)?;
                slot.proxy_user = Some(proxy_user.clone());
                let token = builds::token()?;
                // Kept on the host, so a build container started anew learns it again.
                save_build_session(
                    &slot.session_dir,
                    &BuildSession {
                        name: name.clone(),
                        token: token.clone(),
                        checkout: project.checkout.clone(),
                        display,
                        container: build_container.clone(),
                    },
                )?;
                builds::add_session(&podman, &build_container, &project, &token, display)?;
                slot.build_token = Some((build_container.clone(), token.clone()));
                progress.step("display and browser", || {
                    vision::start(&podman, &build_container, display)
                })?;
                progress.step("container", || {
                    let host = sessions::Host {
                        agent_home: paths.agent_home.clone(),
                        instructions: paths.instructions.clone(),
                        knowledge: paths.knowledge.clone(),
                    };
                    let mut extra = vision::container_args(display);
                    extra.extend(builds::agent_args(&project, &build_container, &token));
                    let (browser, browser_args) = vision::browser_server();
                    let mut servers = vec![agents::Server::Stdio {
                        name: "playwright".into(),
                        command: browser,
                        args: browser_args,
                    }];
                    if let Some(engram) = &engram {
                        extra.extend(
                            engram.agent_args(&project, &paths.engram_command(&project.id))?,
                        );
                        let (command, args) = engram::Engram::bridge();
                        servers.push(agents::Server::Stdio {
                            name: "engram".into(),
                            command,
                            args,
                        });
                    }
                    let launch = cli.launch(&servers, &paths.agent_home)?;
                    // A file that must belong to root: a Podman secret, removed with the session.
                    if let Some((content, target)) = &launch.root_file {
                        secret(&podman, &name, content)?;
                        extra.extend([
                            "--secret".into(),
                            format!("{name},type=mount,target={target},uid=0,gid=0,mode=0444"),
                        ]);
                    }
                    let mut instructions_extra = vec![
                        builds::INSTRUCTIONS,
                        egress::INSTRUCTIONS,
                        relay::INSTRUCTIONS,
                        ::knowledge::INSTRUCTIONS,
                        sessions::GIT_INSTRUCTIONS,
                    ];
                    if sessions::ignores_top_level_memory() {
                        instructions_extra.push(sessions::MEMORY_IGNORED_INSTRUCTIONS);
                    }
                    if engram.is_some() {
                        instructions_extra.push(engram::Engram::SAVE_INSTRUCTIONS);
                    }
                    if engram.is_some() && !cli.reads_engram_entry() {
                        instructions_extra.push(engram::Engram::INSTRUCTIONS);
                    }
                    if builds::uses_mise(checkout) {
                        instructions_extra.push(builds::MISE_INSTRUCTIONS);
                    }
                    extra.extend([
                        "--label".into(),
                        format!("{}={agent}", services::AGENT_LABEL),
                        "--label".into(),
                        format!("{}={proxy_user}", services::PROXY_USER_LABEL),
                    ]);
                    let settings = sessions::Settings {
                        name: &name,
                        image: &image,
                        memory: policy.agent_memory,
                        cpus: policy.agent_cpus,
                        relay_url: relay::URL,
                        proxy_url: &proxy_url,
                        extra,
                        instructions_at: cli.instructions(),
                        instructions_extra: &instructions_extra,
                        env: &launch.env,
                        files: &launch.files,
                        session_dir: &slot.session_dir,
                    };
                    let command = command.map(<[String]>::to_vec).unwrap_or(launch.command);
                    let args = sessions::run_args(&project, &plan, &host, &settings, &command)?;
                    podman.run(&args).map(|_| ()).map_err(|e| e.to_string())?;
                    vision::connect(&podman, &name, display)?;
                    // The session's own rules, before the gate releases it.
                    Services::new(&podman, &paths).rules(&paths)
                })
            })();
            if let Err(e) = started {
                slot.release(&cleanup, &paths);
                return Err(e);
            }
            Ok((plan, slot))
        })();
        match rest {
            Ok(acquired) => acquired,
            Err(e) => {
                let setup = Setup {
                    state_dir: &paths.state,
                    helper_image: &image,
                };
                if let Ok(true) = pod::remove_if_idle(&cleanup, &project, &setup) {
                    let _ = forget_pod(&cleanup, &paths, &project, Some(&policy));
                }
                return Err(e);
            }
        }
    };
    let engram = engram.map(|e| {
        let saver = Saver::start(e.clone(), save_requests.clone());
        (e, saver)
    });
    let session = Session {
        name: slot.name.clone(),
        agent: agent.to_owned(),
        meter: None,
        display: slot.display,
        build_container: slot
            .build_token
            .as_ref()
            .map(|(container, _)| container.clone())
            .unwrap_or_default(),
        slot,
        engram,
        project,
        plan,
        policy,
        paths,
        image,
        podman: cleanup,
    };
    if let Err(e) = progress.step("mount verification", || {
        mountplan::check_mounts(&session.podman, &session.name, &session.plan)
    }) {
        session.end();
        return Err(e);
    }
    eprintln!("agent-run: {agent} ready after {} ms", progress.total());
    Ok(session)
}

/// What the gate prints while it holds a session's command (`agent-run-gate attach`).
const ANNOUNCE: &[u8] = b"\x1b_agent-run-gate\x1b\\";

impl Session {
    /// For a session from [`prepare`]: attaches the terminal, releases the command once the
    /// gate's announcement arrives through the attachment (then nothing the command prints is
    /// missed), waits for it and ends the session. Returns the command's exit status (`podman
    /// attach` doesn't). No detach keys: Claude uses Ctrl-P.
    pub fn run(mut self) -> Result<i32, String> {
        self.meter = Some(Meter::start(self.podman.clone(), self.name.clone()));
        let status = self.attached();
        self.end();
        status
    }

    fn attached(&self) -> Result<i32, String> {
        let mut attach = Command::new("podman")
            .args(["attach", "--detach-keys", "", &self.name])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("podman attach: {e}"))?;
        let (ready, announced) = mpsc::channel();
        let released = Arc::new(AtomicBool::new(false));
        let output = attach.stdout.take().expect("piped");
        let forward = {
            let released = released.clone();
            thread::spawn(move || forward(output, ready, &released))
        };
        let result = (|| {
            // Until the terminal is attached.
            let deadline = Instant::now() + Duration::from_secs(60);
            while announced.try_recv().is_err() {
                if crate::signals::stopped() {
                    return Ok(143);
                }
                if let Some(status) = attach.try_wait().map_err(|e| e.to_string())? {
                    return Err(format!(
                        "podman attach ended before the terminal was connected ({status}); ending the session"
                    ));
                }
                if Instant::now() > deadline {
                    return Err("the terminal wasn't connected (podman attach) within 60 s; ending the session".into());
                }
                thread::sleep(Duration::from_millis(20));
            }
            released.store(true, Ordering::SeqCst);
            mountplan::release(&self.podman, &self.name)?;
            // Until the command ends, or the launcher is told to stop.
            loop {
                if crate::signals::stopped() {
                    return Ok(143);
                }
                if attach.try_wait().map_err(|e| e.to_string())?.is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            // The attachment ends with the container; if it still runs, the terminal was lost.
            for _ in 0..50 {
                let state = self
                    .podman
                    .run(&[
                        "inspect",
                        "--format",
                        "{{.State.Status}} {{.State.ExitCode}}",
                        &self.name,
                    ])
                    .map_err(|e| e.to_string())?;
                if let Some(code) = state.trim().strip_prefix("exited ") {
                    return code
                        .parse::<i32>()
                        .map_err(|_| format!("podman inspect: {state}"));
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err("the terminal's connection (podman attach) ended while the agent still runs; ending the session".into())
        })();
        let _ = attach.kill();
        let _ = attach.wait();
        let _ = forward.join();
        result
    }

    /// The session's peak memory use, against its limit: reported, and recorded for
    /// `agent memory`. An out-of-memory stop reached the limit, whatever was last sampled.
    fn report_memory(&self, peaks: Peaks) {
        let peak = peaks.peak;
        let out_of_memory = sessions::memory::out_of_memory(&self.podman, &self.name);
        let limit = self.policy.agent_memory;
        let record = sessions::memory::Record {
            agent: self.agent.clone(),
            project: self.project.id.clone(),
            peak: if out_of_memory { peak.max(limit) } else { peak },
            own: peaks.own,
            limit,
            out_of_memory,
        };
        eprintln!("agent-run: {}", sessions::memory::report(&record));
        if let Err(e) = sessions::memory::record(&self.paths.memory_log(), &record) {
            eprintln!("agent-run: warning: {e}");
        }
    }

    /// Stops the container; with the project's last session, its pod goes too. Failures only
    /// warn: the session is over.
    pub fn end(mut self) {
        let peaks = self.meter.take().and_then(Meter::stop);
        // Stopped, not removed: the container reserves the slot until it's released.
        let _ = self.podman.run(&["stop", "--time", "5", &self.name]);
        if let Some(peaks) = peaks {
            self.report_memory(peaks);
        }
        // What the session saved: the last requests, then what the saver did meanwhile. Not
        // under the start lock: a save can wait for a passphrase, and starts mustn't.
        if let Some((engram, saver)) = self.engram {
            let mut report = saver.stop();
            match engram.save(&self.paths.engram_requests(&self.project.id)) {
                Ok(Some(summary)) => report.push(format!(
                    "committed {}'s engram context: {summary}",
                    engram.project
                )),
                Ok(None) => {}
                Err(e) => report.push(format!("warning: {e}")),
            }
            report.dedup();
            report
                .iter()
                .for_each(|line| eprintln!("agent-run: {line}"));
        }
        // A session starting now must not take the slot, or set up the pod, while they go.
        let _lock = pod::lock(&self.paths.state);
        self.slot.release(&self.podman, &self.paths);
        let setup = Setup {
            state_dir: &self.paths.state,
            helper_image: &self.image,
        };
        match pod::remove_if_idle(&self.podman, &self.project, &setup) {
            Ok(true) => {
                if let Err(e) =
                    forget_pod(&self.podman, &self.paths, &self.project, Some(&self.policy))
                {
                    eprintln!("agent-run: warning: {e}");
                }
            }
            // The session's identity is gone: its rules go too.
            Ok(false) => {
                if let Err(e) = Services::new(&self.podman, &self.paths).rules(&self.paths) {
                    eprintln!("agent-run: warning: {e}");
                }
            }
            Err(e) => eprintln!("agent-run: warning: {e}"),
        }
    }
}

/// Copies the attachment's output to the terminal, without the gate's announcements before the
/// command's first output; tells `ready` at each one.
fn forward(mut from: impl Read, ready: mpsc::Sender<()>, released: &AtomicBool) {
    let mut out = std::io::stdout();
    let mut pending: Vec<u8> = Vec::new();
    let mut gate = true;
    let mut buffer = [0u8; 8192];
    while let Ok(n) = from.read(&mut buffer) {
        if n == 0 {
            break;
        }
        if !gate {
            let _ = out.write_all(&buffer[..n]).and_then(|()| out.flush());
            continue;
        }
        pending.extend_from_slice(&buffer[..n]);
        loop {
            if pending.starts_with(ANNOUNCE) {
                pending.drain(..ANNOUNCE.len());
                let _ = ready.send(());
            } else if ANNOUNCE.starts_with(&pending) {
                break; // Empty, or the start of an announcement: wait for the rest.
            } else if released.load(Ordering::SeqCst) {
                // The command's output: the gate announces nothing after it.
                gate = false;
                let _ = out.write_all(&pending);
                pending.clear();
                break;
            } else {
                // Not an announcement (an echo of a key typed early): up to the next escape.
                let next = pending[1..]
                    .iter()
                    .position(|&b| b == 0x1b)
                    .map_or(pending.len(), |i| i + 1);
                let _ = out.write_all(&pending[..next]);
                pending.drain(..next);
            }
        }
        let _ = out.flush();
    }
}

/// Samples a session's peak memory use every few seconds while it runs: the container's own
/// count is gone once it stops. It prints nothing; the peak is reported when the session ends.
struct Meter {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<Option<Peaks>>,
}

/// A session's highest memory use, and the highest of the agent's own.
#[derive(Clone, Copy)]
struct Peaks {
    peak: u64,
    own: Option<u64>,
}

impl Meter {
    fn start(podman: Podman, container: String) -> Meter {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || {
            let mut peaks: Option<Peaks> = None;
            while !flag.load(Ordering::SeqCst) {
                if let Some(sample) = sessions::memory::sample(&podman, &container) {
                    peaks = Some(match peaks {
                        None => Peaks {
                            peak: sample.peak,
                            own: sample.own,
                        },
                        Some(p) => Peaks {
                            peak: p.peak.max(sample.peak),
                            own: p.own.max(sample.own),
                        },
                    });
                }
                for _ in 0..50 {
                    if flag.load(Ordering::SeqCst) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            peaks
        });
        Meter { stop, thread }
    }

    /// The highest samples; `None` if none could be read.
    fn stop(self) -> Option<Peaks> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.join().unwrap_or_default()
    }
}

/// Commits a session's engram saves within seconds, on the host, signed by the user, while the
/// agent runs. It prints nothing: the agent's interface is on the terminal. What it did is
/// reported when the session ends; a failed save stays recorded and is retried.
struct Saver {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<Vec<String>>,
}

impl Saver {
    fn start(engram: engram::Engram, requests: PathBuf) -> Saver {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || {
            let mut report = Vec::new();
            while !flag.load(Ordering::SeqCst) {
                match engram.save(&requests) {
                    Ok(Some(summary)) => report.push(format!(
                        "committed {}'s engram context: {summary}",
                        engram.project
                    )),
                    Ok(None) => {}
                    Err(e) => report.push(format!("warning: {e}")),
                }
                for _ in 0..30 {
                    if flag.load(Ordering::SeqCst) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            report
        });
        Saver { stop, thread }
    }

    fn stop(self) -> Vec<String> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.join().unwrap_or_default()
    }
}

/// A checkout linked to an engram package its policy doesn't declare: the user decides at the
/// terminal, seeing the package's path, since the link itself is agent-writable. Yes declares
/// it as `agent engram PACKAGE` does; without a terminal the start goes on without engram.
/// Returns whether it was declared.
fn offer_engram(
    podman: &Podman,
    project: &Project,
    package: &Path,
    paths: &Paths,
) -> Result<bool, String> {
    let checkout = project.checkout.display();
    let command = format!("agent engram {}", package.display());
    let question = format!(
        "agent-run: {checkout}'s CLAUDE.local.md links into the engram package\n  {}\nUse it for this project, as `{command}` does?",
        package.display()
    );
    let Some(yes) = crate::ask(&question)? else {
        eprintln!(
            "agent-run: note: {checkout}'s CLAUDE.local.md links into the engram package {}, which isn't declared; starting without engram. To use it: {command}",
            package.display()
        );
        return Ok(false);
    };
    if !yes {
        eprintln!("agent-run: starting without engram; to use it later: {command}");
        return Ok(false);
    }
    crate::approve::declare_engram(podman, project, package, paths)?;
    Ok(true)
}

/// What the agent reaches, against its known hosts. Reaching nothing at all, its CLI couldn't
/// log in or reach its API, so the user decides at the terminal, seeing the hosts, whether they
/// go into the policy for every project; no starts it without network access. Without a terminal,
/// or for Pi (whose hosts are its provider's), the start is refused with the TOML to add. With
/// a command instead of the CLI (`agent claude bash`), or with only some known hosts missing
/// (which it needs depends on its login), it only warns. Returns whether the policy changed.
fn check_network(
    cli: agents::Agent,
    project: &Project,
    paths: &Paths,
    policy: &Policy,
    home: &Path,
    own_cli: bool,
    ask: impl FnOnce(&str) -> Result<Option<bool>, String>,
) -> Result<bool, String> {
    let (agent, known) = (cli.name(), cli.hosts());
    let session = approvals::Session::new(&paths.state, &project.id, agent);
    let coverage = approvals::coverage(policy, &project.checkout, agent, &session, known)
        .map_err(|e| e.to_string())?;
    let file = paths.policy.display();
    let table = approvals::agent_table(agent, known);
    let missing = match coverage {
        approvals::Coverage::Reaches => return Ok(false),
        approvals::Coverage::Missing(missing) => {
            let hosts: Vec<String> = missing.iter().map(approvals::written).collect();
            eprintln!(
                "agent-run: note: the policy doesn't grant {agent} {}; whether it needs them depends on its login. `agent init {agent}` adds them, `agent denied` shows what it was refused",
                hosts.join(", ")
            );
            return Ok(false);
        }
        approvals::Coverage::Nothing => {
            format!("the policy grants {agent} no hosts here, so every request it makes is refused")
        }
    };
    if !own_cli {
        eprintln!("agent-run: note: {missing}");
        return Ok(false);
    }
    if known.is_empty() {
        return Err(format!(
            "{missing}. Its hosts depend on its provider: add them to {file}, for example\n\n{table}\nSee docs/configuration.md#cloud-providers"
        ));
    }
    let question = format!(
        "agent-run: {missing}. Add its login and API hosts to [agents.{agent}] in {file}, for every project?\n  {}\n",
        known.join("\n  ")
    );
    match ask(&question)? {
        None => Err(format!(
            "{missing}. Run `agent init {agent}` to add its login and API hosts, or add to {file}:\n\n{table}"
        )),
        Some(false) => {
            eprintln!(
                "agent-run: starting {agent} without network access; to add its hosts later: agent init {agent}"
            );
            Ok(false)
        }
        Some(true) => {
            let added = crate::init::add_hosts(paths, home, cli)?;
            eprintln!(
                "agent-run: added to [agents.{agent}] in {file}: {}",
                added.join(", ")
            );
            Ok(true)
        }
    }
}

/// IntelliJ's automatic Gradle reload, on for the checkout: the user decides at the terminal
/// whether agent-run turns it off in `.idea/workspace.xml`. No, or no terminal, refuses the
/// start as the check does.
fn offer_ide_fix(checkout: &Path) -> Result<(), String> {
    let Err(refusal) = workspace::check_ide(checkout) else {
        return Ok(());
    };
    let question = format!(
        "agent-run: {refusal}\nTurn it off for {} (in .idea/workspace.xml)? If IntelliJ has the project open, turn it off there too, or IntelliJ may switch it back.",
        checkout.display()
    );
    match crate::ask(&question)? {
        Some(true) => {
            workspace::disable_ide_reload(checkout).map_err(|e| e.to_string())?;
            eprintln!("agent-run: IntelliJ's Gradle reload is off for this project.");
            Ok(())
        }
        _ => Err(refusal.to_string()),
    }
}

/// Stores a session's root-owned file as a Podman secret of the session's name.
fn secret(podman: &Podman, name: &str, content: &str) -> Result<(), String> {
    let _ = podman.run(&["secret", "rm", name]);
    let mut child = Command::new("podman")
        .args(["secret", "create", name, "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("podman secret create: {e}"))?;
    std::io::Write::write_all(&mut child.stdin.take().expect("piped"), content.as_bytes())
        .map_err(|e| e.to_string())?;
    match child.wait() {
        Ok(status) if status.success() => Ok(()),
        _ => Err(format!("podman secret create {name} failed")),
    }
}

/// The build containers' settings: the policy's, shared by every project. The host SDK (the
/// project's `sdk.dir`, else the usual places) gives the shared SDK volume its licenses.
fn build_settings<'a>(
    policy: &Policy,
    identity: &'a egress::Identity,
    mirror_ca: &'a Path,
    sdk_dir: Option<PathBuf>,
    home: &Path,
    licenses_copied: &'a Path,
) -> builds::Settings<'a> {
    builds::Settings {
        image: images::BUILD,
        proxy: Some((&identity.user, &identity.url)),
        containers: policy.build_containers,
        memory: policy.build_memory,
        cpus: policy.build_cpus,
        max_concurrent: policy.max_concurrent_builds,
        mirror_remotes: policy
            .mirror_remotes
            .iter()
            .map(|(id, url)| format!("{id}={url}"))
            .collect(),
        mirror_url: mirror::URL,
        mirror_ca,
        jdk_list: mirror::jdk_list_url(&policy.mirror_remotes),
        host_sdk: sdk_dir
            .or_else(|| std::env::var_os("ANDROID_HOME").map(PathBuf::from))
            .or(Some(home.join("Library/Android/sdk"))),
        licenses_copied,
    }
}

/// `agent restart --builds`: starts every build container anew between builds (a clean cold
/// start, the current image and settings), with the projects its running sessions use, whose
/// sessions keep running: their tokens, displays and browsers come back. A container no
/// session uses, or beyond `builds.containers`, is removed once no build runs in it. Sessions
/// in a removed container lose builds until they end.
pub fn restart_builds(paths: &Paths) -> Result<(), String> {
    let podman = Podman::default();
    let policy = paths.load_policy()?;
    let home = home_dir()?;
    let _lock = pod::lock(&paths.state).map_err(|e| e.to_string())?;
    let identity = Services::build_identity(paths)?;
    let mirror_ca = services::mirror_tls(paths).ca_cert();
    let running = build_sessions(&podman, paths, policy.build_containers);
    let members = build_members(&podman, paths, &policy, &home)?;
    let members: Vec<builds::Member> = members
        .iter()
        .map(|(project, plan, sdk_dir, link_mounts)| builds::Member {
            project,
            plan,
            sdk_dir: sdk_dir.clone(),
            link_mounts: link_mounts.clone(),
            container: container_of(&running, project),
        })
        .collect();
    let mut kept = Vec::new();
    for joining in &members {
        let Some(container) = &joining.container else {
            continue;
        };
        if kept.contains(container) {
            continue;
        }
        let licenses = paths.licenses(&joining.project.id);
        let settings = build_settings(
            &policy,
            &identity,
            &mirror_ca,
            joining.sdk_dir.clone(),
            &home,
            &licenses,
        );
        // `ensure` leaves the joining project out of the others itself.
        let ready = builds::ensure(
            &podman,
            joining,
            &members,
            &settings,
            true,
            crate::signals::stopped,
        )?;
        restore_sessions(&podman, paths, &running, &ready.container);
        eprintln!("agent-run: started {} anew", ready.container);
        kept.push(ready.container);
    }
    for container in builds::containers(&podman, &paths.namespace)? {
        if !kept.contains(&container) {
            builds::remove(&podman, &container, crate::signals::stopped)?;
            eprintln!(
                "agent-run: removed {container}: no running session uses it, or builds.containers allows fewer"
            );
        }
    }
    Ok(())
}

/// A project the build containers may serve: as its pod planned it, with its SDK folder and
/// link mounts.
type BuildMember = (Project, Plan, Option<PathBuf>, Vec<String>);

/// The projects with running pods. One whose stored plan is lost is left out with a warning:
/// its builds fail until `agent restart` in it.
fn build_members(
    podman: &Podman,
    paths: &Paths,
    policy: &Policy,
    home: &Path,
) -> Result<Vec<BuildMember>, String> {
    let mut members = Vec::new();
    for checkout in pod::checkouts(podman, &paths.namespace).map_err(|e| e.to_string())? {
        let project = Project::new(&paths.namespace, &checkout);
        let plan = match pod::stored_plan(podman, &project, &paths.state) {
            Ok(plan) => plan,
            Err(e) => {
                eprintln!(
                    "agent-run: warning: {}: {e}; the build containers leave it out until then",
                    checkout.display()
                );
                continue;
            }
        };
        let sdk_dir = workspace::sdk_dir(&checkout, home).ok().flatten();
        let link_mounts = policy
            .for_project(&checkout)
            .engram
            .map(engram::Engram::resolve)
            .and_then(Result::ok)
            .map(|e| e.link_mounts())
            .unwrap_or_default();
        members.push((project, plan, sdk_dir, link_mounts));
    }
    Ok(members)
}

/// Where a session keeps its build registration, on the host.
const BUILD_SESSION: &str = "build-session";

/// A running session's build registration: what a build container started anew learns again.
struct BuildSession {
    /// The session's container.
    name: String,
    token: String,
    checkout: PathBuf,
    display: u32,
    /// The build container whose socket the session mounts.
    container: String,
}

fn save_build_session(session_dir: &Path, session: &BuildSession) -> Result<(), String> {
    fs::create_dir_all(session_dir).map_err(|e| format!("{}: {e}", session_dir.display()))?;
    let file = session_dir.join(BUILD_SESSION);
    fs::write(
        &file,
        format!(
            "{}\n{}\n{}\n{}\n",
            session.token,
            session.checkout.display(),
            session.display,
            session.container
        ),
    )
    .map_err(|e| format!("{}: {e}", file.display()))
}

/// The sessions whose containers exist, in one of the `containers` build containers allowed.
/// A session of a container no longer allowed keeps its socket until it ends, but nothing new
/// joins that container.
fn build_sessions(podman: &Podman, paths: &Paths, containers: u32) -> Vec<BuildSession> {
    let allowed: Vec<String> = (1..=containers.max(1))
        .map(|i| builds::container(&paths.namespace, i))
        .collect();
    let dirs = fs::read_dir(paths.state.join("sessions"))
        .into_iter()
        .flatten()
        .flatten();
    let mut found = Vec::new();
    for dir in dirs {
        let name = dir.file_name().to_string_lossy().into_owned();
        let Ok(text) = fs::read_to_string(dir.path().join(BUILD_SESSION)) else {
            continue;
        };
        let mut lines = text.lines();
        let (Some(token), Some(checkout), Some(Ok(display)), Some(container)) = (
            lines.next(),
            lines.next(),
            lines.next().map(str::parse::<u32>),
            lines.next(),
        ) else {
            continue;
        };
        if !allowed.iter().any(|c| c == container)
            || !podman
                .exists(podman::Object::Container, &name)
                .unwrap_or(false)
        {
            continue;
        }
        found.push(BuildSession {
            name,
            token: token.to_owned(),
            checkout: PathBuf::from(checkout),
            display,
            container: container.to_owned(),
        });
    }
    found
}

/// The build container the project's running sessions use, if any.
fn container_of(sessions: &[BuildSession], project: &Project) -> Option<String> {
    sessions
        .iter()
        .find(|s| s.checkout == project.checkout)
        .map(|s| s.container.clone())
}

/// After `container` started anew: each of its sessions' tokens builds again, and its display
/// and browser run again (their earlier state is gone).
fn restore_sessions(podman: &Podman, paths: &Paths, sessions: &[BuildSession], container: &str) {
    for session in sessions.iter().filter(|s| s.container == container) {
        let project = Project::new(&paths.namespace, &session.checkout);
        if let Err(e) =
            builds::add_session(podman, container, &project, &session.token, session.display)
                .and_then(|()| vision::start(podman, container, session.display))
        {
            eprintln!("agent-run: warning: session {}: {e}", session.name);
        }
    }
}

/// After a pod is removed: its session approvals, its rules in the proxy, the services'
/// connections to its network, the network.
fn forget_pod(
    podman: &Podman,
    paths: &Paths,
    project: &Project,
    policy: Option<&Policy>,
) -> Result<(), String> {
    approvals::Session::clear_project(&paths.state, &project.id).map_err(|e| e.to_string())?;
    engram::Engram::remove(podman, project);
    let services = Services::new(podman, paths);
    if policy.is_some() {
        services.rules(paths)?;
    }
    services.leave(&project.network())?;
    pod::remove_network(podman, project).map_err(|e| e.to_string())
}

/// `agent shutdown`: stops everything agent-run runs (pods, build containers, engram services,
/// the shared services); volumes stay, so builds, caches and the mirror's data are kept. With
/// sessions running, refused unless `force`, which ends them.
pub fn shutdown(paths: &Paths, force: bool) -> Result<(), String> {
    let podman = Podman::default();
    let _lock = pod::lock(&paths.state).map_err(|e| e.to_string())?;
    let projects: Vec<Project> = pod::checkouts(&podman, &paths.namespace)
        .map_err(|e| e.to_string())?
        .iter()
        .map(|c| Project::new(&paths.namespace, c))
        .collect();
    let mut active = Vec::new();
    for project in &projects {
        if !services::session_identities(&podman, project)?.is_empty() {
            active.push(project.checkout.display().to_string());
        }
    }
    if !active.is_empty() && !force {
        return Err(format!(
            "sessions run in {}; end them first, or `agent shutdown --force` ends them too",
            active.join(", ")
        ));
    }
    paths
        .namespace
        .stop_all(&podman)
        .map_err(|e| e.to_string())?;
    // What the pods' sessions had: approvals and proxy credentials.
    for project in &projects {
        approvals::Session::clear_project(&paths.state, &project.id).map_err(|e| e.to_string())?;
    }
    Services::forget_all(paths);
    eprintln!(
        "agent-run: stopped; volumes (build state, Gradle homes, SDKs, the mirror's data) are kept"
    );
    Ok(())
}

pub fn restart(checkout: &Path) -> Result<(), String> {
    let paths = Paths::from_env("claude")?;
    let podman = Podman::default();
    let project = Project::new(&paths.namespace, checkout);
    let _lock = pod::lock(&paths.state).map_err(|e| e.to_string())?;
    pod::remove(
        &podman,
        &project,
        &Setup {
            state_dir: &paths.state,
            helper_image: "",
        },
    )
    .map_err(|e| e.to_string())?;
    forget_pod(&podman, &paths, &project, paths.load_policy().ok().as_ref())?;
    eprintln!(
        "agent-run: removed {}'s pod; the next session plans it anew",
        checkout.display()
    );
    Ok(())
}

#[cfg(test)]
mod network_tests {
    use super::*;

    /// The README's policy: Pi with a local model only.
    const PI_ONLY: &str = "version = 1\n\n# Pi and its model.\n[agents.pi]\nlocal = [\"host.containers.internal:11434\"]   # Ollama\n";

    struct Scratch {
        base: PathBuf,
        paths: Paths,
        project: Project,
    }

    impl Scratch {
        fn new(test: &str, policy: &str) -> Scratch {
            let base =
                std::env::temp_dir().join(format!("agent-network-{test}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(&base).unwrap();
            let paths = Paths::new(&base, "claude");
            fs::write(&paths.policy, policy).unwrap();
            let project = Project::new(&paths.namespace, &base.join("app"));
            Scratch {
                base,
                paths,
                project,
            }
        }

        fn check(
            &self,
            agent: &str,
            own_cli: bool,
            answer: Option<bool>,
        ) -> (Result<bool, String>, Option<String>) {
            let policy =
                policy::parse(&fs::read_to_string(&self.paths.policy).unwrap(), &self.base)
                    .unwrap();
            let mut asked = None;
            let result = check_network(
                agents::Agent::parse(agent).unwrap(),
                &self.project,
                &self.paths,
                &policy,
                &self.base,
                own_cli,
                |question| {
                    asked = Some(question.to_owned());
                    Ok(answer)
                },
            );
            (result, asked)
        }

        fn policy(&self) -> String {
            fs::read_to_string(&self.paths.policy).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn without_a_terminal_an_agent_without_hosts_is_refused_with_the_toml() {
        let scratch = Scratch::new("no-terminal", PI_ONLY);
        let (result, asked) = scratch.check("claude", true, None);
        let message = result.unwrap_err();
        assert!(asked.is_some_and(|q| q.contains("api.anthropic.com")));
        assert!(message.contains("agent init claude"), "{message}");
        assert!(
            message.contains("[agents.claude]\nallow = [\"api.anthropic.com\""),
            "{message}"
        );
        assert_eq!(scratch.policy(), PI_ONLY, "nothing granted without a yes");
    }

    #[test]
    fn yes_adds_the_known_hosts_keeping_comments() {
        let scratch = Scratch::new("yes", PI_ONLY);
        assert_eq!(scratch.check("claude", true, Some(true)).0, Ok(true));
        let text = scratch.policy();
        assert!(text.starts_with(PI_ONLY), "{text}");
        let policy = policy::parse(&text, &scratch.base).unwrap();
        assert_eq!(
            policy.agents["claude"].allow.len(),
            agents::Agent::Claude.hosts().len()
        );
        // Granted now: no question again.
        let (result, asked) = scratch.check("claude", true, Some(true));
        assert_eq!((result, asked), (Ok(false), None));
    }

    #[test]
    fn no_starts_without_network_access() {
        let scratch = Scratch::new("no", PI_ONLY);
        assert_eq!(scratch.check("codex", true, Some(false)).0, Ok(false));
        assert_eq!(scratch.policy(), PI_ONLY);
    }

    #[test]
    fn pi_without_hosts_is_refused_and_pi_with_a_local_model_starts() {
        let scratch = Scratch::new("pi", "version = 1\n");
        let (result, asked) = scratch.check("pi", true, Some(true));
        assert!(asked.is_none(), "nothing to offer");
        assert!(result.unwrap_err().contains("local = ["));
        let scratch = Scratch::new("pi-local", PI_ONLY);
        assert_eq!(scratch.check("pi", true, None), (Ok(false), None));
    }

    #[test]
    fn a_command_instead_of_the_cli_or_some_hosts_missing_only_warn() {
        let scratch = Scratch::new("warn", PI_ONLY);
        assert_eq!(scratch.check("claude", false, None), (Ok(false), None));
        let some = format!("{PI_ONLY}\n[agents.gemini]\nallow = [\"accounts.google.com\"]\n");
        let scratch = Scratch::new("some", &some);
        assert_eq!(scratch.check("gemini", true, None), (Ok(false), None));
        assert_eq!(scratch.policy(), some);
    }
}
