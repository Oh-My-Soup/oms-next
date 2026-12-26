# Command line

Run `oms-next <command> --help` for the full help of any command. With no command, `oms-next` opens the [terminal UI](tui.md), or prints a short summary if the `tui` module is not compiled in.

The options of `tui` also work without a command, for example `oms-next -c` or `oms-next --model gpt-5`. In front of any other command they are an error, because that command would not get them.

## Global options

| Option | Description |
| --- | --- |
| `--json` | Print JSON. `init`, `module apply`, `tui` and `acp` ignore it |
| `--config <path>` | Use this config file instead of the default. If it does not exist, `tui`, `run`, `acp` and `rpc` print a note and use the defaults |
| `--profile <name>` | Use the config and the data directory of this [profile](#profiles). Also read from `OMS_PROFILE` |
| `--alias <name>` | Print a shell function with this name that starts `oms-next` with the profile, and exit. `--alias-shell` names the shell |

## Files

| Linux and macOS | Windows | Contents |
| --- | --- | --- |
| `~/.config/oms-next/config.toml` | `%APPDATA%\oms-next\config.toml` | Enabled modules, model, tool rules, `[mcp]`, `data_dir`, `allow_home` and UI preferences |
| `<workspace>/.oms/config.toml` | `<workspace>\.oms\config.toml` | Optional per-project overrides (strictly non-escalating; see [Project config](#project-config)) |
| `~/.local/share/oms-next` | `%LOCALAPPDATA%\oms-next` | Sessions, encrypted credentials (`agent.db`), memory, installed store modules, and the keys of a [mesh](#other-machines) |
| `~/.local/share/oms` | `%LOCALAPPDATA%\oms` | Grants for store modules, shared with the `oms` command |
| `~/.local/bin/oms-next` | `%LOCALAPPDATA%\Programs\oms-next\bin\oms-next.exe` | The program that `module apply` installs |

On Linux and macOS, the config follows `XDG_CONFIG_HOME` and the data `XDG_DATA_HOME`. `~` is your home directory, on Windows the profile directory such as `C:\Users\you`.

You can override the default data directory in `config.toml` with `data_dir = "/path/outside/workspace"`, or per command with `--data-dir <dir>` (which wins over `data_dir` in `config.toml`). Every command that reads or writes sessions, credentials, memory, or store grants resolves `data_dir` uniformly. When `data_dir` is set, that directory also holds the grants and `agent.db`. It must always reside outside the workspace. Without the variables that name the default directory (`HOME` and `XDG_DATA_HOME`, or `LOCALAPPDATA`), `--data-dir` (or `data_dir` in `config.toml`) is required.

When the workspace is your home directory, file, shell, `lsp`, `dap` and `re-disasm` tools are disabled by default. Setting `allow_home = true` in your user `config.toml` opts into exposing `$HOME` as a workspace root while still requiring `data_dir` to reside strictly outside `$HOME`. A workspace that contains your home directory, such as `/home`, is always refused. Both `data_dir` and `allow_home` are ignored with a warning if the config file itself resides inside the workspace.

### Profiles

A profile keeps its config and data apart from the others, in the folder `profiles/<name>` of the config and data directories.

```bash
oms-next --profile work init
oms-next profile list
oms-next profile alias oms-work --profile work --shell zsh
```

`profile alias` prints a shell function that always uses the profile. The shells are `bash`, `zsh`, `fish` and `powershell`.

## Setup

```bash
oms-next init
oms-next init --yes --modules tui,anthropic,files --provider anthropic --apply
oms-next doctor
oms-next module list
oms-next module enable anthropic files board --apply
oms-next module disable browser --apply
oms-next module apply --release
```

| Command | Description |
| --- | --- |
| `init` | Choose modules and save the config |
| `doctor` | Show modules, providers, tools, paths, and the sandbox of the system with what it enforces. Accepts `--workspace` and `--data-dir` |
| `module list` | List all modules and whether they are compiled in or selected |
| `module enable <mods...>` | Add modules to the config |
| `module disable <mods...>` | Remove modules from the config |
| `module apply` | Rebuild with the modules in the config and replace the [installed program](#files) |

`init`, `module enable` and `module disable` accept `--apply` to rebuild straight away. Those three and `module apply` accept `--release` for an optimized build.

Other `init` options:

| Option | Description |
| --- | --- |
| `-y`, `--yes`, `--non-interactive` | Do not prompt |
| `--modules <csv>` | Modules to enable |
| `--provider <id>` | Default provider. Also enables its module |
| `--model <model>` | Default model |
| `--theme <name>`, `--shape <name>` | [Terminal UI appearance](tui.md#themes) |

Modules can be named by alias, Cargo feature or repo name. `all-providers`, `all-tools` and `full` select groups.

## Tool rules

The keys in this section limit what tools may do. They are read only from your own config, never from files in the workspace.

```toml
approval_mode = "default"
denied_tools = ["ssh", "browser"]
restricted_paths = ["secrets", "~/.ssh"]
shell_sandbox = "workspace"
```

| Key | Effect |
| --- | --- |
| `approval_mode` | When you are asked before a tool runs. `default`: if it changes something, runs a program, uses a secret or leaves your machine. `prompt-all`: always. `yolo`: never, except for restricted paths. `--yolo` turns the last one on for one run. `yolo` is ignored with a note if the config file is in the workspace, because the agent could write it there. There is no key for `--auto-approve` |
| `denied_tools` | Tools that are always refused, also with `--yolo` and `--auto-approve`. Use the names that `/tools` shows, for example `read_file` or `shell`. `swarm` and `mesh` are one tool, so each name denies both |
| `restricted_paths` | A call that names a path in one of these places always asks, also with `--yolo`. Paths are relative to the workspace, absolute, or start with `~/`, and upper and lower case count as the same. A path that cannot be compared, for example one with `..`, asks too. So does a store module that can use files and names no path, or a folder that contains one of these places. Skills, rules and slash commands in one of these places are not loaded, and `skill://` and `rule://` never read there |
| `shell_sandbox` | `workspace` (default) or `off`. With `off`, shell commands have all your rights. With `workspace`, a single command can ask to run without the sandbox, and the prompt then says `NO SANDBOX`. `--auto-approve` and `--yolo` refuse that |
| `shell_program` | Absolute path of the POSIX shell that runs the commands. The default is `/bin/sh`, and on Windows the `bash.exe` of Git for Windows |

`run` and `acp` cannot ask, so they refuse a restricted path. With `approval_mode = "yolo"` in the config they print a note, because tools then run without a question. `--auto-approve` answers yes, also for restricted paths. Paths inside a shell command are not checked: to keep shell commands away from a restricted path, deny `shell`.

Everything in this documentation about `--yolo` also holds for `approval_mode = "yolo"`. The terminal UI shows every mode but `default` in its status bar, and [`/settings`](tui.md#settings) changes it.

If the system cannot sandbox shell commands, they are refused and the error says so. This is always so on Windows. A command then runs only if it asks to run without the sandbox and you approve that, or with `shell_sandbox = "off"`. `oms-next doctor` shows the active rules.

### SSH hosts and browser origins

Each call of `ssh` or `browser` asks for exactly the host or web origin it uses, and the prompt shows it. These keys say what else is allowed:

```toml
ssh_hosts = ["build.example.com", "db.example.com:2222"]
browser_origins = ["http://localhost:3000", "https://docs.example.com"]
browser_public_subresources = false
```

| Key | Effect |
| --- | --- |
| `ssh_hosts` | The only hosts that `ssh` can reach with `--auto-approve` or `--yolo`. The port is 22 if you give none. Without these options you can approve any host |
| `browser_origins` | Origins that pages may also use, for example to load files. With `--auto-approve` or `--yolo` only these can be opened. Addresses on your machine or in a private network are blocked until you list one of that kind |
| `browser_public_subresources` | `true` lets pages load scripts, images and other files from any public address. The default is `false`: they come only from the origin of the page and from `browser_origins`, so many sites look incomplete |

These keys do not skip the approval prompt. `ssh` connects only to hosts in `~/.ssh/known_hosts`, and uses your SSH agent or a default key without a passphrase.

### Project config

A repository may contain `<workspace>/.oms/config.toml`. It is applied strictly non-escalating on top of your user `config.toml`, and every applied or rejected field is surfaced as a notice:

- `denied_tools` and `restricted_paths` can only be **added** to your user lists, never removed.
- `approval_mode` can only become **stricter** (e.g. `default` -> `prompt-all`); `yolo` is always rejected.
- `tools` can only name tools that you selected too, and is rejected if the new selection has a right that yours does not have. For example, `board` on its own may write files, so it is rejected if you chose `safe`.
- `default_provider` is rejected if it differs from your configured user provider; `default_model` is accepted only when it targets your configured user provider (a project cannot redirect prompts or API keys to another provider). With `oms-catalog` the model must name the provider of your own `default_model`.
- `[model_presets.<name>]` follows the same rule as `default_model`: a preset that can lead to another provider is rejected. Your own preset wins over one with the same name.
- `memory` and `observer` may only be turned `off`, never turned on when you have disabled them.
- `data_dir`, `allow_home`, `endpoint_override`, `shell_sandbox = "off"`, `shell_program`, `ssh_hosts`, `browser_origins`, `browser_public_subresources`, `[[language_servers]]`, `[[debug_adapters]]`, `mesh_*`, and `mcp.enable_project_config = true` are always rejected from project config.
- `[mcp]` `only_mcp` in project config is intersected with your user `only_mcp` allowlist (strict attenuation).

### MCP servers (`[mcp]`)

When the `mcp` module (`tool-mcp-bridge`) is enabled and included in `--tools`, `oms-next` discovers MCP server definitions from `~/.config/oms-next/mcp.json` (and `.mcp.json`), connects each allowed server under an attenuated principal, and registers its tools as `mcp__<server>__<tool>`.

```toml
[mcp]
enable_project_config = false
only_mcp = ["docs"]
```

| Key | Effect |
| --- | --- |
| `enable_project_config` | `false` (default) skips workspace-local `.mcp.json`, `mcp.json`, and `.oms/mcp.json` files fail-closed. Must be set in your user `config.toml` (never honored from a workspace-resident config) |
| `only_mcp` | Optional allowlist of MCP server names permitted to connect; an empty list allows zero servers |

Notes on MCP transport limits:
- User `mcp.json` is skipped with a notice if the user config directory itself lies inside the active workspace.
- Stdio MCP servers always run under a strict confinement policy (no network access, no subprocess spawning, read-only workspace access). Servers started via wrappers such as `npx`, `uvx`, or `docker` — and stdio servers on Windows when workspace paths are attached — cannot run inside this sandbox and are skipped with a notice.
- HTTP/SSE MCP servers currently support at most one brokered header; servers configured with multiple headers are skipped with a notice naming the configured headers so none are dropped silently.
- The values of environment variables that a server config names as `${VAR}` are redacted in the session, except values shorter than 8 bytes and paths that exist, such as `${HOME}`.

### Language servers and debug adapters

The `lsp` and `debug` tools start programs that you install and list in `config.toml`. TOML tables must come after all other keys.

```toml
[[language_servers]]
command = "rust-analyzer"
languages = ["rust"]
confined = false

[[debug_adapters]]
name = "debugpy"
command = "python3"
args = ["-m", "debugpy.adapter"]
languages = ["python"]
confined = false
```

| Key | Description |
| --- | --- |
| `name` | Debug adapters only. The tool uses it to choose one |
| `command` | A program in your `PATH`, or a path that is absolute or starts with `~/`. On Windows you can leave out `.exe`, `.cmd` and `.bat` |
| `args` | Arguments |
| `languages` | LSP language IDs or file extensions. Leave it out for everything that no other entry names |
| `confined` | `true` (default) runs it in a sandbox: it can read the workspace and the system libraries, and has no network, cannot write files or start other programs. `false` gives it your full access |

On Windows all servers and adapters need `confined = false`, because the sandbox there cannot give access to the workspace. Elsewhere most need it too: `rust-analyzer` starts `cargo`, and a debugger has to start your program. The first call that starts such a program needs your approval for full access. Later calls to a running language server do not ask again. Every call of `debug` asks. With `--auto-approve` or `--yolo` nobody would be asked, so servers and adapters with `confined = false` are left out then, with a notice. All these programs end with the session.

## Agent

```bash
oms-next -c
oms-next -r
oms-next tui --provider anthropic --effort high
oms-next tui --offline --theme amethyst --shape claude
oms-next run "Explain this repo" --tools safe --effort medium
oms-next acp --workspace . --tools standard
oms-next rpc --workspace . --tools standard
```

| Command | Description |
| --- | --- |
| `tui` | Open the terminal UI. Requires the `tui` module |
| `run <prompt>` | Run one turn and print the answer |
| `acp` | Serve the Agent Client Protocol over stdio. Requires the `acp` module |
| `rpc` | Serve JSON lines over stdio, for programs that embed OMS. Requires the `rpc` module |

| Option | Commands | Description |
| --- | --- | --- |
| `--workspace <dir>` | all | Workspace root. Defaults to the current directory |
| `--data-dir <dir>` | all | Data directory |
| `--provider <id>` | all | `openai`, `anthropic`, `google`, `bedrock`, `ollama`, `azure`, `vertex`, `openrouter`, `xai`, `copilot`, or `oms-catalog` for the [model catalog](#providers-and-servers) |
| `--model <model>` | all | Model ID, or `provider/model[:effort]` |
| `--tools <set>` | all | `standard`, `safe`, `full`, `none`, or a comma-separated list |
| `--memory <backend>` | all | `mnemopi`, `local` or `off` |
| `--auto-approve` | all | Approve every tool request that would prompt |
| `--oms-agent-dir <dir>` | all | Use this model catalog instead of `~/.oms/agent` |
| `-c`, `--continue` | `tui`, `run` | Go on with the session that was used last, if possible one of this workspace. If none was saved, start a new one |
| `-r`, `--resume [n]` | `tui` | Go on with session `n`, which must exist. Without a number, choose from a list |
| `--session-id <n>` | `tui`, `run` | Resume this session, or create it |
| `--preset <name>` | `tui`, `run` | Use a [model preset](#model-presets). `--provider`, `--model` and `--effort` win over it |
| `--effort <level>` | `tui`, `run` | `off`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max` |
| `--endpoint <url>` | `tui`, `run` | Provider endpoint |
| `--observer <name>` | `tui`, `run` | `observational` or `off` |
| `--mode <mode>` | `tui`, `run` | `normal`, `plan` or `explore` |
| `--module <id>` | `tui`, `run` | Load an installed store module. Repeatable |
| `--yolo` | `tui`, `run` | Skip approval prompts, except for [restricted paths](#tool-rules). Wins over `approval_mode` in the config |
| `--theme <name>`, `--shape <name>` | `tui` | [Appearance](tui.md#themes) for this session |
| `--offline` | `tui` | Start without a provider |
| `--mesh-listen <addr>` | `tui` | Let [other machines](#other-machines) join at this address |
| `--mesh-control-plane <addr>` | `tui` | Join the mesh of [another machine](#other-machines) |
| `--mesh-node-name <name>` | `tui` | Name of this machine in the mesh |

Only one of `-c`, `-r` and `--session-id` can be used. A resumed session that was last used in another workspace belongs to the current one from then on.

`standard` is files, edit, board, shell and mesh. `safe` allows only file reads, also for subagents, so the board tools are loaded but refused. `full` is every tool. Only tools that are compiled in are loaded.

`run`, `acp` and `rpc` cannot ask for approval, so they deny any request that needs it unless you pass `--auto-approve` (or `--yolo` with `run`), or set `approval_mode = "yolo"`.

SIGINT, SIGTERM and SIGHUP end `tui`, `run` and `acp`, cancel the active turn and kill its running shell commands. On Windows, `Ctrl+C`, `Ctrl+Break`, closing the window and logging off do the same. `run` waits up to three seconds for the turn to record its end, on Windows one second. A second signal ends it at once. A signal that was already ignored at startup, for example SIGHUP under `nohup`, stays ignored.

`run` and `acp` print notices about modules that were not loaded to stderr, also with `--json`.

With the `observational` module and an address for it, `tui`, `run` and `acp` say at exit how many events did not reach the server, and why. `/status` shows the count of the open session, and `oms-next doctor` that of the last one.

`run` removes terminal control sequences from model and tool text before printing it. With `--json` the answer keeps them, escaped.

### Providers and servers

A key and a prompt go only to the server that you chose. The provider is the first of these that names one:

1. `--provider`, or the provider in front of the model in `--model`
2. `default_provider`, or the provider in front of the model in `default_model`, both in `config.toml`
3. The model catalog, if `~/.oms/agent/models.yml` exists. It needs the `openai` module
4. The first provider in your build that has a key in the environment, or else a local Ollama

The catalog has providers of its own, each with a server and a key. If one of the first two steps names a built-in provider, the catalog is not used: with `default_provider = "openai"`, `--model mine` asks OpenAI for `mine`. To use the catalog then, name it with `--provider oms-catalog` or `--model oms-catalog/<provider>/<model>`. A catalog that is needed and cannot be used is an error.

A name in front of the model, as in `--model openai/gpt-5`, means the built-in provider. Only if `default_provider` is `oms-catalog`, or the open session runs on the catalog, a provider in the catalog with that name comes first.

`default_model` is used for the provider in the config, also if you name that provider again without a model.

An endpoint is for one provider only:

- `endpoint_override` in `config.toml` is for the provider in the config, and with the catalog only for the provider of `default_model` in it. Other providers use their own server.
- `--endpoint` wins over it. If you switch to another provider in the terminal UI, the endpoint does not come along, and it is used again when you switch back.
- An endpoint from the environment, for example `OPENAI_BASE_URL` or `AWS_BEDROCK_ENDPOINT`, counts only without one of these two.

A running session keeps its provider, model and server when you change the mode, a setting or the goal, when you use `/reload`, and with `acp` also in `session/load` and `session/fork`. If the catalog no longer has the model, or has another server for it, the session stops with an error until you choose a model again.

### Model presets

A preset is a name for a model in `config.toml`. Use it with `--preset fast`, or with `/modelpreset fast` in the terminal UI.

```toml
[model_presets.fast]
provider = "anthropic"
model = "claude-haiku-4-5"
effort = "low"
```

Only `model` is required.

### Copilot and web search environment variables

- **GitHub Copilot (`provider-copilot`)**: reads `GITHUB_COPILOT_TOKEN` (not ambient `GITHUB_TOKEN`, which is commonly set for `gh` and CI scripts) or an encrypted `github-copilot` OAuth account stored via `oms-next auth login github-copilot`. Set `COPILOT_ENTERPRISE_HOST` (e.g. `company.ghe.com`) for GitHub Enterprise Copilot, or `COPILOT_API_BASE_URL` for an explicit base URL override.
- **Web search (`tool-web`)**: `web_search` registers configured search API keys strictly inside the scoped HTTP credential broker with automatic redaction. Supported keys: `BRAVE_API_KEY`, `TAVILY_API_KEY`, `EXA_API_KEY`, `PERPLEXITY_API_KEY`, `KAGI_API_KEY`, `FIRECRAWL_API_KEY`, `PARALLEL_API_KEY`, `JINA_API_KEY`, and self-hosted `SEARXNG_URL` (without a query, and with optional `SEARXNG_API_KEY`). When `SEARXNG_URL` is set, requests target your configured origin via the scoped broker (`RedirectPolicy::DenyAll`) and the keyless DuckDuckGo fallback is omitted.

## Credentials (`auth`)

Requires the `auth` module (`oms-auth`). Credentials are encrypted at rest in `<data_dir>/agent.db` (strictly outside any workspace) and registered directly into the scoped HTTP credential broker with automatic OAuth refresh.

```bash
oms-next auth status
oms-next auth list --provider openai-codex
oms-next auth login openai-codex
oms-next auth login github-copilot
oms-next auth add anthropic --api-key-env ANTHROPIC_API_KEY --label work
oms-next auth remove 1
```

| Command | Description |
| --- | --- |
| `auth status` | Show encrypted store path, initialization state, key fingerprint, and credential count (secret-free) |
| `auth list` | List non-secret metadata for active credentials; accepts `--provider <id>` |
| `auth login <provider>` | Run the OAuth 2.0 PKCE or Device-Code login flow (`anthropic`, `openai-codex`/`codex`, `github-copilot`/`copilot`, `openrouter`, `xai`); accepts `--callback-port <port>` |
| `auth add <provider>` | Store an encrypted API key for `openai`, `anthropic` (`claude`), `google` (`gemini`), `openrouter`, or `xai`, read from `--api-key-env <VAR>` or stdin (never as a CLI argument); accepts `--label <text>` |
| `auth remove <id>` | Permanently remove credential `#<id>` from `agent.db` |

All `auth` commands accept `--data-dir <dir>` (falling back to `data_dir` in `config.toml`, then the default data directory). `data_dir` is ignored if the config file is in the current directory or below it. `auth login` and `auth add` refuse a data directory there, because tools could read it.

## Subagents

With the `mesh` module, the agent can start other agents and give each of them a task. A subagent works beside the agent, in a session of its own, and its result comes back by itself. They can all write to each other, directly or in channels such as `#main`. In the terminal UI [you can take part](tui.md#other-agents).

- The tool for this is `swarm`, also named `mesh`. Starting a subagent needs no approval, unless it gets a model of another provider than the agent. To keep the agent from it, add `swarm` to [`denied_tools`](#tool-rules).
- A subagent has at most the rights of the agent that started it, and the same tools and [tool rules](#tool-rules). When it needs an approval, the same happens as for that agent. In the terminal UI, the prompt then begins with `Subagent <name>:`.
- It uses the model of that agent, unless it is started with another one, given as `provider/model[:effort]`.
- At most 16 subagents run at a time. One that is allowed to can start others, down to the third level. A turn of a subagent ends after 64 requests to the model. After 50 turns that subagents have started for each other, they wait until you or the agent write to one of them, and a notice says so.
- Messages of other agents reach a model behind a random code of its session, so a file cannot pass for a message. The model is told that they do not speak for you.
- With the `board` module, a subagent starts with what agents have written on the board about its task: what has worked, and which mistakes to avoid. This is only what they wrote in the same workspace, and nothing if the workspace is your home directory. The `board` tool and `/forum` show the whole board, which all workspaces of a data directory share. The subagent writes to the board under its own name, and can vote on what others wrote. The agent itself also has one name there for the whole session.
- `session list` shows the sessions of subagents with `↳` in front of the title. `-c` and the lists to choose from leave them out.

All subagents end with the session, and with `run` after its turn. With `acp`, a result that comes after the turn waits for your next prompt.

### Other machines

A swarm stays in its process and opens no port, unless you start the terminal UI with an address. Then members of other machines can take part, and have names such as `laptop/Scout`.

Start the first machine with an address:

```bash
oms-next --mesh-listen 0.0.0.0:7946
```

Create an invitation there with `/swarm token invite --name laptop --caps discover,send-a2a,spawn-worker`. It works once, for one hour, and says what the other machine may do. Join with it from the second one:

```bash
export OMS_MESH_INVITE="omsmesh-invite1-..."   # line breaks from copying do no harm
oms-next --mesh-control-plane first-machine:7946
```

Later the second machine needs only the address.

| Key in `config.toml` | Option | Description |
| --- | --- | --- |
| `mesh_listen` | `--mesh-listen` | Other machines can join at this address, given as `host:port` |
| `mesh_control_plane` | `--mesh-control-plane` | Address of the machine whose mesh this one joins. If the config has both addresses, this one counts |
| `mesh_node_name` | `--mesh-node-name` | Name of this machine when it is new in a mesh. A name in the invitation wins. The default is `home` for the machine that listens |

An address on the command line replaces both of the config. If the connection fails, the terminal UI says why, and the swarm stays in its process.

- The rules of the mesh say what another machine may do on yours, and nothing is allowed without one. `/swarm policy` shows them.
- A subagent that somebody on another machine starts on yours can only read the workspace. It gets nothing from the board, and with `--auto-approve` everything that needs an approval is denied. It uses the model of your agent, and whoever starts it cannot choose another one. Still, it can send away what it reads, so give `spawn-worker` only to machines that you trust.
- Your agent can write to members of other machines without a question. Starting something there needs your approval, and so does changing the rules of the mesh. With `--yolo` and `--auto-approve` nobody would ask you, so the agent can do neither, nor start a subagent with another provider, and you use `/swarm`.
- The invitation is read only from `OMS_MESH_INVITE`, is never written to `config.toml`, and is redacted like an API key.

The [documentation of oms-mesh](https://github.com/Oh-My-Soup/oms-mesh) explains the rules, how to use a separate router, and the limits.

## Inspect

```bash
oms-next providers
oms-next tools
oms-next bedrock models --region us-east-1 --profile dev
oms-next memory status
oms-next memory recall "deployment policy" --limit 5 --scope project
oms-next memory forget --scope project --yes
```

| Command | Description |
| --- | --- |
| `providers` | List providers, whether they are compiled in and whether credentials were found |
| `tools` | List tool modules |
| `bedrock models` | List Bedrock models and inference profiles in a region. Accepts `--region` and `--profile`. Requires the `bedrock` module |
| `memory status` | Show the memory backend and entry count |
| `memory recall <query>` | Search memory. `--limit` defaults to 10 |
| `memory forget` | Delete all memory of a scope, in every backend. Needs `--yes` |

The `memory` commands accept `--workspace`, `--data-dir` and `--scope <user|project>`. `status` and `recall` also accept `--backend <mnemopi|local|off>`.

`memory forget` deletes the entries of the scope, and the copies that sessions hold for later delivery or replay. The conversations in your sessions stay. A session of that project that is open must be resumed afterwards. In an editor that uses `acp`, load the session again after a prompt has failed. If the data directory has a `mnemopi` database and the module is not compiled in, the command deletes nothing and says so.

## Tasks

Requires the `board` module. Tasks are stored in `.beads/oms-beads.sqlite` in the workspace. Every command accepts `--workspace <dir>`.

```bash
oms-next beads add "Implement feature X" --priority 1 --actor alice
oms-next beads dep bd-2 bd-1
oms-next beads ready
oms-next beads claim bd-1 --actor alice
oms-next beads close bd-1 --reason "Done"
```

| Command | Description |
| --- | --- |
| `beads list` | List tasks |
| `beads ready` | List tasks with no open blockers |
| `beads add <title>` | Create a task. `--priority` is 0 (highest) to 4, default 2 |
| `beads claim <id>` | Assign a task and mark it in progress |
| `beads close <id>` | Close a task, with an optional `--reason` |
| `beads dep <child> <blocker>` | Make one task depend on another. Cycles are rejected |

`add` and `claim` accept `--actor`, which defaults to your user name.

## Module stores

Install tools from a signed store without rebuilding. The `mcp` module has no store version. Grant a module its permissions first, then install it.

```bash
oms-next store grant --store-root <dir> --pubkey <hex> --trust-root <id> --module oms/tool-files --context "project:$PWD"
oms-next store install oms/tool-files --store-root <dir> --pubkey <hex> --trust-root <id> --context "project:$PWD"
oms-next store verify oms/tool-files --context "project:$PWD"
oms-next store revoke --module oms/tool-files --context "project:$PWD"
oms-next store profile --context "project:$PWD"
```

Run these in the project where you will use the tool. The default context, `user`, applies only when you start `oms-next` in your home directory.

An installed module cannot replace a built-in tool. If one of its tools has the name of a built-in tool, `oms-next` skips the whole module and says so. If you asked for the module with `--module`, no session starts: `run` ends with an error, and the terminal UI opens without a session and says why. To use the module, leave the built-in tool out with `--tools`, or build without it.

| Command | Description |
| --- | --- |
| `store grant` | Check a module in a store and grant the permissions it requests |
| `store revoke` | Withdraw all grants of a module in a context. A running session refuses its next call to the module |
| `store install <id>` | Verify and install a module from a local store |
| `store verify <id>` | Recheck an installed module's files and grant |
| `store profile` | Show installed modules and grants |
| `store init-dev` | Create a local store and signing key |
| `store install-tuf <id>` | Verify and install a module from a TUF repository, given with `--repo-url` and `--bootstrap-root` |
| `store install-oci <ref>` | Verify and install a module from an OCI registry. The reference must name its digest, and `--attestation-file`, `--trust-root-id` and `--public-key-hex` are required |
| `store discover` | Check the signature of a local store and list its modules. `--filter <text>` limits the list |
| `store upgrade <id>` | Install the newest version from a local store. An older one is refused |
| `store uninstall <id>` | Deactivate a module and withdraw its grants |
| `store publish-dev` | Add a module binary to a local store and sign the index. `--target <triple>` names the system it was built for, by default this one |
| `store publish-tuf` | Create or update a signed TUF repository |
| `store import-marketplace` | Package a plugin of the older marketplace into a local store |

`grant`, `revoke`, `install`, `upgrade`, `uninstall`, `verify` and `profile` accept `--data-dir` and `--context`. The context is `user`, `project:/path`, `profile:<id>` or `session:<session>:<branch>`. `grant` and `install` accept `--version`. `install --allow-ungranted` installs a module without activating it when no grant exists.

`grant` can also read a remote TUF repository. Pass `--repo-url <url>` and `--bootstrap-root <file>` instead of `--store-root` and `--pubkey`, with `--offline` to use cached metadata.

To create and publish to a local store:

```bash
oms-next store init-dev --store-dir <dir> --key-out <file> --pubkey-out <file> --trust-root <id>
oms-next store publish-dev --store-dir <dir> --key-file <file> --trust-root <id> \
  --manifest oms-module.toml --binary <file>
```

`publish-dev` checks the signature of the existing index first. It fails if the store has only one of `store-index.json` and `store-index.sig`.

## Sessions

```bash
oms-next session list --limit 100 --offset 0
oms-next session export-v4 --session-id 1 --out session.jsonl
oms-next session import-v4 --jsonl session.jsonl
oms-next session import-v3 --jsonl old.jsonl --session-id 2
oms-next session move --source-db <db> --dest-db <db> --coordinator-db <db> --session-id 1
oms-next session recover-move --source-db <db> --dest-db <db> --coordinator-db <db> --tx-id 1
oms-next session pack --session-id 1 --out session.oms
oms-next session unpack --archive session.oms
```

| Command | Description |
| --- | --- |
| `session list` | List saved sessions |
| `session export-v4` | Export a session as JSONL. Prints to stdout without `--out` |
| `session import-v4` | Import a session exported with `export-v4` |
| `session import-v3` | Import a session from the older `oh-my-soup` JSONL format |
| `session move` | Move a session between databases. Also accepts `--tx-id`, `--source-node-id`, `--dest-node-id` and `--new-writer-id` |
| `session recover-move` | Finish or roll back an interrupted move. Also accepts `--fallback-writer-id` |
| `session pack` | Write a session with its attachments into one file, which only you can read |
| `session unpack` | Check such a file and add its session. `--scope` gives it to `user` or `project:/path` |
| `session lease` | Show which program holds a session, without changing that |

The list, export, import, pack, unpack and lease commands accept `--data-dir`.

### Clean up and move

```bash
oms-next gc
oms-next gc --apply --checkpoint-wal
oms-next mv ~/old/project ~/new/project
```

`gc` shows what it would delete: stored content that no session uses. Only with `--apply` it deletes. `--strip-replays` also removes the provider data for exact replays, and `--delete-older-than-days <n>` deletes old sessions that are not pinned. Both need `--daemon-socket <path>`, so that no open session is touched.

`mv` moves a project folder and gives its sessions and memory the new path. With `--virtual` it changes only the path, for a folder that you have moved already.

### Transcripts

These commands require the `session-ops` module.

```bash
oms-next export-html --session-id 1 --out session.html
oms-next import --from codex rollout.jsonl --out rollout.json
oms-next anonymize session.jsonl --out shared.jsonl
oms-next archive index rollout.jsonl
oms-next archive search "database migration"
```

| Command | Description |
| --- | --- |
| `export-html` | Write a session as one HTML page. It holds the whole conversation, and nothing is redacted. `--theme` is `auto`, `dark` or `light` |
| `import` | Convert a transcript of Claude Code (`claude`), Codex (`codex`) or Antigravity (`agy`) to JSON. It adds no session, and without `--out` it only prints a summary |
| `anonymize` | Replace paths, names, addresses and credentials in a JSONL transcript. Read the result before you share it |
| `archive index <file>` | Add a JSONL transcript to a search index, apart from your sessions. `--from` names its format if that is not detected |
| `archive search <words>`, `archive stats` | Search the index, or show its size |

## Git

```bash
oms-next commit
oms-next commit --all --message "fix(cli): keep the draft"
oms-next worktree add feat/search
oms-next worktree list
oms-next worktree clear --all --dry-run
```

`commit` requires the `git` module. Without `--message` it shows the state of the repository. The message must be a [Conventional Commit](https://www.conventionalcommits.org). `-a`, `--all` stages the changes of all tracked files first, but no new files. `--dry-run` only checks the message.

`worktree`, or `wt`, requires the `worktree` module. The worktrees are in the data directory.

| Command | Description |
| --- | --- |
| `worktree list` | List the worktrees of this repository |
| `worktree add <branch>` | Check out a branch in a new worktree. A branch that does not exist is created |
| `worktree remove <id>` | Remove a worktree. With changes in it only with `--force`. `--delete-branch` also deletes a merged branch |
| `worktree clear` | Remove the worktrees of this repository that are no longer usable, or with `--all` all of them. Those with changes, and those that cannot be checked, stay unless you add `--force`. `--dry-run` shows what would happen |

## Daemon

```bash
oms-next daemon serve --socket <path>
oms-next daemon ping --socket <path>
oms-next ps
```

`serve` runs the coordination daemon until it is interrupted, on a Unix socket or on Windows a named pipe derived from the path. Only your user can connect. `ping` checks that it is running, and starts it with `--auto-spawn`.

`ps` lists the background processes of the daemon. `ps logs <id>` shows their output, with `--lines` and `--grep`, and `ps stop <id>` ends one.

## Other commands

| Command | Description |
| --- | --- |
| `secrets set <name> --stdin` | Store a secret, encrypted in the data directory. Requires the `secrets` module, like all `secrets` commands |
| `secrets list`, `secrets rename`, `secrets delete`, `secrets status` | Manage the stored secrets. Sessions do not use them, and mask nothing with them |
| `secrets scan [path]` | Look for credentials in the workspace, with `--env` also in the environment. Rules in `.oms/secrets.yml` are added, but its allowlist is ignored, because it belongs to the repository |
| `toks [file]` | Count the tokens of a file or of the standard input. Requires the `stats` module |
| `ttsr list`, `ttsr test <text>` | Show the TTSR rules in `<data_dir>/ttsr.toml` and `.oms/ttsr.toml`, or which of them match a text. Requires the `middleware` module |
| `a2a <command>` | Talk to an agent with the Agent2Agent protocol, for example `a2a discover --url <url>`. Requires the `a2a` module. `a2a --help` lists all commands |
| `service generate` | Print a service file that runs the daemon, for `systemd`, `launchd` or on Windows WinSW. Requires the `session-ops` module. `--platform windows` works only on Windows, because the file names your account |
| `update --check` | Look for a newer release. It installs nothing. Requires the `session-ops` module |
| `completions <shell>` | Print completions for `bash`, `zsh`, `fish` or `powershell` |

## Custom builds

`build` generates a Cargo crate and a build attestation from a profile file.

```bash
oms-next build --profile oms-profile.toml --output <dir> --compile --release
```

| Option | Description |
| --- | --- |
| `--profile <file>` | Profile to build |
| `--output <dir>`, `--output-dir <dir>` | Where to write the crate and `TCB_BUILD_ATTESTATION.json` |
| `--tcb-opt-in <file>` | Approval manifest for statically linked modules |
| `--compile` | Run `cargo build` on the generated crate |
| `--release` | Use a release build with `--compile` |
| `--cargo-target-dir <dir>` | Cargo target directory for `--compile` |
| `--signing-key-file <file>` | Ed25519 key (hex) used to sign the attestation |
| `--operational` | Generate a complete runtime with the modules of the profile |

`build compute-tcb-digest --crate-dir <dir>` prints the digest of a crate for the approval manifest.
