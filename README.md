# oms-next

OMS is a terminal coding agent written in Rust. This repo builds the `oms-next` binary. Providers, tools, memory and frontends are separate modules that you choose at build time.

## Supported systems

OMS runs on Linux, macOS and Windows, on x64 and ARM64. Linux is used most. Support for macOS and Windows is new.

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Installer | `install.sh` | `install.sh` | `install.ps1` |
| Sandbox for store modules | Landlock and seccomp | Seatbelt, without a memory limit | AppContainer and job object |
| Sandbox for shell commands, language servers and debug adapters | Yes | Yes | No |
| Shell for commands | `/bin/sh` | `/bin/sh` | `bash.exe` of [Git for Windows](https://git-scm.com/download/win) |
| Packages in [oms-store-dev](https://github.com/Oh-My-Soup/oms-store-dev) | x86-64 | None yet | None yet |

`oms-next doctor` shows which sandbox your system has and what it enforces. If a sandbox is required and cannot be set up, the program is not started.

## Install

Requires Rust 1.100.1. On Windows you also need the C++ build tools of Visual Studio, and Git for Windows for the `shell` module. Cargo needs every module repo on disk, including the ones you do not enable, so clone them all next to each other:

```bash
for repo in oms-next oms-contracts oms-engine oms-platform \
  oms-auth oms-context-discovery oms-secrets oms-worktree oms-stats oms-session-ops \
  oms-provider-{openai,anthropic,google,bedrock,ollama,azure,vertex,openrouter,xai,copilot} \
  oms-tool-{files,edit,shell,board,mcp-bridge,lsp,dap,re-disasm,ssh,browser,desktop,web,git,forge,ast,docs,eval,interact} \
  oms-async-jobs oms-a2a oms-mesh \
  oms-memory-mnemopi oms-observer-observational oms-middleware-{core,advanced} \
  oms-frontend-{tui,acp,rpc}; do
  git clone "https://github.com/Oh-My-Soup/$repo"
done
cd oms-next
```

On Windows, run this in Git Bash.

### Linux and macOS

Run the installer. It installs to `~/.local/bin` and replaces `~/.config/oms-next/config.toml`. It keeps your [tool rules](docs/cli.md#tool-rules) and the `mesh_` keys.

```bash
./install.sh                                # choose modules interactively
./install.sh --preset anthropic --release   # terminal UI, Anthropic, files, shell
./install.sh --modules tui,ollama,files     # exact list
```

### Windows

Run the installer in PowerShell. It installs to `%LOCALAPPDATA%\Programs\oms-next\bin` and replaces `%APPDATA%\oms-next\config.toml`. It keeps your tool rules and the `mesh_` keys.

```powershell
.\install.ps1                              # choose modules interactively
.\install.ps1 -Preset anthropic -Release   # terminal UI, Anthropic, files, shell
.\install.ps1 -Modules "tui,ollama,files"  # exact list
```

If PowerShell does not run scripts, use `powershell -ExecutionPolicy Bypass -File .\install.ps1`. With the `shell` module, the installer asks whether commands may run without a sandbox, because Windows has none for them.

### Options

Presets are `openai`, `anthropic`, `google`, `local` and `full`. Builds are debug unless you pass `--release` or `-Release`. See `./install.sh --help` or `.\install.ps1 -Help` for the other options.

Both installers set `tools = "standard"`, which loads only files, edit, board, shell and mesh. For any other tool, run `oms-next module enable <alias>` afterwards.

You can also use Cargo directly. The default build has the terminal UI and no providers or tools.

```bash
cargo install --path . --features preset-bedrock
cargo install --path . --no-default-features --features frontend-tui,provider-openai,tool-files
```

## Quickstart

```bash
export ANTHROPIC_API_KEY=...
oms-next module enable anthropic files shell --apply   # save the choice and rebuild
oms-next doctor                                        # check modules, credentials and sandbox support
oms-next                                               # open the terminal UI
oms-next -c                                            # go on with the last session
oms-next run "Explain what this project does"          # run one turn without the UI
```

## Modules

Use the alias with `oms-next module enable` or the `--modules` option of the installer. `oms-next module list` shows what is compiled in.

| Alias | Repo | Purpose |
| --- | --- | --- |
| `openai` | [oms-provider-openai](https://github.com/Oh-My-Soup/oms-provider-openai) | OpenAI and compatible endpoints |
| `anthropic` | [oms-provider-anthropic](https://github.com/Oh-My-Soup/oms-provider-anthropic) | Anthropic Messages API |
| `google` | [oms-provider-google](https://github.com/Oh-My-Soup/oms-provider-google) | Google Gemini API |
| `bedrock` | [oms-provider-bedrock](https://github.com/Oh-My-Soup/oms-provider-bedrock) | Amazon Bedrock |
| `ollama` | [oms-provider-ollama](https://github.com/Oh-My-Soup/oms-provider-ollama) | Ollama |
| `azure` | [oms-provider-azure](https://github.com/Oh-My-Soup/oms-provider-azure) | Azure OpenAI |
| `vertex` | [oms-provider-vertex](https://github.com/Oh-My-Soup/oms-provider-vertex) | Gemini on Google Cloud Vertex AI |
| `openrouter` | [oms-provider-openrouter](https://github.com/Oh-My-Soup/oms-provider-openrouter) | OpenRouter |
| `xai` | [oms-provider-xai](https://github.com/Oh-My-Soup/oms-provider-xai) | xAI Grok |
| `copilot` | [oms-provider-copilot](https://github.com/Oh-My-Soup/oms-provider-copilot) | GitHub Copilot (public & Enterprise) |
| `files` | [oms-tool-files](https://github.com/Oh-My-Soup/oms-tool-files) | Read files and list directories |
| `edit` | [oms-tool-edit](https://github.com/Oh-My-Soup/oms-tool-edit) | Edit files, after a check that the agent knows their current content |
| `shell` | [oms-tool-shell](https://github.com/Oh-My-Soup/oms-tool-shell) | Run shell commands in the workspace |
| `board` | [oms-tool-board](https://github.com/Oh-My-Soup/oms-tool-board) | Task tracker (beads) and shared board for agents |
| `mcp` | [oms-tool-mcp-bridge](https://github.com/Oh-My-Soup/oms-tool-mcp-bridge) | MCP client library, adds no tools to a session yet |
| `lsp` | [oms-tool-lsp](https://github.com/Oh-My-Soup/oms-tool-lsp) | Code intelligence from the [language servers](docs/cli.md#language-servers-and-debug-adapters) in your config |
| `dap` | [oms-tool-dap](https://github.com/Oh-My-Soup/oms-tool-dap) | Debugging through the [debug adapters](docs/cli.md#language-servers-and-debug-adapters) in your config |
| `re-disasm` | [oms-tool-re-disasm](https://github.com/Oh-My-Soup/oms-tool-re-disasm) | Binary analysis and disassembly |
| `ssh` | [oms-tool-ssh](https://github.com/Oh-My-Soup/oms-tool-ssh) | Remote commands over SSH, on hosts in your `known_hosts` |
| `browser` | [oms-tool-browser](https://github.com/Oh-My-Soup/oms-tool-browser) | Browser automation & gated JavaScript evaluation (auto-launch or `OMS_BROWSER_CDP_URL`) |
| `desktop` | [oms-tool-desktop](https://github.com/Oh-My-Soup/oms-tool-desktop) | Desktop observation & gated computer use |
| `web` | [oms-tool-web](https://github.com/Oh-My-Soup/oms-tool-web) | SSRF-safe URL fetch and brokered multi-provider web search |
| `git` | [oms-tool-git](https://github.com/Oh-My-Soup/oms-tool-git) | Workspace-confined Git/Jujutsu VCS tool, selective hunk staging & conventional commits |
| `forge` | [oms-tool-forge](https://github.com/Oh-My-Soup/oms-tool-forge) | Brokered GitHub & GitLab forge tools (`github`, `gitlab`) |
| `ast` | [oms-tool-ast](https://github.com/Oh-My-Soup/oms-tool-ast) | Structural AST code search (`ast_grep`) and multi-file rewrite (`ast_edit`) |
| `docs` | [oms-tool-docs](https://github.com/Oh-My-Soup/oms-tool-docs) | Bounded readers for archives, PDF/Office docs, SQLite, JSON/YAML/TOML & media metadata |
| `eval` | [oms-tool-eval](https://github.com/Oh-My-Soup/oms-tool-eval) | Confined stateful Python/JavaScript eval kernels and pure-Rust sandboxed expression evaluator |
| `interact` | [oms-tool-interact](https://github.com/Oh-My-Soup/oms-tool-interact) | Interactive `ask` forms (isolated from approvals), session `todo` checklists & `notes` |
| `async-jobs` | [oms-async-jobs](https://github.com/Oh-My-Soup/oms-async-jobs) | Cross-turn async job manager, unified `wait` tool, job widgets & crash-safe schedules/heartbeats |
| `a2a` | [oms-a2a](https://github.com/Oh-My-Soup/oms-a2a) | Agent2Agent (A2A) v1.0.1 + v0.3.0 multi-binding client, server, tool & OMS mesh bridge |
| `mesh` | [oms-mesh](https://github.com/Oh-My-Soup/oms-mesh) | [Subagents](docs/cli.md#subagents) that work beside the agent and talk to each other, also on [other machines](docs/cli.md#other-machines) |
| `worktree` | [oms-worktree](https://github.com/Oh-My-Soup/oms-worktree) | Managed Git worktrees & CoW/reflink workspace isolation (`oms-next worktree`/`wt`) |
| `auth` | [oms-auth](https://github.com/Oh-My-Soup/oms-auth) | Encrypted credential store (`agent.db`) and multi-account OAuth/API-key pool |
| `secrets` | [oms-secrets](https://github.com/Oh-My-Soup/oms-secrets) | Reversible HMAC secret obfuscation, credential scanners & `@s:<name>` user vault |
| `context` | [oms-context-discovery](https://github.com/Oh-My-Soup/oms-context-discovery) | VCS-bounded `AGENTS.md`, skills, rules, and cache-split system prompts |
| `mnemopi` | [oms-memory-mnemopi](https://github.com/Oh-My-Soup/oms-memory-mnemopi) | Local memory with ranked recall |
| `observational` | [oms-observer-observational](https://github.com/Oh-My-Soup/oms-observer-observational) | Session events over WebSocket, set `OMS_OBSERVER_WS_URL` to a `ws://` address |
| `stats` | [oms-stats](https://github.com/Oh-My-Soup/oms-stats) | Cross-session SQLite usage rollups, USD/AIU tracking, offline tokenizer (`toks`) & `/trace` |
| `middleware` | [oms-middleware-core](https://github.com/Oh-My-Soup/oms-middleware-core) | Plan/explore/goal/prewalk mode gates, Shake compaction, TTSR rules, loop mode, LSP writethrough & board write-guard |
| `middleware-advanced` | [oms-middleware-advanced](https://github.com/Oh-My-Soup/oms-middleware-advanced) | Auto-thinking difficulty classifier, advisor reviewer, autolearn skills & vibe director mode |
| `session-ops` | [oms-session-ops](https://github.com/Oh-My-Soup/oms-session-ops) | Session importers, HTML export, anonymizer, FTS5 archive, service host, self-updater & skills registry |
| `tui` | [oms-frontend-tui](https://github.com/Oh-My-Soup/oms-frontend-tui) | Terminal UI, enabled by default |
| `acp` | [oms-frontend-acp](https://github.com/Oh-My-Soup/oms-frontend-acp) | Agent Client Protocol server for editors |
| `rpc` | [oms-frontend-rpc](https://github.com/Oh-My-Soup/oms-frontend-rpc) | Headless JSON-line embedding RPC server (`--mode rpc`) |

### Sandboxing and credentials

Native tools installed from a signed module store run in separate processes in the sandbox of the system, with no network and no direct access to your files. They do not start if the system cannot sandbox them. Tools compiled into the binary run in the main process.

The commands of the `shell` tool run in a sandbox: they can write to the workspace, and have no network and no access to the rest of your home directory, except installed toolchains. A call can ask for more, which needs your approval. Language servers and debug adapters are confined too, unless you turn that off for one. None of this exists on Windows: there a command, server or adapter runs only if you allow it to run without a sandbox. The commands that `ssh` runs on another machine are not sandboxed. In the config you can choose when you are asked, turn the shell sandbox off, deny tools and restrict paths, see [tool rules](docs/cli.md#tool-rules).

[Subagents](docs/cli.md#subagents) never have more rights than the agent that started them, and when they need an approval, you are asked too. They open no port unless you give them an address. Another machine can join only with an invitation from you, and what it starts on yours can only read the workspace.

API keys come from environment variables or the `~/.oms/agent` catalog. Without a provider on the command line or in `config.toml`, `oms-next` uses that catalog if it has a `models.yml`. If the catalog cannot be used, does not have the model that you ask for, or needs the `openai` module and your build lacks it, `oms-next` stops with an error instead of sending your prompts to another provider. To use another provider, name it with `--provider` or as `default_provider` in `config.toml`. A running session stays with its provider and server until you choose another model, see [providers and servers](docs/cli.md#providers-and-servers). Bedrock also uses the AWS credential chain. Keys are not written to `config.toml`, and the active provider's key, if read from the environment, is redacted from prompts, model output, tool arguments and tool output. Keys shorter than 8 bytes are not redacted, because a placeholder key such as `local` would garble normal text.

The runtime uses small kernels checked with Verus. See [oms-engine](https://github.com/Oh-My-Soup/oms-engine) for what is proved.

## Documentation

- [Command line](docs/cli.md)
- [Terminal UI](docs/tui.md)
- [Coding standards (RFC-0002)](docs/RFC-0002.md)
- [Governance and pull requests (RFC-0003)](docs/RFC-0003.md)

## Development

Requires Rust 1.100.1. Clone the repos listed under [Install](#install) next to this repo.

```bash
cargo test
```

Besides `oms-next`, the workspace has one crate:

| Crate | Purpose |
| --- | --- |
| `oms-e2e-acceptance` | End-to-end tests across the engine, both command line tools and the modules |

The end-to-end tests also need [oms-store-dev](https://github.com/Oh-My-Soup/oms-store-dev) next to this repo, and the WebAssembly target:

```bash
rustup target add wasm32-wasip2
cargo test --workspace
```

## License

[MIT](LICENSE)
