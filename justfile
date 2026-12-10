default:
    @just --list

# Build release binaries, verify the real build ships all three, then run the
# one-command Harness onboarding. A missing binary fails before setup.
install:
    cargo build --release --workspace
    scripts/dev/check-release-package.sh --build-dir target/release
    ./target/release/emo setup

# Build independently distributable plugin packages in a new empty directory.
# The output directory must not exist; use `just plugin-packages-rebuild` to
# regenerate the default one.
plugin-packages:
    ./scripts/package-plugins.sh

# Regenerate the default plugin package directory, replacing the packages it
# holds. It never writes into a directory that holds anything else.
plugin-packages-rebuild:
    ./scripts/package-plugins.sh --rebuild

# Build the real workspace, stage a releasable directory and archive, and
# verify both carry emo, emo-mcp and emo-daemon. Never publishes a release.
package dir="dist/emo":
    cargo build --release --workspace
    scripts/dev/package-release.sh {{quote(dir)}}
    scripts/dev/check-release-package.sh {{quote(dir)}}
    scripts/dev/check-release-package.sh {{quote(dir)}}.tar.gz

# The single completion gate.
check: fmt clippy test architecture docs dev-speed-test verify-selftest guard-criterion-test audit-guard worker-recovery release-package-test plugin-package-test verify-observation

# Exercise the observe-only live path using a Unix-socket stand-in, never a provider.
verify-observation:
    cargo build -q -p emo-cli --bin emo
    python3 -I scripts/dev/test-live-observation.py target/debug/emo

fmt:
    cargo fmt --all -- --check

clippy:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

test:
    cargo test --workspace --all-features

architecture:
    cargo test -p emo-store --test architecture
    cargo test -p emo-webhook --test architecture
    cargo test -p emo-channel-xiaohongshu --test architecture
    cargo test -p emo-channel-line --test architecture
    cargo test -p emo-channel-bilibili --all-targets --all-features

docs:
    cargo test -p emo-core --test docs_index

# Offline regression tests for the read-only development-speed collector.
dev-speed-test:
    scripts/dev/test-dev-speed.sh

# Bind the gate to Cargo's actual artifacts, including custom target dirs.
# Running with unusable inherited overrides makes any reselection fail the gate.
verify-selftest:
    #!/usr/bin/env bash
    set -euo pipefail
    bin_dir=$(cargo build --locked -q --message-format=json-render-diagnostics \
        -p emo-cli --bin emo -p emo-mcp --bin emo-mcp -p emo-testkit --bin emo-verify-fixture | \
        jq -ers '
          [.[] | select(.reason == "compiler-artifact" and .executable != null and .target.kind == ["bin"])]
          | if map(.target.name) | sort == ["emo", "emo-mcp", "emo-verify-fixture"] then
              map(.executable | sub("/[^/]+$"; "")) | unique
              | if length == 1 then .[0] else error("expected one artifact directory") end
            else error("expected the three verifier executables") end')
    poison=$(type -P false)
    EMO_BIN="$poison" EMO_MCP_BIN="$poison" EMO_VERIFY_FIXTURE_BIN="$poison" \
        scripts/dev/verify-channel.sh --self-test --built-bin-dir "$bin_dir"

# Offline contract test for the COLLECTED_ENV expansion criterion.
#
# The criterion is the awk program inside scripts/dev/verify-channel.sh.
# These controls extract it BYTE FOR BYTE and judge it, so what is tested
# is what ships. The mutant suite breaks one property of the criterion at
# a time and asserts that the controls catch every break, so a control
# that never fails proves nothing. The oracle then measures every control
# against the RUNTIME, so a control cannot assert something the runtime
# disagrees with.
#
# The controls assert the union over bash 3.2 and bash 5.2, and a single
# interpreter cannot decide that union on its own, so the oracle checks
# what the interpreter it runs under can decide and reports the rest as
# UNDECIDED rather than as a pass. The macOS lane runs bash 3.2, which
# decides all of them; the ubuntu lane runs bash 5.2, which decides fewer
# and reports the rest as undecided. Neither lane fails because of that,
# and neither lane claims to have checked what it could not decide.
guard-criterion-test:
    scripts/dev/test-guard-criterion.sh
    scripts/dev/test-guard-criterion-mutants.sh
    scripts/dev/measure-guard-controls.sh scripts/dev/test-guard-criterion.sh

# Offline contract test for the read-only release-package content check.
release-package-test:
    scripts/dev/test-release-package.sh

# Offline contract test for the plugin packaging script's output ownership
# rules. It never builds a real plugin.
plugin-package-test:
    scripts/dev/test-package-plugins.sh

# Inspect a built release directory or archive for emo, emo-mcp and emo-daemon.
release-package-check directory:
    scripts/dev/check-release-package.sh {{quote(directory)}}

# Offline, read-only isolation audit (prints metadata-only JSON).
audit:
    cargo run -q -p emo-cli -- audit isolation --source-root .

# Static isolation guard + baseline comparison; blocking. Uses a private
# temporary home so ambient desktop state cannot change the CI result.
audit-guard:
    #!/usr/bin/env bash
    set -euo pipefail
    home="$(mktemp -d)"
    trap 'rm -rf "$home"' EXIT
    chmod 700 "$home"
    cargo run -q -p emo-cli -- --home "$home" audit isolation \
        --source-root . \
        --guard docs/isolation/isolation-guard.json \
        --baseline docs/isolation/isolation.baseline.json

# Hermetic contract tests for the read-only Orca recovery helper.
worker-recovery:
    ./scripts/dev/test-worker-recovery.sh

# Offline benchmark (local/operator-run; not currently enforced by CI).
bench:
    cargo run -p emo-bench -- --mode offline --samples 1000 --out docs/performance/benchmark.json

# Offline guard-threshold comparison against perf-guard.json (local/operator-run; not currently enforced by CI).
bench-guard:
    cargo run -p emo-bench -- --mode offline --samples 1000 --guard docs/performance/perf-guard.json

# Prove the Stage 2 collaboration contract runs inside the real resident
# daemon: one human owner, two distinct Harness actors, one handoff.
verify-collaboration:
    cargo build -p emo-daemon -p emo-mcp
    scripts/dev/verify-collaboration.sh

# Fixture-only online skeleton smoke path (status scenario skips the default full guard); no live send/e2e support.
bench-online:
    cargo run -p emo-bench -- --mode online --scenario status --samples 200 --out docs/performance/benchmark-online.json

# Fixture-only e2e skeleton smoke path (status scenario skips the default full guard); no live send/e2e support.
bench-e2e:
    cargo run -p emo-bench -- --mode e2e --scenario status --samples 20 --out docs/performance/benchmark-e2e.json

# Performance PR completion gate.
perf: check bench-guard
