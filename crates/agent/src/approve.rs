//! `agent allow`, `revoke`, `denied` and `policy show`, about the project containing the current folder. Approvals are
//! always one agent's. The decisions are the approvals crate's; this finds the project and the
//! agent and applies the result.

use crate::services::{Services, session_identities};
use crate::{Paths, home_dir};
use approvals::Scope;
use pod::Project;
use podman::{Object, Podman};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn project(podman: &Podman, paths: &Paths, folder: &Path) -> Result<Project, String> {
    let checkout =
        pod::checkout_for(podman, &paths.namespace, folder).map_err(|e| e.to_string())?;
    Ok(Project::new(&paths.namespace, &checkout))
}

/// The agent an approval is for: the named one, else the one running in the project.
fn agent_for(podman: &Podman, project: &Project, named: Option<&str>) -> Result<String, String> {
    if let Some(name) = named {
        return agents::Agent::parse(name)
            .map(|a| a.name().to_owned())
            .ok_or_else(|| format!("unknown agent {name}"));
    }
    let mut running: Vec<String> = if podman
        .exists(Object::Pod, &project.pod())
        .map_err(|e| e.to_string())?
    {
        session_identities(podman, project)?
            .into_iter()
            .map(|(_, agent)| agent)
            .collect()
    } else {
        Vec::new()
    };
    running.sort();
    running.dedup();
    match running.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(format!(
            "no agent runs in {}; name the agent with --agent",
            project.checkout.display()
        )),
        several => Err(format!(
            "{} run in {}; name the agent with --agent",
            several.join(" and "),
            project.checkout.display()
        )),
    }
}

/// Applies an approval change, for one agent unless `agent` is None (the shared list), then
/// the proxy's rules if the proxy runs. The rules are applied even when the change itself is
/// refused: an earlier change whose reload failed is still pending, and repeating the command
/// is how the user retries it. Messages are printed only once the proxy has the change.
fn change(
    paths: &Paths,
    folder: &Path,
    agent: Option<Option<&str>>,
    apply: impl FnOnce(&approvals::Project, &policy::Policy, bool) -> Result<Vec<String>, String>,
) -> Result<(), String> {
    let podman = Podman::default();
    let project = project(&podman, paths, folder)?;
    let agent = match agent {
        Some(named) => agent_for(&podman, &project, named)?,
        None => String::new(),
    };
    let home: PathBuf = home_dir()?;
    // Serialized with session starts, which rewrite the proxy's rules too.
    let _lock = pod::lock(&paths.state).map_err(|e| e.to_string())?;
    let policy = paths.load_policy()?;
    let running = podman
        .exists(Object::Pod, &project.pod())
        .map_err(|e| e.to_string())?;
    let target = approvals::Project {
        checkout: &project.checkout,
        agent: &agent,
        id: &project.id,
        policy_file: &paths.policy,
        home: &home,
        state_dir: &paths.state,
    };
    let outcome = apply(&target, &policy, running);
    let services = Services::new(&podman, paths);
    if podman
        .exists(Object::Container, &services.proxy.service.container)
        .map_err(|e| e.to_string())?
    {
        services
            .rules(paths)
            .map_err(|e| format!("the change is saved, but the proxy didn't apply it: {e}. Run the same command again to retry"))?;
    }
    for message in outcome? {
        eprintln!("agent-run: {message}");
    }
    Ok(())
}

pub fn allow(
    folder: &Path,
    value: &str,
    scope: Scope,
    agent: Option<&str>,
    paths: &Paths,
) -> Result<(), String> {
    let destination = approvals::parse_destination(value).map_err(|e| e.to_string())?;
    change(paths, folder, Some(agent), |target, policy, running| {
        approvals::allow(target, policy, &destination, scope, running)
            .map(|(_, messages)| messages)
            .map_err(|e| e.to_string())
    })
}

pub fn revoke(
    folder: &Path,
    value: &str,
    global: bool,
    agent: Option<&str>,
    paths: &Paths,
) -> Result<(), String> {
    let destination = approvals::parse_destination(value).map_err(|e| e.to_string())?;
    // The shared list isn't an agent's: no agent to find.
    let agent = if global { None } else { Some(agent) };
    change(paths, folder, agent, |target, policy, _| {
        approvals::revoke(target, policy, &destination, global).map_err(|e| e.to_string())
    })
}

/// A GitHub repository approval: for the project's pod, not one agent (the relay tells pods
/// apart), so no agent is looked up.
fn change_repo(
    paths: &Paths,
    folder: &Path,
    apply: impl FnOnce(&approvals::RepoProject, &policy::Policy, bool) -> Result<Vec<String>, String>,
) -> Result<(), String> {
    change(paths, folder, None, |target, policy, running| {
        let project = approvals::RepoProject {
            checkout: target.checkout,
            id: target.id,
            policy_file: target.policy_file,
            home: target.home,
            state_dir: target.state_dir,
        };
        apply(&project, policy, running)
    })
}

pub fn allow_repo(
    folder: &Path,
    value: &str,
    scope: approvals::RepoScope,
    paths: &Paths,
) -> Result<(), String> {
    let repo = approvals::parse_repository(value).map_err(|e| e.to_string())?;
    change_repo(paths, folder, |project, policy, running| {
        approvals::allow_repo(project, policy, &repo, scope, running).map_err(|e| e.to_string())
    })
}

pub fn revoke_repo(folder: &Path, value: &str, global: bool, paths: &Paths) -> Result<(), String> {
    let repo = approvals::parse_repository(value).map_err(|e| e.to_string())?;
    change_repo(paths, folder, |project, policy, _| {
        approvals::revoke_repo(project, policy, &repo, global).map_err(|e| e.to_string())
    })
}

/// The project's recently refused destinations, newest first, with the agent (or build).
pub fn denied(folder: &Path, paths: &Paths) -> Result<(), String> {
    let podman = Podman::default();
    let project = project(&podman, paths, folder)?;
    if !podman
        .exists(Object::Network, &project.network())
        .map_err(|e| e.to_string())?
    {
        return Err(format!(
            "no pod runs for {}; refusals are matched by its pod's network",
            project.checkout.display()
        ));
    }
    let subnet = egress::subnet(&podman, &project.network()).map_err(|e| e.to_string())?;
    let log = Services::new(&podman, paths)
        .proxy
        .service
        .log()
        .map_err(|e| e.to_string())?;
    let denials = egress::denials(&log, &subnet, 20);
    if denials.is_empty() {
        println!("Nothing refused for {}.", project.checkout.display());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    print!("{}", egress::report(&denials, now));
    Ok(())
}

/// What the policy grants: the shared list, then each agent's own destinations and approvals.
pub fn show(folder: &Path, paths: &Paths) -> Result<(), String> {
    let project = project(&Podman::default(), paths, folder)?;
    let policy = paths.load_policy()?;
    // Which file grants this: XDG folders, or `$AGENT_RUN_HOME`.
    println!("Policy: {}", paths.policy.display());
    print!("{}", policy.describe(&project.checkout, &[]));
    let repos = approvals::SessionRepos::new(&paths.state, &project.id)
        .list()
        .map_err(|e| e.to_string())?;
    if !repos.is_empty() {
        println!("  GitHub until restart: {}", repos.join(", "));
    }
    for agent in agents::Agent::ALL {
        let grants = policy.for_agent(&project.checkout, agent.name());
        let session = approvals::Session::new(&paths.state, &project.id, agent.name())
            .list()
            .map_err(|e| e.to_string())?;
        let list = |d: &[policy::Destination]| {
            if d.is_empty() {
                "none".to_owned()
            } else {
                d.iter().map(|d| d.short()).collect::<Vec<_>>().join(", ")
            }
        };
        println!(
            "{}\n  reaches:           {}\n  local:             {}\n  this session:      {}",
            agent.name(),
            list(&grants.allow),
            list(&grants.local),
            list(&session)
        );
    }
    Ok(())
}

/// `agent engram [PACKAGE | --off]`: shows, declares or removes the project's engram package.
/// A package is checked as a session start checks it (engram-core's command and what the
/// package's links resolve to, the checkout's locked links) before the policy names it.
pub fn engram(folder: &Path, change: Option<Option<&str>>, paths: &Paths) -> Result<(), String> {
    let podman = Podman::default();
    let project = project(&podman, paths, folder)?;
    let checkout = &project.checkout;
    let Some(change) = change else {
        let policy = paths.load_policy()?;
        match policy.for_project(checkout).engram {
            Some(package) => println!("{}", package.display()),
            None => {
                println!("No engram package is declared for {}.", checkout.display());
                if let Some(package) = linked_package(checkout) {
                    println!(
                        "Its CLAUDE.local.md links into {0}; to use that package:\n  agent engram {0}",
                        package.display()
                    );
                }
            }
        }
        return Ok(());
    };
    match change {
        Some(value) => {
            let package =
                fs::canonicalize(value).map_err(|e| format!("engram package {value}: {e}"))?;
            declare_engram(&podman, &project, &package, paths)
        }
        None => {
            let home = home_dir()?;
            let _lock = pod::lock(&paths.state).map_err(|e| e.to_string())?;
            let removed = approvals::edit_policy(&paths.policy, &home, |text| {
                approvals::policy_remove_engram(text, checkout, &home)
            })
            .map_err(|e| e.to_string())?;
            if !removed {
                return Err(format!(
                    "no engram package is declared for {}",
                    checkout.display()
                ));
            }
            report_engram(&podman, &project, "is no longer declared", true)
        }
    }
}

/// The engram package a checkout's `CLAUDE.local.md` links into (its `AGENTS.md`, in
/// `<repository>/projects/<package>`), as engram finds it. Only a suggestion: the checkout is
/// agent-writable, so its links never declare anything; a declaration checks the package and
/// the entries again, and the user decides.
pub fn linked_package(checkout: &Path) -> Option<PathBuf> {
    let target = fs::canonicalize(checkout.join("CLAUDE.local.md")).ok()?;
    let package = target.parent()?;
    let is_package = target.file_name()? == "AGENTS.md"
        && package.parent().is_some_and(|p| p.ends_with("projects"));
    is_package.then(|| package.to_path_buf())
}

/// Declares `package` (canonical) as the project's engram package in the policy, checked first
/// as a session start checks it: engram-core's command and what the package's links resolve
/// to, the checkout's locked root entries.
pub fn declare_engram(
    podman: &Podman,
    project: &Project,
    package: &Path,
    paths: &Paths,
) -> Result<(), String> {
    let checkout = &project.checkout;
    let home = home_dir()?;
    let _lock = pod::lock(&paths.state).map_err(|e| e.to_string())?;
    engram::Engram::resolve(package)?;
    workspace::check_engram(checkout, package).map_err(|e| e.to_string())?;
    let changed = approvals::edit_policy(&paths.policy, &home, |text| {
        approvals::policy_set_engram(text, checkout, &home, package)
    })
    .map_err(|e| e.to_string())?;
    let what = if changed {
        "is declared"
    } else {
        "is already declared"
    };
    report_engram(podman, project, what, changed)
}

fn report_engram(
    podman: &Podman,
    project: &Project,
    what: &str,
    changed: bool,
) -> Result<(), String> {
    eprintln!(
        "agent-run: {}'s engram package {what}",
        project.checkout.display()
    );
    // The build container and the engram service keep what they started with.
    if changed
        && podman
            .exists(Object::Pod, &project.pod())
            .map_err(|e| e.to_string())?
    {
        eprintln!("agent-run: run `agent restart` here to apply it to the running pod");
    }
    Ok(())
}
