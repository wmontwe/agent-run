# AGENTS.md

Guidance for agents working on this repository. User documentation is
[README.md](README.md) and [Configuration](docs/configuration.md). Component responsibilities,
trust boundaries and invariants are in [Architecture](docs/architecture.md).
Keep these consistent when behavior changes.

## Purpose

agent-run runs coding agents in rootless Podman containers on macOS, on the user's live
checkout. Threat model: **the agent in the container is untrusted**, and so is anything
it can write. agent-run enforces protections before the command runs.

## Layout

| Path | Role |
|---|---|
| `crates/policy` | Reads and validates `~/.config/agent-run/policy.toml` |
| `crates/workspace` | Inspects a checkout: rule folders, settings roots, the host's Gradle/Rust state, and the IntelliJ, Git config and engram checks |
| `crates/mountplan` | The mount plan, its Podman arguments and hash, and the verification of a gated container |
| `crates/gate` | The container entrypoint that holds the command until the mounts are verified (Linux, static) |
| `crates/podman` | Podman process execution, shared-service lifecycle and object names |
| `crates/pod` | A project pod's lifecycle, its names, the plan it started with and the record of its checkout |
| `crates/egress` | The egress proxy's configuration, and the denials in its log |
| `crates/approvals` | Approved destinations and GitHub repositories: what `allow` and `revoke` change, session approvals, policy edits; whether an agent reaches its known hosts and the policy `agent init` writes; the engram declaration `agent engram` writes |
| `crates/relay` | The GitHub relay's repository map |
| `crates/mirror` | The dependency mirror's configuration and allowlist |
| `crates/agents` | Each agent CLI's conventions: its command line with the session's MCP servers, its global instructions, its files, its known login and API hosts |
| `crates/sessions` | An agent session's container: host mounts, environment and Podman arguments; its memory peaks (`agent memory`) |
| `crates/builds` | The shared build containers: which one serves a project, when one starts anew, volumes, settings, Podman arguments |
| `crates/vision` | A session's display and browser in its build container, and its MCP entry |
| `crates/engram` | A project's engram service: its container, socket, the agent's read-only mounts, the save on the host |
| `crates/cleanup` | What `agent cleanup` removes: projects whose recorded checkout is gone, from what exists |
| `crates/knowledge` | The knowledge folder's GitHub repositories: one commit each, the Git steps on the host, the index for agents |
| `crates/buildrun` | `gradle-run`, `cargo-run`, `kotlin-run`, `mise-run`, the `browser-run` and `display-run` bridges, and their shared server in the build container: session tokens, the cold start (Linux, static) |
| `crates/agent` | The launcher: runs the steps in order and prints progress. `services.rs` wires the shared services |
| `bin/agent` | Builds and runs the launcher |
| `image/` | The agent image (`Containerfile`, built with the gate, `gradle-run`, `cargo-run`, `kotlin-run` and `mise-run`) |
| `build-image/` | The build image: JDKs, Rust/rustfmt/Clippy, mise, the gate, `gradle-run-server`, the init scripts, each session's display and browser (`agent-run-display`, `browser-mcp`) |
| `agents/<agent>/` | The agent CLI's pinned `package.json` and `package-lock.json` |
| `proxy/` | The Squid, GitHub relay (`github-relay/`) and mirror (`mirror/`) images |
| `docs/` | Architecture, threat model and security guarantees |
| `.github/` | Dependabot's configuration and CI |

## Conventions

- One crate per problem, with one job and a narrow interface. The launcher only
  orchestrates and holds no problem-specific logic.
- Solved problems (system calls, signals, randomness, password hashing, parsing) use
  established, maintained crates, not code of our own; never write cryptography. The gate
  stays dependency-free. No async runtime, and the `podman` CLI rather than an API client.
- Errors are messages for the user: name the path, key or value and what to do.
- Paths compare as canonical paths, never by name. Paths Podman's arguments can't carry
  safely (`,`, `:`, tabs, newlines) are refused, not escaped.
- Mounts protect folders only: on a case-insensitive checkout, a mount over a single file
  is bypassed through another spelling.
- Write files the VM shares in place. A file renamed over another shows as missing in
  containers for seconds.
- Shared code is extracted, not copied: a new service is its crate plus one entry in
  `crates/agent/src/services.rs`. Podman object names come from the namespace.
- Short comments that explain why.
- Formatted with `cargo fmt --all` (rustfmt's defaults) before every change is done.

## Testing

```sh
cargo test                                  # unit tests, no Podman
cargo test -p podman -p mountplan -p pod -p egress -p relay -p mirror -p vision -p builds -p engram -p agent -- --ignored   # local release gate (fixtures required below)
cargo clippy --all-targets
cargo fmt --all --check                     # code is formatted with rustfmt's defaults
```

The launcher's and workspace's tests use macOS APIs: run them on macOS. Linux runs only the
portable crates (such as `buildrun`) and is not the release gate.

CI (`.github/workflows/build.yml`) runs formatting, clippy and the unit tests on macOS, checks
the oldest supported Rust (`rust-version`), and builds every image on arm64 Linux. Image
smoke tests exercise the gate hold/release protocol, agent CLI startup, Java majors,
offline Rust compile/test/fmt/Clippy, Playwright/Chromium rendering and infrastructure runtime binaries.

### Local release gate

Before accepting a release or dependency update, run the ignored Podman suites above on
macOS Apple Silicon with rootless krunkit/libkrun. Use disposable checkouts, scratch state
and isolated namespaces, never personal credentials or the real agent-run folders
(`~/.config`, `~/.local/share`, `~/.local/state`, `~/.cache`). Explicitly
set `AGENT_RUN_TEST_ENGRAM_CORE` to a disposable engram-core with its CLI and MCP jars built and
an executable `bin/engram`, and
`AGENT_RUN_TEST_KOTLIN_WRAPPER_FROM` to a Kotlin Toolchain `kotlin` wrapper pinning 0.14.0 or
newer, before running. Use these explicit paths instead of the engram tests' personal-directory defaults.

Record the tested revision, OS/Podman/provider, exact commands and results. Include mount
and case-alias protection, authenticated egress/revocation, lifecycle/rollback, multi-project
service recovery, builds, licenses and resource limits. Record missing fixtures and skipped
suites as verification gaps.

### Test setup

- A crate's own behavior is tested in the crate (`crates/<crate>/tests`). `crates/agent/tests`
  holds only what needs a whole session: the protections, the commands, and how the crates
  work together.
- Podman tests are `#[ignore]` and need the Podman machine. They use
  `localhost/agent-run-gate` (`podman build -t localhost/agent-run-gate -f
  crates/gate/Containerfile --ignorefile crates/gate/Containerfile.ignore .`), an agent
  image (`AGENT_RUN_TEST_IMAGE`, default `localhost/agent-run-claude`), and for egress the
  internet. The relay's test needs `localhost/agent-run-github-relay` (`podman build -t
  localhost/agent-run-github-relay proxy/github-relay`), the mirror's
  `localhost/agent-run-mirror` (`proxy/mirror`). The agent's suites start real sessions with
  `tests/common` (a scratch home and namespace, removed afterwards) and build the images if
  they're missing. `builds` copies the Gradle wrapper in `crates/agent/tests/fixtures` (run it with
  `--test-threads=1`: its tests share a namespace), `kotlin` needs `AGENT_RUN_TEST_KOTLIN_WRAPPER_FROM`, a 0.14.0
  or newer `kotlin` wrapper to copy, and `agents` builds the Codex, Gemini and Pi images. The engram tests
  copy engram-core with its built jars. `rust` tests `cargo-run` with an offline disposable
  project and host-target sentinels; it needs no Gradle wrapper fixture. `mise` installs a locked
  tool through the mirror with `mise-run` (the internet).
  `cli` runs the public `agent` command, `rollback`
  injects failures after each start step (`AGENT_RUN_FAIL_AFTER`, in that test binary only)
  (`AGENT_RUN_TEST_ENGRAM_CORE`). `podman`, `vision` and `engram` use the build image.
- Check that a new test can fail: break the code, run it, restore the code.
- Try the launcher only on throwaway checkouts, with `AGENT_RUN_HOME` pointing at a scratch
  folder instead of the real XDG folders.

## Git hygiene

- Don't commit unless asked.
- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/):
  `<type>(<optional scope>): <summary>`, the scope usually a crate or area, e.g.
  `feat(engram): use engram's own commands for the service and mounts` or
  `fix(buildrun): refresh stale Kotlin JDK catalogs at startup`. Types: `feat`, `fix`, `docs`,
  `test`, `refactor`, `chore`, `build`, `ci`. A breaking change adds `!` after the type or scope.
- Never add generated files or test fixtures. The one exception is the Gradle build in
  `crates/agent/tests/fixtures/gradle-wrapper`, whose wrapper the `builds` tests use: update it
  with `gradle wrapper --gradle-version <version>` there, and `WRAPPER_JAR_SHA256` in
  `crates/agent/tests/builds.rs` to the SHA-256 Gradle publishes for the new jar.
