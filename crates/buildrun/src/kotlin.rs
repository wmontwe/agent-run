//! Kotlin Toolchain wrapper selection and isolated command environment.
//! Contracts inspected at upstream 7133c358a9605541d37d144d73f5860df5be6965.
//! Output redirection is a default, not a sandbox around project/plugin code.

use crate::server::checked_cwd;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// The nearest project wrapper, without falling back to a global tool or another checkout.
pub fn wrapper_root(workspace: &Path, cwd: &Path) -> Result<PathBuf, String> {
    let (workspace, cwd) = checked_cwd(workspace, cwd)?;
    find_root(&workspace, &cwd)
}

fn find_root(workspace: &Path, cwd: &Path) -> Result<PathBuf, String> {
    for dir in cwd.ancestors() {
        let project = dir.join("project.yaml").is_file();
        let module = dir.join("module.yaml").is_file();
        let wrapper = dir.join("kotlin");
        let executable = fs::metadata(&wrapper)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
        if executable && (project || module) {
            let resolved = wrapper
                .canonicalize()
                .map_err(|e| format!("{}: {e}", wrapper.display()))?;
            if !resolved.starts_with(workspace) {
                return Err(format!(
                    "{} resolves outside the checkout",
                    wrapper.display()
                ));
            }
            check_version(&resolved)?;
            return Ok(dir.to_path_buf());
        }
        // A nested multi-module project without its own wrapper must not use an outer version.
        if project || dir == workspace {
            return Err(format!(
                "{}: no executable kotlin wrapper alongside project.yaml or module.yaml; add the project's wrapper",
                dir.display()
            ));
        }
    }
    unreachable!("validated cwd has the checkout as an ancestor")
}

/// The oldest Kotlin Toolchain that lets every download address be replaced: older ones download
/// from fixed hosts, which no mirror serves.
const MINIMUM: (u32, u32, u32) = (0, 14, 0);

/// Refuses a wrapper that pins a Kotlin Toolchain older than [`MINIMUM`].
fn check_version(wrapper: &Path) -> Result<(), String> {
    let text = fs::read_to_string(wrapper).map_err(|e| format!("{}: {e}", wrapper.display()))?;
    let version = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("kotlin_cli_version="))
        .ok_or_else(|| format!("{}: no kotlin_cli_version", wrapper.display()))?;
    // `0.14.0`, or a build such as `0.15.0-dev-4640`.
    let mut numbers = version
        .split(['.', '-'])
        .take(3)
        .map(|n| n.parse::<u32>().unwrap_or(0));
    let found = (
        numbers.next().unwrap_or(0),
        numbers.next().unwrap_or(0),
        numbers.next().unwrap_or(0),
    );
    if found < MINIMUM {
        let (a, b, c) = MINIMUM;
        return Err(format!(
            "{} pins Kotlin Toolchain {version}; agent-run needs {a}.{b}.{c} or newer, whose \
             downloads can come through the mirror. Update the project's wrapper on the host (`./kotlin update`).",
            wrapper.display()
        ));
    }
    Ok(())
}

/// Kotlin Toolchain's own download settings, each with the upstream addresses it replaces and
/// what follows the address. Each points at the mirror remote of that upstream, as Gradle's
/// repositories do: Kotlin Toolchain can't use the proxy.
const DOWNLOADS: &[(&str, &[&str], &str)] = &[
    ("KOTLIN_CLI_DOWNLOAD_ROOT", KOTLIN_REPOSITORY, ""),
    ("KOTLIN_TOOLCHAIN_REPOSITORY_URL", KOTLIN_REPOSITORY, ""),
    (
        "KOTLIN_DEFAULT_MAVEN_CENTRAL_URL",
        &[
            "https://repo.maven.apache.org/maven2",
            "https://repo1.maven.org/maven2",
        ],
        "",
    ),
    (
        "KOTLIN_TOOLCHAIN_GOOGLE_REPOSITORY_URL",
        &[
            "https://dl.google.com/dl/android/maven2",
            "https://maven.google.com",
        ],
        "",
    ),
    (
        "KOTLIN_TOOLCHAIN_JETBRAINS_DOWNLOAD_URL",
        &["https://download.jetbrains.com"],
        "",
    ),
    (
        "KOTLIN_TOOLCHAIN_ANDROID_DOWNLOAD_URL_ROOT",
        &["https://dl.google.com"],
        "",
    ),
    (
        "KOTLIN_TOOLCHAIN_NODE_JS_DIST_URL",
        &["https://nodejs.org/dist"],
        "",
    ),
    (
        "KOTLIN_TOOLCHAIN_PNPM_DOWNLOAD_ROOT_URL",
        &["https://github.com/pnpm/pnpm/releases/download"],
        "",
    ),
    (
        "KOTLIN_TOOLCHAIN_GRADLE_DISTRIBUTION_URL",
        &["https://services.gradle.org/distributions"],
        "/gradle-{{version}}-bin.zip",
    ),
];

/// The Kotlin Toolchain repository: JetBrains' caching proxy of it first, which serves large
/// files itself; the repository redirects them to a CDN host that changes.
const KOTLIN_REPOSITORY: &[&str] = &[
    "https://artifacts-caching-proxy.aws.intellij.net/packages.jetbrains.team/maven/p/amper/amper",
    "https://packages.jetbrains.team/maven/p/amper/amper",
];

/// Kotlin Toolchain's download settings for the mirror at `mirror` with `remotes` (`(id, url)`),
/// and the upstreams no remote serves: Kotlin Toolchain can't download from those.
pub fn downloads(
    mirror: &str,
    remotes: &[(String, String)],
) -> (Vec<(&'static str, String)>, Vec<&'static str>) {
    let mirror = mirror.trim_end_matches('/');
    let (mut env, mut missing) = (Vec::new(), Vec::new());
    for (key, upstreams, suffix) in DOWNLOADS {
        let remote = remotes
            .iter()
            .find(|(_, url)| upstreams.contains(&url.trim_end_matches('/')));
        match remote {
            Some((id, _)) => env.push((*key, format!("{mirror}/{id}{suffix}"))),
            None if !missing.contains(&upstreams[0]) => missing.push(upstreams[0]),
            None => {}
        }
    }
    (env, missing)
}

/// Points Kotlin Toolchain's JDK list at `list`: the mirror's copy, rewritten so every JDK
/// downloads through the mirror. Replaces the plain mirror of JetBrains' list.
pub fn use_jdk_list(downloads: &mut Vec<(&'static str, String)>, list: &str) {
    const KEY: &str = "KOTLIN_TOOLCHAIN_JETBRAINS_DOWNLOAD_URL";
    downloads.retain(|(key, _)| *key != KEY);
    downloads.push((KEY, list.to_owned()));
}

/// The image's Temurin 25: the Kotlin CLI's own runtime, instead of the Zulu JRE the launcher
/// would download from Azul. It doesn't build projects.
pub const CLI_JDK: &str = "/opt/jdk/25";

/// The image's Temurin 21: `JAVA_HOME`, which Kotlin Toolchain uses for a project when it
/// matches the project's JDK criteria. 21, not 25: libraries projects use don't all support 25
/// yet. A project needing another JDK would download one from its vendor's host, which no
/// mirror serves.
pub const PROJECT_JDK: &str = "/opt/jdk/21";

/// Prepares a command without running it or provisioning any tools. `private` holds the
/// checkout's private folders (relative): when the project's `build` is one, output stays
/// there, at the path builds and tests expect, in container storage; otherwise it's
/// redirected into the build state.
/// The caller still owns stdin, output streaming, cancellation and mount verification.
/// In particular this is not an MCP stdio bridge, nor proof of downloader proxy compatibility.
pub fn command(
    workspace: &Path,
    build_state: &Path,
    cwd: &Path,
    args: &[String],
    downloads: &[(&str, String)],
    private: &[String],
) -> Result<Command, String> {
    let (workspace, cwd) = checked_cwd(workspace, cwd)?;
    let root = find_root(&workspace, &cwd)?;
    let relative = root
        .strip_prefix(&workspace)
        .expect("validated wrapper root");
    let state = build_state.join("kotlin-toolchain");
    let mut command = Command::new(root.join("kotlin"));
    command
        .args(args)
        .current_dir(cwd)
        .env("KOTLIN_CLI_BOOTSTRAP_CACHE_DIR", state.join("bootstrap"))
        .env("KOTLIN_SHARED_CACHE_DIR", state.join("shared"))
        .env("KOTLIN_CLI_NO_WELCOME_BANNER", "1")
        .env("KOTLIN_TOOLCHAIN_FUS_ENABLED", "false")
        .env("KOTLIN_CLI_JAVA_HOME", CLI_JDK)
        // Builds don't use the image JDK: not through variables, nor its prepended PATH entry.
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/opt/cargo/bin",
        );
    for key in [
        "JDK_HOME",
        "JAVA_TOOL_OPTIONS",
        "JDK_JAVA_OPTIONS",
        "_JAVA_OPTIONS",
        "JAVA_OPTS",
        "GRADLE_OPTS",
    ] {
        command.env_remove(key);
    }
    let own = relative.join("build");
    if private.iter().any(|p| Path::new(p) == own) {
        command.env_remove("KOTLIN_TOOLCHAIN_BUILD_DIR");
    } else {
        command.env(
            "KOTLIN_TOOLCHAIN_BUILD_DIR",
            state.join("projects").join(relative).join("build"),
        );
    }
    command.env("JAVA_HOME", PROJECT_JDK);
    command.envs(downloads.iter().map(|(key, value)| (*key, value)));
    // The CLI resolves from the mirror over HTTPS: its JVM trusts agent-run's authority.
    command.env("KOTLIN_CLI_JAVA_OPTIONS", crate::trust::java_options());
    // Proxy environment remains inherited from the build container. No anonymous TCP
    // credential bridge: pod-local listeners would also be reachable by agents.
    Ok(command)
}

/// Refreshes the mirrored JDK catalog and its parsed entries before serving builds.
pub fn refresh_jdk_catalog_cache(
    workspace: &Path,
    build_state: &Path,
    private: &[String],
) -> Result<(), String> {
    let kotlin_state = build_state.join("kotlin-toolchain");
    remove_matching_files(&kotlin_state.join("shared/download.cache"), |name| {
        name.ends_with("-jdks.json.xz")
    })?;
    clean_incremental_state(&kotlin_state.join("shared/incremental.state"))?;
    clean_incremental_state(&kotlin_state.join("projects"))?;

    for path in private.iter().map(Path::new).filter(|path| {
        path.file_name().is_some_and(|name| name == "build")
            && path
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
    }) {
        clean_incremental_state(&workspace.join(path))?;
    }
    Ok(())
}

fn clean_incremental_state(root: &Path) -> Result<(), String> {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("{}: {error}", root.display())),
    }

    if root
        .file_name()
        .is_some_and(|name| name == "incremental.state")
    {
        return remove_matching_files(root, |name| name.starts_with("jdk-list-download-"));
    }

    let entries = fs::read_dir(root).map_err(|error| format!("{}: {error}", root.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", root.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("{}: {error}", entry.path().display()))?;
        if file_type.is_dir() {
            clean_incremental_state(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_matching_files(dir: &Path, matches: impl Fn(&str) -> bool) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("{}: {error}", dir.display())),
    }

    let entries = fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", dir.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("{}: {error}", entry.path().display()))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if file_type.is_file() && matches(&name) {
            fs::remove_file(entry.path())
                .map_err(|error| format!("{}: {error}", entry.path().display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "kotlin-backend-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
        fn project(&self, relative: &str) -> PathBuf {
            let root = self.0.join(relative);
            fs::create_dir_all(root.join("app/src")).unwrap();
            fs::write(root.join("project.yaml"), "modules: [app]\n").unwrap();
            fs::write(root.join("app/module.yaml"), "product: jvm/app\n").unwrap();
            fs::write(
                root.join("kotlin"),
                "#!/bin/sh\nkotlin_cli_version=0.14.0\nexit 0\n",
            )
            .unwrap();
            fs::set_permissions(root.join("kotlin"), fs::Permissions::from_mode(0o755)).unwrap();
            root
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn finds_module_and_nested_project_wrappers_within_the_checkout() {
        let scratch = Scratch::new();
        let root = scratch.project("checkout");
        assert_eq!(wrapper_root(&root, &root.join("app/src")).unwrap(), root);
        let nested = scratch.project("checkout/tools");
        assert_eq!(
            wrapper_root(&root, &nested.join("app/src")).unwrap(),
            nested
        );
        fs::remove_file(nested.join("project.yaml")).unwrap();
        fs::write(nested.join("module.yaml"), "product: jvm/app\n").unwrap();
        assert_eq!(wrapper_root(&root, &nested).unwrap(), nested);
    }

    #[test]
    fn ignores_a_wrapper_without_project_markers() {
        let scratch = Scratch::new();
        let root = scratch.project("checkout");
        fs::create_dir_all(root.join("scripts")).unwrap();
        fs::copy(root.join("kotlin"), root.join("scripts/kotlin")).unwrap();
        assert_eq!(wrapper_root(&root, &root.join("scripts")).unwrap(), root);
    }

    #[test]
    fn refuses_missing_nonexecutable_and_escaping_wrappers() {
        let scratch = Scratch::new();
        let root = scratch.project("checkout");
        let nested = scratch.project("checkout/nested");
        fs::set_permissions(nested.join("kotlin"), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            wrapper_root(&root, &nested)
                .unwrap_err()
                .contains("no executable kotlin")
        );
        fs::remove_file(nested.join("kotlin")).unwrap();
        assert!(wrapper_root(&root, &nested.join("app/src")).is_err());
        assert!(
            wrapper_root(&nested, &root)
                .unwrap_err()
                .contains("outside the checkout")
        );
        let outside = scratch.project("outside");
        symlink(outside.join("kotlin"), nested.join("kotlin")).unwrap();
        assert!(
            wrapper_root(&root, &nested)
                .unwrap_err()
                .contains("outside the checkout")
        );
    }

    #[test]
    fn executes_the_wrapper_with_plugin_arguments_and_no_image_jvm_selection() {
        let scratch = Scratch::new();
        let root = scratch.project("checkout");
        fs::write(root.join("kotlin"), "#!/bin/sh\nkotlin_cli_version=0.14.0\n[ \"${JAVA_HOME-}\" = /opt/jdk/21 ] || exit 91\n[ \"${KOTLIN_CLI_JAVA_HOME-}\" = /opt/jdk/25 ] || exit 92\n[ -z \"${JAVA_TOOL_OPTIONS+x}\" ] || exit 93\ncase \"$PATH\" in */opt/jdk/*) exit 94 ;; esac\nprintf 'arg=<%s>\\n' \"$@\"\nprintf 'cwd=<%s>\\n' \"$PWD\"\nexit 7\n").unwrap();
        let args = ["do", "customCommand", "--module", "a b", "", "λ\t%"].map(String::from);
        let output = command(
            &root,
            Path::new("/build-state"),
            &root.join("app/src"),
            &args,
            &[],
            &[],
        )
        .unwrap()
        .output()
        .unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "arg=<do>\narg=<customCommand>\narg=<--module>\narg=<a b>\narg=<>\narg=<λ\t%>\ncwd=<{}>\n",
                root.join("app/src").display()
            )
        );
    }

    #[test]
    fn keeps_plugin_arguments_and_scopes_outputs_by_project_not_cwd() {
        let scratch = Scratch::new();
        let root = scratch.project("checkout");
        let nested = scratch.project("checkout/tools");
        let args: Vec<String> = [
            "do",
            "updateBaseline",
            "--module",
            "api",
            "--module",
            "a b",
            "",
            "λ\t%",
        ]
        .map(String::from)
        .into();
        let cmd = command(
            &root,
            Path::new("/build-state"),
            &nested.join("app/src"),
            &args,
            &downloads(
                "https://mirror:8443",
                &[("kotlin".to_owned(), KOTLIN_REPOSITORY[0].to_owned())],
            )
            .0,
            &[],
        )
        .unwrap();
        assert_eq!(cmd.get_program(), nested.join("kotlin"));
        assert_eq!(
            cmd.get_current_dir(),
            Some(nested.join("app/src").as_path())
        );
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            args.iter().map(OsStr::new).collect::<Vec<_>>()
        );
        let env: BTreeMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            env[OsStr::new("KOTLIN_TOOLCHAIN_BUILD_DIR")],
            Some(OsStr::new(
                "/build-state/kotlin-toolchain/projects/tools/build"
            ))
        );
        assert_eq!(
            env[OsStr::new("KOTLIN_SHARED_CACHE_DIR")],
            Some(OsStr::new("/build-state/kotlin-toolchain/shared"))
        );
        // A private `build` keeps the output at the project's own path; another project's doesn't.
        let private = |folders: &[&str]| {
            let folders: Vec<String> = folders.iter().map(|f| f.to_string()).collect();
            let cmd = command(
                &root,
                Path::new("/build-state"),
                &nested,
                &[],
                &[],
                &folders,
            )
            .unwrap();
            cmd.get_envs()
                .find(|(k, _)| *k == OsStr::new("KOTLIN_TOOLCHAIN_BUILD_DIR"))
                .and_then(|(_, v)| v.map(OsStr::to_os_string))
        };
        assert_eq!(private(&["tools/build"]), None);
        assert_eq!(
            private(&["build", "tools/out"]),
            Some("/build-state/kotlin-toolchain/projects/tools/build".into())
        );
        assert_eq!(
            env[OsStr::new("KOTLIN_CLI_BOOTSTRAP_CACHE_DIR")],
            Some(OsStr::new("/build-state/kotlin-toolchain/bootstrap"))
        );
        // Android's user folder is ~/.android, in the build container's writable home.
        assert!(!env.contains_key(OsStr::new("ANDROID_USER_HOME")));
        assert_eq!(env[OsStr::new("JAVA_TOOL_OPTIONS")], None);
        assert_eq!(
            env[OsStr::new("JAVA_HOME")],
            Some(OsStr::new("/opt/jdk/21"))
        );
        assert_eq!(
            env[OsStr::new("KOTLIN_CLI_JAVA_OPTIONS")],
            Some(OsStr::new(crate::trust::java_options().as_str()))
        );
        // The CLI runs on the image's Temurin; the distribution comes from one fixed host.
        assert_eq!(
            env[OsStr::new("KOTLIN_CLI_JAVA_HOME")],
            Some(OsStr::new("/opt/jdk/25"))
        );
        assert_eq!(
            env[OsStr::new("KOTLIN_CLI_DOWNLOAD_ROOT")],
            Some(OsStr::new("https://mirror:8443/kotlin"))
        );
        assert!(
            !env[OsStr::new("PATH")]
                .unwrap()
                .to_string_lossy()
                .contains("/opt/jdk")
        );
        assert!(
            !env.contains_key(OsStr::new("HTTPS_PROXY")),
            "proxy settings must not be replaced"
        );
        let from_root = command(&root, Path::new("/build-state"), &nested, &[], &[], &[]).unwrap();
        assert_eq!(
            from_root.get_envs().collect::<BTreeMap<_, _>>()
                [OsStr::new("KOTLIN_TOOLCHAIN_BUILD_DIR")],
            env[OsStr::new("KOTLIN_TOOLCHAIN_BUILD_DIR")]
        );
    }

    #[test]
    fn every_download_goes_to_its_upstreams_mirror_remote() {
        let remotes: Vec<(String, String)> = [
            ("c", "https://repo1.maven.org/maven2/"),
            ("g", "https://maven.google.com"),
            ("k", "https://packages.jetbrains.team/maven/p/amper/amper"),
            ("gd", "https://services.gradle.org/distributions"),
        ]
        .into_iter()
        .map(|(id, url)| (id.to_owned(), url.to_owned()))
        .collect();
        let (env, missing) = downloads("https://mirror:8443/", &remotes);
        let get = |key: &str| env.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str());
        // Any spelling of an upstream, with or without a trailing slash.
        assert_eq!(
            get("KOTLIN_DEFAULT_MAVEN_CENTRAL_URL"),
            Some("https://mirror:8443/c")
        );
        assert_eq!(
            get("KOTLIN_TOOLCHAIN_GOOGLE_REPOSITORY_URL"),
            Some("https://mirror:8443/g")
        );
        assert_eq!(
            get("KOTLIN_CLI_DOWNLOAD_ROOT"),
            Some("https://mirror:8443/k")
        );
        assert_eq!(
            get("KOTLIN_TOOLCHAIN_REPOSITORY_URL"),
            Some("https://mirror:8443/k")
        );
        assert_eq!(
            get("KOTLIN_TOOLCHAIN_GRADLE_DISTRIBUTION_URL"),
            Some("https://mirror:8443/gd/gradle-{{version}}-bin.zip")
        );
        // No remote, no setting: Kotlin Toolchain would fail on that download, so it's reported.
        assert_eq!(get("KOTLIN_TOOLCHAIN_PNPM_DOWNLOAD_ROOT_URL"), None);
        assert_eq!(
            missing,
            [
                "https://download.jetbrains.com",
                "https://dl.google.com",
                "https://nodejs.org/dist",
                "https://github.com/pnpm/pnpm/releases/download",
            ]
        );
        // The rewritten JDK list replaces the plain copy of JetBrains' list.
        let mut env = env;
        env.push((
            "KOTLIN_TOOLCHAIN_JETBRAINS_DOWNLOAD_URL",
            "https://mirror:8443/jd".into(),
        ));
        use_jdk_list(&mut env, "https://mirror:8443/agent_run");
        let lists: Vec<_> = env
            .iter()
            .filter(|(k, _)| *k == "KOTLIN_TOOLCHAIN_JETBRAINS_DOWNLOAD_URL")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(lists, ["https://mirror:8443/agent_run"]);
    }

    #[test]
    fn refuses_a_kotlin_toolchain_older_than_0_14() {
        let scratch = Scratch::new();
        let root = scratch.project("checkout");
        let pin = |version: &str| {
            fs::write(
                root.join("kotlin"),
                format!("#!/bin/sh\nkotlin_cli_version={version}\nexit 0\n"),
            )
            .unwrap();
            wrapper_root(&root, &root)
        };
        let old = pin("0.13.0").unwrap_err();
        assert!(old.contains("pins Kotlin Toolchain 0.13.0"), "{old}");
        assert!(old.contains("on the host (`./kotlin update`)"), "{old}");
        assert!(pin("0.14.0").is_ok());
        assert!(pin("0.15.0-dev-4640").is_ok());
        assert!(pin("1.0").is_ok());
    }

    #[test]
    fn refreshes_jdk_catalog_and_parsed_entries_without_following_symlinks() {
        let scratch = Scratch::new();
        let workspace = scratch.0.join("workspace");
        let build_state = scratch.0.join("build-state");
        let kotlin_state = build_state.join("kotlin-toolchain");
        let downloads = kotlin_state.join("shared/download.cache");
        fs::create_dir_all(&downloads).unwrap();
        for name in [
            "63cdf1ea29-jdks.json.xz",
            "c0d4e5b435-jdks.json.xz",
            "keep-this-cache.xz",
        ] {
            fs::write(downloads.join(name), "cache").unwrap();
        }
        let catalog_target = scratch.0.join("linked-catalog");
        fs::write(&catalog_target, "catalog").unwrap();
        symlink(&catalog_target, downloads.join("linked-jdks.json.xz")).unwrap();

        let global_state = kotlin_state.join("shared/incremental.state");
        let private_build = workspace.join("apps/demo/build");
        let fallback_build = kotlin_state.join("projects/apps/other/build");
        for state in [
            &global_state,
            &private_build.join("incremental.state"),
            &fallback_build.join("incremental.state"),
        ] {
            fs::create_dir_all(state).unwrap();
            fs::write(state.join("jdk-list-download-old.bin"), "stale").unwrap();
            fs::write(state.join("unrelated.bin"), "keep").unwrap();
            fs::create_dir(state.join("jdk-list-download-directory")).unwrap();
        }
        let parsed_target = scratch.0.join("linked-parsed-entry");
        fs::write(&parsed_target, "keep").unwrap();
        symlink(
            &parsed_target,
            global_state.join("jdk-list-download-linked.bin"),
        )
        .unwrap();
        let linked_project = scratch.0.join("linked-project");
        let linked_state = linked_project.join("build/incremental.state");
        fs::create_dir_all(&linked_state).unwrap();
        fs::write(linked_state.join("jdk-list-download-old.bin"), "keep").unwrap();
        symlink(
            &linked_project,
            kotlin_state.join("projects/linked-project"),
        )
        .unwrap();

        refresh_jdk_catalog_cache(&workspace, &build_state, &["apps/demo/build".into()]).unwrap();

        assert!(!downloads.join("63cdf1ea29-jdks.json.xz").exists());
        assert!(!downloads.join("c0d4e5b435-jdks.json.xz").exists());
        assert!(downloads.join("keep-this-cache.xz").exists());
        assert!(fs::symlink_metadata(downloads.join("linked-jdks.json.xz")).is_ok());
        assert!(catalog_target.exists());
        for state in [
            &global_state,
            &private_build.join("incremental.state"),
            &fallback_build.join("incremental.state"),
        ] {
            assert!(!state.join("jdk-list-download-old.bin").exists());
            assert!(state.join("unrelated.bin").exists());
            assert!(state.join("jdk-list-download-directory").is_dir());
        }
        assert!(fs::symlink_metadata(global_state.join("jdk-list-download-linked.bin")).is_ok());
        assert!(parsed_target.exists());
        assert!(linked_state.join("jdk-list-download-old.bin").exists());

        refresh_jdk_catalog_cache(&workspace, &scratch.0.join("absent-build-state"), &[]).unwrap();
    }
}
