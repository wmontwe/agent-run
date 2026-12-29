# Configuration

agent-run reads `~/.config/agent-run/policy.toml` (`$XDG_CONFIG_HOME/agent-run`) on your Mac. Keep it outside the writable
workspace. Unknown keys and invalid values are errors. `agent policy show` displays the
effective grants for the current project.

Start with the [README quick start](../README.md#quick-start). The sections below extend
that policy. Avoid defining the same TOML table twice.

## Agent network access

Shared destinations are available to every agent and to builds:

```toml
[network.project]
allow = ["registry.npmjs.org"]
```

### Cloud providers

`agent init claude` (or `codex`, `gemini`) writes the agent's login and API hosts to its
own table, keeping your comments. A start that would reach nothing offers the same. For
any other provider, add its hosts to that agent's `allow` list and use its login or
credential settings inside the session. In Pi, use `/login` to sign in and `/model` to
choose a model.

Use shared grants sparingly. Agent-specific destinations belong in their own sections.
These are the hosts `agent init` writes, plus an example for Pi:

```toml
[agents.claude]
allow = ["api.anthropic.com", "claude.ai", "console.anthropic.com", "platform.claude.com"]

[agents.codex]
allow = ["api.openai.com", "auth.openai.com", "chatgpt.com"]

[agents.gemini]
allow = ["generativelanguage.googleapis.com", "accounts.google.com", "oauth2.googleapis.com", "cloudcode-pa.googleapis.com"]

[agents.pi]
allow = ["auth.openai.com", "chatgpt.com"]
```

Pi's required hosts depend on your chosen providers and login method.
Use `agent denied` to diagnose missing destinations.
Each agent gets the shared list plus its own grants, not another agent's list.

Entries are hostnames with optional ports, for example `example.org:8443`. Ordinary
access uses HTTPS. They are not URL paths. Access to an allowed host can include sending
data to that host.

### Pi with Codex

To use Codex models through Pi, keep the local endpoint and add the OpenAI login hosts
to the same Pi table:

```toml
[agents.pi]
local = ["host.containers.internal:11434"]
allow = ["auth.openai.com", "chatgpt.com"]
```

Start `agent pi`, use `/login` to sign in with your OpenAI/ChatGPT account, then use
`/model` to select a Codex model available to your account. Switch back to the local model
through `/model` whenever you want. Requests to Codex leave your Mac.

This runs Pi with an OpenAI model. To run the separate Codex CLI, use `agent codex` and
configure `[agents.codex]` instead.

### Local services

Explicitly allow local HTTP services per agent:

```toml
[agents.pi]
local = ["host.containers.internal:11434"]
```

This permits that agent to contact an LLM service on your Mac at the named port. Local
exceptions deliberately expose a host service to untrusted code. Enable only what you
need. Replace the Pi table above with this block.

### Pi packages

Pi's image includes the [`pi-loop-police`](https://www.npmjs.com/package/pi-loop-police) and
[`pi-subagents`](https://www.npmjs.com/package/pi-subagents) packages, pinned with Pi in
`agents/pi/package-lock.json`. Packages installed on your Mac are not used: Pi in agent-run
keeps its own settings in `~/.local/share/agent-run/pi/home`. Enable the included packages once, from
a shell in Pi's container:

```sh
agent pi bash
pi install /opt/agent/node_modules/pi-loop-police
pi install /opt/agent/node_modules/pi-subagents
```

This lists their paths in Pi's `~/.pi/agent/settings.json`, so every later session and each
subagent loads them without network access. `pi remove <path>` disables one again. A
package installed from npm or git inside the container needs `registry.npmjs.org` or
`github.com`, and its code runs with the agent's access.

## Other agents

Add the agent's network hosts with `agent init <agent>` (see
[Agent network access](#agent-network-access)), then run its command from the project root:

```sh
agent claude
agent codex
agent gemini
```

For Claude Code, enter `/login` inside the running Claude session and follow its
instructions. Use the agent's own login flow instead of starting a Bash shell to sign in.
For Codex and Gemini CLI, use their supported login or credential settings inside the
session. Browser callbacks to the container are unavailable.

Each agent keeps its own login and settings in `~/.local/share/agent-run/<agent>/home`. Host-exported
provider API keys are not forwarded into containers.

## Resources

Defaults can be written explicitly:

```toml
[agents]
memory = "1g"
cpus = 2

[builds]
memory = "16g"
cpus = 8
max-concurrent = 1
containers = 1
```

Agent limits apply per session. Build containers are the machine's, shared by every
project: `containers` is how many may run, and never more do; `memory`, `cpus` and
`max-concurrent` apply to each of them. Sessions' displays and browsers run in them too and
use that allocation. `max-concurrent` is the number of builds a build container runs at once,
across all the projects it serves; further builds wait and say so.

These are caps, not reservations. All containers still share the Podman machine's CPU
and memory limits. Multiple projects can exhaust the VM even when each respects its
container limit. Memory settings come from policy, not `AGENT_MEMORY`.

When a session ends, agent-run prints its peak memory use against its limit, and how much of
it was the agent's own: the rest is file cache, which the kernel frees when memory runs short.
It warns when the agent's own memory came close, or when the kernel stopped the agent for
reaching the limit. Each session is also recorded; `agent memory` summarizes them by agent
(median, 90th percentile, highest, the agent's own highest, out-of-memory stops), to pick a
limit that fits:

```sh
agent memory
```

For live use, `podman stats` shows every container's memory. Build containers aren't
recorded: their limit is meant for the largest builds.

A project can't size build containers: they serve every project, and `builds.memory` in a
`[projects."..."]` table is refused.

Resource changes affect newly created containers: the build containers take them when they
start again, between builds.

## Workspace folders

```toml
[workspace]
mask = [".signing", ".idea", ".venv", "target"]
read-only = [".git", "gradle/wrapper"]
private = ["kotlin-js-store"]
```

Paths are exact folders relative to the checkout root, not glob patterns:

| Rule | Container view |
|---|---|
| `mask` | Host contents are hidden: the folder is empty and read-only, unless opted into `committed-mask`. |
| `committed-mask` | An explicit subset of `mask`: only regular files from `HEAD` are exposed in a separate read-only directory. |
| `read-only` | Host contents are visible but cannot be changed. |
| `private` | Container-owned storage replaces the host folder. Host contents are not copied into it. |

### Committed files inside a mask

Masking a folder that contains tracked files makes Git in the container report those files as
deleted, even though they remain on the host. To preserve committed IDE settings without
exposing local-only metadata, opt in explicitly:

```toml
[workspace]
mask = [".idea"]
committed-mask = [".idea"]
```

Each `committed-mask` entry must appear in `mask` with the same spelling. Absent host
folders are skipped, just like ordinary masks; no host folders are created. Existing folders
must pass the normal protected-path and IntelliJ reload checks. The view shows the files
committed when the project's pod started (none, in a repository without commits yet): a session
started after `.idea` was committed anew joins with a warning, and `agent restart` refreshes the
view once no session runs. Files absent from `HEAD` are hidden, including staged additions;
local edits and staged changes are not copied. Container Git reflects this committed view, not
the host's actual local changes: use host Git to inspect or commit IDE settings. The view
removes false deletions when the index matches `HEAD`; it does not disguise real index
differences. Git filters and line-ending checkout conversions are not applied.

The launcher exports regular Git blobs into host state outside the checkout; symlinks,
submodules and unsafe names are refused. Both agent and build containers receive the same
read-only directory mount. File permissions alone are not the protection. A committed secret
is still visible, so only opt in for folders whose committed contents may be shared.

Views last for the pod's lifetime and are removed with it. New sessions are refused if `HEAD`
has changed; run `agent restart` to refresh. Existing sessions retain their old view until
restart. Startup currently prepares a temporary export even when reusing a pod, then discards
it after checking the revision. The state directory and checkout must be on the same Podman
file share so mount-source verification can establish their identity; otherwise verification
fails closed. Plain `mask` behavior is unchanged.

Private state is associated with the project and can survive sessions. Agents in the project share it. Everything else in the live checkout can be
edited unless automatically protected. Do not weaken Git metadata protection with
conflicting private/mask rules or case aliases.

Existing host Gradle state, Rust `target` folders, and supported real host-agent configuration folders receive
automatic protection. Paths used as protected mount targets must not traverse symlinks.
Engram's three root entries (`AGENTS.override.md`, `CLAUDE.local.md`, `.mcp.json`) are single files, which a
mount can't protect on a case-insensitive checkout; engram locks them, and agent-run checks the locks.

Workspace-rule changes require `agent restart`, which ends active sessions in the
project. A newly created matching folder may remain unprotected until restart even
when the rule itself has not changed.

## Build network access

Build-only destinations belong in the existing `[builds]` table, not the shared
`[network.project]` list:

```toml
[builds]
allow = ["packages.example.org"]
```

For additions used by just one checkout:

```toml
[projects."~/Projects/app".builds]
allow = ["packages.example.org"]
```

The two build lists merge; neither is added to agents' direct proxy grants. Shared
`network.project.allow` grants still apply to both agents and builds. If these hosts were
previously added there, remove those entries to make their access build-only. Temporary
`agent allow` approvals continue to apply to agent sessions, not builds.

The build container uses its own proxy credentials, stored only in trusted host state and
passed to that container. Dropping authentication does not grant build-only hosts, and
an agent's credentials cannot use them. Clients must honor the authenticated HTTP proxy;
Cargo/curl support this through their proxy environment variables. Java-specific clients
may need their own authentication configuration; Gradle dependency mirroring is unchanged.

This is not isolation from an agent's build code: agents can run arbitrary builds and
reach build-approved destinations indirectly, and project sessions share build services.
Use exact HTTPS hosts/ports; build grants do not authorize private/local services.

After updating the launcher, the build containers start anew between builds with the build
proxy identity. Later allowlist edits reconcile when a session starts;
already-open tunnels can survive revocation until they close. `agent policy show` displays
build-only grants separately and `agent denied` points build denials to `builds.allow`.

## Gradle dependencies

Gradle and Android builds work without configuration: the dependency mirror has these remotes
built in (`agent policy show` lists them):

| Remote | Upstream |
|---|---|
| `central` | `https://repo.maven.apache.org/maven2` |
| `google` | `https://dl.google.com/dl/android/maven2` |
| `gradle-plugins` | `https://plugins.gradle.org/m2` |
| `gradle-distributions` | `https://services.gradle.org/distributions` |
| `android-sdk` | `https://dl.google.com/android/repository` |

Add other repositories deliberately, in `[mirror.remotes]`:

```toml
[mirror.remotes]
company = "https://maven.example.com/releases"
```

A remote you write with a built-in remote's name or upstream replaces it. Gradle repository
routing uses these IDs/URLs. An unknown repository does not automatically gain access.
The Gradle-distribution remote supports wrapper downloads, and the Android remote
supports SDK package downloads.

Configure project dependencies here rather than granting their Maven hosts directly to
every agent. Host builds continue using their own configuration and caches.

## mise tools

`mise-run` runs mise in the build container for projects with a `mise.toml`. Agents are told
about it only when the checkout has a mise configuration when the session starts. Installs are
locked: versions, download addresses and checksums come from `mise.lock`, which must cover
Linux on arm64 (`mise lock --platform linux-arm64` on your Mac, committed with the project).
mise checks every download against the locked checksum.

Downloads come through the mirror: each request for a remote's URL goes to that remote on the
mirror. Add a remote for each tool's download host, for example:

```toml
[mirror.remotes]
adoptium = "https://github.com/adoptium"                              # Java (Temurin)
ripgrep = "https://github.com/BurntSushi/ripgrep/releases/download"   # one GitHub project's releases
```

Prefer a project's release folder over all of `github.com`. A tool without a remote fails to
download; `builds.allow` doesn't help, since GitHub stays closed to builds. Plugins that run
their own download commands (asdf scripts) aren't redirected and fail the same way.

## Rust dependencies

Cargo does not use the Maven/Gradle dependency mirror. Builds reach public crates without
configuration: `index.crates.io` and `static.crates.io` are built into the build-only list
(see [Build network access](#build-network-access)), which `builds.allow` adds to.

Other registries and Git dependencies need their own deliberate grants. The read-only
GitHub API relay is not a Git transport and cannot satisfy Cargo Git dependencies.
Host Cargo credentials/configuration are not imported. Project `.cargo/config.toml` is
untrusted build configuration and can still define aliases, registries, and build tools.

The build image installs a pinned Rust toolchain with rustfmt and Clippy using versioned
rustup bootstrap artifacts checked against their published SHA-256, followed by rustup's
verified toolchain installation. Downloads happen during the trusted image build, not
through a session's dependency mirror. Runtime toolchains are read-only under
`/opt/rustup`; automatic installation is disabled. To support another project-selected
version or component, explicitly install it when building the image, then restart the
project. `cargo-run` does not ignore project toolchain declarations or silently choose a
different version.

Cargo's writable cache and default target directories are isolated under `/build-state/rust`.
CLI/configuration overrides and arbitrary build scripts are not constrained to these
output paths; existing standard host `target` folders are hidden by the mount plan.
Nonstandard host output folders need explicit workspace protection. New folders may need
`agent restart` before receiving mount protection.

## Kotlin Toolchain dependencies

Kotlin Toolchain can't use the egress proxy, so `kotlin-run` points each of its downloads at
the dependency mirror (Kotlin Toolchain 0.14.0 or newer lets every download address be
replaced). The mirror needs a remote for each upstream the project uses. Besides Maven Central, Google's
repository and the Gradle distributions, these are built in:

| Remote | Upstream |
|---|---|
| `kotlin-toolchain` | `https://artifacts-caching-proxy.aws.intellij.net/packages.jetbrains.team/maven/p/amper/amper` |
| `jetbrains-download` | `https://download.jetbrains.com` (the JDK list) |
| `adoptium` | `https://github.com/adoptium` (Temurin JDKs) |
| `jbr` | `https://cache-redirector.jetbrains.com/intellij-jbr` (JetBrains Runtime, for Compose Hot Reload) |
| `google-downloads` | `https://dl.google.com` (the Android SDK) |

Web targets need these too:

```toml
[mirror.remotes]
nodejs = "https://nodejs.org/dist"
pnpm = "https://github.com/pnpm/pnpm/releases/download"

[builds]
allow = ["registry.npmjs.org"]  # pnpm's packages, through the proxy
```

Remote names are free: `kotlin-run` finds each by its upstream address and warns about any
it can't find. The Kotlin Toolchain repository comes through JetBrains' caching proxy: the
repository itself redirects large files to a CDN host that changes, which the mirror's
allowlist can't follow. The wrapper checks the distribution against its pinned checksum.

The mirror serves HTTPS with agent-run's own certificate authority (in agent-run's state;
build containers trust it): Kotlin Toolchain resolves from HTTPS repositories only. Builds
have a writable home in the project's build state, so tools that write under `~` (Android's
`~/.android`, Maven's `~/.m2`, pnpm's `~/.local`) work; agents don't see it.

Kotlin Toolchain provisions the JDK each module asks for (`jvm.jdk`), and Compose Hot Reload's
JetBrains Runtime, through the mirror. The mirror serves Kotlin Toolchain's JDK list (from the
`jetbrains-download` remote) with each JDK's address rewritten to the remote for its vendor's
host, so a JDK downloads once, into the mirror. Add a remote for each vendor your projects
use; a JDK from a vendor without one fails to download. Kotlin Toolchain doesn't check the
list's checksums. `JAVA_HOME` is the image's Temurin 21, used without a download when it
matches a module's criteria; the Kotlin CLI itself runs on Temurin 25.

`kotlin-run` forwards all CLI arguments, including project plugin commands through `do`.
The default output/cache locations and foreground-command limitations are described in
[the README](../README.md#kotlin-toolchain-builds). Compose MCP is not a stdio service
through this framed, stdin-closed build protocol.

## GitHub access

```toml
[network.github]
repos = ["owner/repository"]
```

The relay permits read-only GitHub API access to listed repositories and does not
forward host credentials. This is not authenticated private-repository access or
permission to push. Agents receive its address through `GITHUB_API_URL`.

List repositories every project uses here, and a project's own in its table; those are
served only to that project's pod (the relay tells pods apart by their network):

```toml
[projects."~/Projects/app".network.github]
repos = ["owner/tool-this-project-reads"]
```

`agent allow --github owner/repo` approves a repository for the project's pod until it's
removed; `--project` writes the project's list and `--global` the one above. `agent revoke
--github owner/repo [--global]` withdraws it. These apply live. Edits by hand apply when a
session next starts (or with any `agent allow`/`agent revoke`), also for sessions already
running.

## Knowledge repositories

GitHub repositories to keep in the knowledge folder, mounted read-only into every session at
`/knowledge/github/<owner>/<repo>`. They're listed in a file of their own,
`~/.config/agent-run/knowledge.toml`, not in the policy: they grant nothing, and a mistake
in the list stops only `agent knowledge`, never a session.

```toml
# knowledge.toml
fetch = "ssh"   # or "https", the default

[github]
"earendil-works/pi" = "v1.5.0"
"thunderbird/thunderbird-android" = "main"
```

The value is a tag, a branch or a full 40-character commit. Each folder holds that one commit
without history, so a repository costs the size of one version: agents read it with grep,
`git show HEAD:<path>` and `git ls-files`. agent-run writes `/knowledge/github/INDEX.md`
listing each repository with its ref and commit.

`agent knowledge add owner/repo[]` checks the commit out and then writes the entry (the
default branch without a ref), keeping the file's comments; `agent knowledge remove
owner/repo` asks, then removes the folder and the entry; `agent knowledge update owner/repo`
or `--all` moves branches to their latest commit, while tags and commits stay put. For a release
tag (`v1.5.0`, `rust-v0.169.0`) it offers the newest release of the same form, skipping
pre-releases unless the pin is one: yes checks it out and changes the entry; without a terminal
it only names it. Repositories are updated several at once. `agent
knowledge` lists them with their commit and size, and names folders the file doesn't list.
An entry written by hand is checked out by the next `agent knowledge update`.

Git runs on your Mac for this, only in these folders and without your Git configuration. With
`fetch = "https"` it reaches public repositories without credentials. With `fetch = "ssh"` it
uses `git@github.com:` and your SSH setup (keys, ssh-agent or keychain, `known_hosts`), so your
private repositories work too; it never prompts, so a key needing a passphrase must be in the
agent or keychain, and `ssh -T git@github.com` must work. A clone from before, at
`knowledge/github/<name>`, is left alone: remove it by hand.

## Project-specific grants

Project tables use checkout paths. `~/` expands to your home directory:

```toml
[projects."~/Projects/app"]
network.project.allow = ["downloads.example.org"]
network.github.repos = ["owner/repository"]

[projects."~/Projects/app".agents.pi]
allow = ["provider.example.org"]
```

Shared project grants are available to all agents/builds in that checkout. Agent entries
add access only for that agent in the project. You can also create agent/project grants
with `agent allow HOST --project --agent NAME` from the checkout.

## Engram

First install/configure engram for the project on the host and build its MCP server.
agent-run neither activates engram nor replaces your host configuration.

Declare the existing package path from the checkout:

```sh
cd ~/Projects/app
agent engram ~/engram/projects/app   # checks the package and its entries, then writes the policy
agent engram                         # shows the declared package, or the one CLAUDE.local.md leads to
agent engram --off                   # removes the declaration
```

`agent engram PACKAGE` refuses a package without engram-core's `bin/engram` (and a built CLI,
which lists what the package's links resolve to), and a checkout whose engram entries are
missing, unlocked, another package's or still in engram's old layout. It writes the same entry you
can write by hand, keeping the policy's comments and layout:

```toml
[projects."~/Projects/app"]
engram = "~/engram/projects/app"
```

The path is the project's engram package, not the checkout or `engram-core`. agent-run
never takes it from the checkout by itself: the package decides what containers mount and
which save script runs on your Mac. A change applies to the next session; when the project's
pod runs, `agent engram` tells you to run `agent restart` first.

When a session starts in a checkout whose `CLAUDE.local.md` links into a package that isn't
declared, `agent <agent>` shows the package's path and asks whether to use it. Yes declares
it, with the same checks as `agent engram PACKAGE`, and the start continues with engram; no
starts without it and asks again next time. Without a terminal, it prints the `agent engram`
command and starts without engram.

`engram sync` on the Mac adds the checkout's entries: a generated `AGENTS.override.md` (read by
Codex and Pi), a `CLAUDE.local.md` link (read by Claude Code; Gemini is told to read them), the
package's MCP configurations and skills, each only where the project has nothing of its own. The
three root entries must be locked; links inside agent folders don't need to be, since those folders
are read-only in containers. Memory is reached only through the engram tools.
Agents receive instructions and skills read-only and make context changes through the
engram tools. Save requests run engram's host-side save workflow with your signing
configuration. Ensure its signing/pinentry setup works on the Mac before using it.

## Applying changes

| Change | Action |
|---|---|
| Temporary or persistent destination approval | Use `agent allow`/`agent revoke`. Successful application needs no session restart. |
| Manually edited network/relay settings | Reconcile by starting a session. Use launcher errors to detect failed application. Do not assume file edits are applied immediately. |
| Mirror remote mappings | Start a new session: the build containers take them when they start anew between builds. `agent restart --builds` applies them now. |
| Workspace protection rules or newly appeared protected folders | `agent restart` before starting the next session. |
| `[builds]` settings or a newer build image | As for mirror remote mappings. |
| Agent resource limits | Start a new session. Existing containers retain their limits. |

`agent restart` ends all sessions in the current project. `agent restart --builds` keeps
sessions running. `agent shutdown` stops idle
infrastructure. `agent shutdown --force` explicitly ends active sessions too. Persistent
homes and cache volumes remain.
