# Current-HEAD merge gate: repository settings (owner action)

This page records the GitHub-side enforcement contract for the
[development RSI](development-rsi.md) ready-to-merge rule. Repository files can
pin the CI check name and provide a read-only inspector, but branch protection
and rulesets live in GitHub settings. **No branch-protection change is applied
by a PR.** Everything in the "Owner action" section is pending administrator
execution and must not be described as already enforced.

## Measured state (2026-12-05)

Read-only evidence:

```sh
gh api repos/zhpigh/emo/branches/master/protection
gh api repos/zhpigh/emo/rules/branches/master
gh api repos/zhpigh/emo/rulesets
```

Observed result:

| Setting | Observed value | Enforced today? |
| --- | --- | --- |
| Required status checks (classic protection) | `Greptile Security` only | Yes for that context |
| `Completion gate and workspace build` required | Not present | **No** |
| Strict / up-to-date before merge | `true` for the classic rule | Yes for that rule |
| Required pull request reviews | Not configured | **No** |
| Dismiss stale approvals on new commits | Not configured | **No** |
| Require conversation resolution | `false` | **No** |
| Repository rulesets | Empty list | **No** |
| Include administrators | `enforce_admins.enabled = false` | **No** |

Consequently a PR can currently merge without the completion-gate check, with
an approval from an older commit, and with unresolved threads. The
[read-only inspector](../../scripts/dev/check-merge-readiness.sh) reports this
as `required checks: NOT_PASSING` if the pinned context is not required;
this does not claim that GitHub blocks the merge.

## Pinned required check context

The `pull_request` workflow in [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml)
runs `just check` and `cargo build --workspace` in one job named exactly:

```text
Completion gate and workspace build
```

That job name is the status-check context that must be selected in GitHub
settings. Renaming the job, splitting it, or changing `pull_request` coverage
changes the merge contract. `scripts/dev/test-merge-readiness.sh` asserts the
exact job name and the `pull_request` trigger; `just check` runs that test, so
CI fails if the context drifts. Any intentional rename requires the owner
action below in the same change.

## Owner action (not applied by this PR)

Repository administrator, on `zhpigh/emo`:

1. Open **Settings → Rules → Rulesets → New ruleset** (or **Settings → Branches
   → Branch protection rules → Add rule** if using classic protection). Target
   branch `master`; add no bypass actors, or name only accountable maintainers
   and record the bypass in the retrospective.
2. Enable **Require a pull request before merging** with at least one approval.
   Enable **Dismiss stale pull request approvals when new commits are pushed**
   and, for high-risk paths, **Require review from Code Owners**. This makes an
   approval on an older commit invalid and forces a fresh review after a push.
3. Enable **Require status checks to pass before merging**, then add both
   contexts: `Completion gate and workspace build` and `Greptile Security`.
   Enable **Require branches to be up to date before merging** (strict). Do not
   replace the completion gate with a shorter duplicate check.
4. Enable **Require conversation resolution before merging**, **Block force
   pushes**, and **Block branch deletion**. Confirm the ruleset applies to
   administrators; no owner bypass should silently skip the gate.
5. For high-risk changes (security boundaries, channel credentials, store
   schema, CI/gate files), name the independent reviewer in the PR's
   "Independent review focus" section. With a ruleset, this can be expressed by
   a `.github/CODEOWNERS` entry plus the Code Owners review rule from step 2;
   adding CODEOWNERS alone does not enforce anything.
6. Verify after applying, using read-only commands:

   ```sh
   gh api repos/zhpigh/emo/branches/master/protection
   gh api repos/zhpigh/emo/rules/branches/master
   ./scripts/dev/check-merge-readiness.sh <pr-number>
   ```

   Confirm that the effective settings show the expected source (GitHub
   Actions) for `Completion gate and workspace build`, strict checks, review
   dismissal and required conversation resolution. Verify on a test PR that a
   push after approval blocks merge again; re-review the new SHA and wait for
   CI. A passing inspector alone does not prove those administrator settings.

Status: **OWNER ACTION PENDING**. This PR changes repository files and
documentation only; it does not call any GitHub write endpoint.
