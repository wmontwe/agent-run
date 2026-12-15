//! `agent knowledge`: the GitHub repositories in the knowledge folder. `knowledge.toml` lists them
//! (`[knowledge.github]`); this fetches, swaps and removes their folders and rewrites the index
//! agents read. The Git steps are the knowledge crate's.

use crate::{Paths, ask};
use ::cleanup::human;
use ::knowledge::{Entry, Git, folder, index, is_commit, newer_tags, parse_spec, size};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

fn github(paths: &Paths) -> PathBuf {
    paths.knowledge.join("github")
}

/// Held while folders change, so two commands don't swap the same repository at once.
fn lock(paths: &Paths) -> Result<File, String> {
    fs::create_dir_all(&paths.state).map_err(|e| format!("{}: {e}", paths.state.display()))?;
    let path = paths.state.join("knowledge.lock");
    let file = File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(file)
}

/// Rewrites the index from the list and what's checked out. In place: sessions read it live.
fn write_index(paths: &Paths, git: &Git) -> Result<(), String> {
    let list = ::knowledge::load(&paths.knowledge_list)?;
    let github = github(paths);
    let commits: Vec<(String, String, Option<String>)> = list
        .github
        .iter()
        .map(|(repo, reference)| {
            let commit = git.current(&folder(&github, repo));
            (repo.clone(), reference.clone(), commit)
        })
        .collect();
    let entries: Vec<Entry> = commits
        .iter()
        .map(|(repo, reference, commit)| Entry {
            repo,
            reference,
            commit: commit.as_deref(),
        })
        .collect();
    fs::create_dir_all(&github).map_err(|e| format!("{}: {e}", github.display()))?;
    let path = github.join(::knowledge::INDEX);
    fs::write(&path, index(&entries)).map_err(|e| format!("{}: {e}", path.display()))
}

/// A clone from before agent-run managed the folder, at `github/<name>`, where an owner's folder
/// would go: refused rather than mixed with.
fn refuse_old_clone(github: &Path, repo: &str) -> Result<(), String> {
    let owner = repo.split_once('/').map_or(repo, |(owner, _)| owner);
    let path = github.join(owner);
    if path.join(".git").exists() {
        return Err(format!(
            "{} is a clone agent-run doesn't manage, where {repo}'s owner folder goes; move or remove it first",
            path.display()
        ));
    }
    Ok(())
}

/// The folders in `path`, except hidden ones (a fetch in progress).
fn subfolders(path: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    folders.sort();
    folders
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

/// `agent knowledge list`: each repository, its ref, the commit checked out and its size; and
/// folders the list doesn't name.
pub fn list(paths: &Paths) -> Result<(), String> {
    let list = ::knowledge::load(&paths.knowledge_list)?;
    let github = github(paths);
    let git = Git::github(list.fetch);
    if list.github.is_empty() {
        println!("No repositories; add one with `agent knowledge add owner/repo[@ref]`.");
    }
    for (repo, reference) in &list.github {
        let path = folder(&github, repo);
        match git.current(&path) {
            Some(commit) => println!(
                "{repo}@{reference}  {}  {}",
                short(&commit),
                human(size(&path))
            ),
            None => println!(
                "{repo}@{reference}  not checked out; `agent knowledge update {repo}` fetches it"
            ),
        }
    }
    // What else is there: clones from before (`github/<name>`, a repository itself) and
    // `<owner>/<repo>` folders the list no longer names.
    let mut unlisted = Vec::new();
    for owner in subfolders(&github) {
        if owner.join(".git").exists() {
            unlisted.push(owner);
            continue;
        }
        for repo in subfolders(&owner) {
            let name = repo
                .strip_prefix(&github)
                .unwrap_or(&repo)
                .display()
                .to_string();
            if !list.github.contains_key(&name) {
                unlisted.push(repo);
            }
        }
    }
    for path in unlisted {
        println!(
            "{}  not in {}; remove it by hand if you don't need it",
            path.display(),
            paths.knowledge_list.display()
        );
    }
    Ok(())
}

/// `agent knowledge add owner/repo[@ref]`: fetches the commit the ref names (the default branch
/// without one), then adds it to the list. Nothing is written if the fetch fails.
pub fn add(paths: &Paths, spec: &str) -> Result<(), String> {
    let (repo, reference) = parse_spec(spec)?;
    let list = ::knowledge::load(&paths.knowledge_list)?;
    let git = Git::github(list.fetch);
    let github = github(paths);
    refuse_old_clone(&github, &repo)?;
    let reference = match reference {
        Some(reference) => reference,
        None => git.default_branch(&repo)?,
    };
    let commit = git.resolve(&repo, &reference)?;
    let _lock = lock(paths)?;
    let path = folder(&github, &repo);
    if git.current(&path).as_deref() != Some(commit.as_str()) {
        git.checkout(&path, &repo, &commit)?;
    }
    ::knowledge::edit(&paths.knowledge_list, |github| {
        ::knowledge::set(github, &repo, &reference)
    })?;
    write_index(paths, &git)?;
    println!(
        "{repo}@{reference}  {}  {}  at {}",
        short(&commit),
        human(size(&path)),
        path.display()
    );
    Ok(())
}

/// `agent knowledge remove owner/repo`: its folder and its entry in the list, after a yes.
pub fn remove(paths: &Paths, repo: &str) -> Result<(), String> {
    let list = ::knowledge::load(&paths.knowledge_list)?;
    let github = github(paths);
    let path = folder(&github, repo);
    if !list.github.contains_key(repo) {
        return Err(format!(
            "{repo} isn't in the knowledge list; `agent knowledge list` shows it"
        ));
    }
    let question = format!(
        "Remove {repo} ({}) from the knowledge folder?",
        path.display()
    );
    match ask(&question)? {
        Some(true) => {}
        Some(false) => {
            println!("Nothing removed.");
            return Ok(());
        }
        None => return Err("nothing removed: run it in a terminal to confirm".into()),
    }
    let _lock = lock(paths)?;
    match fs::remove_dir_all(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("{}: {e}", path.display()));
        }
        _ => {}
    }
    // The owner's folder, once its last repository is gone.
    if let Some(owner) = path.parent() {
        let _ = fs::remove_dir(owner);
    }
    ::knowledge::edit(&paths.knowledge_list, |github| {
        ::knowledge::remove(github, repo)
    })?;
    write_index(paths, &Git::github(list.fetch))?;
    println!("Removed {repo}.");
    Ok(())
}

/// How many repositories are checked or fetched at once: each is a Git process waiting on GitHub.
const PARALLEL: usize = 8;

/// One repository's result: its index in the list, and a newer release to offer.
type Checked = (usize, Result<Option<Newer>, String>);

/// A release newer than a pinned tag: the newest, and how many there are.
struct Newer {
    tag: String,
    commit: String,
    count: usize,
}

/// The commit `reference` names now and, for a release tag, a newer release. One request for a
/// tag (its repository's tags), else the ref alone. Refs without digits are branches like `main`.
fn look_up(git: &Git, repo: &str, reference: &str) -> Result<(String, Option<Newer>), String> {
    if is_commit(reference) {
        return Ok((reference.to_lowercase(), None));
    }
    if !reference.contains(|c: char| c.is_ascii_digit()) {
        return Ok((git.resolve(repo, reference)?, None));
    }
    let tags = git.tags(repo)?;
    let Some((_, commit)) = tags.iter().find(|(name, _)| name == reference) else {
        return Ok((git.resolve(repo, reference)?, None));
    };
    let newer = newer_tags(reference, tags.iter().map(|(name, _)| name.as_str()));
    let newer = newer.first().and_then(|tag| {
        let (_, commit) = tags.iter().find(|(name, _)| name == tag)?;
        Some(Newer {
            tag: (*tag).to_owned(),
            commit: commit.clone(),
            count: newer.len(),
        })
    });
    Ok((commit.clone(), newer))
}

/// Checks out `commit` unless it's there already; what to print.
fn bring(
    git: &Git,
    github: &Path,
    repo: &str,
    reference: &str,
    commit: &str,
) -> Result<String, String> {
    let path = folder(github, repo);
    if git.current(&path).as_deref() == Some(commit) {
        return Ok(format!(
            "{repo}@{reference}  up to date ({})",
            short(commit)
        ));
    }
    refuse_old_clone(github, repo)?;
    git.checkout(&path, repo, commit)?;
    Ok(format!(
        "{repo}@{reference}  now {}  {}",
        short(commit),
        human(size(&path))
    ))
}

/// `agent knowledge update owner/repo | --all`: each repository to the commit its ref names
/// now, several at once. Branches move; tags and commits stay where they are, but a tag with a
/// newer release of the same form is offered, one question per repository. One failure doesn't
/// stop the rest.
pub fn update(paths: &Paths, only: Option<&str>) -> Result<(), String> {
    let list = ::knowledge::load(&paths.knowledge_list)?;
    let repos: Vec<(&String, &String)> = match only {
        Some(repo) => {
            let entry = list.github.get_key_value(repo).ok_or_else(|| {
                format!(
                    "{repo} isn't in the knowledge list; add it with `agent knowledge add {repo}`"
                )
            })?;
            vec![entry]
        }
        None => list.github.iter().collect(),
    };
    let git = Git::github(list.fetch);
    let github = github(paths);
    let _lock = lock(paths)?;
    // Each repository waits on GitHub: several at once, printed as they finish.
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Checked>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..PARALLEL.min(repos.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some((repo, reference)) = repos.get(index) else {
                        break;
                    };
                    let result = look_up(&git, repo, reference).and_then(|(commit, newer)| {
                        println!("{}", bring(&git, &github, repo, reference, &commit)?);
                        Ok(newer)
                    });
                    if let Err(e) = &result {
                        eprintln!("agent-run: {e}");
                    }
                    results.lock().unwrap().push((index, result));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(index, _)| *index);
    let mut failed = Vec::new();
    for (index, result) in results {
        let (repo, reference) = repos[index];
        let newer = match result {
            Ok(Some(newer)) => newer,
            Ok(None) => continue,
            Err(_) => {
                failed.push(repo.as_str());
                continue;
            }
        };
        let releases = if newer.count == 1 {
            "1 release".to_owned()
        } else {
            format!("{} releases", newer.count)
        };
        let question = format!(
            "{repo}@{reference}: newer {} ({releases}); update?",
            newer.tag
        );
        match ask(&question)? {
            Some(true) => {}
            Some(false) => continue,
            None => {
                println!(
                    "{repo}@{reference}  newer: {} ({releases}); `agent knowledge add {repo}@{}` updates it",
                    newer.tag, newer.tag
                );
                continue;
            }
        }
        let moved = bring(&git, &github, repo, &newer.tag, &newer.commit).and_then(|line| {
            ::knowledge::edit(&paths.knowledge_list, |list| {
                ::knowledge::set(list, repo, &newer.tag)
            })?;
            Ok(line)
        });
        match moved {
            Ok(line) => println!("{line}"),
            Err(e) => {
                eprintln!("agent-run: {e}");
                failed.push(repo.as_str());
            }
        }
    }
    write_index(paths, &git)?;
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("not updated: {}", failed.join(", ")))
    }
}
