# Command line

Run `oms-next <command> --help` for the full help of any command. With no command, `oms-next` opens the [terminal UI](tui.md), or prints a short summary if the `tui` module is not compiled in.

## Global options

| Option | Description |
| --- | --- |
| `--json` | Print JSON. `init`, `module apply`, `tui` and `acp` ignore it |
| `--config <path>` | Use this config file instead of the default |

## Files

| Path | Contents |
| --- | --- |
| `~/.config/oms-next/config.toml` | Enabled modules, model and UI preferences. Follows `XDG_CONFIG_HOME` |
| `~/.local/share/oms-next` | Sessions, memory and installed store modules. Follows `XDG_DATA_HOME` |
| `~/.local/share/oms` | Grants for store modules, shared with the `oms` command. Follows `XDG_DATA_HOME` |

Commands that use the data directory accept `--data-dir <dir>`. That directory then also holds the grants. It must be outside the workspace. Without `HOME` and `XDG_DATA_HOME` there is no default, so `--data-dir` is required. When the workspace is your home directory, file, shell, `lsp`, `dap` and `re-disasm` tools are disabled.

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
| `doctor` | Show modules, providers, tools, sandbox support and paths. Accepts `--workspace` and `--data-dir` |
| `module list` | List all modules and whether they are compiled in or selected |
| `module enable <mods...>` | Add modules to the config |
| `module disable <mods...>` | Remove modules from the config |
| `module apply` | Rebuild with the modules in the config and install to `~/.local/bin` |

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
denied_tools = ["ssh", "browser"]
restricted_paths = ["secrets", "~/.ssh"]
shell_sandbox = "workspace"
```

| Key | Effect |
| --- | --- |
| `denied_tools` | Tools that are always refused, also with `--yolo` and `--auto-approve`. Use the names that `/tools` shows, for example `read_file` or `shell` |
| `restricted_paths` | A call that names a path in one of these places always asks, also with `--yolo`. Paths are relative to the workspace, absolute, or start with `~/`. A path that cannot be compared, for example one with `..`, asks too, and so does a store module that can use files but names no path |
| `shell_sandbox` | `workspace` (default) or `off`. With `off`, shell commands have all your rights. With `workspace`, a single command can ask to run without the sandbox, and the prompt then says `NO SANDBOX`. `--auto-approve` and `--yolo` refuse that |

`run` and `acp` cannot ask, so they refuse a restricted path. `--auto-approve` answers yes, also for restricted paths. Paths inside a shell command are not checked: to keep shell commands away from a restricted path, deny `shell`.

If the system cannot sandbox shell commands, they are refused and the error says so. Only `shell_sandbox = "off"` lets them run then. `oms-next doctor` shows the active rules.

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
| `command` | A program in your `PATH`, or a path that is absolute or starts with `~/` |
| `args` | Arguments |
| `languages` | LSP language IDs or file extensions. Leave it out for everything that no other entry names |
| `confined` | `true` (default) runs it in a sandbox: it can read the workspace and the system libraries, and has no network, cannot write files or start other programs. `false` gives it your full access |

Most servers and adapters need `confined = false`: `rust-analyzer` starts `cargo`, and a debugger has to start your program. The first call that starts such a program needs your approval for full access. Later calls to a running language server do not ask again. Every call of `debug` asks. All these programs end with the session.

## Agent

```bash
oms-next tui --provider anthropic --effort high
oms-next tui --offline --theme amethyst --shape claude
oms-next run "Explain this repo" --tools safe --effort medium
oms-next acp --workspace . --tools standard
```

| Command | Description |
| --- | --- |
| `tui` | Open the terminal UI. Requires the `tui` module |
| `run <prompt>` | Run one turn and print the answer |
| `acp` | Serve the Agent Client Protocol over stdio. Requires the `acp` module |

| Option | Commands | Description |
| --- | --- | --- |
| `--workspace <dir>` | all | Workspace root. Defaults to the current directory |
| `--data-dir <dir>` | all | Data directory |
| `--provider <id>` | all | `openai`, `anthropic`, `google`, `bedrock`, `ollama`, `azure`, `vertex`, `openrouter` or `xai` |
| `--model <model>` | all | Model ID, or `provider/model[:effort]` |
| `--tools <set>` | all | `standard`, `safe`, `full`, `none`, or a comma-separated list |
| `--memory <backend>` | all | `mnemopi`, `local` or `off` |
| `--auto-approve` | all | Approve every tool request that would prompt |
| `--oms-agent-dir <dir>` | all | Use this model catalog instead of `~/.oms/agent` |
| `--session-id <n>` | `tui`, `run` | Resume this session, or create it |
| `--effort <level>` | `tui`, `run` | `off`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max` |
| `--endpoint <url>` | `tui`, `run` | Provider endpoint |
| `--observer <name>` | `tui`, `run` | `observational` or `off` |
| `--mode <mode>` | `tui`, `run` | `normal`, `plan` or `explore` |
| `--module <id>` | `tui`, `run` | Load an installed store module. Repeatable |
| `--yolo` | `tui`, `run` | Skip approval prompts, except for [restricted paths](#tool-rules) |
| `--theme <name>`, `--shape <name>` | `tui` | [Appearance](tui.md#themes) for this session |
| `--offline` | `tui` | Start without a provider |

`standard` is files, board and shell. `safe` allows only file reads, so the board tools are loaded but refused. `full` is every tool. Only tools that are compiled in are loaded.

`run` and `acp` cannot ask for approval, so they deny any request that needs it unless you pass `--auto-approve` (or `--yolo` with `run`).

SIGINT, SIGTERM and SIGHUP end `tui`, `run` and `acp`, cancel the active turn and kill its running shell commands. `run` waits up to three seconds for the turn to record its end. A second signal ends it at once. A signal that was already ignored at startup, for example SIGHUP under `nohup`, stays ignored.

`run` and `acp` print notices about modules that were not loaded to stderr, also with `--json`.

With the `observational` module and an address for it, `tui`, `run` and `acp` say at exit how many events did not reach the server, and why. `/status` shows the count of the open session, and `oms-next doctor` that of the last one.

`run` removes terminal control sequences from model and tool text before printing it. With `--json` the answer keeps them, escaped.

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

`memory forget` deletes the entries of the scope, and the copies that sessions hold for later delivery or replay. The conversations in your sessions stay. A session of that project that is open must be resumed afterwards. If the data directory has a `mnemopi` database and the module is not compiled in, the command deletes nothing and says so.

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

`add` and `claim` accept `--actor`, which defaults to `$USER`.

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

| Command | Description |
| --- | --- |
| `store grant` | Check a module in a store and grant the permissions it requests |
| `store revoke` | Withdraw all grants of a module in a context. A running session refuses its next call to the module |
| `store install <id>` | Verify and install a module from a local store |
| `store verify <id>` | Recheck an installed module's files and grant |
| `store profile` | Show installed modules and grants |
| `store init-dev` | Create a local store and signing key |
| `store publish-dev` | Add a module binary to a local store and sign the index |

`grant`, `revoke`, `install`, `verify` and `profile` accept `--data-dir` and `--context`. The context is `user`, `project:/path`, `profile:<id>` or `session:<session>:<branch>`. `grant` and `install` accept `--version`. `install --allow-ungranted` installs a module without activating it when no grant exists.

`grant` can also read a remote TUF repository, but `install` cannot. Pass `--repo-url <url>` and `--bootstrap-root <file>` instead of `--store-root` and `--pubkey`, with `--offline` to use cached metadata.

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
```

| Command | Description |
| --- | --- |
| `session list` | List saved sessions |
| `session export-v4` | Export a session as JSONL. Prints to stdout without `--out` |
| `session import-v4` | Import a session exported with `export-v4` |
| `session import-v3` | Import a session from the older `oh-my-soup` JSONL format |
| `session move` | Move a session between databases. Also accepts `--tx-id`, `--source-node-id`, `--dest-node-id` and `--new-writer-id` |
| `session recover-move` | Finish or roll back an interrupted move. Also accepts `--fallback-writer-id` |

The list, export and import commands accept `--data-dir`.

## Daemon

```bash
oms-next daemon serve --socket <path>
oms-next daemon ping --socket <path>
```

`serve` runs the coordination daemon on a Unix socket until it is interrupted. `ping` checks that it is running.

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
