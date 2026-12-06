# emo-channel-weibo

Readiness-only slice for the official Weibo Open Platform. The crate validates
local configuration shape, parses a synthetic `oauth2/get_token_info` fixture,
and reports a fail-closed capability state. It is **not** a `Channel` adapter,
is not registered by `emo-daemon`, and performs no network or filesystem I/O.

Full Weibo messaging remains **blocked**. The legacy public direct-message send
API is officially stopped, and no current official bounded polling or
owner-approved local-only direct-message receive contract was verified. This
slice must not be described as a connected Weibo channel.

## Capability matrix

| Operation | State | Reason |
| --- | --- | --- |
| Local app/account configuration validation | Implemented, offline | Separates App Key/App Secret from account access token/UID |
| Token metadata fixture parsing | Implemented, offline | Matches the documented `oauth2/get_token_info` response shape |
| App/account consistency check | Implemented, local only | Compares parsed metadata with configured identifiers; not an authorization probe |
| Direct-message text send | Blocked | Legacy `direct_messages/new` is documented as stopped |
| Direct-message receive | Blocked | No current official bounded polling contract verified; no owner-approved inbound path |
| Attachments | Blocked | Default-off and no approved messaging contract |
| Public post / link share | Not implemented | Official APIs exist, but they are public posts rather than direct messages |
| Webhook / callback listener | Not implemented | Public ingress and all cloud relays remain paused |

`WeiboReadiness` always reports `send_text: false`, `receive: false`,
`attachments: false`, and `app_account_binding_verified: false`. Complete local
credentials do not change that state.

## Configuration contract

The crate recognizes only these environment-variable names:

| Name | Role |
| --- | --- |
| `EMO_WEIBO_APP_KEY` | Registered application App Key; numeric identifier |
| `EMO_WEIBO_APP_SECRET` | Application App Secret; zeroized after use |
| `EMO_WEIBO_ACCESS_TOKEN` | Account OAuth access token; zeroized after use |
| `EMO_WEIBO_ACCOUNT_UID` | UID of the account that authorized the token; numeric identifier |

If none are present, `WeiboConfig::from_env()` returns `None`. If any are
present, all four are required. App Key and account UID must be nonempty ASCII
decimal strings of at most 4096 bytes. Secrets must be nonempty, at most 4096
bytes, and contain no ASCII whitespace or control characters. These are local
defensive checks, not platform validation.

App credentials and account authorization are intentionally separate. An App
Key/App Secret pair alone does not authorize an account operation. The official
OAuth documentation says the access token, not the UID alone, is the
authorization credential.

Diagnostics redact the App Key, App Secret, access token, account UID, token
scope, and token timestamps. No credential or identifier value is included in
errors. The crate has no logger, transport, listener, relay, scrape, desktop
automation, telemetry, auto-reply, forwarding, or persistence path.

## Official facts and missing facts

The following distinctions come from current official Weibo pages. Public
documentation does not prove that a particular owner account has a scope,
service plan, quota, or permission.

| Topic | Official evidence | Implementation consequence |
| --- | --- | --- |
| App credentials | [OAuth access token](https://open.weibo.com/wiki/Oauth2/access_token) uses `client_id` (App Key), `client_secret`, `grant_type=authorization_code`, `code`, and `redirect_uri` | Keep app and account credentials separate; do not invent token acquisition |
| Account authorization | The same OAuth page returns `access_token`, `expires_in`, `remind_in`, and `uid`, and says the access token rather than UID alone is the authorization credential | Require an account token and UID for readiness input; never treat UID as sufficient |
| Token metadata | [`oauth2/get_token_info`](https://open.weibo.com/wiki/Oauth2/get_token_info) accepts `access_token` and returns `uid`, `appkey`, `scope`, `create_at`, and `expire_in`; negative `expire_in` means expired | Parse the documented fixture shape and compare app/account identifiers locally; no live probe |
| Legacy DM send | [`direct_messages/new`](https://open.weibo.com/wiki/2/direct_messages/new) is deleted and its deletion log says `发送一条私信【该接口已停止开放】` | Do not call or reconstruct the stopped endpoint |
| DM receive | [`direct_messages/received`](https://open.weibo.com/wiki/2/direct_messages/received) currently exposes no usable receive specification | No receive implementation or claimed polling contract |
| Current public text post | [`statuses/update`](https://open.weibo.com/wiki/2/statuses/update) is `POST https://api.weibo.com/2/statuses/update.json`, requires OAuth `access_token` and `status`, limits ordinary text to 140 Chinese characters, supports `is_longtext=1`, and is frequency-limited | It creates a public post, not a direct message; not used as a messaging fallback |
| Current public link share | [`statuses/share`](https://open.weibo.com/wiki/2/statuses/share) is `POST https://api.weibo.com/2/statuses/share.json`, requires OAuth and a URL under the application's bound domain, and is frequency-limited | Not a DM contract; optional images remain default-off |
| Official CLI service | The [official CLI manual](https://open.weibo.com/cli/manual) describes OAuth login, experience/formal service requirements, a formal write limit of 60 calls/hour, dynamic command discovery, relation pagination that is not a snapshot, dedupe by `idstr`, and private messages as a write operation | Useful official context, but it does not establish a stable third-party DM endpoint/scope/receive contract for this adapter |
| Recipient identity | The verified public post APIs have no DM recipient contract; the stopped legacy DM page does not provide a current supported recipient specification | Do not invent `user:`/`group:` target parsing |
| Scopes | Token metadata can contain `scope`, but no current official DM scope name was verified | Do not claim a DM scope is granted or sufficient |
| Pagination | The CLI manual says relation pagination is not a snapshot and not to mix `page`, `cursor`, and `max_time`; dedupe by `idstr` | No DM receive cursor is implemented; do not generalize CLI relation pagination into a message inbox |
| Limits | The public post page documents the 140-Chinese-character ordinary limit and frequency limiting; the CLI manual documents 60 formal write calls/hour | These are not DM limits; no DM quota is claimed |
| Webhook / callback | OAuth authorization-code exchange requires `redirect_uri`; no current official DM webhook callback contract was verified | OAuth redirect is not a messaging webhook; no listener, tunnel, VPS proxy, or cloud relay is added |

The official CLI pages are JavaScript-rendered. The conclusions above were
checked against the rendered official manual rather than third-party summaries.
Account-console permissions, current service-plan entitlement, exact DM scopes,
and any future official receive path still require owner-side verification.

## Tests and validation boundaries

Hermetic tests parse `tests/fixtures/token_info.json`, exercise numeric and
string identifier forms, reject malformed fixture shapes, verify app/account
mismatch detection, prove fail-closed capabilities with complete synthetic
configuration, and check redaction of identifiers and credentials. The fixture
contains synthetic values only.

There is no mock server because this slice implements no transport. Tests do
not use real credentials, network access, GUI automation, or live Weibo calls.
Hosted CI remains responsible for the repository's full `just check` gate.

## Unblock criteria

Weibo can leave readiness-only state only after the owner approves an inbound
architecture and current official documentation establishes all of the
following:

1. a supported direct-message send endpoint, recipient identity, required
   scopes, response contract, and limits;
2. a supported receive path compatible with the outbound-only/private-ingress
   policy, including authentication, pagination/cursor semantics, dedupe,
   retries, and failure behavior;
3. explicit owner approval for any inbound exception, without a public listener,
   tunnel, VPS proxy, cloud relay, scraping, personal-account automation, or
   desktop simulation;
4. hermetic transport fixtures plus separate owner-verified live authorization
   evidence before any claim of interoperability.

Until then, the overall Weibo item is **not complete**.
