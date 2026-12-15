//! The Git steps against a local repository (Git must be installed; no network).

use knowledge::Git;
use std::fs;
use std::path::Path;
use std::process::Command;

fn git(folder: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[test]
fn checks_out_one_commit_and_swaps_versions() {
    let base = std::env::temp_dir().join(format!("knowledge-git-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let work = base.join("work");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    fs::write(work.join("file"), "first\n").unwrap();
    git(&work, &["add", "file"]);
    git(&work, &["commit", "-q", "-m", "first"]);
    git(&work, &["tag", "-a", "v1", "-m", "v1"]);
    let first = git(&work, &["rev-parse", "HEAD"]);
    fs::write(work.join("file"), "second\n").unwrap();
    git(&work, &["commit", "-q", "-am", "second"]);
    let second = git(&work, &["rev-parse", "HEAD"]);
    fs::create_dir_all(base.join("remote/owner")).unwrap();
    git(
        &base,
        &["clone", "-q", "--bare", "work", "remote/owner/repo.git"],
    );

    let remote = Git::new(&format!("file://{}/", base.join("remote").display()));
    assert_eq!(remote.default_branch("owner/repo").unwrap(), "main");
    assert_eq!(remote.resolve("owner/repo", "v1").unwrap(), first);
    assert_eq!(
        remote.tags("owner/repo").unwrap(),
        [("v1".to_owned(), first.clone())]
    );
    assert_eq!(remote.resolve("owner/repo", "main").unwrap(), second);
    assert!(
        remote
            .resolve("owner/repo", "v9")
            .unwrap_err()
            .contains("no tag or branch")
    );

    let folder = base.join("knowledge/github/owner/repo");
    remote.checkout(&folder, "owner/repo", &first).unwrap();
    assert_eq!(fs::read_to_string(folder.join("file")).unwrap(), "first\n");
    assert_eq!(remote.current(&folder).as_deref(), Some(first.as_str()));
    assert_eq!(
        git(&folder, &["rev-list", "--count", "HEAD"]),
        "1",
        "no history"
    );

    remote.checkout(&folder, "owner/repo", &second).unwrap();
    assert_eq!(fs::read_to_string(folder.join("file")).unwrap(), "second\n");

    // A commit the remote doesn't have: the old version stays, and nothing is left beside it.
    assert!(
        remote
            .checkout(&folder, "owner/repo", &"0".repeat(40))
            .is_err()
    );
    assert_eq!(remote.current(&folder).as_deref(), Some(second.as_str()));
    let names: Vec<_> = fs::read_dir(folder.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["repo"]);
    assert!(knowledge::size(&folder) > 0);
    let _ = fs::remove_dir_all(&base);
}

/// The documented `knowledge.toml` examples must stay valid.
#[test]
fn documented_examples_are_valid() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut examples = 0;
    for name in ["README.md", "docs/configuration.md"] {
        let text = fs::read_to_string(repository.join(name)).unwrap();
        for section in text.split("```toml\n").skip(1) {
            let sample = section.split_once("```").expect("closed TOML example").0;
            if sample.starts_with("# knowledge.toml") {
                let path = std::env::temp_dir().join(format!(
                    "knowledge-doc-{}-{examples}.toml",
                    std::process::id()
                ));
                fs::write(&path, sample).unwrap();
                knowledge::load(&path)
                    .unwrap_or_else(|e| panic!("invalid knowledge.toml example in {name}: {e}"));
                let _ = fs::remove_file(&path);
                examples += 1;
            }
        }
    }
    assert!(examples >= 1, "expected a knowledge.toml example");
}
