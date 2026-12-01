//! The dependency mirror: Reposilite with one repository per
//! remote in the policy's `mirror.remotes`, storing what it fetches. Builds reach Maven
//! repositories, Gradle distributions and the Android SDK only through it. It downloads
//! through the egress proxy from its own network, with its own allowlist; no tokens exist
//! and the web interface is off, so clients can only read.
//!
//! It also serves Kotlin Toolchain's JDK list, rewritten so that each JDK downloads from the
//! remote that serves its vendor's host (see [`Mirror::publish_jdk_list`]): Kotlin Toolchain
//! then provisions any JDK a module asks for through the mirror.

mod tls;

pub use tls::{ServerCert, Tls};

use podman::{Namespace, Object, OnChange, Podman, PodmanError, Service};
use std::collections::BTreeMap;
use std::path::Path;

/// The name pods reach the mirror by.
pub const ALIAS: &str = "mirror";
/// HTTPS, with agent-run's own authority (see [`Tls`]): Kotlin Toolchain resolves from HTTPS
/// repositories only.
pub const PORT: u16 = 8443;
pub const URL: &str = "https://mirror:8443";

/// A repository of agent-run's own: no remote, only what agent-run writes into it. Remote ids
/// can't contain `_`, so it never collides with one.
const OWN: &str = "agent_run";
/// Where Kotlin Toolchain's JDK list comes from, and its path below that address.
const JDK_LIST_UPSTREAM: &str = "https://download.jetbrains.com";
const JDK_LIST_PATH: &str = "jdk/feed/v1/jdks.json.xz";

/// Hosts a remote redirects to, which the mirror needs as well.
fn redirects(host: &str) -> &'static [&'static str] {
    match host {
        // Maven Central serves large files from its own mirror host.
        "repo.maven.apache.org" | "repo1.maven.org" => &["gcp.mirrors.maven.org"],
        // Kotlin Toolchain's JDK list, and GitHub release downloads (pnpm).
        "download.jetbrains.com" => &["download-cdn.jetbrains.com"],
        "github.com" => &[
            "objects.githubusercontent.com",
            "release-assets.githubusercontent.com",
        ],
        "plugins.gradle.org" => &["plugins-artifacts.gradle.org"],
        // The JetBrains Runtime (Compose Hot Reload), from CloudFront.
        "cache-redirector.jetbrains.com" => &["d2xrhe97vsfxuc.cloudfront.net"],
        "services.gradle.org" => &[
            "downloads.gradle.org",
            "github.com",
            "objects.githubusercontent.com",
            "release-assets.githubusercontent.com",
        ],
        _ => &[],
    }
}

fn host(url: &str) -> &str {
    let rest = url.strip_prefix("https://").unwrap_or(url);
    rest.split('/').next().unwrap_or(rest)
}

/// The hosts the mirror may reach: each remote's, and where they redirect.
pub fn hosts(remotes: &BTreeMap<String, String>) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for url in remotes.values() {
        let host = host(url);
        for h in std::iter::once(host).chain(redirects(host).iter().copied()) {
            if !hosts.iter().any(|known| known == h) {
                hosts.push(h.to_owned());
            }
        }
    }
    hosts.sort();
    hosts
}

/// What Reposilite may store from a remote: distributions and the SDK need few types.
fn extensions(url: &str) -> &'static [&'static str] {
    if url.starts_with("https://services.gradle.org/") {
        &[".zip", ".sha256"]
    } else if url.starts_with("https://dl.google.com/android/repository") {
        &[".xml", ".zip"]
    } else {
        &[
            ".jar", ".war", ".aar", ".pom", ".xml", ".module", ".md5", ".sha1", ".sha256",
            ".sha512", ".asc", ".klib", ".zip", ".tar.gz", ".tgz", ".tar.xz", ".xz", ".txt",
            ".json",
        ]
    }
}

fn json(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Reposilite's shared configuration: a stored, read-only proxy repository per remote,
/// downloading through `proxy` (`host:port`).
pub fn shared_config(remotes: &BTreeMap<String, String>, proxy: &str) -> String {
    let repositories: Vec<String> = remotes
        .iter()
        .map(|(id, url)| {
            let extensions: Vec<String> = extensions(url).iter().map(|e| json(e)).collect();
            let timeout = if extensions.len() > 2 { 60 } else { 300 };
            format!(
                r#"      {{
        "id": {id},
        "visibility": "PUBLIC",
        "redeployment": false,
        "storageProvider": {{ "type": "fs", "quota": "100%", "mount": "", "filePermissions": "600" }},
        "proxied": [
          {{
            "reference": {url},
            "store": true,
            "allowedExtensions": [{extensions}],
            "connectTimeout": 10,
            "readTimeout": {timeout},
            "httpProxy": {proxy}
          }}
        ]
      }}"#,
                id = json(id),
                url = json(url),
                extensions = extensions.join(", "),
                proxy = json(&format!("HTTP {proxy}")),
            )
        })
        .collect();
    let own = format!(
        r#"      {{
        "id": {id},
        "visibility": "PUBLIC",
        "redeployment": false,
        "storageProvider": {{ "type": "fs", "quota": "100%", "mount": "", "filePermissions": "600" }},
        "proxied": []
      }}"#,
        id = json(OWN)
    );
    let repositories = repositories
        .into_iter()
        .chain(std::iter::once(own))
        .collect::<Vec<_>>();
    format!(
        "{{\n  \"maven\": {{\n    \"repositories\": [\n{}\n    ]\n  }}\n}}\n",
        repositories.join(",\n")
    )
}

/// Where Kotlin Toolchain gets its JDK list (`KOTLIN_TOOLCHAIN_JETBRAINS_DOWNLOAD_URL`): the
/// rewritten one, when a remote serves the original.
pub fn jdk_list_url(remotes: &BTreeMap<String, String>) -> Option<String> {
    upstream_remote(remotes).map(|_| format!("{URL}/{}", jdk_list_folder(remotes)))
}

/// The list's folder in agent-run's repository, named after the remotes it was rewritten for:
/// Kotlin Toolchain caches what it downloaded by address, so a list for other remotes needs
/// another address. Earlier lists stay, for build containers started with them.
fn jdk_list_folder(remotes: &BTreeMap<String, String>) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for (id, url) in remotes {
        hash.update(format!("{id}={url}\n"));
    }
    let digest: String = hash
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{OWN}/{digest}")
}

fn upstream_remote(remotes: &BTreeMap<String, String>) -> Option<&str> {
    remotes
        .iter()
        .find(|(_, url)| url.as_str() == JDK_LIST_UPSTREAM)
        .map(|(id, _)| id.as_str())
}

/// The JDK list with each package's address on a remote's URL replaced by that remote on the
/// mirror (the longest matching remote). Others stay: Kotlin Toolchain can't reach them, and
/// says so when a module needs one.
pub fn rewrite_jdk_list(list: &str, remotes: &BTreeMap<String, String>) -> Result<String, String> {
    let mut doc: serde_json::Value =
        serde_json::from_str(list).map_err(|e| format!("the JDK list isn't JSON: {e}"))?;
    let jdks = doc
        .get_mut("jdks")
        .and_then(|j| j.as_array_mut())
        .ok_or("the JDK list has no `jdks`")?;
    for jdk in jdks {
        let Some(packages) = jdk.get_mut("packages").and_then(|p| p.as_array_mut()) else {
            continue;
        };
        for package in packages {
            let Some(url) = package.get_mut("url") else {
                continue;
            };
            let Some(old) = url.as_str() else { continue };
            let remote = remotes
                .iter()
                .filter(|(_, base)| old.starts_with(&format!("{base}/")))
                .max_by_key(|(_, base)| base.len());
            if let Some((id, base)) = remote {
                *url = format!("{URL}/{id}{}", &old[base.len()..]).into();
            }
        }
    }
    Ok(doc.to_string())
}

/// Reposilite's local configuration: no web interface; no tokens exist.
pub const LOCAL_CONFIG: &str = "# Generated by agent-run; changes are overwritten.
hostname: 0.0.0.0
port: 8080
database: sqlite reposilite.db
sslEnabled: true
sslPort: 8443
keyPath: /app/config/cert.pem /app/config/key.pem
keyPassword: \"\"
enforceSsl: true
webThreadPool: 12
ioThreadPool: 4
databaseThreadPool: 1
compressionStrategy: none
idleTimeout: 30000
bypassExternalCache: true
cachedLogSize: 64
defaultFrontend: false
basePath: /
debugEnabled: false
";

/// The mirror as a shared service, on its own internal network: its way out is the proxy.
pub fn service<'a>(podman: &'a Podman, namespace: &Namespace, state_dir: &Path) -> Service<'a> {
    Service {
        podman,
        container: namespace.name("mirror"),
        network: namespace.name("mirror"),
        internal: true,
        alias: ALIAS,
        config_dir: state_dir.join("mirror"),
        label: namespace.label(),
    }
}

pub struct Mirror<'a> {
    pub service: Service<'a>,
    /// What it stored; kept, so dependencies download once.
    pub volume: String,
    pub image: &'a str,
    /// Its certificate authority, in host state.
    pub tls: Tls,
}

impl Mirror<'_> {
    /// Writes the configuration and makes sure the mirror runs with it, downloading through
    /// the proxy at `proxy` (`ip:port` on the mirror's network). Not by name: the mirror is on
    /// the pods' networks too, where `proxy` is the pods' address, and the proxy would apply a
    /// pod's allowlist. Reposilite reads its configuration at start, so a change restarts it.
    pub fn ensure(
        &self,
        remotes: &BTreeMap<String, String>,
        proxy: &str,
    ) -> Result<(), PodmanError> {
        let cert = self.tls.ensure(ALIAS).map_err(|message| PodmanError {
            command: "mirror certificate".into(),
            message,
        })?;
        let changed = self.service.write_config(&[
            ("configuration.cdn", LOCAL_CONFIG.to_owned()),
            ("configuration.shared.json", shared_config(remotes, proxy)),
            ("cert.pem", cert.cert),
            ("key.pem", cert.key),
        ])?;
        if !self.service.podman.exists(Object::Volume, &self.volume)? {
            self.service.podman.run(&[
                "volume",
                "create",
                "--label",
                &self.service.label,
                &self.volume,
            ])?;
        }
        let options: Vec<String> = [
            "--user", "977:977", "--memory", "1g", "--pids-limit", "256",
            "-v", &format!("{}:/app/config:ro,z", self.service.config_dir.display()),
            "-v", &format!("{}:/app/data:U,z", self.volume),
            "--tmpfs", "/var/log/reposilite:mode=0777", "--tmpfs", "/tmp:mode=1777",
            "-e", "REPOSILITE_OPTS=--local-configuration=/app/config/configuration.cdn --shared-configuration=/app/config/configuration.shared.json",
        ]
        .map(String::from)
        .into();
        self.service
            .ensure(&options, self.image, &[], changed, OnChange::Restart)
    }

    /// Publishes the rewritten JDK list (see [`rewrite_jdk_list`]) in agent-run's repository,
    /// when a remote serves the original and the list for these remotes is missing (see
    /// [`jdk_list_url`]). `network` is a pod's, where the mirror has its name; `image` is the build
    /// image, which has curl and xz (the mirror's has neither). Nothing an agent runs takes part.
    pub fn publish_jdk_list(
        &self,
        remotes: &BTreeMap<String, String>,
        network: &str,
        image: &str,
    ) -> Result<(), PodmanError> {
        let Some(upstream) = upstream_remote(remotes) else {
            return Ok(());
        };
        let podman = self.service.podman;
        let target = format!(
            "/app/data/repositories/{}/{JDK_LIST_PATH}",
            jdk_list_folder(remotes)
        );
        if podman
            .run(&["exec", &self.service.container, "test", "-f", &target])
            .is_ok()
        {
            return Ok(());
        }
        let hardening = [
            "--read-only",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
        ];
        let ca = format!("{}:/ca.crt:ro,z", self.tls.ca_cert().display());
        let source = format!("{URL}/{upstream}/{JDK_LIST_PATH}");
        let mut fetch = vec!["run", "--rm", "--label", &self.service.label];
        fetch.extend(hardening);
        fetch.extend(["--network", network, "-v", &ca, "--entrypoint", "sh", image]);
        fetch.extend([
            "-c",
            "curl -fsS --retry 30 --retry-connrefused --retry-delay 1 --cacert /ca.crt \"$1\" | xz -dc",
            "sh",
            &source,
        ]);
        let list = podman.run(&fetch)?;
        let rewritten = rewrite_jdk_list(&list, remotes).map_err(|message| PodmanError {
            command: format!("JDK list from {source}"),
            message,
        })?;
        // In place: the VM's file share shows a renamed file as missing for seconds.
        let file = self.service.config_dir.with_file_name("mirror-jdks.json");
        std::fs::write(&file, rewritten).map_err(|e| PodmanError {
            command: "write".into(),
            message: format!("{}: {e}", file.display()),
        })?;
        let data = format!("{}:/app/data:z", self.volume);
        let input = format!("{}:/jdks.json:ro,z", file.display());
        // As the mirror's user; renamed into place, so the mirror never serves half a file.
        let mut write = vec!["run", "--rm", "--label", &self.service.label];
        write.extend(hardening);
        write.extend(["--network", "none", "--user", "977:977"]);
        write.extend(["-v", &data, "-v", &input, "--entrypoint", "sh", image]);
        write.extend([
            "-c",
            "mkdir -p \"${1%/*}\" && xz -c /jdks.json > \"$1.new\" && chmod 600 \"$1.new\" && mv \"$1.new\" \"$1\"",
            "sh",
            &target,
        ]);
        podman.run(&write).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remotes() -> BTreeMap<String, String> {
        [
            ("central", "https://repo.maven.apache.org/maven2"),
            ("gradle-plugins", "https://plugins.gradle.org/m2"),
            (
                "gradle-distributions",
                "https://services.gradle.org/distributions",
            ),
            ("android-sdk", "https://dl.google.com/android/repository"),
            ("google", "https://dl.google.com/dl/android/maven2"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
    }

    #[test]
    fn the_mirror_reaches_its_remotes_and_their_redirects_only() {
        assert_eq!(
            hosts(&remotes()),
            [
                "dl.google.com",
                "downloads.gradle.org",
                "gcp.mirrors.maven.org",
                "github.com",
                "objects.githubusercontent.com",
                "plugins-artifacts.gradle.org",
                "plugins.gradle.org",
                "release-assets.githubusercontent.com",
                "repo.maven.apache.org",
                "services.gradle.org",
            ]
        );
    }

    #[test]
    fn kotlin_toolchain_downloads_follow_their_redirects() {
        let remotes: BTreeMap<String, String> = [
            ("jetbrains-download", "https://download.jetbrains.com"),
            ("pnpm", "https://github.com/pnpm/pnpm/releases/download"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let hosts = hosts(&remotes);
        for host in [
            "download-cdn.jetbrains.com",
            "release-assets.githubusercontent.com",
        ] {
            assert!(hosts.iter().any(|h| h == host), "{host}: {hosts:?}");
        }
        // The distribution (.tgz) and the JDK list (.json.xz).
        let config = shared_config(&remotes, "proxy:3128");
        assert!(
            config.contains("\".tgz\"") && config.contains("\".xz\""),
            "{config}"
        );
    }

    #[test]
    fn jdks_download_from_the_remote_that_serves_their_host() {
        let remotes: BTreeMap<String, String> = [
            ("jetbrains-download", "https://download.jetbrains.com"),
            ("adoptium", "https://github.com/adoptium"),
            ("github", "https://github.com"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        // Another address for other remotes: Kotlin Toolchain caches lists by address.
        let url = jdk_list_url(&remotes).unwrap();
        assert!(url.starts_with("https://mirror:8443/agent_run/"), "{url}");
        assert_eq!(jdk_list_url(&remotes).unwrap(), url);
        let mut more = remotes.clone();
        more.insert(
            "jbr".into(),
            "https://cache-redirector.jetbrains.com/intellij-jbr".into(),
        );
        assert_ne!(jdk_list_url(&more).unwrap(), url);
        assert_eq!(jdk_list_url(&BTreeMap::new()), None);
        let list = r#"{"jdks": [{"vendor": "x", "packages": [
            {"url": "https://github.com/adoptium/temurin25-binaries/a.tar.gz", "sha256": "s"},
            {"url": "https://github.com/bell-sw/b.tar.gz"},
            {"url": "https://cdn.azul.com/zulu/c.tar.gz"},
            {"url": "https://github.com/adoptiumX/d.tar.gz"}]}]}"#;
        let out: serde_json::Value =
            serde_json::from_str(&rewrite_jdk_list(list, &remotes).unwrap()).unwrap();
        let urls: Vec<&str> = out["jdks"][0]["packages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["url"].as_str().unwrap())
            .collect();
        assert_eq!(
            urls,
            [
                // The longest remote wins; only whole path segments match.
                "https://mirror:8443/adoptium/temurin25-binaries/a.tar.gz",
                "https://mirror:8443/github/bell-sw/b.tar.gz",
                "https://cdn.azul.com/zulu/c.tar.gz",
                "https://mirror:8443/github/adoptiumX/d.tar.gz",
            ]
        );
        assert_eq!(out["jdks"][0]["packages"][0]["sha256"], "s");
        assert!(rewrite_jdk_list("[]", &remotes).is_err());
        assert!(rewrite_jdk_list("not json", &remotes).is_err());
    }

    #[test]
    fn the_jetbrains_runtime_follows_its_redirect() {
        let remotes: BTreeMap<String, String> = [(
            "jbr".to_owned(),
            "https://cache-redirector.jetbrains.com/intellij-jbr".to_owned(),
        )]
        .into();
        assert!(hosts(&remotes).contains(&"d2xrhe97vsfxuc.cloudfront.net".to_owned()));
    }

    #[test]
    fn one_stored_repository_per_remote() {
        let config = shared_config(&remotes(), "proxy:3128");
        // And agent-run's own, without a remote.
        assert_eq!(config.matches("\"id\": ").count(), 6);
        assert!(config.contains("\"id\": \"agent_run\""));
        assert!(config.contains("\"id\": \"android-sdk\""));
        assert!(config.contains("\"reference\": \"https://services.gradle.org/distributions\""));
        assert!(config.contains("\"allowedExtensions\": [\".zip\", \".sha256\"]"));
        assert!(config.contains("\"httpProxy\": \"HTTP proxy:3128\""));
        assert!(!config.contains(",\n    ]"), "no trailing comma");
        assert_eq!(json("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }
}
