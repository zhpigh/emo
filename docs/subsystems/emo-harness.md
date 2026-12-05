# emo-harness

`emo-harness` describes the user-scope local stdio install contracts that `emo setup` can write. `emo harness list` lists their IDs; `emo harness show <id>` prints the official source and default location or exits `unsupported`. Neither command inspects credentials, runs a Harness, or starts the daemon.

An adapter defines its identity, config path and override, detection evidence, and server-entry format. The renderer takes only the existing config, the absolute `emo-mcp` command and `EMO_HOME`. It does not write files, enumerate the environment, or enable remote transport. Setup owns the transaction. JSON contracts support strict JSON only: malformed/JSONC files fail closed rather than stripping comments. A conflicting existing `emo` entry on a newly supported client must be reviewed manually, not overwritten. The pre-existing Claude/Codex entry replacement behavior is unchanged.

To add an adapter, verify the official location, stdio schema and approval settings; add the registry row and a fixture to `crates/emo-harness/tests/fixtures/install.json`. Run `cargo test -p emo-harness --test install_contract`. The fixtures check actual paths, merge semantics, exact entry keys, preservation of unrelated settings, and byte-idempotence. They do not certify a live Harness version.

See the [install guide](../install.md) for usage, and the [support matrix](../harness-matrix.md) for what remains unsupported.
