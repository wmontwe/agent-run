//! Which projects the shared build container serves and which sessions may build in them.
//! The launcher writes it through `gradle-run-server project|session ...` (`podman exec`), the
//! server reads it for every request. A session is known by a random token its agent's
//! container holds: the server never takes a project or display from the request itself, so
//! the same works once builds run on another machine. It lives in the container's own
//! storage and goes with the container.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// A project the container serves, mounted at its checkout path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub workspace: PathBuf,
    /// The project's build state: build folders, project cache, Kotlin's and Cargo's state.
    pub build_state: PathBuf,
    /// The project's own home for its builds (`~/.android`, Maven local, tools' caches).
    pub home: PathBuf,
    /// The checkout's private folders, relative.
    pub private: Vec<String>,
}

/// A session that may build: its project and its display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub project: String,
    pub display: Option<String>,
}

pub struct Registry {
    dir: PathBuf,
}

/// Tokens are what the launcher makes them: 32 to 128 lowercase hex digits. Anything else is
/// refused before it names a file.
pub fn valid_token(token: &str) -> bool {
    (32..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Project ids as agent-run names them: lowercase letters, digits and `-`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// `key\tvalue` lines; values can't hold tabs or newlines (paths with them are refused).
fn fields(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|line| line.split_once('\t'))
}

fn clean(value: &str, what: &str) -> io::Result<()> {
    if value.contains(['\t', '\n', '\r']) {
        return Err(invalid(format!("{what} holds a tab or newline")));
    }
    Ok(())
}

impl Registry {
    pub fn new(dir: impl Into<PathBuf>) -> Registry {
        Registry { dir: dir.into() }
    }

    fn file(&self, kind: &str, name: &str) -> PathBuf {
        self.dir.join(kind).join(name)
    }

    /// Written beside and renamed: a request never reads half a file.
    fn write(&self, kind: &str, name: &str, text: &str) -> io::Result<()> {
        let folder = self.dir.join(kind);
        fs::create_dir_all(&folder)?;
        let partial = folder.join(format!(".{name}.partial"));
        fs::write(&partial, text)?;
        fs::rename(&partial, folder.join(name))
    }

    pub fn add_project(&self, project: &Project) -> io::Result<()> {
        if !valid_id(&project.id) {
            return Err(invalid(format!("invalid project id {:?}", project.id)));
        }
        let mut text = String::new();
        for (key, path) in [
            ("workspace", &project.workspace),
            ("build-state", &project.build_state),
            ("home", &project.home),
        ] {
            let value = path
                .to_str()
                .ok_or_else(|| invalid(format!("{key} isn't UTF-8")))?;
            if !path.is_absolute() {
                return Err(invalid(format!("{key} {value} isn't absolute")));
            }
            clean(value, key)?;
            text += &format!("{key}\t{value}\n");
        }
        for folder in &project.private {
            clean(folder, "a private folder")?;
            text += &format!("private\t{folder}\n");
        }
        self.write("projects", &project.id, &text)
    }

    pub fn project(&self, id: &str) -> io::Result<Project> {
        if !valid_id(id) {
            return Err(invalid(format!("invalid project id {id:?}")));
        }
        let text = fs::read_to_string(self.file("projects", id))?;
        let mut project = Project {
            id: id.to_owned(),
            workspace: PathBuf::new(),
            build_state: PathBuf::new(),
            home: PathBuf::new(),
            private: Vec::new(),
        };
        for (key, value) in fields(&text) {
            match key {
                "workspace" => project.workspace = value.into(),
                "build-state" => project.build_state = value.into(),
                "home" => project.home = value.into(),
                "private" => project.private.push(value.to_owned()),
                _ => {}
            }
        }
        if [&project.workspace, &project.build_state, &project.home]
            .iter()
            .any(|p| p.as_os_str().is_empty())
        {
            return Err(invalid(format!("project {id} is incomplete")));
        }
        Ok(project)
    }

    pub fn add_session(&self, token: &str, session: &Session) -> io::Result<()> {
        if !valid_token(token) {
            return Err(invalid("invalid session token"));
        }
        if !valid_id(&session.project) {
            return Err(invalid(format!("invalid project id {:?}", session.project)));
        }
        let mut text = format!("project\t{}\n", session.project);
        if let Some(display) = &session.display {
            clean(display, "the display")?;
            text += &format!("display\t{display}\n");
        }
        self.write("sessions", token, &text)
    }

    pub fn remove_session(&self, token: &str) -> io::Result<()> {
        if !valid_token(token) {
            return Err(invalid("invalid session token"));
        }
        match fs::remove_file(self.file("sessions", token)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// The session a request's token names, and its project. The message is for the agent:
    /// it doesn't say whether the token was close to a real one.
    pub fn session(&self, token: &str) -> Result<(Session, Project), String> {
        let unknown = || {
            "this session isn't registered with the build container; end the session and start it again"
                .to_owned()
        };
        if !valid_token(token) {
            return Err(unknown());
        }
        let text = fs::read_to_string(self.file("sessions", token)).map_err(|_| unknown())?;
        let mut session = Session {
            project: String::new(),
            display: None,
        };
        for (key, value) in fields(&text) {
            match key {
                "project" => session.project = value.to_owned(),
                "display" => session.display = Some(value.to_owned()),
                _ => {}
            }
        }
        let project = self.project(&session.project).map_err(|e| {
            format!(
                "the build container doesn't serve this session's project ({e}); end the session and start it again"
            )
        })?;
        Ok((session, project))
    }

    /// Marks a build as running until the guard goes: the launcher recreates the container only
    /// when none runs ([`Registry::idle`]).
    pub fn running(&self, name: &str) -> Running {
        let file = self.file("running", name);
        let _ = fs::create_dir_all(self.dir.join("running"));
        let _ = fs::write(&file, "");
        Running(file)
    }

    /// Whether no build runs.
    pub fn idle(&self) -> bool {
        match fs::read_dir(self.dir.join("running")) {
            Ok(mut entries) => entries.next().is_none(),
            Err(_) => true,
        }
    }
}

pub struct Running(PathBuf);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// `gradle-run-server project add|session add|session remove|idle ...`: the launcher's
/// commands, through `podman exec`. Returns the exit status.
pub fn command(registry: &Registry, args: &[String]) -> Result<i32, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let err = |e: io::Error| e.to_string();
    match words[..] {
        ["project", "add", id, workspace, build_state, home, ref private @ ..] => {
            registry
                .add_project(&Project {
                    id: id.to_owned(),
                    workspace: workspace.into(),
                    build_state: build_state.into(),
                    home: home.into(),
                    private: private.iter().map(|s| (*s).to_owned()).collect(),
                })
                .map_err(err)?;
            Ok(0)
        }
        ["session", "add", token, project] | ["session", "add", token, project, ""] => {
            registry
                .add_session(
                    token,
                    &Session {
                        project: project.to_owned(),
                        display: None,
                    },
                )
                .map_err(err)?;
            Ok(0)
        }
        ["session", "add", token, project, display] => {
            registry
                .add_session(
                    token,
                    &Session {
                        project: project.to_owned(),
                        display: Some(display.to_owned()),
                    },
                )
                .map_err(err)?;
            Ok(0)
        }
        ["session", "remove", token] => {
            registry.remove_session(token).map_err(err)?;
            Ok(0)
        }
        ["idle"] => Ok(if registry.idle() { 0 } else { 1 }),
        _ => Err(
            "usage: gradle-run-server [project add ID WORKSPACE BUILD_STATE HOME [PRIVATE...] | session add TOKEN PROJECT [DISPLAY] | session remove TOKEN | idle | cold-start]"
                .into(),
        ),
    }
}

/// The registry's folder in the build container.
pub fn dir_from_env() -> PathBuf {
    std::env::var_os("AGENT_RUN_REGISTRY")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new("/run/agent-run-builds").to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn scratch(name: &str) -> (PathBuf, Registry) {
        let dir = std::env::temp_dir().join(format!("registry-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        (dir.clone(), Registry::new(dir))
    }

    fn project(id: &str) -> Project {
        Project {
            id: id.into(),
            workspace: format!("/work/{id}").into(),
            build_state: format!("/build-state/{id}").into(),
            home: format!("/build-home/{id}").into(),
            private: vec![".venv".into()],
        }
    }

    #[test]
    fn a_token_names_its_session_and_project() {
        let (dir, registry) = scratch("session");
        registry.add_project(&project("app-1")).unwrap();
        registry
            .add_session(
                TOKEN,
                &Session {
                    project: "app-1".into(),
                    display: Some(":3".into()),
                },
            )
            .unwrap();
        let (session, found) = registry.session(TOKEN).unwrap();
        assert_eq!(session.display.as_deref(), Some(":3"));
        assert_eq!(found, project("app-1"));
        registry.remove_session(TOKEN).unwrap();
        assert!(
            registry
                .session(TOKEN)
                .unwrap_err()
                .contains("isn't registered")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn requests_cant_name_files() {
        let (dir, registry) = scratch("names");
        registry.add_project(&project("app-1")).unwrap();
        for token in [
            "../projects/app-1",
            "",
            "ABCDEF0123456789abcdef0123456789",
            "abc",
        ] {
            assert!(registry.session(token).is_err(), "{token:?}");
        }
        assert!(registry.add_project(&project("../x")).is_err());
        let mut tab = project("app-2");
        tab.workspace = "/work/a\tb".into();
        assert!(registry.add_project(&tab).is_err());
        let mut relative = project("app-3");
        relative.build_state = "build-state".into();
        assert!(registry.add_project(&relative).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_session_of_a_project_the_container_doesnt_serve_is_refused() {
        let (dir, registry) = scratch("unserved");
        registry
            .add_session(
                TOKEN,
                &Session {
                    project: "gone-1".into(),
                    display: None,
                },
            )
            .unwrap();
        assert!(
            registry
                .session(TOKEN)
                .unwrap_err()
                .contains("doesn't serve")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn running_builds_keep_it_busy() {
        let (dir, registry) = scratch("idle");
        assert!(registry.idle());
        let build = registry.running("1");
        assert!(!registry.idle());
        drop(build);
        assert!(registry.idle());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_launchers_commands() {
        let (dir, registry) = scratch("commands");
        let args = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(
            command(
                &registry,
                &args(
                    "project add app-1 /work/app /build-state/app-1 /build-home/app-1 .venv build/x"
                )
            ),
            Ok(0)
        );
        assert_eq!(
            registry.project("app-1").unwrap().private,
            [".venv", "build/x"]
        );
        assert_eq!(
            command(&registry, &args(&format!("session add {TOKEN} app-1 :2"))),
            Ok(0)
        );
        assert_eq!(
            registry.session(TOKEN).unwrap().0.display.as_deref(),
            Some(":2")
        );
        assert_eq!(
            command(&registry, &args(&format!("session add {TOKEN} app-1"))),
            Ok(0)
        );
        assert_eq!(registry.session(TOKEN).unwrap().0.display, None);
        assert_eq!(command(&registry, &args("idle")), Ok(0));
        assert_eq!(
            command(&registry, &args(&format!("session remove {TOKEN}"))),
            Ok(0)
        );
        assert!(command(&registry, &args("bogus")).is_err());
        let _ = fs::remove_dir_all(dir);
    }
}
