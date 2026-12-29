//! An agent's known hosts (its login and API, from the agents crate) against what the policy
//! and the session approvals give it: whether a session would reach anything, and the edits
//! `agent init` and the start's offer make. Known hosts are suggestions: only the policy grants.

use crate::{ApprovalError, List, Session, error, policy_add, policy_contains};
use policy::{Destination, Policy, destination};
use std::path::Path;

/// What an agent reaches compared with its known hosts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coverage {
    /// Every known host, or something for an agent without known hosts.
    Reaches,
    /// Something, but not these known hosts. Which of them it needs depends on its login.
    Missing(Vec<Destination>),
    /// Nothing at all: every request would be refused.
    Nothing,
}

/// What `agent` reaches in the project at `checkout`: its own and the project's grants (`allow`
/// and `local`), the shared list and its session approvals in the project, against `known`.
pub fn coverage(
    policy: &Policy,
    checkout: &Path,
    agent: &str,
    session: &Session,
    known: &[&str],
) -> Result<Coverage, ApprovalError> {
    let grants = policy.for_agent(checkout, agent);
    let mut reached: Vec<Destination> = grants.allow;
    reached.extend(grants.local);
    reached.extend(policy.for_project(checkout).allow.into_iter().cloned());
    reached.extend(session.list()?);
    if reached.is_empty() {
        return Ok(Coverage::Nothing);
    }
    let missing: Vec<Destination> = known_destinations(known)?
        .into_iter()
        .filter(|d| !reached.contains(d))
        .collect();
    Ok(if missing.is_empty() {
        Coverage::Reaches
    } else {
        Coverage::Missing(missing)
    })
}

fn known_destinations(known: &[&str]) -> Result<Vec<Destination>, ApprovalError> {
    known
        .iter()
        .map(|h| destination(h).map_err(|e| error(e.to_string())))
        .collect()
}

/// The table to add to the policy for `agent` with `hosts`, for the user to copy. An agent
/// without known hosts (Pi) gets the local model server's line and a note on providers.
pub fn agent_table(agent: &str, hosts: &[&str]) -> String {
    if hosts.is_empty() {
        return format!(
            "[agents.{agent}]\nlocal = [\"host.containers.internal:11434\"]   # a model server on your Mac\n# or your provider's hosts: allow = [\"...\"]\n"
        );
    }
    let list: Vec<String> = hosts.iter().map(|h| format!("\"{h}\"")).collect();
    format!("[agents.{agent}]\nallow = [{}]\n", list.join(", "))
}

/// Adds those of `hosts` the policy text doesn't grant `agent` everywhere yet (in
/// `[agents.<agent>]` or the shared `[network.project]`) to `[agents.<agent>].allow`, keeping
/// comments and layout. `None` if none were missing; else the text and the hosts added.
pub fn policy_add_hosts(
    text: &str,
    agent: &str,
    hosts: &[&str],
) -> Result<Option<(String, Vec<String>)>, ApprovalError> {
    let own = List::Everywhere { agent };
    let mut text = text.to_owned();
    let mut added = Vec::new();
    for (host, destination) in hosts.iter().zip(known_destinations(hosts)?) {
        if policy_contains(&text, List::Global, &destination)? {
            continue;
        }
        if let Some(changed) = policy_add(&text, own, &destination)? {
            text = changed;
            added.push((*host).to_owned());
        }
    }
    Ok((!added.is_empty()).then_some((text, added)))
}

/// The policy agent-run creates when there's none: the workspace rules, then each agent's hosts
/// in its own table. Resources and build sources are built in (the policy crate's defaults).
/// Shown with [`summary`] before it's written.
pub fn new_policy(agents: &[(&str, &[&str])]) -> Result<String, ApprovalError> {
    let mut text = String::from(NEW_POLICY);
    for (agent, hosts) in agents {
        if let Some((changed, _)) = policy_add_hosts(&text, agent, hosts)? {
            text = changed;
        }
    }
    // Checked as the file will be read.
    parsed(&text)?;
    Ok(text)
}

/// What a policy grants, for the user to read before it's written: each agent's hosts, the
/// build dependency sources, the workspace rules.
pub fn summary(text: &str) -> Result<String, ApprovalError> {
    let policy = parsed(text)?;
    let list = |items: Vec<String>| {
        if items.is_empty() {
            "none".to_owned()
        } else {
            items.join(", ")
        }
    };
    let mut rows: Vec<(String, String)> = policy
        .agents
        .iter()
        .map(|(agent, grants)| {
            let mut reached: Vec<String> = grants.allow.iter().map(Destination::short).collect();
            reached.extend(grants.local.iter().map(|d| d.to_string()));
            (format!("{agent} reaches"), list(reached))
        })
        .collect();
    let shared: Vec<String> = policy
        .project_allow
        .iter()
        .map(Destination::short)
        .collect();
    if !shared.is_empty() {
        rows.push(("every agent reaches".into(), list(shared)));
    }
    rows.push((
        "builds download from".into(),
        list(policy.mirror_remotes.values().cloned().collect()),
    ));
    rows.push((
        "builds also reach".into(),
        list(policy.build_allow.iter().map(Destination::short).collect()),
    ));
    rows.push(("masked".into(), list(policy.workspace.mask.clone())));
    rows.push(("read-only".into(), list(policy.workspace.read_only.clone())));
    rows.push((
        "each agent session".into(),
        format!(
            "{} MiB of memory, {} CPUs",
            policy.agent_memory >> 20,
            policy.agent_cpus
        ),
    ));
    Ok(rows
        .iter()
        .map(|(key, value)| format!("  {:<22}{value}\n", format!("{key}:")))
        .collect())
}

/// It names no `~/` paths, so no home is needed.
fn parsed(text: &str) -> Result<Policy, ApprovalError> {
    policy::parse(text, Path::new("/")).map_err(|e| error(e.to_string()))
}

const NEW_POLICY: &str = r#"# agent-run's policy: what agents and builds may reach and change.
# See docs/configuration.md. Remove what your projects don't use.
#
# Builds get Gradle, Android, Kotlin Toolchain and Cargo dependencies without configuration
# (`agent policy show` lists them). Add other sources in [mirror.remotes] and [builds].
# Each agent session's memory and CPUs have defaults; [agents] memory and cpus change them.
version = 1

[workspace]
mask = [".signing", ".idea", ".venv", "target"]
read-only = [".git", "gradle/wrapper"]
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/Users/me";
    const CLAUDE: &[&str] = &[
        "api.anthropic.com",
        "platform.claude.com",
        "claude.ai",
        "console.anthropic.com",
    ];
    /// The README's policy: Pi with a local model, nothing for the other agents.
    const PI_ONLY: &str = r#"version = 1

# Resources for every session.
[agents]
memory = "2g"
cpus = 2

[agents.pi]
local = ["host.containers.internal:11434"]   # Ollama

[workspace]
mask = [".signing", ".idea", ".venv", "target"]
read-only = [".git", "gradle/wrapper"]
"#;

    fn policy(text: &str) -> Policy {
        policy::parse(text, Path::new(HOME)).unwrap_or_else(|e| panic!("{e}\n{text}"))
    }

    /// No session approvals: a state folder that doesn't exist.
    fn none() -> Session {
        Session::new(Path::new("/nonexistent-agent-run-state"), "id", "claude")
    }

    fn check(text: &str, agent: &str, known: &[&str]) -> Coverage {
        coverage(
            &policy(text),
            Path::new("/Users/me/app"),
            agent,
            &none(),
            known,
        )
        .unwrap()
    }

    fn missing(hosts: &[&str]) -> Coverage {
        Coverage::Missing(hosts.iter().map(|h| destination(h).unwrap()).collect())
    }

    #[test]
    fn without_a_policy_init_writes_one_granting_the_chosen_agents() {
        let text = new_policy(&[("claude", CLAUDE), ("pi", &[])]).unwrap();
        assert_eq!(check(&text, "claude", CLAUDE), Coverage::Reaches);
        // Pi has no known hosts: nothing written for it.
        assert_eq!(check(&text, "pi", &[]), Coverage::Nothing);
        assert!(!text.contains("[agents.pi]"), "{text}");
        let parsed = policy(&text);
        assert_eq!(parsed.workspace.read_only, [".git", "gradle/wrapper"]);
        assert!(
            text.contains("\n[agents.claude]\nallow = [\"api.anthropic.com\""),
            "{text}"
        );
        // Resources and build sources are built in, so changed defaults reach this policy too.
        assert!(
            !text.contains("memory =") && !text.contains("central ="),
            "{text}"
        );
        assert!(new_policy(&[]).unwrap().contains("version = 1"));
        // Builds work out of the box: Gradle, Android, Kotlin Toolchain and Cargo.
        assert_eq!(
            parsed.mirror_remotes["central"],
            "https://repo.maven.apache.org/maven2"
        );
        assert!(parsed.mirror_remotes.contains_key("kotlin-toolchain"));
        assert!(
            !parsed.mirror_remotes.contains_key("nodejs"),
            "web targets aren't built in"
        );
        let crates: Vec<String> = parsed.build_allow.iter().map(Destination::short).collect();
        assert_eq!(crates, ["index.crates.io", "static.crates.io"]);
        assert!(
            parsed.project_allow.is_empty(),
            "nothing in the shared list"
        );
    }

    #[test]
    fn the_summary_names_what_a_new_policy_grants() {
        let summary = summary(&new_policy(&[("claude", CLAUDE)]).unwrap()).unwrap();
        for shown in [
            "claude reaches:",
            "api.anthropic.com, platform.claude.com",
            "builds download from:",
            "https://repo.maven.apache.org/maven2",
            "builds also reach:     index.crates.io, static.crates.io",
            "read-only:             .git, gradle/wrapper",
        ] {
            assert!(summary.contains(shown), "{shown}:\n{summary}");
        }
        assert!(!summary.contains("every agent reaches"), "{summary}");
        let pi = summary(PI_ONLY).unwrap();
        assert!(pi.contains("pi reaches:"), "{pi}");
        assert!(pi.contains("host.containers.internal:11434"), "{pi}");
    }

    #[test]
    fn an_agent_without_hosts_reaches_nothing() {
        assert_eq!(check(PI_ONLY, "claude", CLAUDE), Coverage::Nothing);
        assert_eq!(
            check("version = 1\n", "codex", &["api.openai.com"]),
            Coverage::Nothing
        );
    }

    #[test]
    fn pi_with_only_a_local_model_reaches_it() {
        assert_eq!(check(PI_ONLY, "pi", &[]), Coverage::Reaches);
    }

    #[test]
    fn some_known_hosts_missing_are_named() {
        let text = format!("{PI_ONLY}\n[agents.claude]\nallow = [\"api.anthropic.com\"]\n");
        assert_eq!(
            check(&text, "claude", CLAUDE),
            missing(&["platform.claude.com", "claude.ai", "console.anthropic.com"])
        );
        // The project's approvals for the agent count too.
        let text = format!(
            "{PI_ONLY}\n[projects.\"~/app\"]\nagents.claude.allow = [\"platform.claude.com\", \"claude.ai\", \"console.anthropic.com\", \"api.anthropic.com\"]\n"
        );
        assert_eq!(check(&text, "claude", CLAUDE), Coverage::Reaches);
        assert_eq!(
            coverage(
                &policy(&text),
                Path::new("/Users/me/other"),
                "claude",
                &none(),
                CLAUDE
            )
            .unwrap(),
            Coverage::Nothing,
            "another project's approvals don't"
        );
    }

    #[test]
    fn hosts_in_the_shared_list_count() {
        let text = format!(
            "{PI_ONLY}\n[network.project]\nallow = [\"api.anthropic.com\", \"platform.claude.com\", \"claude.ai\", \"console.anthropic.com\"]\n"
        );
        assert_eq!(check(&text, "claude", CLAUDE), Coverage::Reaches);
        // Something shared but none of the agent's own: it reaches something, so only a warning.
        let text = format!("{PI_ONLY}\n[network.project]\nallow = [\"registry.npmjs.org\"]\n");
        assert_eq!(
            check(&text, "claude", &CLAUDE[..1]),
            missing(&["api.anthropic.com"])
        );
    }

    #[test]
    fn session_approvals_count() {
        let state = std::env::temp_dir().join(format!("approvals-hosts-{}", std::process::id()));
        let session = Session::new(&state, "id", "claude");
        session
            .add(&destination("api.anthropic.com").unwrap())
            .unwrap();
        let reached = coverage(
            &policy(PI_ONLY),
            Path::new("/Users/me/app"),
            "claude",
            &session,
            &CLAUDE[..1],
        )
        .unwrap();
        let _ = std::fs::remove_dir_all(&state);
        assert_eq!(reached, Coverage::Reaches);
    }

    #[test]
    fn adds_only_missing_hosts_keeping_comments() {
        let text = format!(
            "{PI_ONLY}\n[network.project]\nallow = [\"claude.ai\"]   # shared\n\n[agents.claude]   # Claude Code\nallow = [\"api.anthropic.com\"]   # the API\n"
        );
        let (changed, added) = policy_add_hosts(&text, "claude", CLAUDE).unwrap().unwrap();
        assert_eq!(added, ["platform.claude.com", "console.anthropic.com"]);
        for kept in [
            "# Resources for every session.",
            "local = [\"host.containers.internal:11434\"]   # Ollama",
            "[agents.claude]   # Claude Code",
            "allow = [\"claude.ai\"]   # shared",
            "# the API",
        ] {
            assert!(changed.contains(kept), "{kept}:\n{changed}");
        }
        assert_eq!(check(&changed, "claude", CLAUDE), Coverage::Reaches);
        assert_eq!(policy_add_hosts(&changed, "claude", CLAUDE).unwrap(), None);
        assert_eq!(policy_add_hosts(&changed, "pi", &[]).unwrap(), None);
    }

    #[test]
    fn adds_a_table_to_the_readme_policy() {
        let (changed, added) = policy_add_hosts(PI_ONLY, "codex", &["api.openai.com"])
            .unwrap()
            .unwrap();
        assert_eq!(added, ["api.openai.com"]);
        assert!(
            changed.contains("[agents.codex]\nallow = [\"api.openai.com\"]"),
            "{changed}"
        );
        assert!(changed.contains("# Ollama"), "{changed}");
        assert_eq!(policy(&changed).agents["pi"].local.len(), 1);
    }

    #[test]
    fn the_table_to_copy_is_valid_policy() {
        for (agent, hosts) in [("claude", CLAUDE), ("pi", &[][..])] {
            let text = format!("version = 1\n\n{}", agent_table(agent, hosts));
            let parsed = policy(&text);
            assert_eq!(parsed.agents[agent].allow.len(), hosts.len());
        }
        assert_eq!(
            check(
                &format!("version = 1\n{}", agent_table("pi", &[])),
                "pi",
                &[]
            ),
            Coverage::Reaches
        );
    }
}
