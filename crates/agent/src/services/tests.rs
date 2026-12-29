use super::*;

#[test]
fn the_build_container_keeps_one_identity_until_shutdown() {
    let unique = egress::Identity::new("test").unwrap();
    let base = std::env::temp_dir().join(format!("agent-run-{}", unique.user));
    let paths = Paths::new(&base, "pi");
    let first = Services::build_identity(&paths).unwrap();
    let reused = Services::build_identity(&paths).unwrap();
    assert_eq!(first.user, reused.user);
    assert!(
        !paths.agent_home.exists(),
        "credentials must stay outside agent mounts"
    );
    Services::forget_all(&paths);
    assert!(!paths.state.join("build-proxies").exists());
    let replacement = Services::build_identity(&paths).unwrap();
    assert_ne!(
        first.user, replacement.user,
        "a container started after shutdown must not inherit old credentials"
    );
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn an_unreadable_build_identity_only_costs_builds_their_hosts() {
    let unique = egress::Identity::new("test").unwrap();
    let base = std::env::temp_dir().join(format!("agent-run-{}", unique.user));
    let paths = Paths::new(&base, "pi");
    let good = Services::build_identity(&paths).unwrap();
    let path = build_credentials(&paths);
    assert_eq!(rules_build_identity(&path).unwrap().user, good.user);
    // An identity from an older agent-run (an MD5-crypt line): the rules go on without it.
    std::fs::write(
        &path,
        format!(
            "{}\n{}\n{}:$1$abcdefgh$G//4keteveJp0qb8z2DxG/\n",
            good.user, good.url, good.user
        ),
    )
    .unwrap();
    assert!(egress::Identity::load(&path, "build").is_err());
    assert!(rules_build_identity(&path).is_none());
    std::fs::remove_dir_all(base).unwrap();
}
