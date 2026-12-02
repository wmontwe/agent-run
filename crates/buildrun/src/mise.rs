//! mise's backend: the project's locked tools, downloaded only through the mirror. mise's own
//! HTTP client sends every request for a remote's URL to that remote on the mirror instead
//! (`MISE_URL_REPLACEMENTS`); anything else goes to the proxy, which refuses hosts the policy
//! doesn't name. Only locked installs: versions, URLs and checksums come from `mise.lock`, so
//! no release API is asked, and mise checks each download against the locked checksum.
//! Plugins' own commands (asdf scripts, `curl`) bypass mise's client and aren't redirected.

use std::path::Path;
use std::process::Command;

/// The image's mise.
pub const MISE: &str = "/usr/local/bin/mise";

/// mise's environment for a build in `workspace`: its data, cache and state in the build state,
/// the project's configuration trusted (the container is the sandbox), and every download
/// address on a remote's URL redirected to that remote on `mirror`.
pub fn configure(
    command: &mut Command,
    workspace: &Path,
    state: &Path,
    mirror: &str,
    remotes: &[(String, String)],
    ca: Option<&Path>,
) {
    let mise = state.join("mise");
    command
        .env("MISE_DATA_DIR", mise.join("data"))
        .env("MISE_CACHE_DIR", mise.join("cache"))
        .env("MISE_STATE_DIR", mise.join("state"))
        .env("MISE_TRUSTED_CONFIG_PATHS", workspace)
        .env("MISE_LOCKED", "1")
        .env("MISE_YES", "1")
        // The mirror fetches a large file whole before it answers.
        .env("MISE_HTTP_TIMEOUT", "10m")
        .env("MISE_URL_REPLACEMENTS", replacements(mirror, remotes));
    match ca {
        Some(ca) => command.env("MISE_EXTRA_CA_CERTS", ca),
        None => command.env_remove("MISE_EXTRA_CA_CERTS"),
    };
}

/// `{"<remote URL>/": "<mirror>/<id>/"}`: mise matches keys as text in the URL, so the slash
/// keeps `…/adoptium` from matching `…/adoptiumX`.
fn replacements(mirror: &str, remotes: &[(String, String)]) -> String {
    let mirror = mirror.trim_end_matches('/');
    let map: serde_json::Map<String, serde_json::Value> = remotes
        .iter()
        .map(|(id, url)| {
            (
                format!("{}/", url.trim_end_matches('/')),
                format!("{mirror}/{id}/").into(),
            )
        })
        .collect();
    serde_json::Value::Object(map).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::OsStr;

    #[test]
    fn every_remote_is_redirected_to_the_mirror_and_installs_are_locked() {
        let mut command = Command::new(MISE);
        let remotes = [
            (
                "adoptium".to_owned(),
                "https://github.com/adoptium".to_owned(),
            ),
            (
                "rg".to_owned(),
                "https://github.com/BurntSushi/ripgrep/releases/download/".to_owned(),
            ),
        ];
        configure(
            &mut command,
            Path::new("/checkout"),
            Path::new("/build-state"),
            "https://mirror:8443/",
            &remotes,
            Some(Path::new("/etc/agent-run/mirror-ca.crt")),
        );
        let env: BTreeMap<_, _> = command.get_envs().collect();
        let get = |key: &str| env[OsStr::new(key)].unwrap().to_str().unwrap();
        let map: serde_json::Value = serde_json::from_str(get("MISE_URL_REPLACEMENTS")).unwrap();
        assert_eq!(
            map,
            serde_json::json!({
                "https://github.com/adoptium/": "https://mirror:8443/adoptium/",
                "https://github.com/BurntSushi/ripgrep/releases/download/": "https://mirror:8443/rg/",
            })
        );
        assert_eq!(get("MISE_LOCKED"), "1");
        assert_eq!(get("MISE_TRUSTED_CONFIG_PATHS"), "/checkout");
        assert_eq!(get("MISE_DATA_DIR"), "/build-state/mise/data");
        assert_eq!(get("MISE_EXTRA_CA_CERTS"), "/etc/agent-run/mirror-ca.crt");
    }
}
