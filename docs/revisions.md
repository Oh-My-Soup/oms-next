# Cross-repository revisions

`Cargo.lock` pins registry dependencies, but OMS modules are sibling path dependencies. `oms-revisions.lock` is the bill of materials for those sibling repositories. Together, the two lock files define one reproducible OMS source set.

## Invariants

- The lock format has an explicit schema version and organization owner.
- Repository names are unique, lexically ordered, and paired with full 40-character Git commit IDs.
- The lock includes every sibling required by the full `oms-next` CI and release build.
- Releases and integration CI fetch the locked commits, not whichever commits happen to be on `main` when a runner starts.
- A same-named branch may replace a locked sibling only for a coordinated pull request from the same organization. Tags never select a same-named branch.
- Dirty local repositories are never changed by lock tooling.
- Updating the lock reads each local repository's `origin/main`; it never records a feature-branch `HEAD` by accident.
- Lock writes are atomic and deterministic. Repeating an update without changed remote refs produces identical bytes.

## Commands

Run these from `oms-next`:

```bash
scripts/revisions.sh validate
scripts/revisions.sh member oms-tool-web
scripts/revisions.sh list
scripts/revisions.sh candidate oms-tool-web 0123456789abcdef0123456789abcdef01234567
scripts/revisions.sh candidate oms-tool-web 0123456789abcdef0123456789abcdef01234567 --exclude-candidate
scripts/revisions.sh verify ..
scripts/revisions.sh checkout ..
scripts/revisions.sh checkout-candidate oms-tool-web 0123456789abcdef0123456789abcdef01234567 ..
scripts/revisions.sh update ..
```

`validate` checks the document without touching repositories. `member` validates the document and emits `member=true` or `member=false` for one repository. `list` emits exact `repository@commit` tokens for CI. `candidate` emits the same lexically ordered set after replacing exactly one expected repository with a full lowercase commit ID; `--exclude-candidate` omits that already checked-out repository. It does not rewrite the lock.

`verify` compares existing sibling checkouts with the lock. `checkout` materializes the locked source set and refuses dirty checkouts. `checkout-candidate` verifies the candidate is already clean and at the requested commit, refuses every pre-existing wrong or dirty sibling, then clones each missing sibling from `Oh-My-Soup` at its exact selected commit. A failed candidate checkout removes all sibling directories created by that invocation. `update` records local `origin/main` refs after validating that every expected sibling exists.

The root argument defaults to the parent of `oms-next`, matching the sibling layout used by Cargo.

## Update workflow

1. Fetch `main` in every sibling repository.
2. Run `scripts/revisions.sh update ..`.
3. Review the lock diff as a source change, not generated noise.
4. Run lock tests and the full integration checks against the resulting commits.
5. Merge the lock update only when that exact source set passes.
6. Create releases from a commit containing the tested lock.

A future integration bot can automate steps 1–5, but it must still submit an ordinary reviewed lock-file change.

## Compatibility behavior

Each module pull request that calls the shared Rust workflow gets one `oms-next compatibility` job. After validating the lock, the job reports whether the caller is a lock member and skips compatibility cleanly for non-members. For a member, it checks out the exact repository and commit that supplied the reusable workflow, then checks out the pull request's exact head repository and commit in its canonical sibling directory. The pull request commit replaces only that module's locked revision; every other repository remains at `oms-revisions.lock`.

Compatibility always runs on GitHub-hosted `ubuntu-24.04`. Every repository is staged under a unique directory in `$RUNNER_TEMP`, and an unconditional final step removes that directory after success, failure, or a non-member skip. The job has read-only repository permission, persists no checkout credentials, and executes no candidate build code until the repository name, full commit ID, candidate checkout, and complete sibling set have been validated.

The integrated Cargo check is the sole lock-command exemption. A candidate may change its manifest relative to the revision recorded in `Cargo.lock`, so compatibility intentionally lets Cargo resolve that delta inside the disposable `$COMPATIBILITY_ROOT` overlay. The resulting lock state is deleted with the overlay and is never used as release input. All ordinary `oms-next` CI and release commands remain locked and fail closed when their checked-in lock state is stale.

Normal `oms-next` integration and release runs continue to use the immutable locked source set. The ordinary focused module jobs may select coordinated same-named organization branches, but the centralized compatibility job never does: it accepts one exact candidate commit and uses locked commits for every sibling.

Module repositories continue to own focused CI against their declared path dependencies and do not embed `oms-next` lock revisions in generated workflows. `oms-next` owns the compatibility lock, candidate-substitution checks, and full assembly/release evidence. A lock advance therefore changes one integration file instead of rewriting workflows across the organization.

## Failure handling

The tooling fails closed for malformed documents, missing repositories, unknown repositories, duplicate names, abbreviated hashes, dirty checkouts, missing commits, and revision mismatches. Diagnostics identify the repository and expected and observed revisions. There is no implicit fallback to `main` during a locked checkout.
