//! `agent moved OLD`: after a checkout was renamed or moved, what's filed under its old path
//! follows it to this one, after a yes: the agents' sessions, which `/resume` finds by the
//! checkout's path, and its table in the policy.

use crate::{Paths, ask, home_dir};
use agents::Agent;
use std::fs;
use std::path::{Path, PathBuf};

/// One agent's session folder to move.
struct Sessions {
    agent: Agent,
    from: PathBuf,
    to: PathBuf,
}

pub fn moved(checkout: &Path, old: &str) -> Result<(), String> {
    let old = Path::new(old.trim_end_matches('/'));
    if !old.is_absolute() {
        return Err(format!(
            "{}: name the old path in full, as it was (`agent moved /Users/…/old-name`)",
            old.display()
        ));
    }
    if fs::symlink_metadata(old).is_ok() {
        return Err(format!(
            "{} still exists; `agent moved` is for a checkout that was renamed or moved",
            old.display()
        ));
    }
    if old == checkout {
        return Err(format!("{} is this checkout", old.display()));
    }
    let home = home_dir()?;
    let paths = Paths::from_env("claude")?;

    let mut sessions = Vec::new();
    let mut notes = Vec::new();
    for agent in Agent::ALL {
        let agent_home = Paths::from_env(agent.name())?.agent_home;
        match (agent.sessions(old), agent.sessions(checkout)) {
            (Some(from), Some(to)) => {
                let from = agent_home.join(from);
                if from.is_dir() {
                    sessions.push(Sessions {
                        agent,
                        from,
                        to: agent_home.join(to),
                    });
                }
            }
            _ => match agent {
                Agent::Codex => notes.push(
                    "codex: its sessions stay filed under the old path; `codex resume --all` lists them"
                        .to_owned(),
                ),
                Agent::Gemini => notes.push(
                    "gemini: its sessions stay filed under the old path, as `/resume` finds them"
                        .to_owned(),
                ),
                _ => notes.push(format!(
                    "{}: the old path is too long to work out its session folder; move it by hand under {}",
                    agent.name(),
                    agent_home.display()
                )),
            },
        }
    }
    let text = fs::read_to_string(&paths.policy)
        .map_err(|e| format!("{}: {e}", paths.policy.display()))?;
    let table = |path: &Path| {
        approvals::policy_project_table(&text, path, &home).map_err(|e| e.to_string())
    };
    let old_table = table(old)?;
    // This checkout has a table of its own already (a session declared engram here): the old
    // one stays for the user to copy from, the sessions move regardless.
    let kept_table = match table(checkout)? {
        Some(_) => old_table.clone(),
        None => None,
    };
    let policy = old_table.is_some() && kept_table.is_none();

    if sessions.is_empty() && old_table.is_none() {
        for note in &notes {
            println!("{note}");
        }
        return Err(format!(
            "nothing is filed under {}: check the old path's spelling, including case",
            old.display()
        ));
    }
    println!(
        "Filed under {}, to follow this checkout ({}):",
        old.display(),
        checkout.display()
    );
    for s in &sessions {
        let how = if s.to.exists() {
            "replacing"
        } else {
            "renamed to"
        };
        println!(
            "  {} sessions: {}\n    {how} {}",
            s.agent.name(),
            s.from.display(),
            s.to.display()
        );
    }
    if policy {
        println!(
            "  the policy's table for {}, moved to this checkout's",
            old.display()
        );
    }
    if kept_table.is_some() {
        println!(
            "  not the policy's table for {}: this checkout has its own",
            old.display()
        );
    }
    if sessions.is_empty() && !policy {
        let old_table = kept_table.as_deref().unwrap_or_default();
        println!(
            "Nothing to move. Copy what you still need from the old path's table in {}, then delete it:\n\n{old_table}",
            paths.policy.display()
        );
        return Ok(());
    }
    match ask("Move them?")? {
        Some(true) => {}
        Some(false) => {
            println!("Nothing moved.");
            return Ok(());
        }
        None => return Err("nothing moved: run it in a terminal to confirm".into()),
    }
    // Sessions started here since the rename: replaced only on a yes of their own.
    let existing: Vec<&Sessions> = sessions.iter().filter(|s| s.to.exists()).collect();
    let mut skipped = Vec::new();
    if !existing.is_empty() {
        for s in &existing {
            println!(
                "  {} has sessions started here: {}",
                s.agent.name(),
                s.to.display()
            );
        }
        if ask("Overwrite them with the old path's sessions? Those started here are deleted.")?
            != Some(true)
        {
            skipped = existing.iter().map(|s| s.agent).collect();
            println!("Kept the sessions started here; the old path's stay where they are.");
        }
    }

    let mut failed = Vec::new();
    for s in sessions.iter().filter(|s| !skipped.contains(&s.agent)) {
        if let Err(e) = move_folder(&s.from, &s.to) {
            eprintln!("agent-run: {} sessions: {e}", s.agent.name());
            failed.push(s.agent.name());
        }
    }
    if policy {
        // Read again: only the table moves, whatever changed in the policy meanwhile.
        approvals::edit_policy(&paths.policy, &home, |text| {
            approvals::policy_move_project(text, old, checkout, &home)
        })
        .map_err(|e| e.to_string())?;
    }
    for note in &notes {
        println!("{note}");
    }
    if let Some(old_table) = &kept_table {
        println!(
            "This checkout has its own table in {}; the old path's stays. Copy what you still need from it, then delete it (an engram line in it names the package as it was):\n\n{old_table}\n",
            paths.policy.display()
        );
    }
    println!(
        "The old path's pod and volumes go with `agent cleanup`; agents already running here see the sessions after a restart."
    );
    if failed.is_empty() {
        println!("Moved.");
        Ok(())
    } else {
        Err(format!("not moved: {}", failed.join(", ")))
    }
}

/// Renames `from` to `to`, replacing a `to` that exists: only after the user said yes to that.
fn move_folder(from: &Path, to: &Path) -> Result<(), String> {
    if fs::symlink_metadata(to).is_ok() {
        fs::remove_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    } else if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    fs::rename(from, to).map_err(|e| format!("{}: {e}", from.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_a_session_folder_replacing_one_that_exists() {
        let base = std::env::temp_dir().join(format!("agent-moved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (from, to) = (base.join("old"), base.join("new/sessions"));
        fs::create_dir_all(&from).unwrap();
        fs::write(from.join("a.jsonl"), "a").unwrap();
        move_folder(&from, &to).unwrap();
        assert!(!from.exists());
        assert_eq!(fs::read_to_string(to.join("a.jsonl")).unwrap(), "a");

        fs::create_dir_all(&from).unwrap();
        fs::write(from.join("b.jsonl"), "b").unwrap();
        move_folder(&from, &to).unwrap();
        assert!(!from.exists());
        assert!(!to.join("a.jsonl").exists());
        assert_eq!(fs::read_to_string(to.join("b.jsonl")).unwrap(), "b");
        fs::remove_dir_all(base).unwrap();
    }
}
