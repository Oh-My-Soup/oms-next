# `oms-next` (OMS v2)

**Lean-by-default, formally verified, pick-your-own-modules Rust coding agent.**

`oms-next` unifies the modular `Oh-My-Soup` v2 ecosystem under a strict **zero-bloat** design:

- **Lean by default (`default = ["frontend-tui"]`)**: only the Verus-verified core engine, Landlock + seccomp-BPF confinement supervisor, SQLite WAL session journal, lightweight local memory, signed store manager, static profile builder, and 1:1 `oh-my-soup` Ratatui graphical TUI are compiled in.
- **Zero unwanted SDKs or tools**: none of the 9 providers, 10 static tools, cognitive memory (`mnemopi`), trajectory observer (`observational`), middleware pack (`middleware-core`), or ACP IDE server (`frontend-acp`) are compiled into your binary until you opt in.
- **Dynamic out-of-process tools without recompiling**: every tool repo (`oms/tool-*`) can also be installed from signed local/TUF/OCI module stores and executed inside a fail-closed Linux Landlock + seccomp-BPF sandbox mediated by `ConfinedFsCapBroker`.
- **Zero-secret configuration**: `~/.config/oms-next/config.toml` (`0o600`) stores only module choices, model IDs, and UI preferences — API keys stay exclusively in environment variables or `~/.oms/agent/models.yml`, isolated inside `ScopedHttpCredentialBroker` and scrubbed by `StreamingLiteralRedactor`.

---

## Quickstart

### 1. Interactive Zero-Bloat Installer (Recommended)

```bash
# Guided picker — select ONLY the providers, tools, memory & frontends you want
./install.sh

# Or pick a lean preset directly
./install.sh --minimal                              # Core + 1:1 TUI only (zero extra SDKs)
./install.sh --preset anthropic --release           # TUI + Anthropic + files + shell (release)
./install.sh --preset openai                        # TUI + OpenAI + files
./install.sh --preset google                        # TUI + Google Gemini + files
./install.sh --preset local                         # TUI + Ollama + files + board/beads + mnemopi
./install.sh --modules tui,anthropic,files,board    # Exact custom combination
```

### 2. Direct Cargo Install

```bash
# Lean default (core + 1:1 TUI only)
cargo install --path . --root "$HOME/.local" --force

# Exact custom subset (zero bloat)
cargo install --path . --no-default-features \
  --features frontend-tui,provider-anthropic,tool-files,tool-board,memory-mnemopi \
  --root "$HOME/.local" --force

# Everything enabled (all 24 optional modules)
cargo install --path . --features full --root "$HOME/.local" --force
```

### 3. Guided Setup & Rebuilding Modules Anytime

```bash
oms-next init                                       # Interactive wizard -> ~/.config/oms-next/config.toml
oms-next doctor                                     # Check Verus kernels, confinement, providers & modules
oms-next module list                                # See all 24 opt-in modules (compiled vs available)
oms-next module enable anthropic files board --apply
oms-next module disable browser --apply
oms-next                                            # Launch the 1:1 interactive TUI
```

---

## Modular Ecosystem (24 Opt-In Repositories)

Every optional repository in `Oh-My-Soup` maps 1:1 to a Cargo feature flag in `oms-next/Cargo.toml`:

### Slot 1 — Providers (9 opt-in repos)

| Feature | Alias | Repository | Description |
| --- | --- | --- | --- |
| `provider-openai` | `openai` | `oms-provider-openai` | OpenAI Responses & Chat Completions + `~/.oms/agent` catalog compat |
| `provider-anthropic` | `anthropic` / `claude` | `oms-provider-anthropic` | Anthropic Messages API (Claude, extended thinking, prompt caching) |
| `provider-google` | `google` / `gemini` | `oms-provider-google` | Google Gemini API (streaming, thought signatures, function calls) |
| `provider-bedrock` | `bedrock` | `oms-provider-bedrock` | AWS Bedrock Converse Stream (pure-Rust SigV4 + binary EventStream) |
| `provider-ollama` | `ollama` | `oms-provider-ollama` | Ollama native local `/api/chat` NDJSON streaming |
| `provider-azure` | `azure` | `oms-provider-azure` | Azure OpenAI Responses (deployment map, Entra ID & API key) |
| `provider-vertex` | `vertex` | `oms-provider-vertex` | Google Cloud Vertex AI Gemini (regional & global endpoints) |
| `provider-openrouter` | `openrouter` | `oms-provider-openrouter` | OpenRouter unified gateway (routing prefs, keepalives, cost tracking) |
| `provider-xai` | `xai` / `grok` | `oms-provider-xai` | xAI Grok API (regional endpoints, conversation affinity) |

### Slot 3 — Tools (10 opt-in repos; also dynamically loadable from signed stores)

| Feature | Alias | Repository | Dynamic Store ID | Description |
| --- | --- | --- | --- | --- |
| `tool-files` | `files` | `oms-tool-files` | `oms/tool-files` | Workspace file read/list mediated via `ConfinedFsCapBroker` |
| `tool-shell` | `shell` | `oms-tool-shell` | `oms/tool-shell` | Approval-gated workspace shell & process execution |
| `tool-board` | `board` / `beads` | `oms-tool-board` | `oms/tool-board` | Verus-verified Beads task DAG & governed multi-agent blackboard |
| `tool-mcp-bridge` | `mcp` | `oms-tool-mcp-bridge` | `oms/tool-mcp-bridge` | Confined Model Context Protocol (MCP) server bridge |
| `tool-lsp` | `lsp` | `oms-tool-lsp` | `oms/tool-lsp` | Language Server Protocol (LSP) workspace code intelligence |
| `tool-dap` | `dap` | `oms-tool-dap` | `oms/tool-dap` | Debug Adapter Protocol (DAP) step debugging |
| `tool-re-disasm` | `re-disasm` | `oms-tool-re-disasm` | `oms/tool-re-disasm` | Binary disassembly & reverse-engineering SQL analysis tool |
| `tool-ssh` | `ssh` | `oms-tool-ssh` | `oms/tool-ssh` | Confined SSH remote execution with brokered identity handles |
| `tool-browser` | `browser` | `oms-tool-browser` | `oms/tool-browser` | Origin-gated headless CDP browser automation |
| `tool-desktop` | `desktop` | `oms-tool-desktop` | `oms/tool-desktop` | Coordinate-safe desktop observation & gated computer use |

### Slots 2, 4 & 6 — Memory, Observer, Middleware & Frontends (5 opt-in repos)

| Feature | Alias | Repository | Description |
| --- | --- | --- | --- |
| `memory-mnemopi` | `mnemopi` | `oms-memory-mnemopi` | Verus-backed Mnemopi cognitive memory (SQLite FTS5, 5-voice RRF, belief ledger) |
| `observer-observational` | `observational` | `oms-observer-observational` | Non-blocking redacted trajectory observer & WebSocket ingest |
| `middleware-core` | `middleware` | `oms-middleware-core` | Execution mode gates (`normal`/`plan`/`explore`), ShakeCompaction & TTSR rules |
| `frontend-tui` | `tui` | `oms-frontend-tui` | 1:1 `oh-my-soup` Ratatui graphical terminal UI & R16 approval dock *(default)* |
| `frontend-acp` | `acp` | `oms-frontend-acp` | Agent Client Protocol (ACP) JSON-RPC 2.0 IDE server |

---

## CLI Commands

Global flags: `--json` (machine-readable JSON output), `--config <path>` (custom config file).

```bash
# Interactive TUI (default when running bare `oms-next`)
oms-next
oms-next tui --provider anthropic --model claude-sonnet-4-5 --effort high --theme dark --shape band
oms-next tui --offline --theme amethyst --shape claude

# Setup, diagnostics & zero-bloat module management
oms-next init [--yes] [--apply] [--release] [--modules <csv>] [--provider <p>] [--model <m>]
oms-next doctor [--workspace <dir>] [--data-dir <dir>] [--json]
oms-next module list
oms-next module enable <mods...> [--apply] [--release]
oms-next module disable <mods...> [--apply] [--release]
oms-next module apply [--release]

# Single durable turn (streams assistant output live, or --json for automation)
oms-next run "Explain the confinement boundary in this repo" --tools safe --effort medium --auto-approve

# Provider, tool, memory & Beads DAG inspection
oms-next providers [--json]
oms-next tools [--json]
oms-next memory status [--workspace <dir>] [--scope user|project]
oms-next memory recall "confinement policy" --limit 5 [--workspace <dir>] [--scope user|project]
oms-next beads list
oms-next beads ready
oms-next beads add "Implement feature X" --priority 1 --actor alice
oms-next beads claim bd-1 --actor alice
oms-next beads dep bd-2 bd-1
oms-next beads close bd-1 --reason "Done"

# IDE Agent Client Protocol (requires `frontend-acp`)
oms-next acp --workspace . --tools standard

# Signed module stores, sessions, daemon & custom static profile builds
oms-next store init-dev --store-dir <dir> --key-out <key> --pubkey-out <pub> --trust-root <id>
oms-next store publish-dev --store-dir <dir> --key-file <key> --trust-root <id> --manifest <toml> --binary <bin>
oms-next store grant --data-dir <dir> --store-root <dir> --pubkey <hex> --trust-root <id> --module <id> --context user
oms-next store install <module-id> --data-dir <dir> --store-root <dir> --pubkey <hex> --trust-root <id>
oms-next store verify <module-id> --data-dir <dir>
oms-next store profile --data-dir <dir>

oms-next session list [--data-dir <dir>] [--limit 100] [--offset 0]
oms-next session import-v3 --data-dir <dir> --jsonl <file> --session-id <n>
oms-next session export-v4 --data-dir <dir> --session-id <n> [--out <file>]
oms-next session import-v4 --data-dir <dir> --jsonl <file>
oms-next session move --source-db <db> --dest-db <db> --coordinator-db <db> --session-id <n>
oms-next session recover-move --source-db <db> --dest-db <db> --coordinator-db <db> --tx-id <n>

oms-next daemon serve --socket <path>
oms-next daemon ping --socket <path>

oms-next build --profile <oms-profile.toml> --output <dir> [--tcb-opt-in <toml>] [--compile] [--release]
```

---

## Interactive TUI Slash Commands & Input UX

Inside `oms-next` (`frontend-tui`), the composer supports 1:1 `oh-my-soup` slash commands, 4 built-in themes (`dark`, `light`, `alabaster`, `amethyst`), and 8 composer shapes (`band`, `box`, `claude`, `pi`, `borderless`, `rule`, `field`, `rail`). Visual changes via `/theme` and `/shape` persist strictly to the active `--config <path>` file (or `~/.config/oms-next/config.toml` when `--config` is not specified).

| Command | Action |
| --- | --- |
| `/model [spec]` | Inspect or live hot-swap active provider, model, or reasoning effort (`provider/model[:effort]`, bare model ID, or effort level `off\|minimal\|low\|medium\|high\|xhigh`) |
| `/provider` | List compiled & configured providers or switch active provider |
| `/theme [name]` | Switch & persist TUI theme (`dark`, `light`, `alabaster`, `amethyst`) |
| `/shape [name]` | Switch & persist composer frame (`band`, `box`, `claude`, `pi`, `borderless`, `rule`, `field`, `rail`) |
| `/mode [normal\|plan\|explore]` | Switch execution mode gate (`normal`, `plan`, `explore`) |
| `/plan` / `/goal` | Inspect or set active plan / session goal |
| `/tools` | Inspect active built-in & store-loaded confined tools |
| `/memory [status\|recall <query>]` | Inspect workspace/user-scoped memory status (entries, notes, FTS count, active scope) or execute recall against `mnemopi` / `local` memory |
| `/beads [list\|ready\|add\|claim\|close\|dep ...]` | Inspect or mutate the workspace Verus-verified Beads task DAG (`tool-board`) |
| `/board [status\|post\|dibs\|drop\|halt\|unhalt\|rollup ...]` | Inspect or coordinate on the governed multi-agent blackboard (`tool-board`) |
| `/doctor` / `/status` / `/session` | Inspect runtime health, confinement, Verus kernel linkage/integration & session metadata |
| `/compact` | Compact session transcript context via Verus-verified `oms-compaction-kernel` (minimal `ShakeCompaction` stage & atomic exchange-preserving cut) |
| `/clear` / `/expand` | Clear transcript viewport or toggle expanded tool/thinking output |
| `/btw <question>` | Ask an ephemeral side-channel question (dedicated `/btw` composer border accent; keeps the main conversation thread clean) |
| `/help` / `/quit` | Show slash command reference or exit cleanly |

### Keyboard Shortcuts & Composer Input

| Key / Input | Action |
| --- | --- |
| `Shift+Tab` | Cycle reasoning / thinking effort level live (immediately updates powerline chrome and active `/model` effort) |
| `Ctrl+J` (also `Shift+Enter` / `Alt+Enter`) | Insert a newline inside a multi-line prompt without submitting |
| `Ctrl+W` (also `Ctrl+Backspace` / `Alt+Backspace`) | Delete the previous word in the composer |
| **Bracketed Paste** | Captures multi-line clipboard pastes atomically in terminal bracketed-paste mode, sanitizes control/escape sequences, and inserts them without prematurely submitting |
| `Ctrl+O` | Toggle expanded tool output and reasoning panels |
| `Ctrl+C` | Cancel active turn or exit cleanly (RAII `TerminalGuard` always disables bracketed paste and restores raw mode & alternate screen) |

---

## Formal Verification & Security Guarantees

`oms-next` is backed by **8 Verus-verified Rust kernels (1,315 machine-checked proofs)**:

5 core kernels are **always linked and executed in the core runtime path** even in lean `--no-default-features` builds, and the 3 opt-in kernels are genuinely linked and executed inside their opt-in module crates when enabled. Run `oms-next doctor` (or `oms-next doctor --json`) to inspect `total_kernels`, `linked_kernels`, and `integrated_in_runtime_path` truthfully for your active binary.

| Kernel Crate | Linked & Active When | Runtime Consumer | Machine-Checked Guarantees |
| --- | --- | --- | --- |
| `oms-kernel` | Always (core) | `oms-runtime` | Session state machine, tool-call barrier, capability admission, delegation non-amplification, TOCTOU-free approvals |
| `oms-move-kernel` | Always (core) | `oms-storage-sqlite` | Atomic two-phase commit (2PC) fenced cross-node session migration |
| `oms-redaction-kernel` | Always (core) | `oms-security-runtime` | Streaming bounded-literal secret redaction (no chunk-split secret leaks) |
| `oms-store-kernel` | Always (core) | `oms-store` | TUF metadata monotonicity, archive path safety, anti-shadowing & reserved-name guards |
| `oms-compaction-kernel` | Always (core) + `middleware-core` / `tool-desktop` | `oms-runtime` (compaction), `oms-middleware-core` (`ShakeCompaction`), `oms-tool-desktop` (`coords`) | 80% hysteresis non-oscillation, minimal `ShakeCompaction` stages, atomic exchange-preserving transcript cuts & coordinate scaling |
| `oms-beads-kernel` | `tool-board` (opt-in) | `oms-tool-board` | Strict Beads DAG acyclicity, atomic CAS claims, exact-minimum critical-path priority inheritance (`131` proofs), character paging bounds |
| `oms-board-kernel` | `tool-board` (opt-in) | `oms-tool-board` | Monotonic blackboard watermarks, exclusive hierarchical `DIBS` turf locking, `HALT` write-blocking & epistemic standing |
| `oms-mnemopi-kernel` | `memory-mnemopi` (opt-in) | `oms-memory-mnemopi` | 5-voice Reciprocal Rank Fusion (RRF), belief ledger consistency, recall suppression & conservative reward counters |

Additional defense-in-depth invariants:
- **`#![forbid(unsafe_code)]`** across `oms-next` and all core runtime/storage/store crates.
- **Fail-closed OS confinement (`oms-confinement`)**: Linux Landlock LSM + `PR_SET_NO_NEW_PRIVS` + seccomp-BPF + `setrlimit` + FD hygiene + PGID `SIGKILL` cleanup for every out-of-process tool.
- **Physically separated approval channel (R16)**: tool capability approvals flow through `TrustedApprovalChannel` (`TrustedTuiApprovalChannel` in the TUI), never through untrusted prompt/event streams.
- **Origin-bound credential isolation (R19)**: provider API keys live solely inside `ScopedHttpCredentialBroker` with `RedirectPolicy::DenyAll` and are scrubbed on all outputs via `StreamingLiteralRedactor`.
- **`$HOME` workspace protection**: launching bare `oms-next` directly inside `$HOME` runs in `UserGlobal` scope without exposing `$HOME` as a writable tool root.
