# oms-next

OMS is a terminal coding agent written in Rust. This repo builds the `oms-next` binary. Providers, tools, memory and frontends are separate modules that you choose at build time.

## Install

Requires Rust 1.100.1. Cargo needs every module repo on disk, including the ones you do not enable, so clone them all next to each other:

```bash
for repo in oms-next oms-contracts oms-engine oms-platform \
  oms-provider-{openai,anthropic,google,bedrock,ollama,azure,vertex,openrouter,xai} \
  oms-tool-{files,shell,board,mcp-bridge,lsp,dap,re-disasm,ssh,browser,desktop} \
  oms-memory-mnemopi oms-observer-observational oms-middleware-core \
  oms-frontend-{tui,acp}; do
  git clone "https://github.com/Oh-My-Soup/$repo"
done
cd oms-next
```

Then run the installer. It installs to `~/.local/bin` and replaces `~/.config/oms-next/config.toml`. It keeps your [tool rules](docs/cli.md#tool-rules).

```bash
./install.sh                                # choose modules interactively
./install.sh --preset anthropic --release   # terminal UI, Anthropic, files, shell
./install.sh --modules tui,ollama,files     # exact list
```

Presets are `openai`, `anthropic`, `google`, `local` and `full`. Builds are debug unless you pass `--release`. See `./install.sh --help` for the other options.

The installer sets `tools = "standard"`, which loads only files, board and shell. For any other tool, run `oms-next module enable <alias>` afterwards.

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
oms-next run "Explain what this project does"          # run one turn without the UI
```

## Modules

Use the alias with `oms-next module enable` or `./install.sh --modules`. `oms-next module list` shows what is compiled in.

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
| `files` | [oms-tool-files](https://github.com/Oh-My-Soup/oms-tool-files) | Read files and list directories |
| `shell` | [oms-tool-shell](https://github.com/Oh-My-Soup/oms-tool-shell) | Run shell commands in the workspace |
| `board` | [oms-tool-board](https://github.com/Oh-My-Soup/oms-tool-board) | Task tracker (beads) and shared board for agents |
| `mcp` | [oms-tool-mcp-bridge](https://github.com/Oh-My-Soup/oms-tool-mcp-bridge) | MCP client library, adds no tools to a session yet |
| `lsp` | [oms-tool-lsp](https://github.com/Oh-My-Soup/oms-tool-lsp) | Code intelligence from the [language servers](docs/cli.md#language-servers-and-debug-adapters) in your config |
| `dap` | [oms-tool-dap](https://github.com/Oh-My-Soup/oms-tool-dap) | Debugging through the [debug adapters](docs/cli.md#language-servers-and-debug-adapters) in your config |
| `re-disasm` | [oms-tool-re-disasm](https://github.com/Oh-My-Soup/oms-tool-re-disasm) | Binary analysis and disassembly |
| `ssh` | [oms-tool-ssh](https://github.com/Oh-My-Soup/oms-tool-ssh) | Remote commands over SSH, on hosts in your `known_hosts` |
| `browser` | [oms-tool-browser](https://github.com/Oh-My-Soup/oms-tool-browser) | Browser automation, needs `OMS_BROWSER_CDP_URL` |
| `desktop` | [oms-tool-desktop](https://github.com/Oh-My-Soup/oms-tool-desktop) | Desktop control against an in-memory simulator |
| `mnemopi` | [oms-memory-mnemopi](https://github.com/Oh-My-Soup/oms-memory-mnemopi) | Local memory with ranked recall |
| `observational` | [oms-observer-observational](https://github.com/Oh-My-Soup/oms-observer-observational) | Session events over WebSocket, set `OMS_OBSERVER_WS_URL` to a `ws://` address |
| `middleware` | [oms-middleware-core](https://github.com/Oh-My-Soup/oms-middleware-core) | Tool gating in plan and explore modes |
| `tui` | [oms-frontend-tui](https://github.com/Oh-My-Soup/oms-frontend-tui) | Terminal UI, enabled by default |
| `acp` | [oms-frontend-acp](https://github.com/Oh-My-Soup/oms-frontend-acp) | Agent Client Protocol server for editors |

### Sandboxing and credentials

Native tools installed from a signed module store run in separate processes under Landlock and seccomp, with no network and no direct file access. They do not start if the kernel lacks support. Tools compiled into the binary run in the main process.

The commands of the `shell` tool run in a sandbox: they can write to the workspace, and have no network and no access to the rest of your home directory, except installed toolchains. A call can ask for more, which needs your approval. Language servers and debug adapters are confined too, unless you turn that off for one. The commands that `ssh` runs on another machine are not sandboxed. In the config you can turn the shell sandbox off, deny tools and restrict paths, see [tool rules](docs/cli.md#tool-rules).

API keys come from environment variables or the `~/.oms/agent` catalog. Bedrock also uses the AWS credential chain. Keys are not written to `config.toml`, and the active provider's key, if read from the environment, is redacted from prompts, model output, tool arguments and tool output. Keys shorter than 8 bytes are not redacted, because a placeholder key such as `local` would garble normal text.

The runtime uses small kernels checked with Verus. See [oms-engine](https://github.com/Oh-My-Soup/oms-engine) for what is proved.

## Documentation

- [Command line](docs/cli.md)
- [Terminal UI](docs/tui.md)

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
