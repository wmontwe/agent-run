//! `knowledge.toml`, beside the policy in the configuration folder: what the knowledge folder
//! keeps. Only `agent knowledge` reads it, so a mistake in it stops that command, never a
//! session. `add` and `remove` edit it keeping the user's comments and layout.
//!
//! ```toml
//! fetch = "ssh"
//!
//! [github]
//! "earendil-works/pi" = "v1.5.0"
//! ```

use crate::is_git_ref;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use toml_edit::{DocumentMut, Item, Table, value};

/// How repositories are fetched from GitHub.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Fetch {
    /// `https://github.com/`: public repositories, no credentials.
    #[default]
    Https,
    /// `git@github.com:`, with the user's SSH setup: their private repositories too.
    Ssh,
}

/// The validated list.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct List {
    pub fetch: Fetch,
    /// `owner/repo` and the tag, branch or commit to check out.
    pub github: BTreeMap<String, String>,
}

fn document(text: &str) -> Result<DocumentMut, String> {
    text.parse::<DocumentMut>().map_err(|e| e.to_string())
}

/// Validates the file's text: `fetch` and a `[github]` table of `"owner/repo" = "<ref>"`,
/// nothing else.
pub fn parse(text: &str) -> Result<List, String> {
    let doc = document(text)?;
    let mut list = List::default();
    for (key, item) in doc.iter() {
        if key == "fetch" {
            list.fetch = match item.as_str() {
                Some("https") => Fetch::Https,
                Some("ssh") => Fetch::Ssh,
                _ => return Err("fetch: expected \"https\" or \"ssh\"".into()),
            };
            continue;
        }
        if key != "github" {
            return Err(format!(
                "unknown key \"{key}\"; only fetch and [github] are known"
            ));
        }
        let table = item
            .as_table_like()
            .ok_or("github: expected a table of \"owner/repo\" = \"<tag, branch or commit>\"")?;
        for (repo, reference) in table.iter() {
            if !policy::is_repository(repo) {
                return Err(format!("github: \"{repo}\" must be owner/repo"));
            }
            let reference = reference
                .as_str()
                .filter(|r| is_git_ref(r))
                .ok_or_else(|| {
                    format!("github.\"{repo}\": expected a tag, branch or commit in quotes")
                })?;
            list.github.insert(repo.to_owned(), reference.to_owned());
        }
    }
    Ok(list)
}

/// Reads the list; an empty one if the file doesn't exist yet.
pub fn load(path: &Path) -> Result<List, String> {
    match fs::read_to_string(path) {
        Ok(text) => parse(&text).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(List::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Changes the file through `change` (from an empty one if it doesn't exist) and writes it, in
/// place, only if the result is valid. Returns whether anything changed.
pub fn edit(
    path: &Path,
    change: impl FnOnce(&mut Table) -> Result<bool, String>,
) -> Result<bool, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let changed = change_text(&text, change).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(changed) = changed else {
        return Ok(false);
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    fs::write(path, changed).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(true)
}

fn change_text(
    text: &str,
    change: impl FnOnce(&mut Table) -> Result<bool, String>,
) -> Result<Option<String>, String> {
    let mut doc = document(text)?;
    if doc.get("github").is_none() {
        doc.insert("github", Item::Table(Table::new()));
    }
    let github = doc["github"]
        .as_table_mut()
        .ok_or("github isn't a table; edit the file by hand")?;
    if !change(github)? {
        return Ok(None);
    }
    let changed = doc.to_string();
    parse(&changed).map_err(|e| {
        format!("the change would make the file invalid, so it wasn't written: {e}")
    })?;
    Ok(Some(changed))
}

/// Sets `repo`'s ref, adding it if it's new; keeps a comment on the line it replaces.
pub fn set(github: &mut Table, repo: &str, reference: &str) -> Result<bool, String> {
    if github.get(repo).and_then(Item::as_str) == Some(reference) {
        return Ok(false);
    }
    match github.get_mut(repo).and_then(Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = reference.into();
            *old.decor_mut() = decor;
        }
        None => {
            github.insert(repo, value(reference));
        }
    }
    Ok(true)
}

/// Removes `repo`; whether it was there.
pub fn remove(github: &mut Table, repo: &str) -> Result<bool, String> {
    Ok(github.remove(repo).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_names_repositories_and_their_refs() {
        let list = parse(
            "# reference repositories\n[github]\n\"earendil-works/pi\" = \"v1.5.0\" # the agent's\n\"a/b\" = \"release/beta\"\n",
        )
        .unwrap();
        assert_eq!(list.github["earendil-works/pi"], "v1.5.0");
        assert_eq!(list.github.len(), 2);
        assert_eq!(parse("").unwrap(), List::default());
        assert!(
            parse("[github]\n\"pi\" = \"main\"\n")
                .unwrap_err()
                .contains("owner/repo")
        );
        assert!(parse("[research]\n").unwrap_err().contains("unknown key"));
        assert_eq!(parse("").unwrap().fetch, Fetch::Https);
        assert_eq!(
            parse("fetch = \"ssh\"\n[github]\n").unwrap().fetch,
            Fetch::Ssh
        );
        assert!(
            parse("fetch = \"git\"\n")
                .unwrap_err()
                .contains("\"https\" or \"ssh\"")
        );
        assert!(
            parse("[github]\n\"a/b\" = 1\n")
                .unwrap_err()
                .contains("in quotes")
        );
        for bad in ["-c", "a..b", "/main", "main/", "x.lock", "a b", "a//b", ""] {
            let e = parse(&format!("[github]\n\"o/r\" = \"{bad}\"\n")).unwrap_err();
            assert!(e.contains("tag, branch or commit"), "{bad}: {e}");
        }
    }

    #[test]
    fn edits_keep_comments_and_are_checked_before_writing() {
        let text = "[github]\n# the agent's version\n\"earendil-works/pi\" = \"v1.4.0\" # pinned\n";
        let changed = change_text(text, |g| set(g, "earendil-works/pi", "v1.5.0"))
            .unwrap()
            .unwrap();
        assert!(
            changed.contains("# the agent's version\n\"earendil-works/pi\" = \"v1.5.0\" # pinned"),
            "{changed}"
        );
        assert_eq!(
            change_text(&changed, |g| set(g, "earendil-works/pi", "v1.5.0")).unwrap(),
            None
        );
        let removed = change_text(&changed, |g| remove(g, "earendil-works/pi"))
            .unwrap()
            .unwrap();
        assert!(parse(&removed).unwrap().github.is_empty());
        assert_eq!(
            change_text("", |g| set(g, "a/b", "main")).unwrap().unwrap(),
            "[github]\n\"a/b\" = \"main\"\n"
        );
        assert!(
            change_text("", |g| set(g, "a/b", "-x"))
                .unwrap_err()
                .contains("wasn't written")
        );
    }

    #[test]
    fn a_missing_file_is_an_empty_list_until_the_first_edit() {
        let dir = std::env::temp_dir().join(format!("knowledge-list-{}", std::process::id()));
        let path = dir.join("config/knowledge.toml");
        assert_eq!(load(&path).unwrap(), List::default());
        assert!(edit(&path, |g| set(g, "a/b", "v1")).unwrap());
        assert!(!edit(&path, |g| set(g, "a/b", "v1")).unwrap());
        assert_eq!(load(&path).unwrap().github["a/b"], "v1");
        let _ = fs::remove_dir_all(&dir);
    }
}
