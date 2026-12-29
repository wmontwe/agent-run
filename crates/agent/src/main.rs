//! agent-run's command: parses the command line and runs a
//! session through the library. It holds no problem-specific logic of its own.
//!
//! ```text
//! agent claude|codex|gemini|pi [COMMAND [ARGS...]]   a session of that agent here: its CLI,
//!                                                     or the command instead (`agent claude bash`)
//! agent init [AGENT...]      create the policy, or add the named agents' login and API hosts
//!                            to it (in [agents.<agent>], for every project)
//! agent restart              recreate this checkout's pod, for example after a policy change
//! agent restart --builds     start the build containers anew between builds; sessions keep running
//! agent shutdown [--force]   stop everything agent-run runs; volumes stay. --force ends sessions
//! agent allow HOST[:PORT] [--session | --project] [--agent NAME]   approve for one agent
//! agent revoke HOST[:PORT] [--agent NAME | --global]                withdraw an approval
//! agent allow --github OWNER/REPO [--session | --project | --global]  read-only GitHub, for
//!                                                     this project's pod or every project
//! agent revoke --github OWNER/REPO [--global]
//! agent engram [PACKAGE | --off]   show, declare (checked first) or remove this project's
//!                                   engram package in the policy
//! agent denied               what this project's sessions were refused
//! agent memory               how much memory ended sessions used, by agent, against the limit
//! agent policy show          what the policy grants here
//! agent cleanup [--unknown ID...]   remove what projects whose checkout is gone left behind
//!                                   (volumes, state) and images rebuilds left; asks first
//! agent cleanup --here       reset this project: its volumes and state; asks first
//! agent moved OLD            after renaming or moving the checkout: its sessions and policy
//!                            table, filed under the old path, follow it; asks first
//! agent uninstall [--all]    remove everything agent-run keeps in Podman and its state;
//!                            --all also the configuration and the agents' homes; asks first
//! agent knowledge [list]     the GitHub repositories in the knowledge folder (/knowledge)
//! agent knowledge add OWNER/REPO[@REF]   check out one commit of it (a tag, branch or full
//!                                        commit; the default branch without one)
//! agent knowledge remove OWNER/REPO      its folder and its policy entry; asks first
//! agent knowledge update OWNER/REPO | --all   branches to their latest commit; offers newer
//!                                         releases of pinned tags
//! ```
//!
//! `allow`, `revoke`, `engram`, `denied` and `policy show` are about the project whose
//! checkout holds the current folder.
//!
//! Configuration, data, state and cache live in the XDG base directories (`~/.config/agent-run`,
//! `~/.local/share/agent-run`, `~/.local/state/agent-run`, `~/.cache/agent-run`), or all in
//! `$AGENT_RUN_HOME` (tests).

use agent::Paths;
use agent::approve;
use agent::cleanup;
use agent::init;
use agent::knowledge;
use agent::moved;
use agent::session;
use approvals::Scope;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    // From here on, a SIGTERM, SIGHUP or SIGINT ends the session instead of the launcher alone.
    agent::signals::install();
    let names: Vec<&str> = agents::Agent::ALL.iter().map(|a| a.name()).collect();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let here = checkout;
    let paths = || Paths::from_env("claude");
    let done = |r: Result<(), String>| r.map(|()| ExitCode::SUCCESS);
    let result = match words[..] {
        ["init", ref names @ ..] => done(paths().and_then(|p| init::init(&p, names))),
        ["restart"] => done(here().and_then(|c| session::restart(&c))),
        ["restart", "--builds"] => done(paths().and_then(|p| session::restart_builds(&p))),
        ["shutdown"] => done(paths().and_then(|p| session::shutdown(&p, false))),
        ["shutdown", "--force"] => done(paths().and_then(|p| session::shutdown(&p, true))),
        ["cleanup"] => done(paths().and_then(|p| cleanup::cleanup(&p, &[]))),
        ["cleanup", "--unknown", ref ids @ ..] if !ids.is_empty() => {
            done(paths().and_then(|p| cleanup::cleanup(&p, ids)))
        }
        ["cleanup", "--here"] => done(here().and_then(|c| cleanup::reset(&paths()?, &c))),
        ["moved", old] if !old.starts_with('-') => done(here().and_then(|c| moved::moved(&c, old))),
        ["uninstall"] => done(paths().and_then(|p| cleanup::uninstall(&p, false))),
        ["uninstall", "--all"] => done(paths().and_then(|p| cleanup::uninstall(&p, true))),
        ["knowledge"] | ["knowledge", "list"] => done(paths().and_then(|p| knowledge::list(&p))),
        ["knowledge", "add", spec] => done(paths().and_then(|p| knowledge::add(&p, spec))),
        ["knowledge", "remove", repo] => done(paths().and_then(|p| knowledge::remove(&p, repo))),
        ["knowledge", "update", "--all"] => done(paths().and_then(|p| knowledge::update(&p, None))),
        ["knowledge", "update", repo] if !repo.starts_with('-') => {
            done(paths().and_then(|p| knowledge::update(&p, Some(repo))))
        }
        ["knowledge", "update"] => Err(
            "name the repository to update (`agent knowledge update owner/repo`) or update all with `agent knowledge update --all`".into(),
        ),
        ["allow", "--github", repo, ref flags @ ..] => {
            done(here().and_then(|c| approve::allow_repo(&c, repo, repo_scope(flags)?, &paths()?)))
        }
        ["revoke", "--github", repo] => {
            done(here().and_then(|c| approve::revoke_repo(&c, repo, false, &paths()?)))
        }
        ["revoke", "--github", repo, "--global"] => {
            done(here().and_then(|c| approve::revoke_repo(&c, repo, true, &paths()?)))
        }
        ["allow", host, ref flags @ ..] => done(here().and_then(|c| {
            let (scope, agent) = options(flags)?;
            approve::allow(&c, host, scope, agent, &paths()?)
        })),
        ["revoke", "--global", host] | ["revoke", host, "--global"] => {
            done(here().and_then(|c| approve::revoke(&c, host, true, None, &paths()?)))
        }
        ["revoke", host, ref flags @ ..] => done(here().and_then(|c| {
            let (_, agent) = options(flags)?;
            approve::revoke(&c, host, false, agent, &paths()?)
        })),
        ["engram"] => done(here().and_then(|c| approve::engram(&c, None, &paths()?))),
        ["engram", "--off"] => {
            done(here().and_then(|c| approve::engram(&c, Some(None), &paths()?)))
        }
        ["engram", package] if !package.starts_with('-') => {
            done(here().and_then(|c| approve::engram(&c, Some(Some(package)), &paths()?)))
        }
        ["memory"] => done(paths().and_then(|p| agent::memory(&p))),
        ["denied"] => done(here().and_then(|c| approve::denied(&c, &paths()?))),
        ["policy", "show"] => done(here().and_then(|c| approve::show(&c, &paths()?))),
        [agent, ref command @ ..] if agents::Agent::parse(agent).is_some() => {
            here().and_then(|c| run(agent, &c, &args[1..1 + command.len()]))
        }
        _ => Err(format!(
            "usage: agent {} [COMMAND [ARGS...]] | init [AGENT...] | restart [--builds] | shutdown [--force] | allow HOST[:PORT] [--session|--project] [--agent NAME] | revoke HOST[:PORT] [--agent NAME | --global] | allow --github OWNER/REPO [--session|--project|--global] | revoke --github OWNER/REPO [--global] | engram [PACKAGE | --off] | denied | memory | policy show | cleanup [--here | --unknown ID...] | moved OLD | uninstall [--all] | knowledge [list | add OWNER/REPO[@REF] | remove OWNER/REPO | update OWNER/REPO|--all]",
            names.join("|")
        )),
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("agent-run: {message}");
            ExitCode::FAILURE
        }
    }
}

/// The agent's CLI, or `command` instead, in a session in the checkout; its exit status.
fn run(agent: &str, checkout: &std::path::Path, command: &[String]) -> Result<ExitCode, String> {
    let command = (!command.is_empty()).then_some(command);
    let session = session::prepare(agent, checkout, command, Paths::from_env(agent)?)?;
    if agent::signals::stopped() {
        session.end();
        return Ok(ExitCode::from(143));
    }
    let code = session.run()?;
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

/// `--session`, `--project` and `--agent NAME`, in any order.
fn options<'a>(flags: &[&'a str]) -> Result<(Scope, Option<&'a str>), String> {
    let (mut scope, mut agent) = (Scope::Session, None);
    let mut rest = flags.iter();
    while let Some(flag) = rest.next() {
        match *flag {
            "--session" => scope = Scope::Session,
            "--project" => scope = Scope::Project,
            "--agent" => agent = Some(*rest.next().ok_or("--agent needs a name")?),
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok((scope, agent))
}

/// `allow --github`'s scope: temporary unless `--project` or `--global`.
fn repo_scope(flags: &[&str]) -> Result<approvals::RepoScope, String> {
    match flags {
        [] | ["--session"] => Ok(approvals::RepoScope::Session),
        ["--project"] => Ok(approvals::RepoScope::Project),
        ["--global"] => Ok(approvals::RepoScope::Global),
        _ => Err(format!(
            "allow --github OWNER/REPO takes one of --session, --project or --global, not {}",
            flags.join(" ")
        )),
    }
}

/// The checkout: always the current folder.
fn checkout() -> Result<PathBuf, String> {
    let path = std::env::current_dir().map_err(|e| format!("current folder: {e}"))?;
    std::fs::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))
}
