# emo-onboarding

`emo-onboarding` owns the implemented-channel registry and the side-effect-free
offline diagnostic engine. It has no daemon dependency. Setup guides and the
CLI channel summary use this registry instead of maintaining separate lists.

## Registry contract

`CHANNELS` has a stable order and contains only adapters implemented on this
branch: `feishu`, `dingtalk`, `qq`, `discord`, `wecom`, `wechat`, `telegram`,
`googlechat`, `matrix`, `mastodon`, `messenger`, `viber`, `slack`, `email`, `x`,
`whatsapp`.
Mastodon provides official mention polling and reply-only text sends; Messenger
is an official outbound-only text reply slice with receive disabled because the
required public webhook path is not implemented. Viber is an official
outbound-only text sender whose receive capability is false while public HTTPS
webhook ingress remains blocked. WhatsApp Cloud is an official API channel with outbound text plus a signed inbound seam behind the user-operated HTTPS gateway and private Unix ingress; live callback evidence remains owner-supplied. Matrix provides official Client-Server API
receive polling and explicitly authorized text sends. X provides official DM
polling and human-confirmed text sends. Email is one unified top-level channel;
its mailboxes remain internal accounts. Offline doctor checks
`EMO_EMAIL_ACCOUNTS`, the shared authentication usernames, and the required
per-account environment names derived from each account id. It applies the
email crate's pure startup validation to account ids, identities, endpoints,
auth modes, and watched folders. It reports credential references by name and
presence only, never reads credential values, and does not contact a provider.
Use [`emo email discover`](emo-email-onboarding.md) for offline provider
discovery or the [email subsystem guide](emo-channel-email.md) for transport
setup.
`googlechat`, `matrix`, `mastodon`, `messenger`, `viber`, `slack`, `line`.
Messenger is an official outbound-only text reply slice; its receive capability
is false because the required public webhook path is not implemented. Viber is
an official outbound-only text sender whose receive capability is false while
public HTTPS webhook ingress remains blocked. LINE is an official outbound-only
text push slice whose receive and daemon reply remain fail closed. Matrix uses
official bounded receive polling and explicitly authorized text sends. Mastodon
provides official mention polling and reply-only text sends. The planned `email`
adapter is deliberately absent; requesting it produces an `unknown_channel`
diagnostic.

`googlechat` is an official Google Chat API channel with receive polling and
text sends. File send and download are unsupported. Its registry entry records
implementation capability only: live Workspace authorization, Chat app
deployment, and real delivery remain **未验证** until owner evidence exists.

`line` is an official LINE Messaging API **outbound-only** partial channel. Its
registry records `receive: false`, `send_text: true`, `send_file: false`, and
`download: false`, with `default_mode: "send_only"`. The daemon can push text to
explicitly authorized targets, but receive and daemon reply remain fail closed
because LINE requires a public HTTPS webhook and public ingress/cloud relays are
paused. Offline configuration never proves LINE authorization or delivery.
`whatsapp` is an official WhatsApp Cloud API channel with per-contact inbound and per-send-approved outbound text. Receive requires the owner-operated public HTTPS gateway and private Unix connection profile because emo never hosts a public callback; the repository supplies that gateway as a separate loopback-only process (`emo whatsapp gateway`). The AI addresses a person by the scoped opaque contact reference learned from that contact's inbound message, and every send needs one explicit single-use approval bound to the canonical destination and body hash. File send and download are unsupported. The registry requires `EMO_WHATSAPP_ALLOWED_RECIPIENTS` to contain
1–128 unique exact canonical `phone:<8-15 decimal digits>` targets within 8192
bytes and `EMO_WHATSAPP_SEND_AUTHORIZED` to parse as true; offline doctor validates
both without reading the access-token value. The adapter enforces the same
allowlist and explicit authorization before transport. Its `send_only`
onboarding mode and local configuration readiness do not claim live token
authorization or delivery.

`matrix` is an official Matrix Client-Server API channel with bounded outbound
`/sync` receive polling and explicitly authorized text sends. File send and
download are unsupported. Its registry records the access token as a secret
reference, validates the HTTPS homeserver and room lists offline, and enforces
that send rooms are a subset of receive rooms. Live homeserver compatibility and
delivery remain **未验证** until owner evidence exists.

`viber` is an official Viber Bot API channel with outbound text sends only. Its
`receive` capability is false and its default mode is `send_only`; public HTTPS
webhook ingress is paused. File send and download are unsupported. Its registry
descriptor associates `inbound_blocked` with
`approve_public_webhook_ingress`; offline doctor reports `receive: false` but
does not claim that receive can be enabled. Live account authorization and
delivery remain **未验证** until owner evidence exists.

`weibo` is deliberately absent from `CHANNELS`. The
[Weibo readiness crate](emo-channel-weibo.md) is not a daemon adapter and has no
send or receive capability, so listing it as an implemented channel would be
misleading. Its documented capability matrix remains fail-closed.

Each descriptor records:

- implementation capabilities: `receive`, `send_text`, `send_file`, `download`;
- required and optional configuration fields, including secret markers;
- explicit credential pairs shared by every multi-field channel;
- official endpoint profiles and host/path override allowlists;
- platform-side authorization requirements;
- recommended onboarding mode (`receive_only`, `outbound_only` for Messenger, or
  `send_only` for LINE and Viber, with WhatsApp using `receive_only` for its user-gateway connection seam), target
  format, and owner guide;
- stable reason codes and remediation ids.

Personal WeChat (`wechat`, 微信) uses the official Tencent iLink/ClawBot beta
API, so its registry entry is `official_api: true`; the historical
`emo-channel-wechat-desktop` AX connector is not a send/receive provider and is
not loaded by the daemon, so the daemon reports no runtime detection state for
it. WeCom (`wecom`, 企业微信) remains a separate official API channel and
shares no configuration, credentials, destination syntax, or status semantics
with it.
Telegram, Slack, Google Chat, Matrix, Mastodon, Messenger, Viber, WhatsApp
Cloud, and X use official APIs; WhatsApp uses only the owner-operated public
HTTPS gateway plus private Unix ingress, with no emo public webhook or relay.
WhatsApp Cloud pins the Graph API host and exposes signed inbound text plus outbound text in this slice. Messenger advertises
`send_text`
only; receive, file send, and download are false. Viber also advertises outbound
text only and keeps receive blocked. Google Chat pins its OAuth and Chat API
hosts, Messenger pins the Graph API base, and Viber pins its Bot API host.
Mastodon uses an operator-selected instance, but both the connector and doctor
require a canonical HTTPS origin without credentials, query, fragment, port,
path, IP literal, or localhost host. X pins `api.x.com` and `x.com`, records its
four exact OAuth scopes, and requires the authenticated numeric user id alongside
the access token so own events are excluded from inbound delivery.
Telegram, Slack, Google Chat, Matrix, Messenger, LINE, Mastodon, and Viber use
official APIs; no public webhook or relay is introduced. Messenger is an official
outbound-only text-reply slice; its receive capability is false because the
required public webhook path is not implemented. It advertises `send_text` only;
receive, file send, and download are false. Viber also advertises outbound text
only and keeps receive blocked. Google Chat pins its OAuth and Chat API hosts,
Messenger pins the Graph API base, and Viber pins its Bot API host. LINE pins
`https://api.line.me` with no endpoint override. Its access token is required for
push; its channel secret is optional for push and mandatory before any future
webhook verifier can be enabled, but does not make receive available. Matrix
uses a validated HTTPS homeserver, receive-room allowlist, and send-room subset
contract. Mastodon uses an operator-selected instance, but both the connector and
doctor require a canonical HTTPS origin without credentials, query, fragment,
port, path, IP literal, or localhost host.

The registry describes implementation, not live authorization. `default_mode`
is onboarding metadata for this slice: it does not change the existing daemon
send policy or bypass `EMO_ALLOW_SEND` / destination allowlists. LINE additionally
requires exact channel and destination grants in the daemon; token-only
configuration can be reported as configured while sends remain denied until
those grants exist.

## Offline doctor

```sh
emo doctor --offline
emo doctor --offline --json
emo doctor --offline --json --channel feishu --channel wecom
```

Global `--home` / `EMO_HOME` selects the directory to inspect. An empty channel
selection reports all implemented channels; repeated `--channel` flags filter
channel diagnostics while local invariant checks still run. Selected known
channels retain registry order and unknown ids sort last. Summary counters are
scoped to the reported selection; `registry_total` always reports the complete
registry size.

Offline mode:

- never starts, stops, signals, or contacts the daemon;
- performs no network I/O and opens no channel connection;
- normally treats fields marked secret as presence-only;
- makes one documented exception for LINE: it reads present LINE credential
  values locally and applies the same pure UTF-8/printable-ASCII/length/pairing
  contract as daemon startup, without network access or echoing values;
- reports credential references truthfully: present LINE credentials use
  `value_inspected: true`, while all other references remain
  `present` / `value_inspected: false` only;
- validates non-secret fields without echoing their values;
- reads only existing local files and does not create `EMO_HOME` or runtime
  files;
- reports platform authorization as `authorized: "not_checked"` in every case.

Configuration validation is intentionally narrower than a live probe. Presence
does not prove that a token is valid. `configured: "configured"` means required
references are present and all applicable local pure-validation contracts and
non-secret field profiles are satisfied; for LINE this includes rejecting a
channel secret without an access token. It does not prove platform authorization,
reachability, target validity, or permission to send.

For email, an unconfigured selection reports `email_not_configured` with
`EMO_EMAIL_ACCOUNTS` as the next environment-only step. Once accounts are
present, missing `EMO_EMAIL_ACCOUNT_<PREFIX>_*` fields are reported by their
concrete environment-variable names. Account ids, sender identities, endpoint
hosts, auth modes, default-identity flags, and watched folders use the same pure
validation contract as daemon startup. Case-variant INBOX aliases are rejected
as duplicates while ordinary folder names remain case-sensitive. OAuth refresh
client settings are checked only when an account selects `oauth2`, matching
daemon startup behavior. Diagnostics contain environment-variable names and
reason codes only, never raw account configuration values.

Credential-bearing endpoint overrides fail closed to explicit official host
and path allowlists. Feishu additionally accepts the official Lark international
host. Arbitrary HTTPS overrides are rejected by both the connector and doctor;
diagnostics never echo the rejected value. WeChat is enabled only by an explicit
true opt-in value, and its parseable poll interval is clamped with the same
helper used by the connector.

### Read-only store inspection

The permission check inspects metadata only for `facts.db` and its WAL/SHM
sidecars, in addition to the existing private paths. It never reads row data or
changes file contents. Newly opened stores are created with owner-only `0600`
permissions on Unix.

The store opens with SQLite `mode=ro&immutable=1` plus `query_only`, preventing
creation of WAL/SHM sidecars. Because immutable mode reads the checkpointed
snapshot, a nonempty `facts.db-wal` yields a `store_wal_pending` skip rather than
claiming to have audited stale schema. A missing store yields `store_missing`.
Neither case is presented as a passing privacy check. The schema audit
enumerates every user table and every column, rejects tables outside the
`task_facts` allowlist, and checks all columns for forbidden content names.

### Stable JSON schema

`--json` emits one JSON object on stdout and no human preamble. Diagnostics and
remediation ids are stable; schema changes require incrementing
`schema_version` (currently `2`).

```json
{
  "schema_version": 2,
  "mode": "offline",
  "status": "warn",
  "exit_code": 2,
  "summary": {
    "implemented": 14,
    "registry_total": 14,
    "enabled": 0,
    "configured": 0,
    "invalid": 0,
    "not_configured": 14
  },
  "checks": [
    {
      "id": "local_permissions",
      "status": "pass",
      "reason": null,
      "evidence": ["home: checked"]
    },
    {
      "id": "no_message_persistence",
      "status": "skipped",
      "reason": {
        "code": "store_missing",
        "remediation": "start_daemon_once",
        "fields": []
      },
      "evidence": ["store: absent"]
    }
  ],
  "channels": [
    {
      "id": "feishu",
      "display_name": "飞书",
      "implemented": true,
      "enabled": false,
      "configured": "not_configured",
      "authorized": "not_checked",
      "capabilities": {
        "receive": true,
        "send_text": true,
        "send_file": true,
        "download": true
      },
      "credential_refs": [
        {
          "name": "EMO_FEISHU_APP_SECRET",
          "present": false,
          "value_inspected": false
        }
      ],
      "reasons": []
    }
  ]
}
```

The example is abbreviated to one channel; the real all-channel report contains
all implemented channels in registry order. Check evidence contains fixed labels
and counts, not credential values, configuration values, row data, or schema
column names.
Unknown channels have `implemented: false`, `configured: "invalid"`, and an
`unknown_channel` reason.

### Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Enabled channels are locally healthy and local invariant checks pass. Disabled channels are allowed. |
| `1` | An enabled channel is invalid, or an unknown channel was requested. |
| `2` | No channel/local failure, but offline evidence is incomplete (for example missing store or uncheckpointed WAL). |
| `3` | A local privacy, schema, or permission invariant failed. |

Local invariant failures take precedence over channel failures, which take
precedence over incomplete-evidence warnings. JSON and human output use the
same report and process exit code.

## Tests

Registry tests pin the implemented set/order, including the single `email`
channel. Diagnostic tests cover exact partial-pair reasons, secret non-access,
email account readiness and OAuth refresh dependencies, endpoint redaction,
schema key stability, exit-code precedence, unknown/filter ordering, WeChat
poll bounds, Discord intent-flag values, Mastodon configuration and redaction,
Viber's exact receiver allowlist and blocked receive state, empty schemas,
forbidden columns, permissions, and missing or uncheckpointed stores. CLI
integration tests run with a fake daemon that would leave a marker if spawned,
verify byte-for-byte database and directory snapshots, and assert secret
canaries never reach stdout or stderr. No test requires channel credentials or
external network access.
Registry tests pin the implemented set/order and exclude planned channels.
Diagnostic tests cover exact partial-pair reasons, secret non-access outside the
LINE pure-validation exception, LINE invalid-pair/shape and non-UTF-8 redaction,
endpoint redaction, schema key stability, exit-code precedence,
unknown/filter ordering, WeChat poll bounds, Discord intent-flag values,
Mastodon configuration and
redaction, WhatsApp's send-only capability and metadata validation, Viber's
exact receiver allowlist and blocked receive state, empty
schemas, forbidden columns, permissions, and missing or uncheckpointed stores.
CLI integration tests run with a fake daemon that
Diagnostic tests cover exact partial-pair reasons, secret non-access, endpoint
redaction, schema key stability, exit-code precedence, unknown/filter ordering,
WeChat poll bounds, Discord intent-flag values, WhatsApp's send-only capability
and metadata validation, Mastodon configuration and redaction, Viber's exact
receiver allowlist and blocked receive state, empty schemas, forbidden columns,
permissions, and missing or uncheckpointed stores. CLI integration tests run with
a fake daemon that
would leave a marker if spawned, verify byte-for-byte database and directory
snapshots, and assert secret canaries never reach stdout or stderr. No test
requires channel credentials or external network access.
