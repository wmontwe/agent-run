//! A working policy for a fresh setup: offered by an agent's first start, or written by
//! `agent init [AGENT...]`, which also adds the named agents' known hosts to an existing one.
//! What's written is shown; the user's yes, or naming the agent, grants it.

use crate::{Paths, home_dir};
use agents::Agent;
use std::fs;
use std::io::Write;
use std::path::Path;

pub fn init(paths: &Paths, names: &[&str]) -> Result<(), String> {
    let mut chosen: Vec<Agent> = Vec::new();
    for name in names {
        let agent = Agent::parse(name).ok_or_else(|| {
            let known: Vec<&str> = Agent::ALL.iter().map(|a| a.name()).collect();
            format!("unknown agent {name}; known are {}", known.join(", "))
        })?;
        if !chosen.contains(&agent) {
            chosen.push(agent);
        }
    }
    let policy = paths.policy.display();
    if paths.policy.exists() {
        if chosen.is_empty() {
            eprintln!(
                "agent-run: {policy} exists; name the agents whose hosts to add, such as `agent init claude`"
            );
        }
        let home = home_dir()?;
        for agent in chosen.iter().filter(|a| !a.hosts().is_empty()) {
            let added = add_hosts(paths, &home, *agent)?;
            if added.is_empty() {
                eprintln!(
                    "agent-run: {policy} already grants {} its hosts",
                    agent.name()
                );
            } else {
                eprintln!(
                    "agent-run: {} may now reach, in every project ([agents.{}] in {policy}):\n  {}",
                    agent.name(),
                    agent.name(),
                    added.join("\n  ")
                );
            }
        }
    } else {
        let text = new_policy(&chosen)?;
        create(paths, &text)?;
        let summary = approvals::summary(&text).map_err(|e| e.to_string())?;
        eprintln!(
            "agent-run: wrote {policy}:\n{summary}Edit it to change what agents and builds reach."
        );
    }
    if chosen.contains(&Agent::Pi) {
        eprintln!("agent-run: {PI_HOSTS}");
    }
    Ok(())
}

const PI_HOSTS: &str = "pi's hosts depend on its provider: add them, or a model server on your Mac, to [agents.pi] (see the README's \"Pi with a local model\" and docs/configuration.md#cloud-providers)";

/// An agent's first start without a policy: the user decides at the terminal, seeing what it
/// grants, whether agent-run writes its defaults with the agent's hosts. No, or no terminal,
/// refuses the start and names `agent init`, which writes the same.
pub(crate) fn offer(
    paths: &Paths,
    agent: Agent,
    ask: impl FnOnce(&str) -> Result<Option<bool>, String>,
) -> Result<(), String> {
    let text = new_policy(&[agent])?;
    let summary = approvals::summary(&text).map_err(|e| e.to_string())?;
    let policy = paths.policy.display();
    let pi = if agent == Agent::Pi {
        format!("  ({PI_HOSTS})\n")
    } else {
        String::new()
    };
    let question = format!(
        "agent-run: there's no policy at {policy} yet. Create it with agent-run's defaults?\n{summary}{pi}"
    );
    match ask(&question)? {
        Some(true) => {
            create(paths, &text)?;
            eprintln!("agent-run: wrote {policy}; edit it to change what agents and builds reach");
            Ok(())
        }
        _ => Err(format!(
            "no policy at {policy}. `agent init {}` creates it with agent-run's defaults:\n{summary}{pi}Or write it by hand: see docs/configuration.md",
            agent.name()
        )),
    }
}

fn new_policy(agents: &[Agent]) -> Result<String, String> {
    let tables: Vec<(&str, &[&str])> = agents.iter().map(|a| (a.name(), a.hosts())).collect();
    approvals::new_policy(&tables).map_err(|e| e.to_string())
}

/// Writes a new policy file, never over one written meanwhile.
fn create(paths: &Paths, text: &str) -> Result<(), String> {
    fs::create_dir_all(&paths.config).map_err(|e| format!("{}: {e}", paths.config.display()))?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&paths.policy)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|e| format!("{}: {e}", paths.policy.display()))
}

/// Adds the agent's known hosts the policy doesn't grant it everywhere yet to `[agents.<agent>]`,
/// keeping the file's comments; the hosts added.
pub(crate) fn add_hosts(paths: &Paths, home: &Path, agent: Agent) -> Result<Vec<String>, String> {
    let mut added = Vec::new();
    approvals::edit_policy(&paths.policy, home, |text| {
        Ok(
            approvals::policy_add_hosts(text, agent.name(), agent.hosts())?.map(|(text, hosts)| {
                added = hosts;
                text
            }),
        )
    })
    .map_err(|e| e.to_string())?;
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(test: &str) -> (PathBuf, Paths) {
        let base = std::env::temp_dir().join(format!("agent-init-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        // The config folder doesn't exist yet on a fresh machine.
        let paths = Paths::new(&base.join("config"), "claude");
        (base, paths)
    }

    #[test]
    fn creates_a_policy_with_the_named_agents_hosts() {
        let (base, paths) = scratch("new");
        init(&paths, &["claude", "pi", "claude"]).unwrap();
        let policy = paths.load_policy().unwrap();
        let _ = fs::remove_dir_all(&base);
        assert_eq!(
            policy.agents["claude"].allow.len(),
            Agent::Claude.hosts().len()
        );
        assert!(!policy.agents.contains_key("pi"));
        assert_eq!(policy.workspace.read_only, [".git", "gradle/wrapper"]);
        assert!(
            policy.mirror_remotes.contains_key("google"),
            "builds work too"
        );
    }

    #[test]
    fn adds_to_an_existing_policy_keeping_comments() {
        let (base, paths) = scratch("existing");
        fs::create_dir_all(&paths.config).unwrap();
        let before = "version = 1\n\n# mine\n[agents.codex]   # Codex\nallow = [\"api.openai.com\"]   # its API\n";
        fs::write(&paths.policy, before).unwrap();
        init(&paths, &["codex"]).unwrap();
        let after = fs::read_to_string(&paths.policy).unwrap();
        init(&paths, &[]).unwrap();
        let again = fs::read_to_string(&paths.policy).unwrap();
        assert!(
            init(&paths, &["junie"])
                .unwrap_err()
                .contains("unknown agent junie")
        );
        let _ = fs::remove_dir_all(&base);
        for kept in ["# mine", "[agents.codex]   # Codex", "# its API"] {
            assert!(after.contains(kept), "{kept}:\n{after}");
        }
        assert!(
            after.contains("\"auth.openai.com\", \"chatgpt.com\""),
            "{after}"
        );
        assert_eq!(after, again, "nothing named, nothing changed");
    }

    #[test]
    fn a_first_start_offers_the_defaults_and_writes_them_after_a_yes() {
        let (base, paths) = scratch("offer-yes");
        let mut asked = String::new();
        offer(&paths, Agent::Claude, |q| {
            asked = q.to_owned();
            Ok(Some(true))
        })
        .unwrap();
        let policy = paths.load_policy();
        let _ = fs::remove_dir_all(&base);
        for shown in [
            "no policy at",
            "claude reaches:",
            "api.anthropic.com",
            "builds download from:",
        ] {
            assert!(asked.contains(shown), "{shown}:\n{asked}");
        }
        let policy = policy.unwrap();
        assert_eq!(
            policy.agents["claude"].allow.len(),
            Agent::Claude.hosts().len()
        );
        assert!(policy.mirror_remotes.contains_key("central"));
    }

    #[test]
    fn without_a_yes_or_a_terminal_the_first_start_names_agent_init() {
        for answer in [None, Some(false)] {
            let (base, paths) = scratch("offer-no");
            let message = offer(&paths, Agent::Codex, |_| Ok(answer)).unwrap_err();
            let written = paths.policy.exists();
            let _ = fs::remove_dir_all(&base);
            assert!(!written, "nothing written without a yes");
            assert!(message.contains("agent init codex"), "{message}");
            assert!(message.contains("chatgpt.com"), "{message}");
        }
        let (base, paths) = scratch("offer-pi");
        let message = offer(&paths, Agent::Pi, |_| Ok(None)).unwrap_err();
        let _ = fs::remove_dir_all(&base);
        assert!(message.contains("[agents.pi]"), "{message}");
    }
}
