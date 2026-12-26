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
scripts/revisions.sh list
scripts/revisions.sh verify ..
scripts/revisions.sh checkout ..
scripts/revisions.sh update ..
```

`validate` checks the document without touching repositories. `list` emits `repository@commit` tokens for CI. `verify` compares existing sibling checkouts with the lock. `checkout` materializes the exact source set and refuses dirty checkouts. `update` records local `origin/main` refs after validating that every expected sibling exists.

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

Normal `oms-next` integration runs use the locked source set. Coordinated changes spanning repositories use the same branch name in each repository; integration CI selects those same-named branches while retaining the lock as the fallback for every untouched sibling. Fork pull requests do not select sibling branches from the fork because a fork branch name does not establish authority over organization repositories.

Module repositories continue to own focused CI against their declared path dependencies and do not embed `oms-next` lock revisions in generated workflows. `oms-next` owns the compatibility lock, candidate-substitution checks, and full assembly/release evidence. A lock advance therefore changes one integration file instead of rewriting workflows across the organization.

## Failure handling

The tooling fails closed for malformed documents, missing repositories, unknown repositories, duplicate names, abbreviated hashes, dirty checkouts, missing commits, and revision mismatches. Diagnostics identify the repository and expected and observed revisions. There is no implicit fallback to `main` during a locked checkout.
