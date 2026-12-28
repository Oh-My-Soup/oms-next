#!/usr/bin/env bash
set -euo pipefail

export LC_ALL=C

readonly SCHEMA="oms-revisions"
readonly VERSION=1
readonly OWNER="Oh-My-Soup"
readonly EXPECTED_REPOSITORIES=(
  oms-a2a
  oms-auth
  oms-context-discovery
  oms-contracts
  oms-engine
  oms-frontend-acp
  oms-frontend-rpc
  oms-frontend-tui
  oms-memory-mnemopi
  oms-mesh
  oms-middleware-core
  oms-observer-observational
  oms-platform
  oms-provider-anthropic
  oms-provider-azure
  oms-provider-bedrock
  oms-provider-copilot
  oms-provider-google
  oms-provider-ollama
  oms-provider-openai
  oms-provider-openrouter
  oms-provider-vertex
  oms-provider-xai
  oms-secrets
  oms-session-ops
  oms-stats
  oms-store-dev
  oms-tool-ast
  oms-tool-board
  oms-tool-browser
  oms-tool-dap
  oms-tool-desktop
  oms-tool-docs
  oms-tool-edit
  oms-tool-eval
  oms-tool-files
  oms-tool-forge
  oms-tool-git
  oms-tool-interact
  oms-tool-lsp
  oms-tool-mcp-bridge
  oms-tool-re-disasm
  oms-tool-shell
  oms-tool-ssh
  oms-tool-web
  oms-worktree
)
LOCKED_REVISIONS=()
CREATED_PATHS=()

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_dir="$(dirname -- "$script_dir")"
readonly lock_file="$repo_dir/oms-revisions.lock"
readonly default_root="$(dirname -- "$repo_dir")"

temporary_path=""

cleanup_temporary_path() {
  if [[ -n "${temporary_path:-}" ]]; then
    rm -rf -- "$temporary_path"
    temporary_path=""
  fi
}

cleanup_created_paths() {
  local path
  if (( ${#CREATED_PATHS[@]} == 0 )); then
    return
  fi
  for path in "${CREATED_PATHS[@]}"; do
    rm -rf -- "$path"
  done
  CREATED_PATHS=()
}

cleanup_and_exit() {
  local status=$?
  trap - EXIT HUP INT TERM
  cleanup_temporary_path
  cleanup_created_paths
  exit "$status"
}

trap cleanup_and_exit EXIT HUP INT TERM

is_repository_root() {
  local inside prefix path="$1"

  [[ -d "$path" ]] || return 1
  inside="$(git -C "$path" rev-parse --is-inside-work-tree 2>/dev/null)" || return 1
  [[ "$inside" == "true" ]] || return 1
  prefix="$(git -C "$path" rev-parse --show-prefix 2>/dev/null)" || return 1
  [[ -z "$prefix" ]]
}

usage() {
  echo "usage: scripts/revisions.sh {validate|member <repo>|list [repo ...]|candidate <repo> <sha> [--exclude-candidate]|verify [root]|checkout [root]|checkout-candidate <repo> <sha> [root]|update [root]}" >&2
  exit 2
}

require_commands() {
  local command
  for command in git jq; do
    if ! command -v "$command" >/dev/null 2>&1; then
      echo "error: required command not found: $command" >&2
      exit 1
    fi
  done
}

validate_lock() {
  local actual expected found i name previous revision valid
  local name_count=0
  local -a names revisions

  if [[ ! -f "$lock_file" ]]; then
    echo "error: revision lock not found: $lock_file" >&2
    return 1
  fi
  if ! jq empty "$lock_file" >/dev/null 2>&1; then
    echo "error: revision lock is not valid JSON: $lock_file" >&2
    return 1
  fi
  if ! jq -e 'type == "object" and (keys == ["owner", "repositories", "schema", "version"])' "$lock_file" >/dev/null; then
    echo "error: revision lock must contain exactly schema, version, owner, and repositories" >&2
    return 1
  fi

  actual="$(jq -r '.schema | if type == "string" then . else @json end' "$lock_file")"
  if [[ "$actual" != "$SCHEMA" ]]; then
    echo "error: revision lock schema: expected $SCHEMA, actual $actual" >&2
    return 1
  fi
  actual="$(jq -r '.version | @json' "$lock_file")"
  if [[ "$actual" != "$VERSION" ]]; then
    echo "error: revision lock version: expected $VERSION, actual $actual" >&2
    return 1
  fi
  actual="$(jq -r '.owner | if type == "string" then . else @json end' "$lock_file")"
  if [[ "$actual" != "$OWNER" ]]; then
    echo "error: revision lock owner: expected $OWNER, actual $actual" >&2
    return 1
  fi
  if ! jq -e '.repositories | type == "array"' "$lock_file" >/dev/null; then
    echo "error: revision lock repositories must be an array" >&2
    return 1
  fi
  if ! jq -e 'all(.repositories[]; type == "object" and (keys == ["name", "revision"]) and (.name | type == "string") and (.revision | type == "string"))' "$lock_file" >/dev/null; then
    echo "error: every repository must contain exactly string name and revision fields" >&2
    return 1
  fi

  names=()
  revisions=()
  while IFS=$'\t' read -r name revision; do
    names[$name_count]="$name"
    revisions[$name_count]="$revision"
    name_count=$((name_count + 1))
  done < <(jq -r '.repositories[] | [.name, .revision] | @tsv' "$lock_file")

  valid=true
  previous=""
  for ((i = 0; i < name_count; i++)); do
    name="${names[$i]}"
    revision="${revisions[$i]}"
    if [[ ! "$name" =~ ^oms-[a-z0-9]+(-[a-z0-9]+)*$ ]]; then
      echo "error: invalid repository name: $name" >&2
      valid=false
    fi
    if [[ ! "$revision" =~ ^[0-9a-f]{40}$ ]]; then
      echo "error: $name: invalid revision '$revision'; expected 40 lowercase hexadecimal characters" >&2
      valid=false
    fi
    if [[ -n "$previous" ]]; then
      if [[ "$name" == "$previous" ]]; then
        echo "error: duplicate repository: $name" >&2
        valid=false
      elif [[ "$name" < "$previous" ]]; then
        echo "error: repositories out of lexical order: $name follows $previous" >&2
        valid=false
      fi
    fi
    previous="$name"
  done

  for expected in "${EXPECTED_REPOSITORIES[@]}"; do
    found=false
    for ((i = 0; i < name_count; i++)); do
      actual="${names[$i]}"
      if [[ "$actual" == "$expected" ]]; then
        found=true
        break
      fi
    done
    if ! $found; then
      echo "error: missing repository: $expected" >&2
      valid=false
    fi
  done
  for ((i = 0; i < name_count; i++)); do
    actual="${names[$i]}"
    found=false
    for expected in "${EXPECTED_REPOSITORIES[@]}"; do
      if [[ "$actual" == "$expected" ]]; then
        found=true
        break
      fi
    done
    if ! $found; then
      echo "error: unexpected repository: $actual" >&2
      valid=false
    fi
  done

  if ! $valid; then
    return 1
  fi
  LOCKED_REVISIONS=()
  for ((i = 0; i < name_count; i++)); do
    LOCKED_REVISIONS[$i]="${revisions[$i]}"
  done
}

print_membership() {
  local candidate="$1"
  local name

  for name in "${EXPECTED_REPOSITORIES[@]}"; do
    if [[ "$name" == "$candidate" ]]; then
      printf 'member=true\n'
      return
    fi
  done
  printf 'member=false\n'
}

substitute_candidate() {
  local candidate="$1"
  local revision="$2"
  local found=false
  local i

  for ((i = 0; i < ${#EXPECTED_REPOSITORIES[@]}; i++)); do
    if [[ "${EXPECTED_REPOSITORIES[$i]}" == "$candidate" ]]; then
      found=true
      break
    fi
  done
  if ! $found; then
    echo "error: candidate repository not in revision lock: $candidate" >&2
    return 1
  fi
  if [[ ! "$revision" =~ ^[0-9a-f]{40}$ ]]; then
    echo "error: $candidate: invalid candidate revision '$revision'; expected 40 lowercase hexadecimal characters" >&2
    return 1
  fi

  LOCKED_REVISIONS[$i]="$revision"
}

list_candidate_repositories() {
  local candidate="$1"
  local exclude_candidate="$2"
  local i name output=""

  for ((i = 0; i < ${#EXPECTED_REPOSITORIES[@]}; i++)); do
    name="${EXPECTED_REPOSITORIES[$i]}"
    if $exclude_candidate && [[ "$name" == "$candidate" ]]; then
      continue
    fi
    output+="${output:+ }$name@${LOCKED_REVISIONS[$i]}"
  done
  printf '%s\n' "$output"
}

list_repositories() {
  local candidate found i j name output
  local requested_count=$#
  local -a requested
  requested=("$@")
  for ((i = 0; i < requested_count; i++)); do
    candidate="${requested[$i]}"
    found=false
    for name in "${EXPECTED_REPOSITORIES[@]}"; do
      if [[ "$candidate" == "$name" ]]; then
        found=true
        break
      fi
    done
    if ! $found; then
      echo "error: repository not in revision lock: $candidate" >&2
      return 1
    fi
    for ((j = 0; j < i; j++)); do
      if [[ "$candidate" == "${requested[$j]}" ]]; then
        echo "error: duplicate requested repository: $candidate" >&2
        return 1
      fi
    done
  done

  output=""
  for ((i = 0; i < ${#EXPECTED_REPOSITORIES[@]}; i++)); do
    name="${EXPECTED_REPOSITORIES[$i]}"
    found=false
    if ((requested_count == 0)); then
      found=true
    else
      for candidate in "${requested[@]}"; do
        if [[ "$candidate" == "$name" ]]; then
          found=true
          break
        fi
      done
    fi
    if $found; then
      output+="${output:+ }$name@${LOCKED_REVISIONS[$i]}"
    fi
  done
  printf '%s\n' "$output"
}

verify_repositories() {
  local root="$1"
  local dirty head i name path revision
  local failed=false

  if [[ ! -d "$root" ]]; then
    echo "error: sibling root is not a directory: $root" >&2
    return 1
  fi

  for ((i = 0; i < ${#EXPECTED_REPOSITORIES[@]}; i++)); do
    name="${EXPECTED_REPOSITORIES[$i]}"
    revision="${LOCKED_REVISIONS[$i]}"
    path="$root/$name"
    if [[ ! -e "$path" && ! -L "$path" ]]; then
      echo "error: $name: missing checkout at $path (expected $revision)" >&2
      failed=true
      continue
    fi
    if ! is_repository_root "$path"; then
      echo "error: $name: not a Git checkout at $path (expected $revision)" >&2
      failed=true
      continue
    fi
    if ! dirty="$(git -C "$path" status --porcelain --untracked-files=normal 2>/dev/null)"; then
      echo "error: $name: unable to inspect checkout at $path" >&2
      failed=true
      continue
    fi
    if [[ -n "$dirty" ]]; then
      echo "error: $name: dirty checkout at $path" >&2
      failed=true
    fi
    if ! head="$(git -C "$path" rev-parse --verify HEAD 2>/dev/null)"; then
      echo "error: $name: unable to read HEAD (expected $revision)" >&2
      failed=true
    elif [[ "$head" != "$revision" ]]; then
      echo "error: $name: expected $revision, actual $head" >&2
      failed=true
    fi
  done

  ! $failed
}

checkout_repositories() {
  local root="$1"
  local dirty head i name path revision tmp url
  local failed=false

  if [[ ! -d "$root" ]]; then
    echo "error: sibling root is not a directory: $root" >&2
    return 1
  fi

  # Refuse all known-unsafe state before changing any checkout.
  for name in "${EXPECTED_REPOSITORIES[@]}"; do
    path="$root/$name"
    if [[ ! -e "$path" && ! -L "$path" ]]; then
      continue
    fi
    if ! is_repository_root "$path"; then
      echo "error: $name: refusing to replace non-Git path $path" >&2
      failed=true
      continue
    fi
    if ! dirty="$(git -C "$path" status --porcelain --untracked-files=normal 2>/dev/null)"; then
      echo "error: $name: unable to inspect checkout at $path" >&2
      failed=true
    elif [[ -n "$dirty" ]]; then
      echo "error: $name: refusing to modify dirty checkout at $path" >&2
      failed=true
    fi
  done
  if $failed; then
    return 1
  fi

  failed=false
  for ((i = 0; i < ${#EXPECTED_REPOSITORIES[@]}; i++)); do
    name="${EXPECTED_REPOSITORIES[$i]}"
    revision="${LOCKED_REVISIONS[$i]}"
    path="$root/$name"
    if [[ ! -e "$path" && ! -L "$path" ]]; then
      temporary_path="$(mktemp -d "$root/.${name}.checkout.XXXXXX")"
      tmp="$temporary_path"
      url="https://github.com/$OWNER/$name.git"
      if git -C "$tmp" init --quiet &&
        git -C "$tmp" remote add origin "$url" &&
        git -C "$tmp" fetch --quiet origin "$revision" &&
        git -C "$tmp" checkout --quiet --detach "$revision"; then
        if mv -- "$tmp" "$path"; then
          temporary_path=""
        else
          echo "error: $name: unable to install checkout at $path (expected $revision)" >&2
          cleanup_temporary_path
          failed=true
        fi
      else
        echo "error: $name: unable to fetch locked revision $revision from $url" >&2
        cleanup_temporary_path
        failed=true
      fi
      continue
    fi

    if ! head="$(git -C "$path" rev-parse --verify HEAD 2>/dev/null)"; then
      head="<unborn>"
    fi
    if [[ "$head" != "$revision" ]] &&
      ! git -C "$path" rev-parse --verify --quiet "${revision}^{commit}" >/dev/null; then
      if ! git -C "$path" fetch --quiet origin "$revision"; then
        echo "error: $name: unable to fetch expected $revision; actual $head" >&2
        failed=true
        continue
      fi
    fi
    if git -C "$path" symbolic-ref --quiet HEAD >/dev/null 2>&1 || [[ "$head" != "$revision" ]]; then
      if ! git -C "$path" checkout --quiet --detach "$revision"; then
        echo "error: $name: unable to check out expected $revision; actual $head" >&2
        failed=true
      fi
    fi
  done

  ! $failed
}

retry_fetch_revision() {
  local path="$1"
  local revision="$2"
  local delay status

  for delay in 5 15 45 ""; do
    status=0
    git -C "$path" fetch --quiet --depth=1 origin "$revision" || status=$?
    if ((status == 0)) || [[ -z "$delay" ]]; then
      return "$status"
    fi
    sleep "$delay"
  done
}

checkout_candidate_repositories() {
  local root="$1"
  local candidate="$2"
  local dirty head i name path revision tmp url
  local failed=false

  if [[ ! -d "$root" ]]; then
    echo "error: sibling root is not a directory: $root" >&2
    return 1
  fi

  # Candidate compatibility runs never mutate an existing checkout. Validate every
  # pre-existing root before cloning anything so candidate code cannot run first.
  for ((i = 0; i < ${#EXPECTED_REPOSITORIES[@]}; i++)); do
    name="${EXPECTED_REPOSITORIES[$i]}"
    revision="${LOCKED_REVISIONS[$i]}"
    path="$root/$name"
    if [[ ! -e "$path" && ! -L "$path" ]]; then
      if [[ "$name" == "$candidate" ]]; then
        echo "error: $name: missing candidate checkout at $path (expected $revision)" >&2
        failed=true
      fi
      continue
    fi
    if ! is_repository_root "$path"; then
      echo "error: $name: refusing pre-existing non-Git path $path" >&2
      failed=true
      continue
    fi
    if ! dirty="$(git -C "$path" status --porcelain --untracked-files=normal 2>/dev/null)"; then
      echo "error: $name: unable to inspect checkout at $path" >&2
      failed=true
      continue
    fi
    if [[ -n "$dirty" ]]; then
      echo "error: $name: refusing pre-existing dirty checkout at $path" >&2
      failed=true
    fi
    if ! head="$(git -C "$path" rev-parse --verify HEAD 2>/dev/null)"; then
      head="<unborn>"
    fi
    if [[ "$head" != "$revision" ]]; then
      echo "error: $name: refusing pre-existing checkout at $head; expected $revision" >&2
      failed=true
    fi
  done
  if $failed; then
    return 1
  fi

  CREATED_PATHS=()
  for ((i = 0; i < ${#EXPECTED_REPOSITORIES[@]}; i++)); do
    name="${EXPECTED_REPOSITORIES[$i]}"
    revision="${LOCKED_REVISIONS[$i]}"
    path="$root/$name"
    if [[ "$name" == "$candidate" || -e "$path" || -L "$path" ]]; then
      continue
    fi

    temporary_path="$(mktemp -d "$root/.${name}.checkout.XXXXXX")"
    tmp="$temporary_path"
    url="https://github.com/$OWNER/$name.git"
    if ! git -C "$tmp" init --quiet ||
      ! git -C "$tmp" remote add origin "$url" ||
      ! retry_fetch_revision "$tmp" "$revision" ||
      ! git -C "$tmp" checkout --quiet --detach "$revision" ||
      ! head="$(git -C "$tmp" rev-parse --verify HEAD 2>/dev/null)" ||
      [[ "$head" != "$revision" ]]; then
      echo "error: $name: unable to fetch exact candidate-set revision $revision from $url" >&2
      cleanup_temporary_path
      cleanup_created_paths
      return 1
    fi
    if ! mv -- "$tmp" "$path"; then
      echo "error: $name: unable to install candidate-set checkout at $path (expected $revision)" >&2
      cleanup_temporary_path
      cleanup_created_paths
      return 1
    fi
    temporary_path=""
    CREATED_PATHS+=("$path")
  done

  if ! verify_repositories "$root"; then
    cleanup_created_paths
    return 1
  fi
  CREATED_PATHS=()
}

update_lock() {
  local root="$1"
  local i name path revision tmp
  local failed=false
  local -a revisions

  if [[ ! -d "$root" ]]; then
    echo "error: sibling root is not a directory: $root" >&2
    return 1
  fi

  revisions=()
  i=0
  for name in "${EXPECTED_REPOSITORIES[@]}"; do
    path="$root/$name"
    if ! is_repository_root "$path"; then
      echo "error: $name: missing or non-Git repository at $path" >&2
      failed=true
      revisions[$i]=""
      i=$((i + 1))
      continue
    fi
    if ! revision="$(git -C "$path" rev-parse --verify 'refs/remotes/origin/main^{commit}' 2>/dev/null)" ||
      [[ ! "$revision" =~ ^[0-9a-f]{40}$ ]]; then
      echo "error: $name: invalid or missing origin/main ref" >&2
      failed=true
      revisions[$i]=""
      i=$((i + 1))
      continue
    fi
    revisions[$i]="$revision"
    i=$((i + 1))
  done
  if $failed; then
    return 1
  fi

  temporary_path="$(mktemp "$repo_dir/.oms-revisions.lock.XXXXXX")"
  tmp="$temporary_path"
  {
    printf '{\n'
    printf '  "schema": "%s",\n' "$SCHEMA"
    printf '  "version": %d,\n' "$VERSION"
    printf '  "owner": "%s",\n' "$OWNER"
    printf '  "repositories": [\n'
    for ((i = 0; i < ${#EXPECTED_REPOSITORIES[@]}; i++)); do
      if ((i + 1 == ${#EXPECTED_REPOSITORIES[@]})); then
        printf '    {"name": "%s", "revision": "%s"}\n' "${EXPECTED_REPOSITORIES[$i]}" "${revisions[$i]}"
      else
        printf '    {"name": "%s", "revision": "%s"},\n' "${EXPECTED_REPOSITORIES[$i]}" "${revisions[$i]}"
      fi
    done
    printf '  ]\n}\n'
  } >"$tmp"
  chmod 0644 "$tmp"
  mv -- "$tmp" "$lock_file"
  temporary_path=""
}

require_commands
command_name="${1:-}"
case "$command_name" in
  validate)
    [[ $# -eq 1 ]] || usage
    validate_lock
    ;;
  member)
    [[ $# -eq 2 ]] || usage
    validate_lock
    print_membership "$2"
    ;;
  list)
    validate_lock
    shift
    list_repositories "$@"
    ;;
  candidate)
    [[ $# -eq 3 || ($# -eq 4 && "$4" == "--exclude-candidate") ]] || usage
    validate_lock
    substitute_candidate "$2" "$3"
    exclude_candidate=false
    if [[ $# -eq 4 ]]; then
      exclude_candidate=true
    fi
    list_candidate_repositories "$2" "$exclude_candidate"
    ;;
  verify)
    [[ $# -le 2 ]] || usage
    validate_lock
    verify_repositories "${2:-$default_root}"
    ;;
  checkout)
    [[ $# -le 2 ]] || usage
    validate_lock
    checkout_repositories "${2:-$default_root}"
    ;;
  checkout-candidate)
    [[ $# -eq 3 || $# -eq 4 ]] || usage
    validate_lock
    substitute_candidate "$2" "$3"
    checkout_candidate_repositories "${4:-$default_root}" "$2"
    ;;
  update)
    [[ $# -le 2 ]] || usage
    update_lock "${2:-$default_root}"
    ;;
  *)
    usage
    ;;
esac
