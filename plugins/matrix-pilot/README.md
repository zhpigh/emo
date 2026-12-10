# Matrix plugin pilot (item 128)

This standalone package tests whether the existing channel host can install,
discover and invoke a new plugin without any core registration. Its ID
`matrix-pilot` does not replace the host-native `matrix` channel. Do not enable
it in an existing production home. This is an offline contract test, **not** a
Matrix integration or a live account acceptance test.

## Matrix contract and explicit send boundary

- The [official Matrix Client-Server API][api] defines `GET
  /_matrix/client/v3/sync` for receive and `PUT
  /_matrix/client/v3/rooms/{roomId}/send/m.room.message/{txnId}` for room text.
  The latter requires a client transaction ID and an `m.text` message body.
- These endpoints use an access token. The default pilot only builds URLs;
  the optional `/sync` fixture below uses a synthetic bearer over a private
  Unix socket, not an account or a live homeserver.
- The normal pilot setting is `EMO_MATRIX_PILOT_HOMESERVER`, an HTTPS origin.
  A normal poll returns `missing_config`, `invalid_config`, or `connect_failed`:
  even valid configuration never triggers DNS, HTTP, or an inbound event.
- `channel.receive_text` is required by the host for a channel manifest. It
  does not imply working receive. The manifest omits `channel.send_text` and
  `send_scope`; the host denies sends before forwarding. A direct protocol
  `channel.send_text` request also fails with `not_permitted`. No send flag,
  default-room fallback, file transfer, automatic reply or webhook exists.
- Enabling real operations would require a separate review of owner consent,
  host and plugin send policy, an exact room allowlist, token handling, sync
  bounds and memory-only event handling. The normal manifest grants no
  credentials. The fixture can create metadata-only facts through the daemon;
  the pilot has no store access or persistent message or cursor state.

[api]: https://spec.matrix.org/latest/client-server-api/

## Core compatibility

The host gates every install on the manifest's `core_compatibility` range: a
package whose range excludes the running core version is refused with
`CoreVersionIncompatible` and never becomes an available channel. The pilot
therefore declares the exact core version it ships with
(`0.2.0..=0.2.0`, the same range the other first-party channel packages
declare) rather than a range the pilot was never built against.

`tests/core_compatibility.rs` reads the core version from the root workspace
manifest instead of hardcoding a literal, so a core bump fails that test
instead of leaving the pilot uninstallable. The same file pins the
`Cargo.lock` versions of `emo-core` and `emo-plugin-host` to the workspace
version, which is what keeps the `--locked` builds above working.

Two details a plugin author copying this pattern should know:

- The core version comes from the root workspace's
  `[workspace.package] version`, not from the plugin's own
  `CARGO_PKG_VERSION`: the latter names the plugin package, not the core it
  has to be compatible with. Reading the wrong one is exactly how a
  mismatched range hides behind a test that hardcodes a literal.
- The helper resolves that root manifest as `plugins/<name>/../../Cargo.toml`,
  relative to this package's own directory. The pilot therefore has to stay
  two levels under the repository root. Copying the package out of the
  repository does not silently misreport a version: the `../../crates/...`
  path dependencies fail to resolve first, so the build stops before any
  test runs.

Reading the workspace manifest needs a TOML parser, so the tests take a
`toml_edit` dev-dependency. It is a dev-dependency only: it is not linked
into the plugin binary and never reaches a packaged artifact. It pulls in
seven new lockfile entries — `toml_edit`, `indexmap`, `equivalent`,
`hashbrown`, `toml_datetime`, `toml_write` and `winnow` — which is the
observable dependency cost of this test pattern for a plugin author.

## Package and test without touching the host

Run these commands from the repository root. The standalone manifest keeps the
plugin out of the root workspace's dependencies and default packaging. The
per-package `Cargo.lock` pins this build independently of the host workspace.

```sh
cargo fmt --manifest-path plugins/matrix-pilot/Cargo.toml -- --check
cargo clippy --locked --manifest-path plugins/matrix-pilot/Cargo.toml \
  -p emo-plugin-matrix-pilot --all-targets --all-features -- -D warnings
cargo test --locked --manifest-path plugins/matrix-pilot/Cargo.toml \
  -p emo-plugin-matrix-pilot
```

The integration test computes the SHA-256 of the actual binary and assembles
`plugin.json` plus `bin/emo-plugin-matrix-pilot` in a temporary directory. The
base host installs it disabled, discovers it after explicit enable, and spawns
it for the first poll. The test observes an application-level denial from that
child, not just channel metadata. Separate requests verify v1 framing,
correlation, shutdown, send denial and hash mismatch rejection. The tests use
synthetic values in memory and never contact a homeserver or a real emo home.

To build that same package shape yourself, use a new temporary directory:

```sh
cargo build --locked --manifest-path plugins/matrix-pilot/Cargo.toml \
  -p emo-plugin-matrix-pilot
package=$(mktemp -d)
mkdir "$package/bin"
cp plugins/matrix-pilot/target/debug/emo-plugin-matrix-pilot "$package/bin/"
digest=$(shasum -a 256 "$package/bin/emo-plugin-matrix-pilot" | cut -d ' ' -f 1)
sed "s/@SHA256@/$digest/" plugins/matrix-pilot/plugin.json.in > "$package/plugin.json"
printf 'Offline plugin package: %s\n' "$package"
```

## One-shot synthetic inbound fixture

The normal build and checked-in `plugin.json.in` remain fail-closed. For a
local daemon smoke check only, build the standalone pilot with
`--features synthetic-fixture`, hash that executable, and add
`EMO_MATRIX_PILOT_SYNTHETIC_FIXTURE` to `permissions.environment_variables`
**in the temporary package manifest only**. Install and enable that package in
an isolated `EMO_HOME`; launch the daemon with that variable set to exactly
`1` in a clean environment. Never distribute the fixture binary or change the
normal manifest. Without both the compile flag and the runtime grant/opt-in,
polls still return the configuration stub errors listed above.

The first valid poll per fixture child generates a random ASCII canary in
memory and emits one v1 text event for `!synthetic:example.invalid`; later
polls return `null`. The stable event ID is `synthetic-inbound-once`. A
successful event can mark the channel connected momentarily under the ordinary
host semantics; this is synthetic and is not a check of Matrix connectivity.
All sends remain denied. Read or wait over private Unix-socket IPC, compare
without printing or writing message content, and scan temporary SQLite files,
sidecars and memory-captured diagnostics for both canary forms.

Run the scoped tests for both builds:

```sh
cargo test --offline --locked --manifest-path plugins/matrix-pilot/Cargo.toml
cargo test --offline --locked --manifest-path plugins/matrix-pilot/Cargo.toml \
  --features synthetic-fixture
```

## Matrix-shaped `/sync` fixture

`--features sync-fixture` adds a separate receive-only integration path. It uses
`GET /_matrix/client/v3/sync`, a synthetic `Authorization: Bearer` header, Matrix
`timeout` and room `filter` query values, and `since` from the prior page. The
only transport is HTTP over an explicitly granted Unix socket in a `0700`
directory with a `0600` socket. The fixed `.invalid` origin never reaches DNS
or IP; proxy, redirect and HTTP retry handling are disabled. Do not use real
credentials or a real homeserver.

In a temporary test package only, declare the following environment variables
and the synthetic credential name (`required: false` in `credential_variables`,
so the plugin can exercise its own missing-config path). The checked-in manifest
intentionally grants none of them.

| Variable | Purpose |
| --- | --- |
| `EMO_MATRIX_PILOT_SYNC_FIXTURE` | Explicit opt-in, exactly `1` |
| `EMO_MATRIX_PILOT_SYNC_SOCKET` | Absolute path to the private fixture socket |
| `EMO_MATRIX_PILOT_SYNC_ROOMS` | 1–16 unique, exact, comma-separated Matrix room IDs |
| `EMO_MATRIX_PILOT_SYNC_USER` | Synthetic own-user ID to exclude; no account lookup |
| `EMO_MATRIX_PILOT_SYNC_TOKEN` | Synthetic bearer beginning with `matrix-fixture-` |

The plugin caps each long-poll request at 1 s with a 1.8 s total HTTP deadline,
each response at 1 MiB, each page at 128 timeline events, and each text at 64
KiB. It validates a complete page before yielding any event. Only non-redacted
`m.text` from exact allowed joined rooms is delivered; a timeline event may
omit `room_id`, but an explicit value must agree with its room key. Malformed,
limited, oversized, rejected, or timed-out pages do not advance `since` and
return fixed redacted errors. An empty repeated cursor is idle and backs off;
a repeated cursor with deliverable events fails closed. The cursor is in memory
and advances only when the page has been drained to the host, not on daemon
storage acknowledgement: protocol v1 provides no accept/reject signal to the
child. There is no backfill, durable cursor, or exactly-once delivery guarantee.

```sh
cargo test --offline --locked --manifest-path plugins/matrix-pilot/Cargo.toml \
  --features sync-fixture --test sync_fixture
```

Real Matrix still needs owner-authorized HTTPS and account identity
(`/account/whoami`) verification, credentials, room membership, retry/gap policy, and separately authorized send support. No live round trip
is implied by the fixture results.

The [runtime contract](../../docs/plugins/contract.md) calls the install
manifest `plugin.json`; `install.json` in the base is a Harness test fixture,
not an input to the channel host. The production daemon's channel factory
already uses the generic host discovery API tested here. The test does not
start the production daemon. The root `just check` does not include this
standalone crate: a hosted job running the pilot commands above must be wired
separately to certify the pilot itself.

No mapping is needed for `matrix-pilot`. Switching the existing `matrix` ID
would require removing its host-native registration/dependency and addressing
migration: if both providers are configured, the daemon rejects the duplicate
instead of selecting one. No such migration or onboarding change is in scope.
