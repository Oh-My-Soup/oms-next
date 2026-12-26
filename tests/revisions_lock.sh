#!/usr/bin/env bash
set -euo pipefail

export LC_ALL=C

readonly SOURCE_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
readonly TMP="$(mktemp -d)"
trap 'rm -rf -- "$TMP"' EXIT HUP INT TERM

readonly PROJECT="$TMP/project"
readonly ROOT="$TMP/checkouts"
readonly REMOTES="$TMP/remotes"
readonly SEED="$TMP/seed"
readonly SCRIPT="$PROJECT/scripts/revisions.sh"
readonly LOCK="$PROJECT/oms-revisions.lock"
readonly OUTPUT="$TMP/output"
readonly REPOSITORIES=(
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

fail() {
  echo "not ok: $*" >&2
  exit 1
}

expect_failure() {
  local diagnostic="$1"
  shift
  if "$@" >"$OUTPUT" 2>&1; then
    fail "command unexpectedly succeeded: $*"
  fi
  if ! grep -F "$diagnostic" "$OUTPUT" >/dev/null; then
    cat "$OUTPUT" >&2
    fail "missing diagnostic '$diagnostic' from: $*"
  fi
}

expect_no_glob() {
  local pattern="$1"
  if compgen -G "$pattern" >/dev/null; then
    fail "unexpected temporary path matching: $pattern"
  fi
}

write_lock() {
  local i name revision="$1"
  {
    printf '{\n'
    printf '  "schema": "oms-revisions",\n'
    printf '  "version": 1,\n'
    printf '  "owner": "Oh-My-Soup",\n'
    printf '  "repositories": [\n'
    for ((i = 0; i < ${#REPOSITORIES[@]}; i++)); do
      name="${REPOSITORIES[$i]}"
      if ((i + 1 == ${#REPOSITORIES[@]})); then
        printf '    {"name": "%s", "revision": "%s"}\n' "$name" "$revision"
      else
        printf '    {"name": "%s", "revision": "%s"},\n' "$name" "$revision"
      fi
    done
    printf '  ]\n}\n'
  } >"$LOCK"
}

mutate_lock() {
  local filter="$1"
  jq "$filter" "$TMP/valid.lock" >"$LOCK"
}

mkdir -p "$PROJECT/scripts" "$ROOT" "$REMOTES"
cp "$SOURCE_ROOT/scripts/revisions.sh" "$SCRIPT"
chmod +x "$SCRIPT"

export GIT_CONFIG_GLOBAL="$TMP/gitconfig"
export GIT_CONFIG_NOSYSTEM=1
git config --global user.name "Revision Lock Test"
git config --global user.email "revision-lock@example.invalid"
git config --global init.defaultBranch main
git config --global protocol.file.allow always
git config --global url."file://$REMOTES/".insteadOf "https://github.com/Oh-My-Soup/"

git init --quiet --bare "$REMOTES/template.git"
git -C "$REMOTES/template.git" symbolic-ref HEAD refs/heads/main
git init --quiet "$SEED"
printf 'first\n' >"$SEED/content"
git -C "$SEED" add content
git -C "$SEED" commit --quiet -m first
git -C "$SEED" remote add origin "$REMOTES/template.git"
git -C "$SEED" push --quiet --set-upstream origin main
readonly FIRST_REVISION="$(git -C "$SEED" rev-parse HEAD)"

for name in "${REPOSITORIES[@]}"; do
  ln -s template.git "$REMOTES/$name.git"
done

git clone --quiet --branch main "$REMOTES/template.git" "$TMP/clean"
for name in "${REPOSITORIES[@]}"; do
  ln -s "$TMP/clean" "$ROOT/$name"
done

write_lock "$FIRST_REVISION"
cp "$LOCK" "$TMP/valid.lock"
"$SCRIPT" validate
list_output="$("$SCRIPT" list)"
[[ "$list_output" != *$'\n'* ]] || fail "list output was not one line"
read -r -a listed <<<"$list_output"
[[ "${#listed[@]}" == "${#REPOSITORIES[@]}" ]] || fail "list did not emit one token per repository"
[[ "${listed[0]}" == "oms-a2a@$FIRST_REVISION" ]] || fail "list token is not repo@sha"
expected_subset="oms-a2a@$FIRST_REVISION oms-engine@$FIRST_REVISION"
[[ "$("$SCRIPT" list oms-engine oms-a2a)" == "$expected_subset" ]] || fail "filtered list output was not lexical"
expect_failure "repository not in revision lock: oms-unknown" "$SCRIPT" list oms-unknown

mutate_lock '.schema = "wrong"'
expect_failure "revision lock schema" "$SCRIPT" validate

mutate_lock '.repositories[0].revision = "abc"'
expect_failure "oms-a2a: invalid revision 'abc'" "$SCRIPT" validate

mutate_lock '.repositories[1] = .repositories[0]'
expect_failure "duplicate repository: oms-a2a" "$SCRIPT" validate
expect_failure "missing repository: oms-auth" "$SCRIPT" validate

mutate_lock '.repositories[0] as $first | .repositories[1] as $second | .repositories[0] = $second | .repositories[1] = $first'
expect_failure "repositories out of lexical order: oms-a2a follows oms-auth" "$SCRIPT" validate

mutate_lock 'del(.repositories[-1])'
expect_failure "missing repository: oms-worktree" "$SCRIPT" validate

mutate_lock '.repositories[0].name = "../bad"'
expect_failure "invalid repository name: ../bad" "$SCRIPT" validate
expect_failure "unexpected repository: ../bad" "$SCRIPT" validate

mutate_lock '.repositories = []'
expect_failure "missing repository: oms-a2a" env BASH_COMPAT=3.2 bash "$SCRIPT" validate
if grep -F "unbound variable" "$OUTPUT" >/dev/null; then
  fail "empty repository array triggered an unbound-variable diagnostic"
fi

cp "$TMP/valid.lock" "$LOCK"

mkdir -p "$TMP/ancestor/plain"
git init --quiet "$TMP/ancestor"
rm "$ROOT/oms-a2a"
ln -s "$TMP/ancestor/plain" "$ROOT/oms-a2a"
expect_failure "oms-a2a: not a Git checkout" "$SCRIPT" verify "$ROOT"
expect_failure "oms-a2a: refusing to replace non-Git path" "$SCRIPT" checkout "$ROOT"
expect_failure "oms-a2a: missing or non-Git repository" "$SCRIPT" update "$ROOT"

rm "$ROOT/oms-a2a"
git init --quiet --bare "$TMP/bare.git"
ln -s "$TMP/bare.git" "$ROOT/oms-a2a"
expect_failure "oms-a2a: not a Git checkout" "$SCRIPT" verify "$ROOT"
expect_failure "oms-a2a: refusing to replace non-Git path" "$SCRIPT" checkout "$ROOT"

rm "$ROOT/oms-a2a" "$REMOTES/oms-a2a.git"
expect_failure "oms-a2a: unable to fetch locked revision" "$SCRIPT" checkout "$ROOT"
expect_no_glob "$ROOT/.oms-a2a.checkout.*"
ln -s template.git "$REMOTES/oms-a2a.git"

git clone --quiet --branch main "$REMOTES/template.git" "$ROOT/oms-a2a"
printf 'dirty\n' >"$ROOT/oms-a2a/untracked"
readonly BEFORE_DIRTY="$(git -C "$ROOT/oms-a2a" rev-parse HEAD)"
expect_failure "oms-a2a: refusing to modify dirty checkout" "$SCRIPT" checkout "$ROOT"
[[ "$(git -C "$ROOT/oms-a2a" rev-parse HEAD)" == "$BEFORE_DIRTY" ]] || fail "checkout changed dirty repository HEAD"
[[ -f "$ROOT/oms-a2a/untracked" ]] || fail "checkout removed dirty repository content"
rm "$ROOT/oms-a2a/untracked"

printf 'second\n' >>"$SEED/content"
git -C "$SEED" add content
git -C "$SEED" commit --quiet -m second
git -C "$SEED" push --quiet origin main
readonly SECOND_REVISION="$(git -C "$SEED" rev-parse HEAD)"

rm -rf "$ROOT/oms-a2a"
"$SCRIPT" checkout "$ROOT"
[[ "$(git -C "$ROOT/oms-a2a" rev-parse HEAD)" == "$FIRST_REVISION" ]] || fail "checkout did not select exact locked revision"
if git -C "$ROOT/oms-a2a" symbolic-ref --quiet HEAD >/dev/null 2>&1; then
  fail "checkout did not detach HEAD"
fi
"$SCRIPT" verify "$ROOT"

git -C "$ROOT/oms-a2a" fetch --quiet origin main
git -C "$ROOT/oms-a2a" checkout --quiet --detach "$SECOND_REVISION"
git -C "$ROOT/oms-a2a" remote set-url origin "$TMP/unavailable.git"
"$SCRIPT" checkout "$ROOT"
[[ "$(git -C "$ROOT/oms-a2a" rev-parse HEAD)" == "$FIRST_REVISION" ]] ||
  fail "checkout fetched instead of using the locally present locked commit"
git -C "$ROOT/oms-a2a" remote set-url origin "$REMOTES/template.git"
git -C "$ROOT/oms-a2a" checkout --quiet --detach "$SECOND_REVISION"
expect_failure "oms-a2a: expected $FIRST_REVISION, actual $SECOND_REVISION" "$SCRIPT" verify "$ROOT"
printf 'dirty-again\n' >"$ROOT/oms-a2a/untracked"
expect_failure "oms-a2a: dirty checkout" "$SCRIPT" verify "$ROOT"
rm "$ROOT/oms-a2a/untracked"

# All fixture repositories now expose the second commit as origin/main. The shared checkout
# supplies every symlinked sibling, and oms-a2a is the one independent checkout.
git -C "$TMP/clean" fetch --quiet origin main
"$SCRIPT" update "$ROOT"
cp "$LOCK" "$TMP/updated.lock"
"$SCRIPT" update "$ROOT"
cmp "$TMP/updated.lock" "$LOCK" >/dev/null || fail "unchanged updates were not byte-identical"
"$SCRIPT" validate
jq -e --arg revision "$SECOND_REVISION" 'all(.repositories[]; .revision == $revision)' "$LOCK" >/dev/null ||
  fail "update did not use origin/main revisions"

rm "$ROOT/oms-worktree"
cp "$LOCK" "$TMP/before-failed-update.lock"
expect_failure "oms-worktree: missing or non-Git repository" "$SCRIPT" update "$ROOT"
cmp "$TMP/before-failed-update.lock" "$LOCK" >/dev/null || fail "failed update modified the lock"
expect_no_glob "$PROJECT/.oms-revisions.lock.*"
if grep -F "unbound variable" "$OUTPUT" >/dev/null; then
  fail "early update failure triggered an unbound-variable diagnostic"
fi

ln -s "$TMP/clean" "$ROOT/oms-worktree"
mkdir "$TMP/fail-bin"
cat >"$TMP/fail-bin/chmod" <<'EOF'
#!/usr/bin/env bash
echo "forced chmod failure" >&2
exit 23
EOF
chmod +x "$TMP/fail-bin/chmod"
cp "$LOCK" "$TMP/before-temp-failure.lock"
expect_failure "forced chmod failure" env PATH="$TMP/fail-bin:$PATH" "$SCRIPT" update "$ROOT"
expect_no_glob "$PROJECT/.oms-revisions.lock.*"
cmp "$TMP/before-temp-failure.lock" "$LOCK" >/dev/null || fail "failed update modified the lock"
if grep -F "unbound variable" "$OUTPUT" >/dev/null; then
  fail "temporary-file cleanup triggered an unbound-variable diagnostic"
fi

echo "ok: revision lock tests"
