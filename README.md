# agent-run

Run Claude Code, Codex, Gemini CLI or Pi on your Mac, while their tools run in rootless
Podman containers. Pi can also use a local model through Ollama, LM Studio, or another
compatible local server.
Agents edit your live checkout, while container mounts and network policy restrict their
access. Gradle and Rust builds run separately from your host's build state.

> [!NOTE]
> agent-run is built for personal use: one developer on macOS
> (Apple Silicon) with Podman, and the projects and tools I work with
> (Gradle, Android, engram). Defaults and allowlists reflect that setup. It
> comes without support or guarantees. Review it before relying on it, and
> adapt it to your own threat model.

Agents can still change source and build scripts. Review their changes before running
host tools. Containers do not make those changes safe to execute on your Mac.

## Requirements

- macOS on Apple Silicon.
- [Podman](https://podman.io/) and [krunkit](https://github.com/containers/krunkit),
  with a running rootless machine using the `libkrun` provider.
- Rust 1.89 or newer, including Cargo.
- A Git checkout to work on. Run agent-run from its root directory.

## Quick start

### 1. Prepare Podman

If you use Homebrew:

```sh
brew install podman slp/krunkit/krunkit
```

Select the krunkit-backed provider in this terminal and in your shell startup file
(such as `~/.zshrc`):

```sh
export CONTAINERS_MACHINE_PROVIDER=libkrun
```

For a new installation, create and start a machine:

```sh
podman machine init --provider libkrun
podman machine start
```

If a machine already exists, do not initialize another one. Check it with
`podman machine list`, and start it if stopped. Its `VM TYPE` must be `libkrun`.
A machine created with another provider does not become a libkrun machine by changing
the environment variable. Confirm rootless mode:

```sh
podman info --format '{{.Host.Security.Rootless}}'
```

The result must be `true`. Builds share the machine's CPU and memory allocation. Large
projects may need more memory than its initial allocation.

### 2. Add agent-run to your PATH

From this repository's root, run:

```sh
export PATH="$PWD/bin:$PATH"
```

To keep it across terminals, add an equivalent line with the repository's **absolute
path** to your shell startup file, such as `~/.zshrc`.

### 3. Start a session

Change to the root of the project you want the agent to edit, then run the agent of your
choice: `claude`, `codex`, `gemini` or `pi`.

```sh
agent claude
```

On the first start there's no policy yet. agent-run shows the one it would create and asks
before writing it to `~/.config/agent-run/policy.toml`:

- the agent's login and API hosts, in its own `[agents.claude]` table, for every project
- the workspace rules: `.signing`, `.idea`, `.venv` and `target` masked, `.git` and
  `gradle/wrapper` read-only

It also shows what's built in and needs no configuration: where builds get their
dependencies (Maven Central, Google's Maven repository and Android SDK, the Gradle plugin
portal and distributions, Kotlin Toolchain and its JDKs, crates.io), and 1 GB of memory and
2 CPUs for each agent session.

Answer yes and the session starts. The file is commented: remove what your projects don't
use, and see the [configuration guide](docs/configuration.md) for everything else. Which of
an agent's hosts it needs depends on how it logs in: `claude.ai`, for example, is only for
logins with a claude.ai account.

Without a terminal to answer (scripts), create the policy first with `agent init claude`,
which writes the same. Name several agents at once (`agent init claude codex`). Later, the
first start of another agent offers its hosts too. `agent init codex` adds them as well,
keeping your comments.

Pi's hosts depend on its provider, so the policy grants it none. Set it up with a
[local model](#pi-with-a-local-model) or a
[cloud provider](docs/configuration.md#cloud-providers).

The first launch compiles the launcher and builds container images. Downloads and image
builds can take several minutes. Later launches reuse images unless their inputs change.

Log in with the agent's own flow inside the session: `/login` in Claude Code, and the
supported login or credential settings for Codex and Gemini CLI (see
[Other agents](docs/configuration.md#other-agents)).

Browser callbacks to the container are not supported. Login and settings persist under
`~/.local/share/agent-run/<agent>/home`. Your normal host-agent home is not automatically imported.
Provider API keys exported in your Mac's shell are **not forwarded** into sessions.

### 4. Optional settings

If `.idea` contains committed settings, add `committed-mask = [".idea"]` under
`[workspace]` to expose only their `HEAD` versions, read-only, while hiding local IDE
metadata. Plain masks remain empty. A changed commit requires `agent restart`;
local and staged settings are deliberately not copied. See the
[workspace rules](docs/configuration.md#workspace-folders) for limitations.

Optional global instructions go in `~/.config/agent-run/instructions.md`. Agents receive them
read-only, followed by what agent-run tells every session itself: how to build, the network and
GitHub access, the knowledge folder, that the workspace's Git is read-only (agents give you the
`git add` and `git commit` commands instead of committing), and, if your global gitignore lists
`/.memory`, that new files in the top-level `.memory/` don't show in `git status`. Use it only for
your own additions.

## Pi with a local model

Pi can use a model server on your Mac, such as Ollama or LM Studio, with no cloud login.
Without a policy yet, create it with `agent init pi` (or answer yes on the first `agent pi`),
then add the server's port to Pi's table in `~/.config/agent-run/policy.toml`:

```toml
[agents.pi]
local = ["host.containers.internal:11434"]
```

Start your model server on the Mac and make sure it has a model ready to use. This example
uses Ollama's compatible API on port 11434 with Qwen 3.8. Use the exact model ID and port
provided by your own server.

Create Pi's configuration directory on the host:

```sh
mkdir -p ~/.local/share/agent-run/pi/home/.pi/agent
```

Add the endpoint to `~/.local/share/agent-run/pi/home/.pi/agent/models.json`:

```json
{
  "providers": {
    "local": {
      "baseUrl": "http://host.containers.internal:11434/v1",
      "api": "openai-completions",
      "apiKey": "ollama",
      "models": [{"id": "qwen3.8"}]
    }
  }
}
```

Merge this provider into the file if it already exists. The API type describes the local
server's protocol. Requests go to your Mac. Ollama ignores the dummy key. For a server
that requires authentication, use its actual credentials.

Use `host.containers.internal` to reach your Mac from the container. The server must listen
on an address reachable from Podman. Match any changed port in both policy and `baseUrl`.
Expose only the service you intend the agent to use.

Start `agent pi` in your project, enter `/model` and select your local model. For
cloud-provider login and host allowlists, see the
[configuration guide](docs/configuration.md#cloud-providers).

Pi's fullscreen mode can't copy to your Mac's clipboard from the container. To copy and
paste with your terminal, set the TUI mode to `regular` in Pi's `/settings`.

## Daily use

Run an agent from your project's root:

```sh
agent claude
agent codex
agent gemini
agent pi
```

Each needs its hosts in the policy: `agent init <agent>` adds them. See
[Other agents](docs/configuration.md#other-agents) for setup and login instructions.
To keep using Pi with Codex models, see [Pi with Codex](docs/configuration.md#pi-with-codex).

Use a shell or another command instead of the agent CLI:

```sh
agent pi bash
agent pi bash -lc 'pwd && git status --short'
```

agent-run uses the current checkout and branch. It does not create worktrees or switch
branches. Edits are visible immediately in both your IDE and the container.

### Approve network access

Run approval commands **on your Mac**, in the same project:

```sh
agent denied
agent allow example.org
agent allow example.org --project
agent revoke example.org
agent policy show
```

- `allow` without a scope is temporary: it lasts until the project pod is removed.
- `--project` stores the approval in policy for that agent and project.
- If several agent types are running, select one explicitly:

  ```sh
  agent allow example.org --agent pi
  agent revoke example.org --agent pi
  ```

- `agent revoke example.org --global` removes a shared-list approval.

GitHub repositories, read-only through the relay, are approved for the project's pod
rather than one agent:

```sh
agent allow --github owner/repo              # until the project's pod is removed
agent allow --github owner/repo --project    # this project, in the policy
agent allow --github owner/repo --global     # every project, in the policy
agent revoke --github owner/repo [--global]
```

Agents' global instructions tell them that a proxy 403 means a refused destination: they
stop and name the host instead of working around it. They're also told that GitHub is
reachable only through the read-only relay (`$GITHUB_API_URL`), and to name the
repository they need for `agent allow --github`.

Successful approval/revocation applies without restarting sessions. Already-open
connections can remain usable after revocation until they close. If applying a change
fails, treat the error as unresolved rather than assuming access changed.

### Restart or shut down

```sh
agent restart
```

This **ends all agent sessions in the current project** and removes its pod. The next
launch creates it again. Use it after workspace-rule changes, to protect newly created
rule folders.

```sh
agent restart --builds
```

Starts the build containers anew once no build runs, for a clean cold start with the current
image and `[builds]` settings. Sessions keep running: their builds, displays and browsers come
back (a browser's pages don't; an agent may have to reconnect its `playwright` MCP server).
Without it, a build container whose image or settings changed, or that's older than a day,
starts anew by itself between builds when the next session starts.

```sh
agent shutdown
```

Stops agent-run infrastructure when no sessions are active. To explicitly end active
sessions too:

```sh
agent shutdown --force
```

Persistent homes, policy, cache volumes and agent logins are retained.

### Clean up or uninstall

Build state stays in Podman volumes after sessions end, per project (the Gradle homes and SDK
are the build containers', shared), until removed:

```sh
agent cleanup
```

Lists, with sizes, the volumes and state of projects whose checkout no longer exists, and old
images earlier builds left behind, then asks before removing them. It never touches a project
whose pod runs or whose engram saves aren't committed yet. Volumes of projects used before
agent-run recorded their checkouts are listed separately and removed only when you name them:
`agent cleanup --unknown ID...`.

```sh
agent cleanup --here
```

Resets the current project after its sessions ended: its build state, Gradle home and SDK
volumes and its state files. The next session builds them anew.

```sh
agent moved /Users/me/Projects/old-name
```

After renaming or moving a checkout, run it in the checkout's new place. Agents file their
sessions by the checkout's path, and the policy its project table, so `/resume` shows nothing
there until they follow. It lists Pi's and Claude's session folders and the policy
table filed under the old path and moves them after a yes. If an agent already has sessions
under the new path, it asks again before overwriting them. Codex's and Gemini's sessions stay
where they are (`codex resume --all` lists them). `agent cleanup` removes the old path's pod and volumes.

```sh
agent uninstall
```

Asks, then removes everything agent-run keeps in Podman (pods, volumes, images) and its state
folder. It refuses while sessions run or engram saves aren't committed. Your configuration and
the agents' homes stay; `agent uninstall --all` removes them too. The launcher itself is this
repository: remove it and the `agent` link on your PATH by hand.

## Gradle builds

Agents invoke this **inside their container**:

```sh
gradle-run test
```

Agent containers have no JDK; every agent's global instructions tell it to use `gradle-run`.
The build uses the project's shared build container, not the host Gradle installation.
The image provides JDKs 11, 17, 21, and 25. Dependencies and Gradle distributions come
through the configured mirror, and so do Robolectric's Android jars (from the remote for Maven
Central). See [Gradle configuration](docs/configuration.md#gradle-dependencies).
Tools a project declares with mise run there too: `mise-run install`, then
`mise-run exec -- <command>`. See [mise tools](docs/configuration.md#mise-tools).

- Build state is stored under `/build-state`, separately from host build folders/caches.
- All agent types and sessions on the same checkout share container build state and caches.
  Different checkouts have separate state.
- Agents can read build results. Builds write them.
- By default, one build runs per project at a time. Additional requests wait.
- Output streams back to the caller. Ctrl+C requests cancellation. Interactive build
  prompts and general forwarding of caller environment variables are not supported.

Android builds use a container SDK. Accept required SDK licenses on your Mac first.
agent-run copies licenses from the host SDK and refreshes them on later launches. It does
not expose your host SDK's writable contents to builds.

## Rust builds

Inside the agent container:

```sh
cargo-run test
cargo-run fmt --all
cargo-run clippy --all-targets
```

Rust runs in the same build container and queue as Gradle. The image provides Rust 1.99.1,
rustfmt, Clippy, and a native Linux C/C++ compiler. The agent container has no Rust compiler.
Project `rust-toolchain.toml` files and `+toolchain` selectors are honored only when that
toolchain is installed in the image; missing versions fail instead of downloading into
the read-only image. Extend/rebuild the image to add a required toolchain.

Cargo caches live under `/build-state/rust/cargo`. Default target output is under
`/build-state/rust/targets/<working-directory-relative-to-checkout>`; invoking from different
folders uses different target directories. Agents can read these results. Existing host
`target` folders are automatically hidden, including nested targets. Explicit output
options and build scripts can still write other writable checkout paths; review their
changes before using host tools.

These are **Linux builds**, not macOS builds. Platform-specific code and host integration
still require macOS CI or host tests. For registry permissions, see
[Rust dependencies](docs/configuration.md#rust-dependencies). Put registry hosts in
`[builds].allow` for build-only access, not the shared agent/build list. After upgrading existing
images, start a new session to use the new client; target protections need `agent restart`.

## Kotlin Toolchain builds

For a project with a checked-in `kotlin` wrapper and `project.yaml` or `module.yaml`, agents use:

```sh
kotlin-run build
kotlin-run test
kotlin-run show commands
kotlin-run do <plugin-command>
```

The command runs the project's wrapper in the build container, with streamed output,
exit status and cancellation. Arguments are forwarded unchanged; plugins need no agent-run
command registration.

The project's wrapper must pin Kotlin Toolchain **0.14.0 or newer**; older wrappers are refused.
Update it on your Mac with `./kotlin update` and commit the result. Its downloads come through the dependency mirror: add the
remotes listed in [Kotlin Toolchain dependencies](docs/configuration.md#kotlin-toolchain-dependencies).
Kotlin Toolchain downloads the JDKs projects ask for, and Compose Hot Reload's JetBrains Runtime,
through the mirror (a remote per JDK vendor). iOS and other Kotlin/Native targets don't build in the
container (Kotlin/Native has no compiler for Linux on arm64): build them on the Mac.
The Mac's `~/.m2` isn't shared. Modules a project publishes to `mavenLocal` for its own
use (such as a compiler plugin) are published once in the build container, where they're kept.

Caches use `/build-state/kotlin-toolchain/{bootstrap,shared}`. Existing host build folders
are hidden; Gradle settings and Kotlin project/module roots get private build folders even
when the folder is initially absent. Build output stays in the project's own `build` folder,
in that private storage, where tests and nested `./kotlin` calls expect it. A project root
added after the pod started gets its output under
`/build-state/kotlin-toolchain/projects/<wrapper-root-relative-to-checkout>/build` until
`agent restart`. Explicit
output overrides and plugin source edits remain possible and need normal review.

Commands are noninteractive. `kotlin-run run` keeps a queue slot until it exits. Compose
Hot Reload MCP needs a separate bidirectional stdio/lifecycle integration and is not
provided by this build bridge.

After updating the launcher/images, run `agent restart` in the Kotlin project and start a
new agent session so it gets the client, matching build server, protections and instructions.
When a rewritten JDK catalog is configured, the build server also clears only cached JDK
catalog downloads and parsed JDK-list entries at startup, so a restart picks up refreshed
catalog data without discarding other Kotlin caches.

## Browser and display

Each session gets a display and a browser through its `playwright` MCP server. Both run in
the build container and are reached through its socket with the session's token, so a
session reaches only its own. The browser can reach services that builds start in the build
container at `localhost`; builds of every project share that container, so it can reach
theirs too. The session can also capture windows opened by its builds using `scrot`.
Screenshots are available under `/build-state/<project>/screenshots/display-<n>`.

## Knowledge

Sessions see `~/.cache/agent-run/knowledge` read-only at `/knowledge`. agent-run keeps
GitHub repositories there, one version each, without history:

```sh
agent knowledge add earendil-works/pi@v1.5.0   # a tag, branch or full commit
agent knowledge update --all                    # branches to their latest commit; offers newer releases of tags
agent knowledge                                 # what's there, with commits and sizes
agent knowledge remove earendil-works/pi
```

Agents find them at `/knowledge/github/<owner>/<repo>`, listed in
`/knowledge/github/INDEX.md`. The list is `~/.config/agent-run/knowledge.toml`; see
[Configuration](docs/configuration.md#knowledge-repositories).
Every session is told where they are and, when one or a version is missing, to ask you to
run `agent knowledge add`.

## Optional engram integration

engram must already be installed and configured for the project **on the host**.
agent-run does not activate it or replace your project's `.claude` setup.

Build engram's CLI and MCP server on the host, as engram's README describes (agent-run runs
them, it doesn't build them), then declare the project's package from its checkout with `agent engram <package>`, which checks it and
writes the [policy](docs/configuration.md#engram) entry. `agent engram --off` removes it.
If you start a session before declaring it, agent-run shows the package the checkout links
into and asks whether to use it.

Agents receive instructions and skills read-only and update context through engram's MCP
tools. A save request triggers a commit on your Mac using engram's save workflow and your
Git signing setup. Configure signing and any pinentry UI on the host beforehand. Prompts
or failures can delay saves. Saves run during the session, but the launcher prints their
success/failure summaries when the session ends. Silence during a session does not confirm
a successful save. These are engram-context commits, not commits to the checkout the
agent is editing.

## Security and limitations

- Agents work on your live files. They cannot commit or push the workspace through the
  intended protected-Git setup. Engram context saves are a separate host operation.
- Masked folders are hidden. Read-only folders cannot be edited. Private folders use
  container-owned storage instead of host contents.
- Host Gradle state, existing Rust `target` folders, and existing supported host-agent configuration folders are protected.
  Folder protections are planned at pod creation. Newly appearing folders can require
  `agent restart`.
- Network access is limited to shared policy destinations, the agent's own destinations,
  and its approvals. Allowed services can still receive data an agent can read.
- GitHub relay access is read-only for the repositories listed in policy: globally, or
  for one project only. It does not forward your GitHub credentials.
- On case-insensitive macOS filesystems, single-file mounts are not reliable protection
  against alternate spellings. `local.properties` is therefore accepted only with
  `sdk.dir` and `ndk.dir` entries. Agents and builds can read it but not change it. Do not
  store secrets there.
- Disable IntelliJ's automatic Gradle reload before starting a session (in a terminal, agent-run
  offers to turn it off in `.idea/workspace.xml`). An automatic host
  sync could execute an agent-edited build script.
- Keep the agent-run installation, policy/state, and host-executed tooling outside the
  writable workspace.
- Review `git diff` and `git status --ignored` before running host builds, scripts, or
  tools on agent-edited files. Agents and builds can execute arbitrary project code
  inside their containers.

## Troubleshooting

| Problem | What to check |
|---|---|
| `agent` is not found | Check that the repository's absolute `bin` path is on `PATH` in this terminal. |
| `/resume` shows no earlier sessions after renaming the checkout | Run `agent moved <old path>` in the renamed checkout. |
| Cargo cannot build the launcher | Check `rustc --version` and `cargo --version`. Rust 1.89+ is required. |
| Podman is unavailable or rootful | Check `podman machine list`, start your machine, and verify rootless mode as above. |
| The agent has no internet or can't log in | Run `agent policy show` on the host in the project. If the agent has no hosts, run `agent init <agent>`, or answer yes when the start offers them. Pi's hosts are its provider's: add them to `[agents.pi]`. `agent denied` lists what was refused, but only while a session of the project runs: its pod goes with the last session. |
| A request or login is denied | Run `agent denied` and `agent policy show` on the host in the project. Add only the destination you intend to permit. |
| IntelliJ reload check fails | Answer yes when agent-run offers to turn it off, or turn off Settings > Build Tools > "Reload project after changes in the build scripts". For new projects too: File > New Projects Setup > Settings for New Projects. If IntelliJ has the project open, turn it off there as well, or it may switch it back. Masking `.idea` does not disable host reloads. |
| Gradle dependencies are unavailable | Add the project's repositories to `mirror.remotes`, then run `agent restart` before relaunching. This ends its active sessions. Arbitrary repository URLs are not automatically allowed. |
| A required JDK/tool is unavailable | Check the image's tools, or declare the tool with mise (locked for linux-arm64, with a mirror remote for its download host) and use `mise-run`. |
| Android SDK packages cannot install | Check the host SDK path and accepted licenses, then start another session to refresh copied licenses. |
| engram fails to start/save | Check host installation, package path, that `engram sync` ran and locked the root entries, and host signing setup. After an engram update, the jars are outdated ("older than … src"): run any command through the context repository's launcher on the Mac, such as `./engram doctor` in `engram-work`, which rebuilds them. |
| The agent was stopped for running out of memory | The launcher says so when the session ends. Run `agent memory` to see what sessions used, then raise `memory` in the policy's `[agents]` table (see [Resources](docs/configuration.md#resources)). |
| Workspace rules changed or an image is stale | Finish work, then run `agent restart`. This ends the project's sessions. |

The launcher prints startup steps and errors to the terminal. Engram save summaries appear
when the session ends. Include the failing step and message when reporting a problem.
Do not share credentials or entire agent homes.

## Stored files

| Path | Purpose |
|---|---|
| `~/.config/agent-run/policy.toml` | Access rules and resource limits |
| `~/.config/agent-run/instructions.md` | Optional global agent instructions |
| `~/.config/agent-run/knowledge.toml` | GitHub repositories kept in the knowledge folder (`agent knowledge`) |
| `~/.cache/agent-run/knowledge` | The knowledge folder's checkouts, read-only at `/knowledge`. Downloaded again with `agent knowledge update --all` |
| `~/.local/share/agent-run/<agent>/home` | Persistent login and settings. Treat as sensitive |
| `~/.local/state/agent-run` | Internal plans, approvals, service/session configuration, and sessions' memory peaks (`agent memory`) |

These follow the XDG Base Directory specification: `$XDG_CONFIG_HOME`, `$XDG_DATA_HOME`,
`$XDG_STATE_HOME` and `$XDG_CACHE_HOME` replace `~/.config`, `~/.local/share`, `~/.local/state` and
`~/.cache` when set to absolute paths. Build caches are not files on your Mac: they live in Podman volumes.

For Pi, edit user MCP servers on the host in
`~/.local/share/agent-run/pi/home/.pi/agent/mcp.json`. The host file stays unchanged. Other user MCP
entries remain available, but session-provided `playwright` and, when enabled, `engram`
entries take precedence over the same names in the session configuration. Do not edit
internal `state` files while agent-run is running.

## Contributing

See [Architecture and security model](docs/architecture.md) for component responsibilities,
trust boundaries, and verification requirements. [AGENTS.md](AGENTS.md) documents repository
conventions and test commands. [Publishing signed images](docs/releases.md) describes the
release workflow and manual signature verification.
