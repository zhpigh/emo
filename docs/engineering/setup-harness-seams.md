# Setup and Harness seams for the integration batch

This note records the minimal seams between the D1 same-name-entry fix, the
D5 release-package check, the per-client skip, and the open branches #50
(Antigravity adapter), #51 (ambiguous-config message design) and the
integration batch #53.

Base: `58bbac64e` (integration batch 2 / #56, which already contains #50, #51
and #55). The D1–D5 commits were rebased onto that master from the earlier
`4ef5bee` line. The integrator's obsolete `2d6bbd3` reconciliation was
dropped: this master already carries those production fixes (the old commit
still had `DEBUG` prints and the pre-`carries_body` match).

## What each change owns

| Change | Commit | Files |
| --- | --- | --- |
| D1: never overwrite a differing same-name `emo` entry | `41ad9476` | `crates/emo-harness/src/render.rs`, `crates/emo-harness/tests/install_contract.rs`, `docs/subsystems/emo-harness.md` |
| D1 CLI-level coverage (content + mtime) | `226eb048` | `crates/emo-cli/tests/harness_setup.rs` |
| D5: release package content check | `4aba873a` | `scripts/dev/check-release-package.sh`, `scripts/dev/test-release-package.sh`, `justfile`, `docs/install.md` |
| D2/D3/D4: ambiguous isolation + `--strict`, dry-run target/field preview, `--config-only` | `17cb9743` | `crates/emo-cli/src/setup.rs`, `crates/emo-cli/src/main.rs`, `crates/emo-cli/tests/{harness_setup,setup_binary}.rs`, `docs/subsystems/emo-cli.md` |
| D5 real packaging flow + branch CI | `bc181524` | `justfile`, `scripts/dev/package-release.sh`, `.github/workflows/isolated-branch.yml`, `docs/install.md` |
| Per-client skip (`--skip-harness`) | `2bf60cd8` | `crates/emo-cli/src/main.rs`, `crates/emo-cli/src/setup.rs`, `docs/install.md`, `docs/subsystems/emo-cli.md` |
| CLI isolation/strict tests and a discriminating D1 rerun | `b53ec9bd` | `crates/emo-cli/tests/{setup_binary,harness_setup}.rs` |

## Seams with #50 (Antigravity adapter)

#50 changes `crates/emo-cli/src/setup.rs`,
`crates/emo-cli/tests/harness_setup.rs`,
`crates/emo-harness/src/capability.rs`, `crates/emo-harness/src/registry.rs`,
`crates/emo-harness/src/render.rs`,
`crates/emo-harness/tests/fixtures/install.json`,
`crates/emo-harness/tests/install_contract.rs` and adds
`packaging/harness-adapters/antigravity/plugin.json.in`.

On the new master #50 is already merged. The rebase resolved the shared-file
conflicts as a union: keep #50's `ConfigTarget` planning, its per-client
Antigravity skips and every Antigravity test, then add D1's Claude/Codex
byte-identical handling and D2's policy-aware ambiguity branches on top.
`install_contract.rs` auto-merged. No conflict was resolved with `-X`; every
hunk was inspected.

The changes are semantically disjoint:

- #50 adds a new `Format::AntigravityJson` variant, a new
  `render_antigravity_json` function, a new `has_unsafe_config_target`
  helper and a new registry row. It does not touch the Claude JSON path or
  the Codex TOML path.
- D1 changes the Claude JSON path (drop the `Format::ClaudeJson` exemption
  from the conflict check, and return the user's bytes when the entry
  already matches) and the Codex TOML path (compare instead of replace, and
  return the user's bytes when the table already matches).
- The skip feature adds `plan_excluding`/`plan_with_policy` next to `plan`
  and filters detection by adapter id. It reports an exclusion through
  `HarnessReport.skipped_reason: Option<String>`, the same field name and
  type #50 introduces, so the rebase keeps one field instead of two. #50's
  `plan` hunk adds the `has_unsafe_config_target` check at the top of the
  per-harness loop; the skip hunk changes the `ADAPTERS` map closure above
  it. Both can be kept. D2 also writes `skipped_reason` for a client-local
  ambiguity instead of failing that client; #50's Antigravity path does the
  same for its own client-local reasons.
- #50's `install_contract.rs` hunk extends the fixture-driven contract test.
  D1 extends the same test with three named tests and relaxes the
  `id != "claude-code"` exemption in the shared conflict loop. The named
  tests and the shared-loop change are independent of the Antigravity
  fixture rows.

**Resolution order.** Land #50 first, then rebase D1 and the skip feature
onto it. When resolving, keep #50's `render_antigravity_json` and
`has_unsafe_config_target` intact and re-apply D1's Claude/Codex changes
verbatim; they do not interact.

## Seams with #51 (ambiguous-config message design)

#51 adds only `docs/design/setup-ambiguous-config-messages.md`. There is no
code overlap, so the design document can be updated independently once its
implementation lands.

The design document covers the *ambiguous-config* diagnostic. D1 introduces
a different diagnostic — `existing emo entry differs; review it manually` —
which already existed for every client except Claude Code and Codex. D1
reuses that exact message, so #51's templates do not need to be extended
for it. If #51's implementation later changes the wording of that message,
the D1 assertions in `install_contract.rs` and `crates/emo-cli/src/setup.rs`
that check `contains("existing emo entry differs")` must be updated in the
same change.

**Behavior seam.** #51's design says plan and apply always fail closed on an
ambiguous config. D2 changes the default CLI behavior to isolate that client
and continue with the healthy ones; `--strict` preserves the fail-closed
behavior the design describes. The strict branches keep the existing
`<client> config is ambiguous: ...` wording, so #51's templates still fit the
strict path. The default isolation reason is a shorter, content-free
`ambiguous config: <reason>; left unchanged` line that names files only, and
never configuration contents. If #51 implements its path-rich templates, apply
them to the strict error and keep the isolation reason value-free. Apply's
pre-write recheck still fails the whole run for a *non-isolated* client when
a sibling layer or JSONC file appears after planning; an isolated client is
not rechecked because it is never written.

## Seams with the #53 integration batch

The D1/skip/D2–D5 work originally started from `4ef5bee`, then followed
`2d6bbd3` and later master through merges. This branch is now rebased onto
master `58bbac64e` (#56, integration batch 2), which folds in #50, #51, #53
and #55. The old `2d6bbd3` reconciliation is not replayed; it conflicts with
newer master code and its fixes are already upstream. `Cargo.lock` stays at
the base revision: this branch adds no dependency, so the unrelated
transitive upgrades from the first regeneration were reverted. Nothing here
modified any other branch.

## Base-blocking compile breaks (not introduced here)

The `4ef5bee` base did not compile. These were pre-existing on that base and
were confirmed by stashing the local changes and rebuilding. Current master
resolves them; the list is kept so the original block stays distinguishable
from this branch's changes:

- `crates/emo-daemon/src/server.rs`: `line.zeroize()` on a non-value, an
  untyped `mpsc::channel`, and `Arc<Shared>` passed where `&Shared` is
  expected at the `prepare_email`, `prepare_line_send` and
  `confirm_line_send` call sites.
- `crates/emo-daemon/src/client.rs`: `request` moves `command` before
  borrowing it for `response_timeout`.
- `crates/emo-daemon/src/ipc.rs`: the `Debug` impls for `Command` and
  `ResponseBody` do not cover `WaitMessages`, `CancelWait`, `WaitResult`,
  `WaitCancelled` and `SubscriptionOverflow`.
- `crates/emo-api/src/lib.rs`: `#[serde(default)]` on a field of a struct
  that does not derive `Serialize`/`Deserialize`.
- `crates/emo-cli/src/main.rs`: `anyhow::ensure!`/`anyhow::bail!` used in a
  function returning `Result<_, EmoError>`, and `EmoError` has no
  `From<anyhow::Error>`.

The `emo-cli` `guide_text` fix (unescaped quotes in a `format!` string) is
already upstream; the local commit that carried it was dropped during the
rebase. The remaining listed breaks were fixed by the integration owner.

## Verification that ran on this branch

For the D2–D5 batch the machine's only heavy compile slot was reserved for
the integration owner, and `cargo build`, `cargo test`, `cargo clippy` and
`just check` were forbidden locally. Only static checks ran on the edits:
`rustfmt --edition 2024 --check`, `bash -n` on the scripts, and
`git diff --check`. Hosted verification is branch-scoped in
`.github/workflows/isolated-branch.yml`, because `ci.yml` triggers only on
pushes to `master` and on pull requests.

Before the rebase onto `58bbac64e`, hosted run
[47669121614](https://github.com/zhpigh/emo/actions/runs/47669121614) passed
both jobs on commit `58d83fb9`; the rebased head is verified by the draft PR's
two hosted gates:

- **Completion gate on the isolated branch head** — `just check` (fmt, clippy
  with `-D warnings`, all tests including the new D2/D3/D4 tests, architecture,
  docs, dev-speed-test, audit-guard, worker-recovery, release-package-test) and
  the Rust 1.89 workspace build.
- **Real release artifact ships all three binaries** — `cargo build --release
  --workspace`, `scripts/dev/package-release.sh dist/emo`, the checker on both
  `dist/emo` and `dist/emo.tar.gz`, and the missing-`emo-daemon` negative case,
  which failed as required. This is a real build, not a synthetic package.

The D1 batch ran these before the heavy-slot restriction:

- `cargo test -p emo-harness --all-features` — 34 passed.
- `cargo test -p emo-cli --lib` — 26 passed. Run with the base-blocking
  daemon and `emo-api` breaks patched locally; those patches are not part
  of this branch.
- `cargo test -p emo-core --test docs_index` — 5 passed.
- `cargo clippy -p emo-cli --lib --all-features -- -D warnings` — clean.
- `cargo clippy -p emo-harness --all-targets --all-features -- -D warnings`
  — clean.
- `cargo fmt --all -- --check` — clean.
- `scripts/dev/test-release-package.sh` — PASS.

`just check` could not run end to end because the base does not compile.
