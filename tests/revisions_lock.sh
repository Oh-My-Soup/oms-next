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

clone_revision() {
  local name="$1"
  local revision="$2"
  local root="$3"
  local path="$root/$name"

  git init --quiet "$path"
  git -C "$path" remote add origin "https://github.com/Oh-My-Soup/$name.git"
  git -C "$path" fetch --quiet origin "$revision"
  git -C "$path" checkout --quiet --detach "$revision"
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
[[ "$("$SCRIPT" member oms-engine)" == "member=true" ]] ||
  fail "locked repository membership was not true"
[[ "$(env BASH_COMPAT=3.2 bash "$SCRIPT" member oms-not-locked 2>"$OUTPUT")" == "member=false" ]] ||
  fail "non-locked repository membership was not false"
if grep -F "unbound variable" "$OUTPUT" >/dev/null; then
  fail "empty created-path cleanup triggered an unbound-variable diagnostic"
fi

readonly RUST_WORKFLOW="$SOURCE_ROOT/.github/workflows/rust.yml"
readonly SETUP_ACTION="$SOURCE_ROOT/.github/actions/setup/action.yml"
readonly RELEASE_WORKFLOW="$SOURCE_ROOT/.github/workflows/release.yml"
compatibility_job="$(sed -n '/^  compatibility:/,/^  format:/p' "$RUST_WORKFLOW")"
ordinary_jobs="$(sed -n '/^  format:/,$p' "$RUST_WORKFLOW")"
[[ "$compatibility_job" == *'cargo check --workspace --all-targets --all-features'* ]] ||
  fail "compatibility did not allow candidate manifest resolution"
[[ "$compatibility_job" != *'cargo check --locked'* ]] ||
  fail "compatibility unexpectedly required the source lock after candidate substitution"
[[ "$compatibility_job" == *'$COMPATIBILITY_ROOT overlay; ordinary oms-next CI and release builds stay locked.'* ]] ||
  fail "compatibility lock exemption was not limited to the disposable overlay"
grep -F 'if [ -f Cargo.lock ]; then echo "LOCKED=--locked" >> "$GITHUB_ENV"; fi' \
  "$SETUP_ACTION" >/dev/null ||
  fail "ordinary shared CI no longer enables fail-closed Cargo locking"
[[ "$ordinary_jobs" == *'cargo clippy $LOCKED --workspace --all-targets'* ]] ||
  fail "ordinary shared lint no longer honors Cargo locking"
[[ "$ordinary_jobs" == *'cargo test $LOCKED --workspace --all-features --no-fail-fast'* ]] ||
  fail "ordinary shared tests no longer honor Cargo locking"
grep -F 'cargo build --locked --release --features full --target "$TARGET"' \
  "$RELEASE_WORKFLOW" >/dev/null ||
  fail "ordinary release builds no longer fail closed on stale lock state"


readonly SYNTHETIC_REVISION="1111111111111111111111111111111111111111"
candidate_output="$("$SCRIPT" candidate oms-engine "$SYNTHETIC_REVISION")"
read -r -a candidate_listed <<<"$candidate_output"
[[ "${#candidate_listed[@]}" == "${#REPOSITORIES[@]}" ]] ||
  fail "candidate set did not emit one token per repository"
for ((i = 0; i < ${#REPOSITORIES[@]}; i++)); do
  expected_revision="$FIRST_REVISION"
  if [[ "${REPOSITORIES[$i]}" == "oms-engine" ]]; then
    expected_revision="$SYNTHETIC_REVISION"
  fi
  [[ "${candidate_listed[$i]}" == "${REPOSITORIES[$i]}@$expected_revision" ]] ||
    fail "candidate substitution changed the wrong locked selection"
done
candidate_output="$("$SCRIPT" candidate oms-engine "$SYNTHETIC_REVISION" --exclude-candidate)"
read -r -a candidate_listed <<<"$candidate_output"
[[ "${#candidate_listed[@]}" == $((${#REPOSITORIES[@]} - 1)) ]] ||
  fail "candidate exclusion emitted the wrong number of repositories"
for selection in "${candidate_listed[@]}"; do
  [[ "$selection" != oms-engine@* ]] || fail "excluded candidate remained in the selection"
done
expect_failure "candidate repository not in revision lock: oms-unknown" \
  "$SCRIPT" candidate oms-unknown "$SYNTHETIC_REVISION"
expect_failure "invalid candidate revision 'abc'" "$SCRIPT" candidate oms-engine abc
expect_failure "invalid candidate revision 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA'" \
  "$SCRIPT" candidate oms-engine AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA

mutate_lock '.schema = "wrong"'
expect_failure "revision lock schema" "$SCRIPT" validate

mutate_lock '.repositories[0].revision = "abc"'
expect_failure "oms-a2a: invalid revision 'abc'" "$SCRIPT" validate

mutate_lock '.repositories[1] = .repositories[0]'
expect_failure "duplicate repository: oms-a2a" "$SCRIPT" validate
expect_failure "missing repository: oms-auth" "$SCRIPT" validate
expect_failure "duplicate repository: oms-a2a" \
  "$SCRIPT" candidate oms-engine "$SYNTHETIC_REVISION"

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

readonly CANDIDATE_ROOT="$TMP/candidate-checkouts"
mkdir "$CANDIDATE_ROOT"
clone_revision oms-a2a "$SECOND_REVISION" "$CANDIDATE_ROOT"
"$SCRIPT" checkout-candidate oms-a2a "$SECOND_REVISION" "$CANDIDATE_ROOT"
for name in "${REPOSITORIES[@]}"; do
  expected_revision="$FIRST_REVISION"
  if [[ "$name" == "oms-a2a" ]]; then
    expected_revision="$SECOND_REVISION"
  fi
  [[ "$(git -C "$CANDIDATE_ROOT/$name" rev-parse HEAD)" == "$expected_revision" ]] ||
    fail "$name did not use the exact candidate-substituted revision"
  [[ -z "$(git -C "$CANDIDATE_ROOT/$name" status --porcelain --untracked-files=normal)" ]] ||
    fail "$name candidate-set checkout was dirty"
done
expect_no_glob "$CANDIDATE_ROOT/.oms-*.checkout.*"

readonly TRANSIENT_ROOT="$TMP/transient-checkouts"
readonly RETRY_BIN="$TMP/retry-bin"
readonly RETRY_COUNT="$TMP/retry-count"
readonly RETRY_SLEEP_LOG="$TMP/retry-sleep.log"
readonly REAL_GIT="$(command -v git)"
mkdir "$TRANSIENT_ROOT" "$RETRY_BIN"
clone_revision oms-a2a "$SECOND_REVISION" "$TRANSIENT_ROOT"
cat >"$RETRY_BIN/git" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
for argument in "$@"; do
  if [[ "$argument" == "fetch" ]]; then
    count=0
    if [[ -f "$RETRY_COUNT" ]]; then
      read -r count <"$RETRY_COUNT"
    fi
    if ((count < 3)); then
      printf '%d\n' "$((count + 1))" >"$RETRY_COUNT"
      exit 75
    fi
    break
  fi
done
exec "$REAL_GIT" "$@"
EOF
cat >"$RETRY_BIN/sleep" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$1" >>"$RETRY_SLEEP_LOG"
EOF
chmod +x "$RETRY_BIN/git" "$RETRY_BIN/sleep"
env PATH="$RETRY_BIN:$PATH" REAL_GIT="$REAL_GIT" RETRY_COUNT="$RETRY_COUNT" \
  RETRY_SLEEP_LOG="$RETRY_SLEEP_LOG" \
  "$SCRIPT" checkout-candidate oms-a2a "$SECOND_REVISION" "$TRANSIENT_ROOT"
printf '5\n15\n45\n' >"$TMP/expected-retry-sleeps"
cmp "$TMP/expected-retry-sleeps" "$RETRY_SLEEP_LOG" >/dev/null ||
  fail "transient fetch did not use the 5/15/45 retry schedule"
for name in "${REPOSITORIES[@]}"; do
  [[ -d "$TRANSIENT_ROOT/$name/.git" ]] ||
    fail "transient fetch recovery did not complete the candidate set"
done
expect_no_glob "$TRANSIENT_ROOT/.oms-*.checkout.*"


readonly STRICT_ROOT="$TMP/strict-checkouts"
mkdir "$STRICT_ROOT"
expect_failure "missing candidate checkout" \
  "$SCRIPT" checkout-candidate oms-a2a "$SECOND_REVISION" "$STRICT_ROOT"
[[ ! -e "$STRICT_ROOT/oms-auth" ]] || fail "missing candidate failure cloned a sibling"

clone_revision oms-a2a "$FIRST_REVISION" "$STRICT_ROOT"
expect_failure "refusing pre-existing checkout at $FIRST_REVISION; expected $SECOND_REVISION" \
  "$SCRIPT" checkout-candidate oms-a2a "$SECOND_REVISION" "$STRICT_ROOT"
[[ ! -e "$STRICT_ROOT/oms-auth" ]] || fail "wrong candidate failure cloned a sibling"

git -C "$STRICT_ROOT/oms-a2a" fetch --quiet origin "$SECOND_REVISION"
git -C "$STRICT_ROOT/oms-a2a" checkout --quiet --detach "$SECOND_REVISION"
printf 'dirty\n' >"$STRICT_ROOT/oms-a2a/untracked"
expect_failure "refusing pre-existing dirty checkout" \
  "$SCRIPT" checkout-candidate oms-a2a "$SECOND_REVISION" "$STRICT_ROOT"
[[ -f "$STRICT_ROOT/oms-a2a/untracked" ]] || fail "dirty candidate content was removed"
[[ ! -e "$STRICT_ROOT/oms-auth" ]] || fail "dirty candidate failure cloned a sibling"
rm "$STRICT_ROOT/oms-a2a/untracked"

clone_revision oms-auth "$SECOND_REVISION" "$STRICT_ROOT"
expect_failure "oms-auth: refusing pre-existing checkout at $SECOND_REVISION; expected $FIRST_REVISION" \
  "$SCRIPT" checkout-candidate oms-a2a "$SECOND_REVISION" "$STRICT_ROOT"
[[ "$(git -C "$STRICT_ROOT/oms-auth" rev-parse HEAD)" == "$SECOND_REVISION" ]] ||
  fail "wrong pre-existing sibling was modified"
[[ ! -e "$STRICT_ROOT/oms-context-discovery" ]] ||
  fail "wrong pre-existing sibling failure cloned another repository"

readonly ATOMIC_ROOT="$TMP/atomic-checkouts"
readonly EXHAUSTION_BIN="$TMP/exhaustion-bin"
readonly EXHAUSTION_SLEEP_LOG="$TMP/exhaustion-sleep.log"
mkdir "$ATOMIC_ROOT" "$EXHAUSTION_BIN"
cat >"$EXHAUSTION_BIN/sleep" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$1" >>"$EXHAUSTION_SLEEP_LOG"
EOF
chmod +x "$EXHAUSTION_BIN/sleep"
clone_revision oms-a2a "$SECOND_REVISION" "$ATOMIC_ROOT"
rm "$REMOTES/oms-context-discovery.git"
expect_failure "oms-context-discovery: unable to fetch exact candidate-set revision" \
  env PATH="$EXHAUSTION_BIN:$PATH" EXHAUSTION_SLEEP_LOG="$EXHAUSTION_SLEEP_LOG" \
  "$SCRIPT" checkout-candidate oms-a2a "$SECOND_REVISION" "$ATOMIC_ROOT"
printf '5\n15\n45\n' >"$TMP/expected-exhaustion-sleeps"
cmp "$TMP/expected-exhaustion-sleeps" "$EXHAUSTION_SLEEP_LOG" >/dev/null ||
  fail "exhausted fetch did not use the 5/15/45 retry schedule"
[[ ! -e "$ATOMIC_ROOT/oms-auth" ]] || fail "failed candidate checkout retained an earlier cloned sibling"
[[ "$(git -C "$ATOMIC_ROOT/oms-a2a" rev-parse HEAD)" == "$SECOND_REVISION" ]] ||
  fail "failed candidate checkout modified the candidate"
expect_no_glob "$ATOMIC_ROOT/.oms-*.checkout.*"
ln -s template.git "$REMOTES/oms-context-discovery.git"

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
