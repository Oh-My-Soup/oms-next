#!/usr/bin/env bash
# oms-next — Interactive zero-bloat installer
# Builds ONLY the core engine + the exact modules you choose.

set -euo pipefail

case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    printf 'error: use install.ps1 on Windows:\n' >&2
    printf '  powershell -ExecutionPolicy Bypass -File install.ps1\n' >&2
    exit 1
    ;;
esac

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PREFIX="${HOME}/.local"
RELEASE=0
NON_INTERACTIVE=0
DRY_RUN=0
EXPLICIT_SELECTION=0
SELECTED_FEATURES=""

ALL_PROVIDER_FEATURES=(
  provider-openai
  provider-anthropic
  provider-google
  provider-bedrock
  provider-ollama
  provider-azure
  provider-vertex
  provider-openrouter
  provider-xai
  provider-copilot
)

ALL_TOOL_FEATURES=(
  tool-files
  tool-edit
  tool-shell
  tool-board
  tool-mcp-bridge
  tool-lsp
  tool-dap
  tool-re-disasm
  tool-ssh
  tool-browser
  tool-desktop
  tool-web
  tool-git
  tool-forge
  tool-ast
  tool-docs
  tool-eval
  tool-interact
  async-jobs
  a2a
  mesh
)

ALL_FEATURES=(
  "${ALL_PROVIDER_FEATURES[@]}"
  "${ALL_TOOL_FEATURES[@]}"
  auth
  secrets
  context-discovery
  memory-mnemopi
  observer-observational
  stats
  middleware-core
  middleware-advanced
  worktree
  session-ops
  frontend-tui
  frontend-acp
  frontend-rpc
)

usage() {
  cat <<'EOF'
oms-next installer — lean-by-default, pick-your-own-modules Rust coding agent

Usage:
  ./install.sh [OPTIONS]

Options:
  --minimal                     Install lean default (core + 1:1 TUI only, zero extra SDKs)
  --modules <csv>               Comma-separated modules or Cargo features to compile in
                                (e.g. tui,anthropic,files,board,mnemopi)
  --preset <name>               Use a curated preset:
                                  openai     (tui, provider-openai, tool-files)
                                  anthropic  (tui, provider-anthropic, tool-files, tool-shell)
                                  google     (tui, provider-google, tool-files)
                                  local      (tui, provider-ollama, tool-files, tool-board, memory-mnemopi)
                                  full       (all 44 optional modules)
  --release                     Build optimized release binary (default: fast debug build)
  --prefix <dir>                Install prefix (default: $HOME/.local)
  --non-interactive, -y, --yes  Skip interactive prompts
  --dry-run                     Print resolved config and cargo command without installing
  -h, --help                    Show this help message

Examples:
  ./install.sh                                          # Interactive zero-bloat module picker
  ./install.sh --minimal                                # Lean core + TUI only
  ./install.sh --preset anthropic --release             # Anthropic + files + shell (release)
  ./install.sh --modules tui,ollama,files,mnemopi       # Exact custom lean build
EOF
}

resolve_module_token() {
  local raw
  raw="$(printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
  case "$raw" in
    "") return 0 ;;
    none|off) return 0 ;;
    all-providers) printf '%s\n' "${ALL_PROVIDER_FEATURES[@]}" ;;
    all-tools) printf '%s\n' "${ALL_TOOL_FEATURES[@]}" ;;
    full|all) printf '%s\n' "${ALL_FEATURES[@]}" ;;

    openai|provider-openai|oms-provider-openai) printf '%s\n' "provider-openai" ;;
    anthropic|claude|provider-anthropic|oms-provider-anthropic) printf '%s\n' "provider-anthropic" ;;
    google|gemini|provider-google|oms-provider-google) printf '%s\n' "provider-google" ;;
    bedrock|provider-bedrock|oms-provider-bedrock) printf '%s\n' "provider-bedrock" ;;
    ollama|provider-ollama|oms-provider-ollama) printf '%s\n' "provider-ollama" ;;
    azure|provider-azure|oms-provider-azure) printf '%s\n' "provider-azure" ;;
    vertex|provider-vertex|oms-provider-vertex) printf '%s\n' "provider-vertex" ;;
    openrouter|provider-openrouter|oms-provider-openrouter) printf '%s\n' "provider-openrouter" ;;
    xai|grok|provider-xai|oms-provider-xai) printf '%s\n' "provider-xai" ;;
    copilot|github-copilot|provider-copilot|oms-provider-copilot) printf '%s\n' "provider-copilot" ;;

    files|tool-files|oms-tool-files|oms/tool-files) printf '%s\n' "tool-files" ;;
    edit|hashline|tool-edit|oms-tool-edit|oms/tool-edit) printf '%s\n' "tool-edit" ;;
    shell|tool-shell|oms-tool-shell|oms/tool-shell) printf '%s\n' "tool-shell" ;;
    board|beads|tool-board|oms-tool-board|oms/tool-board) printf '%s\n' "tool-board" ;;
    mcp|mcp-bridge|tool-mcp-bridge|oms-tool-mcp-bridge|oms/tool-mcp-bridge) printf '%s\n' "tool-mcp-bridge" ;;
    lsp|tool-lsp|oms-tool-lsp|oms/tool-lsp) printf '%s\n' "tool-lsp" ;;
    dap|tool-dap|oms-tool-dap|oms/tool-dap) printf '%s\n' "tool-dap" ;;
    re-disasm|tool-re-disasm|oms-tool-re-disasm|oms/tool-re-disasm) printf '%s\n' "tool-re-disasm" ;;
    ssh|tool-ssh|oms-tool-ssh|oms/tool-ssh) printf '%s\n' "tool-ssh" ;;
    browser|tool-browser|oms-tool-browser|oms/tool-browser) printf '%s\n' "tool-browser" ;;
    desktop|tool-desktop|oms-tool-desktop|oms/tool-desktop) printf '%s\n' "tool-desktop" ;;
    web|web-search|fetch|tool-web|oms-tool-web|oms/tool-web) printf '%s\n' "tool-web" ;;
    git|commit|tool-git|oms-tool-git|oms/tool-git) printf '%s\n' "tool-git" ;;
    forge|github|gitlab|tool-forge|oms-tool-forge|oms/tool-forge) printf '%s\n' "tool-forge" ;;
    ast|ast-grep|ast-edit|tool-ast|oms-tool-ast|oms/tool-ast) printf '%s\n' "tool-ast" ;;
    docs|markit|tool-docs|oms-tool-docs|oms/tool-docs) printf '%s\n' "tool-docs" ;;
    eval|tool-eval|oms-tool-eval|oms/tool-eval) printf '%s\n' "tool-eval" ;;
    interact|ask|todo|notes|tool-interact|oms-tool-interact|oms/tool-interact) printf '%s\n' "tool-interact" ;;
    async-jobs|jobs|wait|scheduler|schedule|heartbeat|oms-async-jobs|oms/async-jobs) printf '%s\n' "async-jobs" ;;
    a2a|agent2agent|oms-a2a) printf '%s\n' "a2a" ;;
    mesh|swarm|oms-mesh) printf '%s\n' "mesh" ;;

    worktree|wt|oms-worktree) printf '%s\n' "worktree" ;;
    auth|oms-auth) printf '%s\n' "auth" ;;
    secrets|oms-secrets) printf '%s\n' "secrets" ;;
    context|context-discovery|oms-context-discovery) printf '%s\n' "context-discovery" ;;
    mnemopi|memory-mnemopi|oms-memory-mnemopi) printf '%s\n' "memory-mnemopi" ;;
    observational|observer-observational|oms-observer-observational) printf '%s\n' "observer-observational" ;;
    stats|toks|trace|oms-stats) printf '%s\n' "stats" ;;
    middleware|middleware-core|oms-middleware-core) printf '%s\n' "middleware-core" ;;
    middleware-advanced|advisor|autolearn|auto-thinking|vibe|oms-middleware-advanced) printf '%s\n' "middleware-advanced" ;;
    session-ops|importers|export-html|anonymize|archive|service-host|updater|skills|oms-session-ops) printf '%s\n' "session-ops" ;;
    tui|frontend-tui|oms-frontend-tui) printf '%s\n' "frontend-tui" ;;
    acp|frontend-acp|oms-frontend-acp) printf '%s\n' "frontend-acp" ;;
    rpc|frontend-rpc|oms-frontend-rpc) printf '%s\n' "frontend-rpc" ;;
    *)
      printf 'error: unknown module `%s`\n' "$1" >&2
      printf 'Run `./install.sh --help` or `oms-next module list` for valid module names.\n' >&2
      exit 1
      ;;
  esac
}

normalize_csv_features() {
  local csv="$1"
  local -a tokens=()
  local -a resolved=()
  IFS=',' read -r -a tokens <<< "$csv"
  local tok names line
  # An empty array counts as unset in the bash of macOS.
  for tok in ${tokens[@]+"${tokens[@]}"}; do
    names="$(resolve_module_token "$tok")" || exit 1
    while IFS= read -r line; do
      [ -n "$line" ] && resolved+=("$line")
    done <<< "$names"
  done
  if [ "${#resolved[@]}" -eq 0 ]; then
    printf ''
    return 0
  fi
  printf '%s\n' "${resolved[@]}" | LC_ALL=C sort -u | paste -sd ',' -
}

has_feature() {
  local csv="$1"
  local feat="$2"
  case ",${csv}," in
    *",${feat},"*) return 0 ;;
    *) return 1 ;;
  esac
}

prompt_line() {
  local message="$1"
  local default_val="$2"
  local reply=""
  printf '%s [%s]: ' "$message" "$default_val" >&2
  if ! IFS= read -r reply; then
    reply=""
  fi
  if [ -z "${reply// }" ]; then
    printf '%s' "$default_val"
  else
    printf '%s' "$reply"
  fi
}

prompt_yn() {
  local message="$1"
  local default_yn="$2"
  local hint
  if [ "$default_yn" = "y" ]; then
    hint="Y/n"
  else
    hint="y/N"
  fi
  local reply=""
  printf '%s [%s]: ' "$message" "$hint" >&2
  if ! IFS= read -r reply; then
    reply=""
  fi
  reply="$(printf '%s' "$reply" | tr '[:upper:]' '[:lower:]' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
  if [ -z "$reply" ]; then
    [ "$default_yn" = "y" ]
    return
  fi
  case "$reply" in
    y|yes|1|true) return 0 ;;
    *) return 1 ;;
  esac
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --minimal)
      EXPLICIT_SELECTION=1
      SELECTED_FEATURES="frontend-tui"
      shift
      ;;
    --modules)
      [ "$#" -ge 2 ] || { printf 'error: --modules requires a value\n' >&2; exit 1; }
      EXPLICIT_SELECTION=1
      SELECTED_FEATURES="$2"
      shift 2
      ;;
    --preset)
      [ "$#" -ge 2 ] || { printf 'error: --preset requires a value\n' >&2; exit 1; }
      EXPLICIT_SELECTION=1
      case "$(printf '%s' "$2" | tr '[:upper:]' '[:lower:]')" in
        openai)
          SELECTED_FEATURES="frontend-tui,provider-openai,tool-files"
          ;;
        anthropic)
          SELECTED_FEATURES="frontend-tui,provider-anthropic,tool-files,tool-shell"
          ;;
        google)
          SELECTED_FEATURES="frontend-tui,provider-google,tool-files"
          ;;
        local)
          SELECTED_FEATURES="frontend-tui,provider-ollama,tool-files,tool-board,memory-mnemopi"
          ;;
        full)
          SELECTED_FEATURES="full"
          ;;
        *)
          printf 'error: unknown preset `%s` (expected openai, anthropic, google, local, or full)\n' "$2" >&2
          exit 1
          ;;
      esac
      shift 2
      ;;
    --release)
      RELEASE=1
      shift
      ;;
    --prefix)
      [ "$#" -ge 2 ] || { printf 'error: --prefix requires a directory\n' >&2; exit 1; }
      PREFIX="$2"
      shift 2
      ;;
    --non-interactive|-y|--yes)
      NON_INTERACTIVE=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf 'error: unknown option `%s`\n' "$1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

if [ "$EXPLICIT_SELECTION" -eq 0 ] && [ "$NON_INTERACTIVE" -eq 0 ]; then
  cat <<'BANNER' >&2

╔══════════════════════════════════════════════════════════════════╗
║  oms-next — Zero-Bloat Modular Installer                         ║
║  Core verified engine + sandbox + SQLite WAL always on            ║
║  Pick ONLY the providers, tools, memory & frontends you want.    ║
╚══════════════════════════════════════════════════════════════════╝

BANNER

  picked=()

  printf '1) Providers (comma-separated, `none`, or `all-providers`):\n' >&2
  printf '   openai, anthropic, google, bedrock, ollama, azure, vertex, openrouter, xai, copilot\n' >&2
  prov_choice="$(prompt_line '   Select providers' 'none')"
  if [ "$prov_choice" != "none" ]; then
    picked+=("$prov_choice")
  fi

  printf '\n2) Cognitive Memory:\n' >&2
  printf '   Lightweight `local` SQLite memory is always included with zero extra deps.\n' >&2
  if prompt_yn '   Enable Verus-backed `mnemopi` cognitive memory (FTS5 + 5-voice RRF + belief ledger)?' 'n'; then
    picked+=("memory-mnemopi")
  fi

  printf '\n3) Trajectory Observer:\n' >&2
  if prompt_yn '   Enable `observational` redacted trajectory observer?' 'n'; then
    picked+=("observer-observational")
  fi

  printf '\n4) Middleware:\n' >&2
  if prompt_yn '   Enable `middleware-core` (plan/explore/goal/prewalk mode gates, Shake, TTSR, loop)?' 'n'; then
    picked+=("middleware-core")
  fi
  if prompt_yn '   Enable `middleware-advanced` (auto-thinking, advisor, autolearn, vibe)?' 'n'; then
    picked+=("middleware-advanced")
  fi

  printf '\n5) Static Tools (comma-separated, `none`, or `all-tools`):\n' >&2
  printf '   files, edit, shell, board, mcp, lsp, dap, re-disasm, ssh, browser, desktop, web,\n' >&2
  printf '   git, forge, ast, docs, eval, interact, async-jobs, a2a, mesh\n' >&2
  printf '   (Tip: all but mcp, a2a, and mesh can also be installed dynamically from signed stores without compiling them in.)\n' >&2
  tool_choice="$(prompt_line '   Select static tools' 'none')"
  if [ "$tool_choice" != "none" ]; then
    picked+=("$tool_choice")
  fi

  printf '\n6) Auth, Secrets, Context & Operations:\n' >&2
  if prompt_yn '   Enable encrypted `oms-auth` credential store (`auth`)?' 'n'; then
    picked+=("auth")
  fi
  if prompt_yn '   Enable reversible `oms-secrets` obfuscator & user vault (`secrets`)?' 'n'; then
    picked+=("secrets")
  fi
  if prompt_yn '   Enable VCS-bounded `oms-context-discovery` (`AGENTS.md`, skills, rules)?' 'n'; then
    picked+=("context-discovery")
  fi
  if prompt_yn '   Enable `oms-worktree` managed Git/CoW worktrees (`worktree`)?' 'n'; then
    picked+=("worktree")
  fi
  if prompt_yn '   Enable `oms-stats` usage rollups, offline tokenizer & trace (`stats`)?' 'n'; then
    picked+=("stats")
  fi
  if prompt_yn '   Enable `oms-session-ops` import/export-html/anonymize/archive/updater/skills (`session-ops`)?' 'n'; then
    picked+=("session-ops")
  fi

  printf '\n7) Frontends:\n' >&2
  if prompt_yn '   Enable 1:1 `oh-my-soup` graphical TUI (`frontend-tui`)?' 'y'; then
    picked+=("frontend-tui")
  fi
  if prompt_yn '   Enable ACP JSON-RPC 2.0 IDE server (`frontend-acp`)?' 'n'; then
    picked+=("frontend-acp")
  fi
  if prompt_yn '   Enable headless JSON-line embedding RPC server (`frontend-rpc`)?' 'n'; then
    picked+=("frontend-rpc")
  fi

  if [ "$RELEASE" -eq 0 ]; then
    printf '\n8) Build Profile:\n' >&2
    if prompt_yn '   Compile optimized `--release` binary? (N = fast local debug build)' 'n'; then
      RELEASE=1
    fi
  fi

  # An empty array counts as unset in the bash of macOS.
  SELECTED_FEATURES="$(IFS=','; printf '%s' "${picked[*]-}")"
elif [ "$EXPLICIT_SELECTION" -eq 0 ] && [ "$NON_INTERACTIVE" -eq 1 ]; then
  SELECTED_FEATURES="frontend-tui"
fi

FEATURES="$(normalize_csv_features "$SELECTED_FEATURES")"

# Determine config path & write secret-free ~/.config/oms-next/config.toml (mode 0600)
# Like oms-next, ignore a relative path in XDG_CONFIG_HOME.
case "${XDG_CONFIG_HOME:-}" in
  /*) CONFIG_DIR="${XDG_CONFIG_HOME}/oms-next" ;;
  *) CONFIG_DIR="${HOME}/.config/oms-next" ;;
esac
CONFIG_PATH="${CONFIG_DIR}/config.toml"

MEMORY_SETTING="local"
if has_feature "$FEATURES" "memory-mnemopi"; then
  MEMORY_SETTING="mnemopi"
fi

OBSERVER_SETTING="off"
if has_feature "$FEATURES" "observer-observational"; then
  OBSERVER_SETTING="observational"
fi

format_toml_modules() {
  if [ -z "$FEATURES" ]; then
    printf '[]'
    return
  fi
  local -a arr=()
  IFS=',' read -r -a arr <<< "$FEATURES"
  local out="["
  local i
  for i in "${!arr[@]}"; do
    if [ "$i" -gt 0 ]; then
      out+=", "
    fi
    out+="\"${arr[$i]}\""
  done
  out+="]"
  printf '%s' "$out"
}

MODULES_TOML="$(format_toml_modules)"
ESCAPED_SOURCE_DIR="${SCRIPT_DIR//\\/\\\\}"
ESCAPED_SOURCE_DIR="${ESCAPED_SOURCE_DIR//\"/\\\"}"

# Print the tool rules and the mesh of the old config, so that a new install does not drop them.
kept_tool_rules() {
  [ -f "$CONFIG_PATH" ] || return 0
  awk '
    # The nesting of brackets at the end of `line`, without those in strings and comments.
    function depth_after(line, depth,    pos, char, quote) {
      quote = ""
      for (pos = 1; pos <= length(line); pos++) {
        char = substr(line, pos, 1)
        if (quote != "") {
          if (char == "\\" && quote == "\"") pos++
          else if (char == quote) quote = ""
        } else if (char == "\"" || char == "\047") quote = char
        else if (char == "#") break
        else if (char == "[") depth++
        else if (char == "]") depth--
      }
      return depth
    }
    depth == 0 && /^[ \t]*\[/ {
      in_table = 1
      kept = /^[ \t]*(\[\[[ \t]*(language_servers|debug_adapters)[ \t]*\]\]|\[[ \t]*mcp[ \t]*\])/
    }
    {
      if (depth == 0 && !in_table) kept = /^[ \t]*(data_dir|allow_home|approval_mode|denied_tools|restricted_paths|shell_sandbox|shell_program|ssh_hosts|browser_origins|browser_public_subresources|mesh_listen|mesh_control_plane|mesh_node_name)[ \t]*=/
      if (kept) print
      depth = depth_after($0, depth)
    }
  ' "$CONFIG_PATH"
}

# Fail if a key is in the file twice, which TOML forbids. Tables at the end may repeat keys.
check_unique_keys() {
  local repeated
  repeated="$(sed -n \
    -e '/^[[:space:]]*\[/q' \
    -e 's/^[[:space:]]*\([A-Za-z0-9_-]\{1,\}\)[[:space:]]*=.*/\1/p' "$1" | sort | uniq -d)"
  if [ -n "$repeated" ]; then
    printf 'error: the new config would have a key twice: %s\n' "$repeated" >&2
    printf 'The old config `%s` is unchanged. Remove the key there and run the installer again.\n' "$CONFIG_PATH" >&2
    return 1
  fi
}

# Cargo reads every repo that Cargo.toml names, also those of modules that are not selected.
check_sibling_repos() {
  local parent name missing=""
  parent="$(dirname -- "$SCRIPT_DIR")"
  while IFS= read -r name; do
    [ -d "${parent%/}/${name}" ] ||
      missing+="  git clone https://github.com/Oh-My-Soup/${name} \"${parent%/}/${name}\""$'\n'
  done <<< "$(sed -n 's|.*[{ ]path = "\.\./\([^/"]*\).*|\1|p' "${SCRIPT_DIR}/Cargo.toml" | LC_ALL=C sort -u)"
  if [ -n "$missing" ]; then
    printf 'error: Cargo needs repos that are missing next to this one. The config is unchanged. Get them and run the installer again:\n%s' "$missing" >&2
    exit 1
  fi
}

write_config() {
  if [ -L "$CONFIG_PATH" ]; then
    printf 'error: refusing to write through symlink `%s`\n' "$CONFIG_PATH" >&2
    exit 1
  fi
  mkdir -p "$CONFIG_DIR"
  chmod 700 "$CONFIG_DIR" 2>/dev/null || true
  local tmp_cfg tool_rules
  tool_rules="$(kept_tool_rules)"
  tmp_cfg="${CONFIG_DIR}/.config.toml.tmp.$$"
  umask 077
  cat > "$tmp_cfg" <<EOF
# oms-next configuration (secret-free — API keys are read from environment variables or ~/.oms/agent/)

enabled_modules = ${MODULES_TOML}
thinking_effort = "high"
memory = "${MEMORY_SETTING}"
observer = "${OBSERVER_SETTING}"
tools = "standard"
mode = "normal"
theme = "dark"
composer_shape = "band"
source_dir = "${ESCAPED_SOURCE_DIR}"
${tool_rules}
EOF
  chmod 600 "$tmp_cfg"
  if ! check_unique_keys "$tmp_cfg"; then
    rm -f "$tmp_cfg"
    exit 1
  fi
  mv -f "$tmp_cfg" "$CONFIG_PATH"
}

# Resolve cargo binary
CARGO_BIN="$(command -v cargo 2>/dev/null || true)"
if [ -z "$CARGO_BIN" ] && [ -x "${HOME}/.cargo/bin/cargo" ]; then
  CARGO_BIN="${HOME}/.cargo/bin/cargo"
fi
if [ -z "$CARGO_BIN" ]; then
  printf 'error: `cargo` not found in PATH or ~/.cargo/bin\n' >&2
  printf 'Install Rust via https://rustup.rs and re-run ./install.sh\n' >&2
  exit 1
fi

CARGO_ARGS=(
  install
  --path "$SCRIPT_DIR"
  --no-default-features
  --root "$PREFIX"
  --force
)
if [ -n "$FEATURES" ]; then
  CARGO_ARGS+=(--features "$FEATURES")
fi
if [ "$RELEASE" -eq 0 ]; then
  CARGO_ARGS+=(--debug)
fi

printf '\n==> Resolved module selection: %s\n' "${FEATURES:-<core-only>}"
printf '==> Config file: %s\n' "$CONFIG_PATH"
printf '==> Build command:\n    %s' "$CARGO_BIN"
printf ' %q' "${CARGO_ARGS[@]}"
printf '\n\n'

if [ "$DRY_RUN" -eq 1 ]; then
  printf '(dry-run: skipped writing config and running cargo install)\n'
  exit 0
fi

check_sibling_repos
write_config
"$CARGO_BIN" "${CARGO_ARGS[@]}"

BIN_PATH="${PREFIX}/bin/oms-next"
cat <<EOF

✓ Installed tailored lean oms-next binary:
    ${BIN_PATH}
  Selected modules: ${FEATURES:-core-only}
  Saved profile   : ${CONFIG_PATH} (mode 0600, secret-free)

Next steps:
  oms-next              # Launch the 1:1 interactive TUI (or CLI summary if headless)
  oms-next doctor       # Inspect Verus kernels, confinement, providers, tools & modules
  oms-next module list  # View all 43 opt-in modules and add/remove anytime
  oms-next init         # Re-run the interactive module & provider picker
EOF

case ":${PATH}:" in
  *":${PREFIX}/bin:"*) ;;
  *)
    printf '\nNote: `%s/bin` is not currently in your PATH. Add this to your shell profile:\n' "$PREFIX"
    printf '  export PATH="%s/bin:$PATH"\n' "$PREFIX"
    ;;
esac
