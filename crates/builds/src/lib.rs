//! The machine's build container, shared by every project: started behind the gate with the
//! mounts of each project's pod plan and verified against each of them like an agent's
//! container, serving build requests on a socket agents' containers mount. A session's token
//! names its project; builds get that project's checkout, build state and home, and share the
//! Gradle home (and so its daemons) and the Android SDK.

use mountplan::{Plan, check_mounts, release};
use pod::Project;
use podman::{Namespace, Object, Podman};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The build user's home, writable (see [`pod::BUILD_HOME`]).
const HOME: &str = "/home/build";
const GRADLE_HOME: &str = "/home/build/.gradle";
const ANDROID_HOME: &str = "/android";
/// Where projects' build states are, each in a folder named by the project's ID.
pub const BUILD_STATE: &str = "/build-state";
/// Lets reused containers prove they still have the current build proxy credentials.
pub const PROXY_USER_LABEL: &str = "agent-run.build-proxy-user";
/// Each project's plan hash, on the container: which projects it serves, as planned.
const PLAN_LABEL_PREFIX: &str = "agent-run.build-plan.";
/// The build server's socket, in the socket volume.
const SOCKET_DIR: &str = "/run/agent-run-build";
/// The build server's projects and sessions: in the container, never in agents' reach.
const REGISTRY: &str = "/tmp/agent-run-builds";
const SERVER: &str = "/usr/local/bin/gradle-run-server";
/// A build container's settings ([`Settings::fingerprint`]): a different value starts it anew.
const SETTINGS_LABEL: &str = "agent-run.build-settings";
/// When a build container started, in seconds since 1970: one older than a day starts anew.
const STARTED_LABEL: &str = "agent-run.build-started";

/// Added to every agent's global instructions: compilers run in the build container.
pub const INSTRUCTIONS: &str = "This container has no JDK or Gradle. Run Gradle tasks with `gradle-run <tasks>` \
     (e.g. `gradle-run test`), not `./gradlew`: it runs the project's Gradle wrapper in the build \
     container (JDKs 11, 17, 21 and 25) and streams the output back. \
     Robolectric's Android jars come through the dependency mirror too. Build results are readable under \
     `/build-state/<project>` (the one folder in `/build-state`). This container also has no Rust toolchain. Use `cargo-run <arguments>` \
     (e.g. `cargo-run test`, `cargo-run fmt --all`, `cargo-run clippy --all-targets`) instead of `cargo`: \
     Rust runs in the same build container, with caches under `/build-state/<project>/rust/cargo` and target \
     output under `/build-state/<project>/rust/targets/<working-directory-relative-to-checkout>`. Only the \
     image's installed Rust toolchains are available; macOS-specific code still needs macOS tests. \
     For Kotlin Toolchain projects (project.yaml/module.yaml and a kotlin wrapper), use \
     `kotlin-run <arguments>` (e.g. `kotlin-run build`, `kotlin-run test`, \
     `kotlin-run show commands`, `kotlin-run do <plugin-command>`), not `./kotlin`: \
     it executes the project's checked-in wrapper in the build container, preserving its version, \
     checksum and command arguments. The wrapper must pin Kotlin Toolchain 0.14.0 or newer \
     (updated on the host with `./kotlin update`); its downloads come through the dependency mirror, and so do the JDKs \
     projects ask for (`jvm.jdk`) and Compose Hot Reload's JetBrains Runtime; a JDK vendor without a mirror remote \
     fails to download (report it). iOS and other Kotlin/Native targets don't build here (no Linux arm64 \
     compiler); don't install a JDK or compiler here as a workaround. The host's Maven local \
     repository isn't shared: when a dependency the project publishes itself (a module with \
     `repositories: - url: mavenLocal` and `publish: true`) doesn't resolve, publish that module \
     here first with `kotlin-run publish mavenLocal -m <module>` (`gradle-run publishToMavenLocal` \
     for Gradle); the build container's Maven local repository is kept between builds. Caches are under \
     `/build-state/<project>/kotlin-toolchain/{bootstrap,shared}`; results are in the project's own `build` folder \
     (container storage, not the host's), or under \
     `/build-state/<project>/kotlin-toolchain/projects/<wrapper-root-relative-to-checkout>/build` for a project \
     added after the pod started. \
     Report actual download errors (a missing mirror remote is named in the output); hosts \
     go in the host-side policy. Do not run on the host as a workaround. Builds are noninteractive. \
     `kotlin-run run` holds a build slot until it exits; Compose MCP's bidirectional stdio \
     server is not supported through this foreground build bridge.";

/// Added for a checkout with a mise configuration ([`uses_mise`]): its tools run in the build
/// container too.
pub const MISE_INSTRUCTIONS: &str = "This project declares tools with mise. They run in the \
     build container: `mise-run install`, then `mise-run exec -- <command>` (or \
     `mise-run run <task>`); not `mise` here. Installs are locked: mise.lock must cover linux-arm64 \
     (`mise lock --platform linux-arm64` on the host). Downloads come through the mirror; a tool \
     whose download host has no mirror remote fails (report it, don't work around it).";

/// Whether the checkout has a mise configuration in one of the places mise reads a project's:
/// only then are agents told about `mise-run`, which works either way.
pub fn uses_mise(checkout: &Path) -> bool {
    [
        "mise.toml",
        ".mise.toml",
        "mise/config.toml",
        ".mise/config.toml",
        ".config/mise.toml",
        ".config/mise/config.toml",
    ]
    .iter()
    .any(|f| checkout.join(f).is_file())
}

/// The JVM's proxy settings; Java ignores the proxy variables. The mirror is reached directly
/// (the Android SDK library ignores `nonProxyHosts`; the proxy passes its reads).
const JAVA_PROXY: &str = "-Dhttp.proxyHost=proxy -Dhttp.proxyPort=3128 -Dhttps.proxyHost=proxy -Dhttps.proxyPort=3128 \
     -Dhttp.nonProxyHosts=localhost|127.0.0.1|mirror";

/// Maven Central's spellings, for the remote that serves it.
const CENTRAL: [&str; 2] = [
    "https://repo.maven.apache.org/maven2",
    "https://repo1.maven.org/maven2",
];

/// Robolectric downloads its Android jars from Maven Central itself, in the test JVM, not
/// through Gradle's repositories: its own setting points it at the mirror. Without a Central
/// remote it's left alone, and egress refuses the download visibly.
fn robolectric(settings: &Settings) -> String {
    settings
        .mirror_remotes
        .iter()
        .filter_map(|remote| remote.split_once('='))
        .find(|(_, url)| CENTRAL.contains(&url.trim_end_matches('/')))
        .map(|(id, _)| {
            format!(
                " -Drobolectric.dependency.repo.url={}/{id}",
                settings.mirror_url
            )
        })
        .unwrap_or_default()
}

/// What the build containers get from the policy, beside their projects.
pub struct Settings<'a> {
    pub image: &'a str,
    /// Authenticated build identity: user label and proxy URL, never supplied to agents.
    pub proxy: Option<(&'a str, &'a str)>,
    pub memory: u64,
    pub cpus: f64,
    pub max_concurrent: u32,
    /// How many build containers may run (`builds.containers`); never more do.
    pub containers: u32,
    /// `id=url` for each mirror remote, for the mirror init script.
    pub mirror_remotes: Vec<String>,
    pub mirror_url: &'a str,
    /// agent-run's authority for the mirror's HTTPS, on the host.
    pub mirror_ca: &'a Path,
    /// Kotlin Toolchain's JDK list on the mirror ([`mirror::jdk_list_url`]), if it serves one.
    pub jdk_list: Option<String>,
    /// The host's SDK, for its licenses.
    pub host_sdk: Option<PathBuf>,
    /// Records which of the host's licenses the SDK volume has.
    pub licenses_copied: &'a Path,
}

impl Settings<'_> {
    /// What a running container must have started with to be reused as it is: its image is
    /// checked apart. A different value starts it again, between builds.
    fn fingerprint(&self) -> String {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (
            self.memory,
            self.cpus.to_bits(),
            self.max_concurrent,
            &self.mirror_remotes,
            self.mirror_url,
            &self.jdk_list,
        )
            .hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }
}

/// A project the build containers serve: its checkout with the pod's plan, what its builds need
/// outside it, and the container its running sessions use, if any (their socket is mounted
/// for their lifetime, so the project stays there).
pub struct Member<'a> {
    pub project: &'a Project,
    /// The plan its pod started with; the container is verified against it.
    pub plan: &'a Plan,
    /// `sdk.dir` from `local.properties`, checked.
    pub sdk_dir: Option<PathBuf>,
    /// Read-only mounts that make links in the checkout resolve (engram's).
    pub link_mounts: Vec<String>,
    pub container: Option<String>,
}

/// The machine's `index`th build container (from 1); `builds.containers` of them may run.
pub fn container(namespace: &Namespace, index: u32) -> String {
    namespace.name(&format!("build-{index}"))
}

/// The build containers' network: internal, their only way out the egress proxy.
pub fn network(namespace: &Namespace) -> String {
    namespace.name("builds")
}

/// A build container's volumes, named after it: its Gradle home (its projects share daemons),
/// the build user's home, the socket its sessions mount.
fn volume(container: &str, kind: &str) -> String {
    format!("{container}-{kind}")
}

/// The Android SDK every build container shares.
pub fn android_volume(namespace: &Namespace) -> String {
    namespace.name("build-android")
}

/// A project's build state in the build container and in its agents' containers.
pub fn build_state(project: &Project) -> String {
    format!("{BUILD_STATE}/{}", project.id)
}

/// A project's home in the build container: Maven local, Android's user folder, `HOME`.
fn project_home(project: &Project) -> String {
    format!("/build-home/{}", project.id)
}

/// The label with the project's plan hash: the container serves the project, as planned.
fn plan_label(project: &Project) -> String {
    format!("{PLAN_LABEL_PREFIX}{}", project.id)
}

/// What agents' containers get: the project's build state (read-only), their build
/// container's socket (read-only; the session's token decides what it may build) and the token.
pub fn agent_args(project: &Project, container: &str, token: &str) -> Vec<String> {
    vec![
        "--mount".into(),
        format!(
            "type=volume,src={},dst={},subpath={},ro,relabel=shared",
            project.state_volume(),
            build_state(project),
            pod::BUILD_STATE
        ),
        "-v".into(),
        format!("{}:{SOCKET_DIR}:ro,z", volume(container, "socket")),
        "-e".into(),
        format!("AGENT_RUN_BUILD_TOKEN={token}"),
    ]
}

/// A new session token: 32 random bytes, in hex.
pub fn token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| format!("session token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Creates the build containers' network unless it exists; the services join it.
pub fn ensure_network(podman: &Podman, namespace: &Namespace) -> Result<(), String> {
    let err = |e: podman::PodmanError| e.to_string();
    if !podman
        .exists(Object::Network, &network(namespace))
        .map_err(err)?
    {
        podman
            .run(&[
                "network",
                "create",
                "--internal",
                "--label",
                &namespace.label(),
                &network(namespace),
            ])
            .map_err(err)?;
    }
    Ok(())
}

/// What [`ensure`] did, and in which container.
#[derive(Debug, PartialEq, Eq)]
pub struct Ready {
    pub container: String,
    /// It was started anew: the sessions of its projects must register again, and their
    /// displays start again.
    pub created: bool,
}

/// A build container older than this is started again once no build runs in it: a clean cold
/// start ([`buildrun::cold`]), so nothing a build left in shared caches lasts.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Makes a build container serve `joining`: the one its running sessions use; else one that
/// serves it already; else one that doesn't run, while fewer than `builds.containers` do;
/// else the one serving the fewest projects, once no build runs in it. A container that
/// mounts the project's plan is reused as it is, unless its image or settings changed or it's
/// older than a day and no build runs: then, as when it lacks the project, it starts anew with
/// every project whose sessions use it, verified against each one's plan before its server
/// starts. With `fresh`, it starts anew in any case, between builds (`agent restart --builds`).
/// Gives the SDK volume the host's current licenses either way.
pub fn ensure(
    podman: &Podman,
    joining: &Member,
    others: &[Member],
    settings: &Settings,
    fresh: bool,
    cancelled: impl Fn() -> bool,
) -> Result<Ready, String> {
    let namespace = &joining.project.namespace;
    let err = |e: podman::PodmanError| e.to_string();
    let name = choose(podman, joining, settings)?;
    for volume in [
        volume(&name, "gradle"),
        volume(&name, "home"),
        volume(&name, "socket"),
        android_volume(namespace),
    ] {
        if !podman.exists(Object::Volume, &volume).map_err(err)? {
            podman
                .run(&["volume", "create", "--label", &namespace.label(), &volume])
                .map_err(err)?;
        }
    }
    sync_licenses(podman, &android_volume(namespace), settings)?;
    if running(podman, &name)? {
        let labels = podman.labels(Object::Container, &name).map_err(err)?;
        let serves = labels.get(&plan_label(joining.project)) == Some(&joining.plan.hash());
        let stale = fresh
            || settings.proxy.is_some_and(|(user, _)| {
                labels.get(PROXY_USER_LABEL).map(String::as_str) != Some(user)
            })
            || labels.get(SETTINGS_LABEL) != Some(&settings.fingerprint())
            || podman.image_differs(&name, settings.image).map_err(err)?
            || labels
                .get(STARTED_LABEL)
                .and_then(|s| s.parse::<u64>().ok())
                .is_none_or(|started| now().saturating_sub(started) > MAX_AGE.as_secs());
        // Started anew only between builds; if it serves the project, nobody waits for that.
        if serves && (!stale || (!fresh && !idle(podman, &name)?)) {
            add_project(podman, &name, joining)?;
            return Ok(Ready {
                container: name,
                created: false,
            });
        }
        let why = if serves {
            "start again".to_owned()
        } else {
            format!("start again with {}", joining.project.checkout.display())
        };
        wait_idle(podman, &name, &why, &cancelled)?;
    }
    if podman.exists(Object::Container, &name).map_err(err)? {
        podman
            .run(&["rm", "--force", "--time", "5", &name])
            .map_err(err)?;
    }
    // Its projects: the joining one and every one whose sessions use it.
    let mut members: Vec<&Member> = others
        .iter()
        .filter(|m| m.project.id != joining.project.id && m.container.as_deref() == Some(&name))
        .collect();
    members.push(joining);
    check_disjoint(&members)?;
    podman
        .run(&run_args(&name, &members, settings))
        .map_err(err)?;
    let started = members
        .iter()
        .try_for_each(|m| check_mounts(podman, &name, m.plan))
        .and_then(|()| release(podman, &name))
        .and_then(|()| {
            members
                .iter()
                .try_for_each(|m| add_project(podman, &name, m))
        });
    started
        .map(|()| Ready {
            container: name.clone(),
            created: true,
        })
        .map_err(|e| {
            let _ = podman.run(&["rm", "--force", "--time", "0", &name]);
            format!("build container: {e}")
        })
}

/// Which build container serves `joining` (see [`ensure`]).
fn choose(podman: &Podman, joining: &Member, settings: &Settings) -> Result<String, String> {
    if let Some(name) = &joining.container {
        return Ok(name.clone());
    }
    let namespace = &joining.project.namespace;
    let err = |e: podman::PodmanError| e.to_string();
    let mut fewest: Option<(usize, String)> = None;
    let mut free = None;
    for index in 1..=settings.containers.max(1) {
        let name = container(namespace, index);
        if !running(podman, &name)? {
            free = free.or(Some(name));
            continue;
        }
        let labels = podman.labels(Object::Container, &name).map_err(err)?;
        if labels.contains_key(&plan_label(joining.project)) {
            return Ok(name);
        }
        let projects = labels
            .keys()
            .filter(|k| k.starts_with(PLAN_LABEL_PREFIX))
            .count();
        if fewest.as_ref().is_none_or(|(n, _)| projects < *n) {
            fewest = Some((projects, name));
        }
    }
    Ok(free
        .or(fewest.map(|(_, name)| name))
        .unwrap_or_else(|| container(namespace, 1)))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn running(podman: &Podman, name: &str) -> Result<bool, String> {
    let err = |e: podman::PodmanError| e.to_string();
    if !podman.exists(Object::Container, name).map_err(err)? {
        return Ok(false);
    }
    Ok(podman
        .run(&[
            "container",
            "inspect",
            "--format",
            "{{.State.Running}}",
            name,
        ])
        .map_err(err)?
        .trim()
        == "true")
}

/// Whether no build runs in the container (`gradle-run-server idle` exits with 0).
fn idle(podman: &Podman, name: &str) -> Result<bool, String> {
    match podman.run(&["exec", name, SERVER, "idle"]) {
        Ok(_) => Ok(true),
        // Exits with 1 while a build runs; a container that stopped meanwhile is idle too.
        Err(_) => Ok(!running(podman, name)?),
    }
}

/// Waits until no build runs in `name`, saying once that it waits and why.
fn wait_idle(
    podman: &Podman,
    name: &str,
    why: &str,
    cancelled: &impl Fn() -> bool,
) -> Result<(), String> {
    let mut told = false;
    while !idle(podman, name)? {
        if cancelled() {
            return Err("stopped while waiting for the build container's builds".into());
        }
        if !told {
            eprintln!(
                "agent-run: waiting for the builds running in {name} to finish, so it can {why}"
            );
            told = true;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    Ok(())
}

/// Removes a build container once no build runs in it.
pub fn remove(podman: &Podman, name: &str, cancelled: impl Fn() -> bool) -> Result<(), String> {
    wait_idle(podman, name, "stop", &cancelled)?;
    podman
        .run(&["rm", "--force", "--time", "5", name])
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Checkouts mount at their host paths: one inside another would put mounts inside the outer
/// checkout that its plan doesn't have, which its verification refuses.
fn check_disjoint(members: &[&Member]) -> Result<(), String> {
    for a in members {
        for b in members {
            if a.project.id != b.project.id && a.project.checkout.starts_with(&b.project.checkout) {
                return Err(format!(
                    "{} is inside {}, which the build container serves too; projects inside other projects can't share it",
                    a.project.checkout.display(),
                    b.project.checkout.display()
                ));
            }
        }
    }
    Ok(())
}

/// Tells the build server about a project: its checkout, build state, home and private folders.
fn add_project(podman: &Podman, container: &str, member: &Member) -> Result<(), String> {
    let project = member.project;
    let mut args = vec![
        "exec".to_owned(),
        container.to_owned(),
        SERVER.into(),
        "project".into(),
        "add".into(),
        project.id.clone(),
        project.checkout.display().to_string(),
        build_state(project),
        project_home(project),
    ];
    args.extend(private_folders(member.plan));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    podman
        .run(&args)
        .map(|_| ())
        .map_err(|e| format!("registering {} with {container}: {e}", project.id))
}

/// Lets a session's token build its project, with its display.
pub fn add_session(
    podman: &Podman,
    container: &str,
    project: &Project,
    token: &str,
    display: u32,
) -> Result<(), String> {
    podman
        .run(&[
            "exec",
            container,
            SERVER,
            "session",
            "add",
            token,
            &project.id,
            &format!(":{display}"),
        ])
        .map(|_| ())
        .map_err(|e| format!("registering the session with {container}: {e}"))
}

/// The session's token builds nothing anymore.
pub fn remove_session(podman: &Podman, container: &str, token: &str) -> Result<(), String> {
    podman
        .run(&["exec", container, SERVER, "session", "remove", token])
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The namespace's build containers, running or not: what `agent restart --builds` restarts.
pub fn containers(podman: &Podman, namespace: &Namespace) -> Result<Vec<String>, String> {
    let listing = podman
        .run(&[
            "ps",
            "--all",
            "--filter",
            &format!("label={}", namespace.label()),
            "--filter",
            &format!("label={SETTINGS_LABEL}"),
            "--format",
            "{{.Names}}",
        ])
        .map_err(|e| e.to_string())?;
    Ok(listing
        .lines()
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect())
}

fn run_args(name: &str, members: &[&Member], settings: &Settings) -> Vec<String> {
    let namespace = &members[0].project.namespace;
    let mut args: Vec<String> = [
        "run",
        "-d",
        "--rm",
        "--name",
        name,
        "--network",
        &network(namespace),
        // The pods' user mapping: the socket and what builds write belong to agents' user.
        "--userns",
        "keep-id:uid=1000,gid=1000",
        // An init as PID 1 reaps what sessions' displays and builds leave behind; the build
        // server, as PID 1, only waits for its own children.
        "--init",
    ]
    .map(String::from)
    .into();
    args.extend(["--label".into(), namespace.label()]);
    args.extend([
        "--label".into(),
        format!("{SETTINGS_LABEL}={}", settings.fingerprint()),
        "--label".into(),
        format!("{STARTED_LABEL}={}", now()),
    ]);
    if let Some((user, _)) = settings.proxy {
        args.extend(["--label".into(), format!("{PROXY_USER_LABEL}={user}")]);
    }
    for member in members {
        args.extend([
            "--label".into(),
            format!("{}={}", plan_label(member.project), member.plan.hash()),
        ]);
    }
    let proxy = settings
        .proxy
        .map(|(_, url)| url)
        .unwrap_or("http://proxy:3128");
    args.extend(
        [
            "--read-only",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--pids-limit",
            "8192",
        ]
        .map(String::from),
    );
    args.extend([
        "--memory".into(),
        settings.memory.to_string(),
        "--cpus".into(),
        settings.cpus.to_string(),
    ]);
    // A writable home, before the Gradle home that's mounted inside it.
    args.extend(["-v".into(), format!("{}:{HOME}:z", volume(name, "home"))]);
    args.extend([
        "-v".into(),
        format!("{}:{GRADLE_HOME}:z", volume(name, "gradle")),
    ]);
    args.extend([
        "-v".into(),
        format!("{}:{ANDROID_HOME}:z", android_volume(namespace)),
    ]);
    args.extend([
        "-v".into(),
        format!("{}:{SOCKET_DIR}:z", volume(name, "socket")),
    ]);
    args.extend([
        "-v".into(),
        format!(
            "{}:{}:ro,z",
            settings.mirror_ca.display(),
            buildrun::trust::CA
        ),
    ]);
    // Several projects may name the same SDK or link target: each is mounted once.
    let mut shared: Vec<String> = Vec::new();
    for member in members {
        let project = member.project;
        for (subpath, target) in [
            (pod::BUILD_STATE, build_state(project)),
            (pod::BUILD_HOME, project_home(project)),
        ] {
            args.extend([
                "--mount".into(),
                format!(
                    "type=volume,src={},dst={target},subpath={subpath},relabel=shared",
                    project.state_volume()
                ),
            ]);
        }
        if let Some(sdk_dir) = &member.sdk_dir {
            // local.properties' sdk.dir wins over ANDROID_HOME: the SDK is there too.
            let mount = format!("{}:{}:z", android_volume(namespace), sdk_dir.display());
            if !shared.contains(&mount) {
                args.extend(["-v".into(), mount.clone()]);
                shared.push(mount);
            }
        }
        for pair in member.link_mounts.chunks(2) {
            if !shared.contains(&pair.join(" ")) {
                args.extend(pair.iter().cloned());
                shared.push(pair.join(" "));
            }
        }
        args.extend(member.plan.podman_args());
    }
    for (key, value) in [
        ("HOME", HOME.to_owned()),
        ("GRADLE_USER_HOME", GRADLE_HOME.to_owned()),
        ("ANDROID_HOME", ANDROID_HOME.to_owned()),
        (
            "AGENT_RUN_BUILD_SOCKET",
            buildrun::DEFAULT_SOCKET.to_owned(),
        ),
        ("AGENT_RUN_REGISTRY", REGISTRY.to_owned()),
        // A clean cold start before the server serves (see buildrun::cold).
        ("AGENT_RUN_COLD_START", "1".to_owned()),
        ("AGENT_RUN_MIRROR", settings.mirror_url.to_owned()),
        (
            "AGENT_RUN_MIRROR_REMOTES",
            settings.mirror_remotes.join(","),
        ),
        (
            "AGENT_RUN_MAX_CONCURRENT",
            settings.max_concurrent.to_string(),
        ),
        ("AGENT_RUN_MIRROR_CA", buildrun::trust::CA.to_owned()),
        (
            "AGENT_RUN_JDK_LIST",
            settings.jdk_list.clone().unwrap_or_default(),
        ),
        (
            "JAVA_TOOL_OPTIONS",
            format!(
                "{JAVA_PROXY}{} {}",
                robolectric(settings),
                buildrun::trust::java_options()
            ),
        ),
        // The server writes these before it serves (see buildrun::trust).
        ("CURL_CA_BUNDLE", buildrun::trust::BUNDLE.to_owned()),
        ("SSL_CERT_FILE", buildrun::trust::BUNDLE.to_owned()),
        ("NODE_EXTRA_CA_CERTS", buildrun::trust::CA.to_owned()),
        ("HTTPS_PROXY", proxy.to_owned()),
        ("HTTP_PROXY", proxy.to_owned()),
        ("https_proxy", proxy.to_owned()),
        ("http_proxy", proxy.to_owned()),
        ("NO_PROXY", "localhost,127.0.0.1,mirror".to_owned()),
    ] {
        args.extend(["-e".into(), format!("{key}={value}")]);
    }
    args.extend([
        settings.image.to_owned(),
        "run".into(),
        "--".into(),
        SERVER.into(),
    ]);
    args
}

/// The plan's private folders, relative, for the build server: a Kotlin Toolchain project's
/// `build` among them keeps its output.
fn private_folders(plan: &Plan) -> Vec<String> {
    plan.mounts
        .iter()
        .filter(|m| matches!(m.kind, mountplan::Kind::Private { .. }))
        .map(|m| m.relative.clone())
        .collect()
}

/// Copies the host's SDK licenses into the SDK volume when they changed since the last copy
/// (or it failed): accepting a license on the Mac reaches builds on the next start. Licenses
/// are only added or updated, never removed; the host's stay as they are.
/// Without them the Android Gradle Plugin installs nothing.
pub fn sync_licenses(podman: &Podman, volume: &str, settings: &Settings) -> Result<(), String> {
    let Some(licenses) = settings
        .host_sdk
        .as_ref()
        .map(|sdk| sdk.join("licenses"))
        .filter(|l| l.is_dir())
    else {
        eprintln!(
            "agent-run: note: no Android SDK licenses on this Mac; builds that need SDK packages will fail until the SDK volume has them"
        );
        return Ok(());
    };
    // The volume by name and creation, so a recreated volume gets them again.
    let created = podman
        .run(&["volume", "inspect", "--format", "{{.CreatedAt}}", volume])
        .map_err(|e| e.to_string())?;
    let current = format!(
        "{} {}\n{}",
        volume,
        created.trim(),
        licenses_digest(&licenses)?
    );
    if fs::read_to_string(settings.licenses_copied).ok().as_deref() == Some(current.as_str()) {
        return Ok(());
    }
    // As the build container's user, the volume's first user, so it owns it.
    let target = format!("{ANDROID_HOME}/licenses");
    podman
        .run(&[
            "run",
            "--rm",
            "--network",
            "none",
            "--userns",
            "keep-id:uid=1000,gid=1000",
            "-v",
            &format!("{volume}:{ANDROID_HOME}"),
            "-v",
            &format!("{}:/licenses:ro", licenses.display()),
            "--entrypoint",
            "sh",
            settings.image,
            "-c",
            &format!("mkdir -p {target} && cp -R /licenses/. {target}/"),
        ])
        .map_err(|e| e.to_string())?;
    fs::write(settings.licenses_copied, current)
        .map_err(|e| format!("{}: {e}", settings.licenses_copied.display()))
}

/// The license files' names and contents, so any change shows.
fn licenses_digest(licenses: &Path) -> Result<String, String> {
    let mut entries: Vec<_> = fs::read_dir(licenses)
        .map_err(|e| format!("{}: {e}", licenses.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();
    let mut digest = String::new();
    for path in entries.iter().filter(|p| p.is_file()) {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        digest += &format!(
            "{}={}\n",
            path.file_name().unwrap_or_default().to_string_lossy(),
            text.trim()
        );
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_instructions_cover_kotlin_toolchain_and_project_plugins() {
        assert!(INSTRUCTIONS.contains("`kotlin-run <arguments>`"));
        assert!(INSTRUCTIONS.contains("`kotlin-run build`"));
        assert!(INSTRUCTIONS.contains("`kotlin-run do <plugin-command>`"));
        assert!(INSTRUCTIONS.contains("not `./kotlin`"));
        assert!(INSTRUCTIONS.contains("Kotlin Toolchain 0.14.0 or newer"));
        assert!(INSTRUCTIONS.contains("iOS and other Kotlin/Native targets don't build here"));
        assert!(INSTRUCTIONS.contains("`kotlin-run publish mavenLocal -m <module>`"));
    }

    #[test]
    fn robolectric_uses_the_remote_that_serves_central() {
        let settings = |remotes: &[&str]| Settings {
            image: "img",
            proxy: None,
            memory: 1,
            cpus: 1.0,
            max_concurrent: 1,
            containers: 1,
            mirror_remotes: remotes.iter().map(|r| r.to_string()).collect(),
            mirror_url: "https://mirror:8443",
            mirror_ca: Path::new("/ca.crt"),
            jdk_list: None,
            host_sdk: None,
            licenses_copied: Path::new("/nonexistent"),
        };
        assert_eq!(
            robolectric(&settings(&[
                "google=https://dl.google.com/dl/android/maven2",
                "mc=https://repo1.maven.org/maven2/",
            ])),
            " -Drobolectric.dependency.repo.url=https://mirror:8443/mc"
        );
        assert_eq!(
            robolectric(&settings(&[
                "google=https://dl.google.com/dl/android/maven2"
            ])),
            ""
        );
    }

    #[test]
    fn agents_hear_of_mise_only_where_the_project_uses_it() {
        let dir = std::env::temp_dir().join(format!("builds-mise-{}", std::process::id()));
        fs::create_dir_all(dir.join(".config")).unwrap();
        assert!(!uses_mise(&dir));
        fs::write(dir.join(".config/mise.toml"), "[tools]\n").unwrap();
        assert!(uses_mise(&dir));
        assert!(!INSTRUCTIONS.contains("mise") && MISE_INSTRUCTIONS.contains("mise-run install"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_build_server_learns_the_private_folders() {
        let mount = |relative: &str, kind| mountplan::Mount {
            relative: relative.into(),
            kind,
            host_ino: None,
        };
        let plan = Plan {
            checkout: "/Users/me/app".into(),
            volume: "v".into(),
            mounts: vec![
                mount("", mountplan::Kind::Workspace),
                mount("lib", mountplan::Kind::Pin),
                mount(
                    "lib/build",
                    mountplan::Kind::Private {
                        subpath: "private/lib/build".into(),
                    },
                ),
                mount("secrets", mountplan::Kind::Mask),
                mount(
                    "build",
                    mountplan::Kind::Private {
                        subpath: "private/build".into(),
                    },
                ),
            ],
        };
        assert_eq!(private_folders(&plan), ["lib/build", "build"]);
    }

    #[test]
    fn one_container_serves_every_member_with_its_own_state() {
        let ns = podman::Namespace::default();
        let (app, lib) = (
            Project::new(&ns, Path::new("/Users/me/app")),
            Project::new(&ns, Path::new("/Users/me/lib")),
        );
        let plan = |project: &Project| Plan {
            checkout: project.checkout.clone(),
            volume: project.state_volume(),
            mounts: vec![mountplan::Mount {
                relative: String::new(),
                kind: mountplan::Kind::Workspace,
                host_ino: Some(1),
            }],
        };
        let (app_plan, lib_plan) = (plan(&app), plan(&lib));
        let sdk = PathBuf::from("/Users/me/Library/Android/sdk");
        let links = vec![
            "-v".to_owned(),
            "/engram/AGENTS.md:/engram/AGENTS.md:ro,z".to_owned(),
        ];
        let member = |project, plan| Member {
            project,
            plan,
            sdk_dir: Some(sdk.clone()),
            link_mounts: links.clone(),
            container: None,
        };
        let members = [member(&app, &app_plan), member(&lib, &lib_plan)];
        let settings = Settings {
            image: "img",
            proxy: Some(("build-123", "http://build-123:secret@proxy:3128")),
            memory: 16 << 30,
            cpus: 8.0,
            max_concurrent: 1,
            containers: 2,
            mirror_remotes: vec!["central=https://repo.maven.apache.org/maven2".into()],
            mirror_url: "https://mirror:8443",
            mirror_ca: Path::new("/state/mirror-tls/ca.crt"),
            jdk_list: Some("https://mirror:8443/agent_run".into()),
            host_sdk: None,
            licenses_copied: Path::new("/nonexistent"),
        };
        let name = container(&ns, 2);
        let argv = run_args(&name, &members.iter().collect::<Vec<_>>(), &settings);
        let args = argv.join(" ");
        let pair = |a: &str, b: &str| argv.windows(2).any(|w| w == [a, b]);
        let count = |needle: &str| args.matches(needle).count();
        assert!(pair("--name", &name) && pair("--network", &network(&ns)));
        assert!(!args.contains("--pod"), "{args}");
        assert!(pair("--userns", "keep-id:uid=1000,gid=1000"));
        assert!(
            argv.iter().any(|a| a == "--init"),
            "orphans are reaped: {args}"
        );
        // What decides whether it's reused: its settings and its age; a clean cold start first.
        assert!(pair(
            "--label",
            &format!("agent-run.build-settings={}", settings.fingerprint())
        ));
        assert!(
            argv.iter()
                .any(|a| a.starts_with("agent-run.build-started="))
        );
        assert!(pair("-e", "AGENT_RUN_COLD_START=1"));
        // Each project: its plan, labeled, and its own build state and home.
        for project in [&app, &lib] {
            assert_eq!(
                count(&format!(
                    "type=bind,src={0},dst={0}",
                    project.checkout.display()
                )),
                1,
                "{args}"
            );
            assert!(pair(
                "--label",
                &format!(
                    "agent-run.build-plan.{}={}",
                    project.id,
                    plan(project).hash()
                )
            ));
            assert!(args.contains(&format!(
                "src={},dst=/build-state/{},subpath=build,",
                project.state_volume(),
                project.id
            )));
            assert!(args.contains(&format!(
                "src={},dst=/build-home/{},subpath=home,",
                project.state_volume(),
                project.id
            )));
        }
        // What both name is mounted once.
        assert_eq!(count(":/Users/me/Library/Android/sdk:z"), 1, "{args}");
        assert_eq!(
            count("/engram/AGENTS.md:/engram/AGENTS.md:ro,z"),
            1,
            "{args}"
        );
        // The shared Gradle home, SDK and socket.
        assert!(pair(
            "-v",
            &format!("{}:/home/build/.gradle:z", volume(&name, "gradle"))
        ));
        assert!(pair("-v", &format!("{}:/android:z", android_volume(&ns))));
        assert!(pair(
            "-v",
            &format!("{}:/run/agent-run-build:z", volume(&name, "socket"))
        ));
        assert!(
            args.find(&format!("{}:/home/build:z", volume(&name, "home")))
                .unwrap()
                < args.find(":/home/build/.gradle:z").unwrap(),
            "a writable home, before the Gradle home inside it: {args}"
        );
        let env = |pair: &str| argv.windows(2).any(|w| w[0] == "-e" && w[1] == pair);
        assert!(env(
            "AGENT_RUN_BUILD_SOCKET=/run/agent-run-build/build.sock"
        ));
        assert!(env("AGENT_RUN_REGISTRY=/tmp/agent-run-builds"));
        assert!(env("HTTPS_PROXY=http://build-123:secret@proxy:3128"));
        assert!(pair("--label", "agent-run.build-proxy-user=build-123"));
        assert!(env("AGENT_RUN_JDK_LIST=https://mirror:8443/agent_run"));
        assert!(env("AGENT_RUN_MIRROR=https://mirror:8443"));
        assert!(env("AGENT_RUN_MIRROR_CA=/etc/agent-run/mirror-ca.crt"));
        assert!(env("CURL_CA_BUNDLE=/tmp/agent-run/ca-bundle.pem"));
        assert!(env("NODE_EXTRA_CA_CERTS=/etc/agent-run/mirror-ca.crt"));
        assert!(
            args.contains("AGENT_RUN_MIRROR_REMOTES=central=https://repo.maven.apache.org/maven2")
        );
        assert!(args.contains("--memory 17179869184 --cpus 8 "), "{args}");
        assert!(
            args.contains("-v /state/mirror-tls/ca.crt:/etc/agent-run/mirror-ca.crt:ro,z"),
            "{args}"
        );
        assert!(
            args.contains(
                "-Drobolectric.dependency.repo.url=https://mirror:8443/central -Djavax.net.ssl"
            ),
            "Robolectric downloads through the mirror: {args}"
        );
        assert!(
            argv.iter()
                .any(|a| a.starts_with("JAVA_TOOL_OPTIONS=-Dhttp.proxyHost=proxy")
                    && a.ends_with("-Djavax.net.ssl.trustStore=/tmp/agent-run/truststore.p12 -Djavax.net.ssl.trustStorePassword=changeit")),
            "{args}"
        );
        assert!(args.ends_with("img run -- /usr/local/bin/gradle-run-server"));
    }

    #[test]
    fn settings_that_change_start_the_container_anew() {
        let settings = |memory| Settings {
            image: "img",
            proxy: None,
            memory,
            cpus: 8.0,
            max_concurrent: 1,
            containers: 1,
            mirror_remotes: vec![],
            mirror_url: "https://mirror:8443",
            mirror_ca: Path::new("/ca.crt"),
            jdk_list: None,
            host_sdk: None,
            licenses_copied: Path::new("/nonexistent"),
        };
        assert_eq!(
            settings(16 << 30).fingerprint(),
            settings(16 << 30).fingerprint()
        );
        assert_ne!(
            settings(16 << 30).fingerprint(),
            settings(8 << 30).fingerprint()
        );
    }

    #[test]
    fn nested_checkouts_cannot_share_the_container() {
        let ns = podman::Namespace::default();
        let (outer, inner) = (
            Project::new(&ns, Path::new("/Users/me/app")),
            Project::new(&ns, Path::new("/Users/me/app/tools")),
        );
        let plan = |project: &Project| Plan {
            checkout: project.checkout.clone(),
            volume: project.state_volume(),
            mounts: vec![],
        };
        let (a, b) = (plan(&outer), plan(&inner));
        let member = |project, plan| Member {
            project,
            plan,
            sdk_dir: None,
            link_mounts: vec![],
            container: None,
        };
        let (outer_m, inner_m) = (member(&outer, &a), member(&inner, &b));
        let error = check_disjoint(&[&outer_m, &inner_m]).unwrap_err();
        assert!(
            error.contains("/Users/me/app/tools is inside /Users/me/app"),
            "{error}"
        );
        let sibling = Project::new(&ns, Path::new("/Users/me/application"));
        let c = plan(&sibling);
        assert!(check_disjoint(&[&outer_m, &member(&sibling, &c)]).is_ok());
    }

    #[test]
    fn agents_get_their_project_state_the_socket_and_the_token() {
        let project = Project::new(&podman::Namespace::default(), Path::new("/Users/me/app"));
        let args = agent_args(&project, "agent-run-build-2", "ab").join(" ");
        assert!(args.contains(&format!(
            "type=volume,src={},dst=/build-state/{},subpath=build,ro,",
            project.state_volume(),
            project.id
        )));
        assert!(
            args.contains("-v agent-run-build-2-socket:/run/agent-run-build:ro,z"),
            "its own build container's socket: {args}"
        );
        assert!(args.ends_with("-e AGENT_RUN_BUILD_TOKEN=ab"));
        let token = token().unwrap();
        assert_eq!(token.len(), 64);
        assert!(buildrun::registry::valid_token(&token));
        assert_ne!(token, super::token().unwrap());
    }
}
