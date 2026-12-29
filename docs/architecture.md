# Architecture and security model

Maintainer reference for agent-run. Installation and daily use belong in the
[README](../README.md). Supported policy settings belong in
[Configuration](configuration.md). Keep those documents consistent with behavior.

## Components and ownership

agent-run uses rootless Podman on macOS Apple Silicon with the krunkit-backed `libkrun`
provider. The host launcher reads trusted configuration and orchestrates containers.
Agents edit the user's live checkout. Changes appear directly on the host.

```mermaid
flowchart LR
    subgraph host[macOS host]
        policy[Trusted policy]
        launcher[Launcher]
        checkout[Live checkout]
        saves[Engram host saves]
        policy --> launcher
    end

    subgraph vm[Rootless Podman VM]
        subgraph pod[Project pod: one per checkout]
            agents[Agent sessions]
            build[Shared build container<br/>Gradle, Rust, Kotlin Toolchain, displays, browsers]
            agents -->|gradle-run / cargo-run / kotlin-run over localhost| build
        end
        proxy[Egress proxy]
        relay[Read-only GitHub relay]
        mirror[Dependency mirror]
        engram[Separate engram service<br/>No network access]

        agents --> proxy
        build --> proxy
        agents --> relay
        build --> mirror
        agents -->|Project Unix socket| engram
    end

    launcher -.->|Start, verify mounts, release gate| agents
    launcher -.->|Start, verify mounts, release gate| build
    checkout -->|Filtered mounts| agents
    checkout -->|Filtered mounts| build
    engram -->|Save requests| saves
```

Arrows show selected data/control paths. The engram service uses a socket and request
storage to communicate with the host save process.

| Component | Responsibility |
|---|---|
| `policy` | Strict policy parsing, validated settings and project identity. |
| `workspace` | Checkout inspection, protected-folder discovery, IDE/Git/engram preconditions. |
| `mountplan` | Deterministic mount plan, identity/hash, Podman arguments and verification. |
| `gate` | Hold the command until verified mounts are released. Announce attachment readiness. |
| `podman` | Podman process execution, object namespace and shared-service lifecycle. |
| `pod` | Project identity, internal network, pod, volumes, stored plan and the record of its checkout. |
| `agents` | CLI-specific arguments, instructions, session MCP configuration and each CLI's known login/API hosts (suggestions, never grants). |
| `sessions` | Agent-container preparation and arguments, independent of CLI conventions; sessions' memory peaks. |
| `builds` / `buildrun` | Build-container state, typed Gradle/Cargo/Kotlin Toolchain backends and their shared request/queue/output protocol. |
| `vision` | Per-session display and browser in the build container. |
| `egress` / `approvals` | Proxy rules, denials, session grants and persistent approval edits (destinations and relay repositories), whether an agent reaches its known hosts, the policy `agent init` writes, and the user's engram package declaration. |
| `relay` / `mirror` | Restricted GitHub API access and dependency repository configuration. |
| `engram` | Separate context service, socket/mounts and requested host saves. |
| `cleanup` | Which projects `agent cleanup` removes, from the volumes, records, running pods and pending saves that exist. |
| `knowledge` | The knowledge folder's GitHub repositories: one commit each, fetched on the host with the user's Git configuration left out; the index agents read. |
| `agent` | Composition, progress, public commands and lifecycle ownership. |

Keep domain decisions in their owning modules. The launcher wires dependencies and
orders steps. It should not duplicate path classification, service policy or CLI logic.
Use explicit process/effect seams where failure tests need control.

## Trust model

**Untrusted:** agent CLIs, their subprocesses, build scripts, build containers, writable
homes/caches/outputs, and every file an agent can modify.

**Trusted:** the host launcher and installation, policy/state used for security decisions,
container images, and infrastructure configuration. Proxy, relay, mirror and engram
request handlers are exposed attack surfaces: their inputs must be validated.

Never interpret agent-writable data as trusted host commands or configuration. An
explicit host-side save workflow is a separate boundary whose arguments, paths, commit
scope and Git environment require validation.

Git runs on the host for the knowledge folder's repositories only (`agent knowledge`): in
folders agent-run creates and containers mount read-only, with the user's Git configuration
left out, checked against the commit the ref in `knowledge.toml` resolved to. Their content reaches
agents as data, never as host commands.

The Podman VM and host are outside the containment model if already compromised.
Keep trusted installation/configuration/tooling outside writable workspaces.

## Workspace enforcement

- Bind-mount the canonical checkout at its host path. Policy specifies exact relative
  folder names, not glob rules.
- Read-only folders expose host contents without writes. Masks hide contents behind an
  empty, read-only tmpfs that can be listed (Podman's own mask can't be, which fails
  builds that walk the checkout); the tmpfs must not copy up what it covers. Private
  mounts replace host folders with project-owned container storage, without copying host
  contents.
- `workspace.committed-mask` opts selected explicit masks into a committed-only view.
  The launcher pins `HEAD`, reads regular blobs without checkout filters into fresh trusted
  host state outside the checkout, and replaces the mask with one read-only directory bind.
  Working-tree/index contents are never copied. Symlinks, submodules and unsafe paths are
  refused. Git metadata remains protected; committed contents are deliberately disclosed,
  not guaranteed secret-free. No single-file mounts or Git index flags implement this view.
  Plans retain the source path, inode and commit. The gate checks the translated source root,
  checkout-share filesystem/device, inode, directory readability and read-only mount option.
  A source whose shared-root identity cannot be established is refused, not guessed.
  Pods retain their original exports; later sessions prepare and discard temporary exports to
  compare their files with the pod's, and join with a warning when they differ: the view stays
  as of the pod's start until restart. Commits that leave a view's files alone go unnoticed.
  Multi-folder exports must resolve to the same commit. A repository without commits exports an
  empty view under Git's null object ID. Removal/rollback owns cleanup of these read-only
  host trees; stale recorded projects remove them through `pod::forget`. Existing sessions are
  not automatically refreshed when host Git changes. The host's local/index differences remain
  authoritative: the container deliberately sees a different, committed-only working view.
- Git metadata must be read-only independently of optional policy rules. Conflicting
  rules or physical/case aliases must not weaken that invariant.
- Protect existing supported real host-agent configuration folders, host Gradle state,
  and Rust `target` folders (including case aliases and nested targets).
  Build scripts and ordinary source remain writable.
- Discover Gradle state/settings using case-insensitive names on the supported filesystem
  while preserving actual paths. Pin mount-target parents so renaming an ancestor cannot
  move protected content back into the writable view.
- Reject unsafe mount-argument characters and symlink traversal in ordinary protected
  targets. Compare canonical identities, not textual path prefixes.
- On case-insensitive host filesystems, single-file mounts can be bypassed through another
  spelling. Do not rely on them to protect secrets. `local.properties` is accepted only
  for supported SDK/NDK path entries, and mounted read-only as a regular file: builds read
  it, and host tools run the SDK it names. A masked file is a device, which Gradle refuses
  as an input.

Both agent and build containers start behind the gate. Verify the actual mounted
filesystem against the plan before releasing any command. Checks include type-specific
source identity, bind inodes, mount roots/options, private-volume subpaths, required
masks and that each is empty, and unexpected checkout submounts. Plan generation must include every required
protection.

Store plans outside the checkout and bind their hashes to pod labels. Reused pods retain
their original plan. Workspace-rule changes require restart. Newly appearing rule folders
can remain unprotected until then and must be reported.

Host-tool checks are part of this boundary:

- Refuse automatic IntelliJ Gradle reload that could execute live agent edits on the host;
  on the user's yes at the terminal, turn it off in `.idea/workspace.xml`, changing nothing else.
- Refuse Git configuration/includes/hooks and detectable command references depending on
  writable checkout paths. Physical resolution must account for missing tails, symlinks,
  `..` and replaceable traversal components. Command analysis is best-effort.
- Validate engram's checkout entries: its three root entries (`AGENTS.override.md`, `CLAUDE.local.md`,
  `.mcp.json`) belong to the declared package and carry engram's immutable flag, and engram's old
  layout is gone. Links inside agent folders are protected by those folders' read-only mounts.
  agent-run does not install or activate engram or replace host project configuration.

## Containers and build state

Each checkout has one internal network and project pod with a shared `keep-id` user
namespace. Different checkouts use separate project identities and volumes. Build
containers are the machine's: `builds.containers` of them (default 1) serve every project,
which share their Gradle home, daemons and localhost, so builds of different projects can read
each other's files. Agents stay apart: an agent mounts only its own project's build state
and its build container's socket, and the server takes the project and display from the
session's token (kept on the host, registered in the container's tmpfs), never from the
request. A project stays in the container its running sessions use; a new one joins a free
slot, else the container serving the fewest projects, which starts anew with it between
builds. A container starts anew between builds when its image or settings changed or it's
older than a day; each start is a clean cold start (`gradle-run-server cold-start`): the
Gradle home's hook points and derived caches go, and downloaded artifacts must match the
SHA-1 their folder names. Its sessions' tokens, displays and browsers are registered again.

Agent/build containers use read-only roots, dropped capabilities, no-new-privileges,
PID limits and policy CPU/memory caps. Defaults are 2 CPUs/2 GiB per agent and
8 CPUs/16 GiB per build container. The VM's
allocation limits aggregate resources.

`gradle-run`, `cargo-run` and `kotlin-run` run inside an agent container and send cwd, arguments and supported
session metadata to the build server. The wire greeting selects an explicit backend;
`gradle-run 1` retains its existing meaning, `cargo-run 1` selects Cargo, and
`kotlin-run 1` selects the project-local Kotlin Toolchain wrapper. The server
validates canonical checkout/cwd (and Gradle's wrapper root), queues both tools under one
per-project limit, streams output and returns status. Clients cannot select an arbitrary
executable. General environment
forwarding and interactive build stdin are not requirements.

Redirect build outputs, project caches and Kotlin state into container-owned storage.
Keep safety-net submounts for writes occurring before redirection. Gradle home and Android
SDK use separate project volumes. The build user's home is a writable subpath of the
project's state volume, which agents don't mount: tools writing under `~` (including the
JVM's `user.home`, which ignores `HOME`) work. Agents read build results. Builds write them.
Host Gradle state must remain untouched.

Rust toolchains and rustup proxies are installed in the trusted image under `/opt/rustup`
and `/opt/cargo`. Runtime automatic toolchain installation is disabled; project selectors
must name an installed toolchain. Cargo's writable home and default target outputs use
project-owned `/build-state/rust` storage. No host Cargo home is mounted. Existing `target`
folders are masked without walking their contents, with their ancestors pinned. Explicit
output overrides and arbitrary build code can still write other writable checkout paths.
Cargo registry/Git dependencies use controlled egress, not the Maven mirror. Linux builds
do not replace macOS-specific verification.

Kotlin Toolchain requests discover an executable project-local wrapper within the canonical
checkout, rejecting escaping wrapper symlinks and missing nested project wrappers rather
than using a global installation, and wrappers older than 0.14.0. Plugin argv is forwarded
verbatim. Bootstrap/shared caches are namespaced under `/build-state/kotlin-toolchain`.
Kotlin project/module manifests trigger private `build` folders; the build container learns
the plan's private folders (`AGENT_RUN_PRIVATE`), and output stays in a project's private
`build`, at the path its tests and nested builds expect. A root without one (added after the
pod started) is redirected under `/build-state/kotlin-toolchain/projects`. Explicit folder rules are compared canonically to avoid conflicting
duplicate mounts. Kotlin Toolchain has no proxy support: each of its download addresses
(0.14.0 lets every one be replaced) points at the mirror remote of that upstream, found by
URL like Gradle's repositories; a missing remote is reported. JDKs too: agent-run publishes
Kotlin Toolchain's JDK list in a mirror repository of its own (`agent_run`), each JDK's address
rewritten to the remote for its vendor's host, at an address named after the remotes (Kotlin
Toolchain caches downloads by address; build containers keep the list they started with). When
a rewritten list is configured, build-server startup removes only compressed JDK-list downloads
and parsed JDK-list entries from shared and project state, so restarting picks up refreshed
catalog data without clearing other Kotlin caches. A trusted one-shot container from the build
image fetches and writes the list, not the project's build container. Kotlin Toolchain ignores
the list's checksums. The Kotlin CLI runs on the image's
Temurin 25; `JAVA_HOME` is Temurin 21, used without a download when it matches.
Kotlin/Native has no Linux arm64 compiler, so iOS targets don't build in the container. The
foreground protocol closes stdin and is not a Compose MCP transport.

`mise-run` runs the image's mise for a project's `mise.toml`, locked only (`MISE_LOCKED`):
versions, addresses and checksums come from `mise.lock`, and mise checks each download against
it. mise's HTTP client sends each request for a policy remote's URL to that remote on the mirror
(`MISE_URL_REPLACEMENTS`); anything else goes to the build proxy, which refuses hosts outside
the build allowlist. GitHub never joins that list. Plugin scripts and the commands they run
bypass mise's client and aren't redirected. mise's data, cache and state live in the build state.

Redirect build outputs, project caches and Kotlin state into container-owned storage.
Keep safety-net submounts for writes occurring before redirection. Gradle home and Android
SDK use separate project volumes. Agents read build results. Builds write them. Host
Gradle state must remain untouched.

Rust toolchains and rustup proxies are installed in the trusted image under `/opt/rustup`
and `/opt/cargo`. Runtime automatic toolchain installation is disabled; project selectors
must name an installed toolchain. Cargo's writable home and default target outputs use
project-owned `/build-state/rust` storage. No host Cargo home is mounted. Existing `target`
folders are masked without walking their contents, with their ancestors pinned. Explicit
output overrides and arbitrary build code can still write other writable checkout paths.
Cargo registry/Git dependencies use controlled egress, not the Maven mirror. Linux builds
do not replace macOS-specific verification.

Kotlin Toolchain requests discover an executable project-local wrapper within the canonical
checkout, rejecting escaping wrapper symlinks and missing nested project wrappers rather
than using a global installation. Plugin argv is forwarded verbatim. Bootstrap/shared
caches are namespaced under `/build-state/kotlin-toolchain`; output stays in a project's
private `build` folder (from its project/module manifests), or under
`/build-state/kotlin-toolchain/projects` when the root has none. Explicit folder rules are compared
canonically to avoid conflicting duplicate mounts. Image JVM selectors
and JVM-option variables are removed; Kotlin owns provisioning and JVM selection for
projects. The Kotlin CLI itself runs on the image's Temurin 25 (`KOTLIN_CLI_JAVA_HOME`),
chosen always, not as a fallback, so the launcher downloads no runtime. The wrapper fetches
the distribution from JetBrains' caching proxy (`KOTLIN_CLI_DOWNLOAD_ROOT`): the repository
itself redirects to a CDN host that changes, which an exact-host allowlist cannot follow. Its
upstream checksums and cold download/authentication paths still require real integration
acceptance. At build-server startup, a configured rewritten JDK catalog clears only its
compressed downloads and parsed list entries from shared, fallback and private build state;
agents' read-only state mount remains read-only. The foreground protocol closes stdin and is
not a Compose MCP transport.

Cancellation must remain observable during continuous output, installer-lock contention,
downloads and extraction. Own request processes/descendants, reap them and release queue
capacity within bounded time. Do not terminate unrelated shared daemon work.

Images provide tools and JDKs. Mirror wrapper
installations check published/configured checksums before marking completion. Refresh
host SDK licenses without modifying host files, including retries after failed copies.

Displays and browsers are allocated per session and live in its build container. A
session reaches only its own, through its token (`display-run`, `browser-run`); a browser
reaches the build container's localhost, other projects' servers included.

## Egress and services

Project networks are internal. The proxy is the controlled outbound route. Ordinary
allowlisted access uses HTTPS CONNECT. Explicit local-service exceptions deliberately
permit named host/port HTTP access.

- Shared grants are available to builds and agents. `builds.allow` and project build
  additions require a dedicated build proxy identity, never an unauthenticated subnet
  allow. Its credentials live in trusted host state and only the build container's
  environment; they are shared by the build containers and removed on shutdown. Reused
  containers must match the stored identity or require restart. Agents' own credentials
  and unauthenticated requests cannot use build-only hosts. Authenticated session grants combine
  identity and project subnet. One agent type's direct grants do not automatically become
  another agent type's grants.
- Agents in a project control build code and share localhost/state. Access available
  through shared services remains shared. Build-only grants restrict direct proxy access,
  not an agent's ability to delegate arbitrary build code or extract build credentials
  through that code.
- The supported build systems' dependency sources (Gradle and Android, Kotlin Toolchain and
  its JDKs, crates.io) are built in, build-only, so builds work without configuration; the
  policy adds to them or replaces one by name or upstream. They never reach agents directly.
- Each agent CLI's known login and API hosts are suggestions, never implicit grants. They
  reach the policy only after the user says yes, with what they grant shown: by naming the agent in
  `agent init`, or by answering the offer a start makes when there's no policy yet or the
  agent would reach nothing. Agent hosts go into that agent's own `[agents.<agent>]` table,
  never the shared list builds also get. The policy file remains the only persistent source
  of agents' access: without one, nothing starts.
- Refuse unapproved names before address resolution, block private/host destinations
  except explicit narrow exceptions, restrict ports/methods and deny by default.
- The GitHub relay fixes its upstream, restricts repository paths/methods and does not
  forward host credentials. Global repositories are served to every pod; a project's own
  only to clients in its pod network's subnets, the same identity the egress proxy uses.
  Any other source address gets the global list only.
- The dependency mirror serves configured remotes over HTTPS only, with agent-run's own
  certificate authority (created in trusted host state; its key is never mounted). Build
  containers mount its certificate; the build server writes a JVM trust store and a PEM
  bundle (public authorities plus agent-run's) before serving. Pods reach the mirror
  directly or through a proxy tunnel; the mirror refuses writes itself. Build repository
  mappings are captured when a build container starts; changed mappings start it anew
  between builds.

Authorization reconciliation must reload current trusted policy under the appropriate lock. Desired configuration and successfully applied state
are distinct. Failed application must remain retryable through the public command even
when desired persistent state already reflects the request.

Image replacement must preserve data and every required project-network attachment,
address and alias. Record restoration intent before destructive changes and retain it
until retries succeed. Handle stale active project-container images explicitly.

Revocation applies to fresh connections after successful application. Existing tunnels
can survive until closed. Permitted destinations can receive anything an agent can read.

## Engram host-save boundary

The host prepares engram and declares its existing project package in policy. The checkout's
links only suggest a package: a session start offers an undeclared one at the terminal, and
only the user's yes declares it (with the same checks as `agent engram`). The context
service is outside the project pod, with its own network namespace and no network access.
It mounts engram data. Agents reach it through a project-specific
Unix socket and receive narrow read-only instruction/skill mounts, including linked targets.

agent-run uses only engram's fixed commands (`engram-core/bin/engram`): the service serves
`engram mcp --package`, agents' read-only mounts are what `engram link-targets --package` prints
(each refused unless it exists inside the engram repository and Podman can carry it), and host
saves run `engram save --package`. A start probes the server once without input, so a server
engram can't run fails the start with engram's own message. The package's MCP configurations name
`engram-core/bin/engram mcp --package` for agents on the host; in agents' containers that path
holds a read-only command of agent-run's that reaches the session's engram service for that
package only and refuses engram's CLI, so the same configurations work in both.

Agents request context saves through engram tools. The host save workflow commits context
using host signing configuration. Workspace Git metadata stays read-only. Validate
external request paths and commit scope, use separate argv values rather than generated
shell commands, serialize project saves and retain failed requests for retry.

Verify request paths, commit scope and Git/signing behavior in the external engram
server/save implementation. Join save workers and wait for signing outside the global
startup lock. Save summaries are printed when the session ends.

## Lifecycle invariants

- Own resources from first acquisition, including pre-pod networks/helpers, through
  attachment and cleanup. Roll back partial failures without deleting reused/shared
  resources or intentionally persistent volumes.
- Serialize allocation and short destructive teardown. Keep stopped session reservations
  until output/status collection and cleanup finish.
- Use acquisition/generation identity, not reusable names alone, when old cleanup may run
  after forced shutdown or replacement. Previous owners must not delete new resources.
- Handle signals during startup, lock waits, subprocess/input waits, attachment and exit
  collection. Noncancellable operations belong only in bounded cleanup where necessary.
- Establish actual attachment readiness before command release. Separate readiness control
  from output. Afterward preserve command bytes verbatim, including control sequences.
- Preserve primary command status/errors while reporting cleanup failures separately.
- Project restart ends its sessions. Infrastructure shutdown protects active sessions unless
  explicitly forced, remains namespace-scoped and preserves persistent data.
- Persistent data is removed only by `agent cleanup` and `agent uninstall`, after the user
  confirms at a terminal. A project counts as gone only when its recorded checkout no longer
  exists (volumes name only its ID); projects without a record are removed only when named.
  Neither removes a project whose pod runs or whose engram saves aren't committed.

## Accepted limitations

- Live source, build scripts and tracked agent instructions can be edited. Users must
  review them, including ignored/new files, before running host tools.
- Newly appearing protected folders need pod restart. Single-file aliases and pre-existing
  hard links can expose content outside the intended folder mount view.
- Nested repositories can contain command-bearing Git configuration. Host tools must not
  automatically operate on agent-created repository roots.
- Sessions of one checkout share build state, localhost, displays and service exposure.
- Allowed destinations can receive sensitive data. Revocation does not close established
  tunnels.
- The agent's own API hosts are allowed destinations, and the proxy matches hosts, not paths.
  Claude Code's features that send work to Anthropic's services (artifacts, claude.ai
  connectors and projects, Remote Control, cloud scheduled tasks, push notifications,
  non-essential traffic) are therefore turned off in the Claude image's managed settings
  (`image/claude-managed-settings.json`, installed root-owned at
  `/etc/claude-code/managed-settings.json`, above user and project settings), not at the
  proxy. Settings and deny rules name features of the pinned version: review them when
  Claude Code is updated. Still open: whatever the agent reads reaches its API; `WebSearch`
  queries leave through Anthropic, not the proxy; a remote `Agent` and messages to existing
  cloud sessions have no setting to turn them off.
- Trusted installation/state must remain outside writable workspaces. Host/VM compromise
  and manually executing edited code are outside containment.

## Verification requirements

Run enabled tests, Clippy and formatting checks as documented in [AGENTS.md](../AGENTS.md).
Verify filesystem, namespace and Squid enforcement in integration tests.

- Test deterministic policy, classification, argv and mount-report decisions locally.
  Assert structured values, not joined command strings.
- Cover aliases, traversal, malformed input, partial acquisition, failed application/retry,
  blocked signing, signals, output-byte boundaries, cancellation under load and generation
  replacement. Prove new regression tests fail when the defect is reintroduced.
- Exercise public wrapper/CLI seams as well as library composition. Use self-contained
  fixtures, isolated Git child environments, bounded readiness/exit waits and explicit
  cleanup. Never run planted host payloads to demonstrate a guard failure.
- Use disposable rootless Podman namespaces/checkouts and scratch `AGENT_RUN_HOME` for
  integration tests. Check real mount aliases, fresh versus established connections,
  multi-project service recovery, resource quotas and actual cancellation.
- Use controlled listeners to prove filtering, authenticated ready tunnels to test
  revocation, and frozen external engram fixtures rather than personal defaults.
- Preserve existing credentials/settings/user MCP entries and verify effective session
  overrides without modifying host files.
- Record the tested environment, results, unrun boundaries and end-to-end startup timings.
