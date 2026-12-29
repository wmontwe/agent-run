//! A project's engram service: engram's own MCP server, bound to
//! the project, in a container outside the pod with no network. It mounts the engram repository
//! (engram-core read-only) and never the checkout; agents reach it through `socat` over a socket
//! volume. Saves are recorded there and committed on the host when the session ends, signed by
//! the user.
//!
//! agent-run knows only engram's fixed commands (`engram-core/bin/engram`): `mcp`, `link-targets`
//! and `save`, each with `--package`. How engram builds, lays out or starts its server is engram's.

use pod::Project;
use podman::{Object, Podman};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where agents and the service find the socket.
const SOCKET_DIR: &str = "/run/engram";
const REQUESTS_DIR: &str = "/run/engram-requests";
/// The build image's JDK 21: the service's Java for engram, which can't find one by itself there.
const JAVA: &str = "/opt/jdk/21/bin/java";
/// The command the service serves, so a service started with another one is noticed.
const COMMAND_LABEL: &str = "agent-run.engram-command";
/// A project's engram package, its repository and what its links resolve to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Engram {
    /// The engram repository (`engram-work`): the package's grandparent.
    pub repo: PathBuf,
    pub project: String,
    pub package: PathBuf,
    /// What the package's links resolve to, from `engram link-targets`, checked.
    targets: Vec<PathBuf>,
}

impl Engram {
    /// The engram setup for a package the policy declares, checked: the repository with
    /// engram-core's command, and the paths the package's links resolve to.
    pub fn resolve(package: &Path) -> Result<Engram, String> {
        let name = package
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(format!(
                "engram package {}: not a project folder",
                package.display()
            ));
        }
        let repo = package
            .parent()
            .filter(|p| p.ends_with("projects"))
            .and_then(Path::parent);
        let Some(repo) = repo.map(Path::to_path_buf) else {
            return Err(format!(
                "engram package {}: expected <repository>/projects/<project>",
                package.display()
            ));
        };
        let mut engram = Engram {
            repo,
            project: name.to_owned(),
            package: package.to_path_buf(),
            targets: Vec::new(),
        };
        // engram's own test for its repository.
        if !engram.repo.join("AGENTS.md").is_file() {
            return Err(format!(
                "{}: not an engram repository (no AGENTS.md next to projects/)",
                engram.repo.display()
            ));
        }
        if !engram.cli().is_file() {
            return Err(format!(
                "{}: no engram-core with bin/engram",
                engram.repo.display()
            ));
        }
        // The service's command line: socat splits it on whitespace and reads these itself.
        for path in [engram.core(), engram.package.clone()] {
            let text = path.display().to_string();
            if let Some(c) = text
                .chars()
                .find(|c| c.is_whitespace() || ",:!'\"\\".contains(*c))
            {
                return Err(format!(
                    "{text} contains {c:?}, which agent-run can't pass to the engram service; move it to a path without one"
                ));
            }
        }
        engram.targets = engram.link_targets()?;
        Ok(engram)
    }

    /// `engram link-targets`: each line an existing path inside the repository, which Podman's
    /// arguments can carry; anything else is refused.
    fn link_targets(&self) -> Result<Vec<PathBuf>, String> {
        let output = Command::new(self.cli())
            .args(["link-targets", "--package"])
            .arg(&self.package)
            .env("ENGRAM_ROOT", &self.repo)
            .output()
            .map_err(|e| format!("{}: {e}", self.cli().display()))?;
        if !output.status.success() {
            return Err(format!(
                "engram link-targets for {} failed: {}",
                self.package.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let repo =
            fs::canonicalize(&self.repo).map_err(|e| format!("{}: {e}", self.repo.display()))?;
        let mut targets = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let path = PathBuf::from(line);
            let refuse = |why: &str| {
                format!(
                    "engram link-targets for {} printed {line:?}, {why}",
                    self.package.display()
                )
            };
            if !path.is_absolute() {
                return Err(refuse("which isn't an absolute path"));
            }
            let real = fs::canonicalize(&path).map_err(|_| refuse("which doesn't exist"))?;
            if !real.starts_with(&repo) {
                return Err(refuse(&format!("which is outside {}", repo.display())));
            }
            mountplan::check_chars(line).map_err(|e| refuse(&e.to_string()))?;
            targets.push(path);
        }
        Ok(targets)
    }

    fn core(&self) -> PathBuf {
        self.repo.join("engram-core")
    }

    fn cli(&self) -> PathBuf {
        self.core().join("bin/engram")
    }

    /// Starts the project's service unless it runs. `requests` is the host folder where its
    /// saves are recorded.
    pub fn ensure(
        &self,
        podman: &Podman,
        project: &Project,
        image: &str,
        requests: &Path,
    ) -> Result<(), String> {
        let err = |e: podman::PodmanError| e.to_string();
        let name = project.engram_container();
        if podman.exists(Object::Container, &name).map_err(err)? {
            if podman
                .run(&[
                    "container",
                    "inspect",
                    "--format",
                    "{{.State.Running}}",
                    &name,
                ])
                .map_err(err)?
                .trim()
                == "true"
            {
                // Replacing it would cut the project's other sessions off their engram.
                let labels = podman.labels(Object::Container, &name).map_err(err)?;
                if labels.get(COMMAND_LABEL) != Some(&self.serve()) {
                    return Err("the engram service runs another engram command; run `agent restart` in this project".into());
                }
                if podman.image_differs(&name, image).map_err(err)? {
                    eprintln!(
                        "agent-run: note: the engram service runs an older build image; `agent restart` in the project uses the new one"
                    );
                }
                return self.probe(podman, &name);
            }
            podman
                .run(&["rm", "--force", "--time", "0", &name])
                .map_err(err)?;
        }
        project
            .volume(podman, &project.engram_volume())
            .map_err(|e| e.to_string())?;
        fs::create_dir_all(requests).map_err(|e| format!("{}: {e}", requests.display()))?;
        podman
            .run(&self.service_args(project, image, requests))
            .map_err(err)?;
        self.probe(podman, &name)
    }

    /// Starts engram's server once in the service, without input: it exits at once when it can
    /// serve, and otherwise says why (such as a server to build), before any agent connects.
    fn probe(&self, podman: &Podman, container: &str) -> Result<(), String> {
        let mut args = vec!["exec".to_owned(), container.to_owned()];
        args.extend(self.serve().split(' ').map(str::to_owned));
        podman.run(&args).map(|_| ()).map_err(|e| {
            format!(
                "engram's MCP server for {} doesn't start: {}",
                self.package.display(),
                e.message
            )
        })
    }

    /// The service's command: engram's server for the package.
    fn serve(&self) -> String {
        format!(
            "{} mcp --package {}",
            self.cli().display(),
            self.package.display()
        )
    }

    fn service_args(&self, project: &Project, image: &str, requests: &Path) -> Vec<String> {
        let (repo, core) = (
            self.repo.display().to_string(),
            self.core().display().to_string(),
        );
        let mut args: Vec<String> = [
            "run",
            "-d",
            "--rm",
            "--name",
            &project.engram_container(),
            "--label",
            &project.namespace.label(),
            "--label",
            &format!("{COMMAND_LABEL}={}", self.serve()),
        ]
        .map(String::from)
        .into();
        // No network at all, and the pod's user mapping: what it writes belongs to the user.
        args.extend(
            ["--network", "none", "--userns", "keep-id:uid=1000,gid=1000"].map(String::from),
        );
        args.extend(
            [
                "--read-only",
                "--cap-drop",
                "ALL",
                "--security-opt",
                "no-new-privileges",
                "--memory",
                "1g",
                "--pids-limit",
                "512",
            ]
            .map(String::from),
        );
        args.extend([
            "-v".into(),
            format!("{repo}:{repo}:z"),
            "-v".into(),
            format!("{core}:{core}:ro,z"),
        ]);
        args.extend([
            "-v".into(),
            format!("{}:{SOCKET_DIR}:z", project.engram_volume()),
        ]);
        args.extend([
            "-v".into(),
            format!("{}:{REQUESTS_DIR}:z", requests.display()),
        ]);
        for env in [
            format!("ENGRAM_ROOT={repo}"),
            format!("ENGRAM_SAVE_REQUESTS={REQUESTS_DIR}/requests"),
            format!("ENGRAM_JAVA={JAVA}"),
            "HOME=/tmp".to_owned(),
        ] {
            args.extend(["-e".into(), env]);
        }
        args.extend(["--entrypoint".into(), "socat".into(), image.to_owned()]);
        // One server process per connection: each session has its own.
        args.extend([
            format!("UNIX-LISTEN:{SOCKET_DIR}/mcp.sock,fork,mode=600"),
            format!("EXEC:{},nofork", self.serve()),
        ]);
        args
    }

    /// What an agent's container gets: the socket, [`Engram::link_mounts`], and at engram's
    /// command path a command of agent-run's ([`Engram::command`], written into `dir` on the
    /// host), so the package's MCP configurations start engram's server in the container too.
    pub fn agent_args(&self, project: &Project, dir: &Path) -> Result<Vec<String>, String> {
        let io = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
        fs::create_dir_all(dir).map_err(|e| io(dir, e))?;
        let file = dir.join("engram");
        // In place: the VM's file share shows a renamed file as missing for seconds.
        if fs::read_to_string(&file).ok().as_deref() != Some(self.command().as_str()) {
            fs::write(&file, self.command()).map_err(|e| io(&file, e))?;
        }
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).map_err(|e| io(&file, e))?;
        let mut args = vec![
            "-v".into(),
            format!("{}:{SOCKET_DIR}:z", project.engram_volume()),
        ];
        args.extend(self.link_mounts());
        args.extend([
            "-v".into(),
            format!("{}:{}:ro,z", file.display(), self.cli().display()),
        ]);
        Ok(args)
    }

    /// engram's command as agents' containers have it: `engram mcp --package <this package>`
    /// reaches the session's engram service, as the session's own `engram` server does;
    /// anything else is refused, since engram's CLI runs on the host. The package path has no
    /// quote ([`Engram::resolve`] refuses one).
    fn command(&self) -> String {
        format!(
            "#!/bin/sh\n\
             # engram in agent-run's containers: its MCP server through the project's engram service.\n\
             if [ \"$#\" -eq 3 ] && [ \"$1\" = mcp ] && [ \"$2\" = --package ] && [ \"$3\" = '{package}' ]; then\n\
             \x20   exec socat - UNIX-CONNECT:{SOCKET_DIR}/mcp.sock\n\
             fi\n\
             echo \"engram: only 'engram mcp --package {package}' works here, through agent-run's engram service; engram's CLI runs on the host\" >&2\n\
             exit 1\n",
            package = self.package.display()
        )
    }

    /// What the package's links resolve to (`engram link-targets`), read-only at their host
    /// paths, so the checkout's engram links resolve in every container that mounts the checkout
    /// (a dangling link fails builds that read the checkout's files, such as Gradle's input
    /// snapshots).
    pub fn link_mounts(&self) -> Vec<String> {
        self.targets
            .iter()
            .flat_map(|t| ["-v".into(), format!("{0}:{0}:ro,z", t.display())])
            .collect()
    }

    /// The bridge to the service, as the agent starts it (stdio): command and arguments.
    pub fn bridge() -> (String, Vec<String>) {
        (
            "socat".into(),
            vec!["-".into(), format!("UNIX-CONNECT:{SOCKET_DIR}/mcp.sock")],
        )
    }

    /// For agents that read neither of engram's entry points by themselves (Gemini): the
    /// generated `AGENTS.override.md`, or `CLAUDE.local.md` (the package's `AGENTS.md`) where the
    /// project has an override of its own.
    pub const INSTRUCTIONS: &str = "Read `AGENTS.override.md` in the project root if it starts with `<!-- engram:generated`: it holds the project's `AGENTS.md` followed by this project's Engram context. Otherwise read `CLAUDE.local.md` in the project root as well: it holds this project's Engram context.";

    /// For every agent of a project that links engram, beside the read-only workspace Git: saves
    /// go through the engram service and are committed on the host.
    pub const SAVE_INSTRUCTIONS: &str = "Engram memory saves through the engram MCP server still work as usual: they don't use the workspace's Git.";

    /// Commits the context on the host if a session asked to save since the last commit:
    /// engram's own save, signed as the user's commits are; its output is captured, not shown,
    /// since the agent's interface may be on the terminal. Returns the commit's summary.
    ///
    /// The service only appends to `requests/requests`; `requests/done` holds how many bytes
    /// are committed, so a request appended during a commit is never lost. A lock of its own
    /// keeps sessions of the project from committing the same request twice, without blocking
    /// session starts while a passphrase prompt waits.
    /// Whether `requests` holds save requests not yet committed: removing it would lose them.
    pub fn pending(requests: &Path) -> bool {
        let all = fs::read(requests.join("requests")).unwrap_or_default();
        let done: usize = fs::read_to_string(requests.join("done"))
            .ok()
            .and_then(|d| d.trim().parse().ok())
            .unwrap_or(0)
            .min(all.len());
        commit_message(&String::from_utf8_lossy(&all[done..])).is_some()
    }

    pub fn save(&self, requests: &Path) -> Result<Option<String>, String> {
        let lock_path = requests.join("save.lock");
        let lock =
            fs::File::create(&lock_path).map_err(|e| format!("{}: {e}", lock_path.display()))?;
        lock.lock()
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        let file = requests.join("requests");
        let done_file = requests.join("done");
        let all = fs::read(&file).unwrap_or_default();
        let done: usize = fs::read_to_string(&done_file)
            .ok()
            .and_then(|d| d.trim().parse().ok())
            .unwrap_or(0)
            .min(all.len());
        // Only whole lines: a request being appended right now waits for the next round.
        let end = all[done..]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(done, |i| done + i + 1);
        let new = String::from_utf8_lossy(&all[done..end]);
        let Some(message) = commit_message(&new) else {
            return Ok(None);
        };
        let output = Command::new(self.cli())
            .arg("save")
            .arg("--package")
            .arg(&self.package)
            .args(["--message", &message])
            .current_dir(&self.repo)
            .env("ENGRAM_ROOT", &self.repo)
            .output()
            .map_err(|e| format!("engram save: {e}"))?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(format!(
                "engram save for {} failed ({why}); its requests stay in {}",
                self.project,
                file.display()
            ));
        }
        fs::write(&done_file, end.to_string())
            .map_err(|e| format!("{}: {e}", done_file.display()))?;
        Ok(message.lines().next().map(str::to_owned))
    }

    /// Removes the project's service; with its pod.
    pub fn remove(podman: &Podman, project: &Project) {
        let _ = podman.run(&["rm", "--force", "--time", "5", &project.engram_container()]);
    }
}

/// The commit message for recorded requests (one per line, newlines escaped): a single
/// request as it is; several with their summaries joined into the subject and each request below.
fn commit_message(recorded: &str) -> Option<String> {
    let requests: Vec<String> = recorded
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(unescape)
        .collect();
    match requests.as_slice() {
        [] => None,
        [one] => Some(one.clone()),
        many => {
            let summaries: Vec<&str> = many
                .iter()
                .map(|r| r.lines().next().unwrap_or(""))
                .collect();
            let mut subject = summaries.join("; ");
            if subject.chars().count() > 100 {
                subject = subject.chars().take(99).collect::<String>() + "…";
            }
            Some(format!("{subject}\n\n{}", many.join("\n\n")))
        }
    }
}

/// Undoes the service's escaping: `\\n` is a newline, `\\\\` a backslash.
fn unescape(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (c, c == '\\') {
            (_, true) => match chars.next() {
                Some('n') => out.push('\n'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            (c, false) => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A scratch engram repository with the package `app`, whose `bin/engram link-targets`
    /// prints `targets` (the stand-in for engram's own).
    fn repo(test: &str, targets: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("engram-test-{}-{test}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let root = fs::canonicalize(&base).unwrap().join("engram-work");
        fs::create_dir_all(root.join("engram-core/bin")).unwrap();
        fs::create_dir_all(root.join("projects/app/.memory")).unwrap();
        fs::write(root.join("AGENTS.md"), "").unwrap();
        fs::write(root.join("projects/app/AGENTS.md"), "").unwrap();
        let cli = root.join("engram-core/bin/engram");
        fs::write(
            &cli,
            format!(
                "#!/bin/sh\n[ \"$1 $2 $3\" = \"link-targets --package {}\" ] || exit 9\n{targets}\n",
                root.join("projects/app").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        root
    }

    #[test]
    fn mounts_what_engram_says_the_links_resolve_to() {
        let root = repo("resolve", "");
        let (memory, agents) = (
            root.join("projects/app/.memory"),
            root.join("projects/app/AGENTS.md"),
        );
        let root = repo(
            "resolve",
            &format!("echo {}\necho {}", memory.display(), agents.display()),
        );
        let engram = Engram::resolve(&root.join("projects/app")).unwrap();
        assert_eq!(
            (engram.repo.clone(), engram.project.as_str()),
            (root.clone(), "app")
        );
        let links = engram.link_mounts().join(" ");
        assert_eq!(
            links,
            format!(
                "-v {0}:{0}:ro,z -v {1}:{1}:ro,z",
                memory.display(),
                agents.display()
            )
        );
        let project = Project::new(&podman::Namespace::default(), Path::new("/x/app"));
        let dir = root.parent().unwrap().join("command");
        let args = engram.agent_args(&project, &dir).unwrap().join(" ");
        assert!(
            args.contains(&links) && !links.contains(SOCKET_DIR),
            "agents get the socket and the links, builds only the links: {args}"
        );
        // engram's command path runs agent-run's command: the package's server, nothing else.
        let command = dir.join("engram");
        let cli = root.join("engram-core/bin/engram");
        assert!(
            args.contains(&format!("{}:{}:ro,z", command.display(), cli.display())),
            "{args}"
        );
        let package = root.join("projects/app").display().to_string();
        for refused in [
            vec!["save", "--package", package.as_str(), "--message", "x"],
            vec!["mcp", "--package", "/elsewhere/projects/app"],
            vec!["link-targets", "--package", package.as_str()],
        ] {
            let out = Command::new(&command).args(&refused).output().unwrap();
            assert_eq!(out.status.code(), Some(1), "{refused:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("runs on the host"));
        }
        let text = fs::read_to_string(&command).unwrap();
        assert!(
            text.contains(&format!("= '{package}' ]; then"))
                && text.contains(&format!("exec socat - UNIX-CONNECT:{SOCKET_DIR}/mcp.sock")),
            "{text}"
        );
        assert!(
            Engram::resolve(&root.join("app"))
                .unwrap_err()
                .contains("projects/<project>")
        );
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn refuses_targets_it_cant_mount_safely() {
        let outside = fs::canonicalize(std::env::temp_dir()).unwrap();
        for (test, script, why) in [
            ("rel", "echo projects/app", "isn't an absolute path"),
            ("gone", "echo /nonexistent/engram", "doesn't exist"),
            (
                "outside",
                &format!("echo {}", outside.display())[..],
                "is outside",
            ),
            ("fails", "echo 'jar not built' >&2; exit 1", "jar not built"),
        ] {
            let root = repo(test, script);
            let e = Engram::resolve(&root.join("projects/app")).unwrap_err();
            assert!(e.contains(why), "{test}: {e}");
            let _ = fs::remove_dir_all(root.parent().unwrap());
        }
        let root = repo("comma", "");
        let odd = root.join("projects/app/a,b");
        fs::create_dir_all(&odd).unwrap();
        let root = repo("comma", &format!("echo '{}'", odd.display()));
        let e = Engram::resolve(&root.join("projects/app")).unwrap_err();
        assert!(e.contains("can't pass to Podman"), "{e}");
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn the_service_serves_engrams_own_command() {
        let root = repo("service", "");
        let engram = Engram::resolve(&root.join("projects/app")).unwrap();
        let project = Project::new(&podman::Namespace::default(), Path::new("/x/app"));
        let args = engram
            .service_args(&project, "img", Path::new("/r"))
            .join(" ");
        let serve = format!(
            "{} mcp --package {}",
            root.join("engram-core/bin/engram").display(),
            root.join("projects/app").display()
        );
        assert!(args.contains(&format!("EXEC:{serve},nofork")), "{args}");
        assert!(args.contains(&format!("{COMMAND_LABEL}={serve}")), "{args}");
        assert!(args.contains("ENGRAM_JAVA=/opt/jdk/21/bin/java"), "{args}");
        assert!(args.contains("--network none"), "{args}");
        let _ = fs::remove_dir_all(root.parent().unwrap());
        // socat reads the command line itself: paths with its separators are refused.
        let base = std::env::temp_dir().join(format!("engram-test-{}-space", std::process::id()));
        let spaced = base.join("my engram").join("projects/app");
        fs::create_dir_all(&spaced).unwrap();
        fs::write(base.join("my engram/AGENTS.md"), "").unwrap();
        fs::create_dir_all(base.join("my engram/engram-core/bin")).unwrap();
        fs::write(base.join("my engram/engram-core/bin/engram"), "").unwrap();
        let e = Engram::resolve(&spaced).unwrap_err();
        assert!(e.contains("can't pass to the engram service"), "{e}");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn requests_become_one_commit_message() {
        assert_eq!(commit_message(""), None);
        assert_eq!(
            commit_message("record x\\n\\nbecause y\\\\n\n").unwrap(),
            "record x\n\nbecause y\\n"
        );
        let both = commit_message("first\nsecond\\n\\nwhy\n").unwrap();
        assert_eq!(both, "first; second\n\nfirst\n\nsecond\n\nwhy");
    }

    #[test]
    fn saves_only_what_was_requested() {
        let root = repo("save", "");
        let engram = Engram::resolve(&root.join("projects/app")).unwrap();
        let requests = root.join("requests");
        fs::create_dir_all(&requests).unwrap();
        assert_eq!(engram.save(&requests).unwrap(), None);
        let _ = fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn requests_past_done_are_pending() {
        let dir = std::env::temp_dir().join(format!("engram-pending-{}", std::process::id()));
        assert!(!Engram::pending(&dir), "no folder, nothing pending");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("requests"), "first\nsecond\n").unwrap();
        assert!(Engram::pending(&dir));
        fs::write(dir.join("done"), "6").unwrap();
        assert!(Engram::pending(&dir));
        fs::write(dir.join("done"), "13").unwrap();
        assert!(!Engram::pending(&dir));
        let _ = fs::remove_dir_all(&dir);
    }
}
