# emo-channel-teams

`teams` (Microsoft Teams) is an opt-in, **public-preview**, text-only bot channel. The
resident daemon receives activities over an outbound ACS Socket Mode connection and
sends explicitly approved text via the official Connector REST API. No polling,
webhook, public listener, tunnel, relay, personal account, Graph API, history import,
attachment handling, cards, or interactive invokes. See the [decision record](../adr/0012-microsoft-teams-acs-socket-mode.md).

## Owner-supplied requirements

1. Use a newly created Teams bot/agent eligible for Socket Mode in a tenant the
   owner is authorized to administer. In Teams Developer Portal, open **Tools →
   Bot management → Configure → Delivery method → Socket mode** and save. Allow
   about a minute for propagation. Existing bots/tenants may not be eligible;
   the Teams Store requires HTTPS delivery, and Microsoft recommends HTTPS for
   production. emo does not substitute that delivery mode when preview is unavailable.
2. Use the bot's own Microsoft Entra application ID and client secret **value**.
   The app uses the OAuth client-credentials grant, requesting only
   `https://api.botframework.com/.default`. No delegated user consent, extra
   Microsoft Graph permissions, or application-wide chat-read permissions are used.
3. Create or upload the Teams app package through the tenant's approved process.
   Enable the Teams channel on an Azure Bot registration if applicable. In the
   app manifest declare only the bot scopes you need (`personal`, `team`, or
   `groupchat`), and install the bot in a dedicated test chat/team with the
   required tenant app approval. This adapter does not use resource-specific
   consent to read unmentioned conversations; in a team or group chat, address
   the bot with an @mention where Teams requires one.
4. Supply the following names only to the process starting `emo-daemon`. Do not
   put values in repositories, Harness configs, chat, command history, or evidence.

| Variable | Set to |
| --- | --- |
| `EMO_TEAMS_TENANT_ID` | Directory tenant GUID for single-tenant registrations; `botframework.com` for multi-tenant registrations |
| `EMO_TEAMS_CLIENT_ID` | Bot's Entra application GUID |
| `EMO_TEAMS_CLIENT_SECRET` | Bot's client secret value |
| `EMO_TEAMS_REGION` | One public geo: `amer` (default), `emea`, or `apac` |
| `EMO_TEAMS_TENANT_IN_PATH` | Default `false`; set to `true` only if the owner confirms the preview tenant-path route is enabled and a directory GUID is configured |

All three required values must be present together. `emo doctor --offline --json
--channel teams` checks non-secret configuration without opening a socket or checking
authorization; the secret is checked for presence only. Restart the daemon after
changing configuration. `emo doctor --channel teams` shows live connectivity from
the daemon: `connected` means it validated a matching `SocketReady` for the configured
geo, not that it can send to every conversation. Configure only the geo under test;
this slice does not provide global coverage. Microsoft recommends one socket per geo
for global delivery; connectivity in one geo does not establish it for the others.

## Transport, limits, and cost

- Entra token: `https://login.microsoftonline.com/<tenant>/oauth2/v2.0/token`.
  The daemon caches it in memory and refreshes shortly before expiration.
- ACS connect: `POST https://{geo}.botapi.skype.com/{geo}/v3/websockets/connect`
  with an empty body and a bot bearer token. The opt-in route inserts
  `/{tenant-guid}` before `/v3`. These routes follow the **official Microsoft
  sample**, which says the tenant route depends on a service rollout flag.
  Microsoft Learn shows the shorter `/{version}/websockets/connect` route on
  the same host. There is no route probing or implicit fallback; neither route
  variant is claimed to work in a live tenant based on offline tests alone.
- SignalR: one-use token, HTTPS `/client/negotiate` and TLS WebSocket JSON hub
  protocol on the validated `*.service.signalr.net` instance. The daemon waits up
  to 30 seconds for `SocketReady`, sends a SignalR keepalive every 15 seconds,
  and reconnects on socket inactivity or loss. It reconnects with a fresh ACS
  token after drops and requests replacement about 60 seconds before expiry,
  while continuing to poll the active socket for inbound activities and
  keepalives. It keeps the retired socket for five seconds of inactivity after
  its last received activity so pending client invocations can drain. An explicit
  `reconnect: false` close notice is terminal, including `Replaced`; the gateway
  does not reconnect after an external replacement. ACS `401`/`403` stop retries
  until restart; `429` honors a numeric `Retry-After` (capped at 24 hours), and
  other transient failures use jittered backoff. Microsoft applies per-bot
  regional socket quotas; do not run extra instances for the same test bot.
- Intake: a SignalR `Activity` carries the ACS envelope. A text delivery gets
  a client result `200` after its normalized message enters the bounded queue;
  a full queue gets `500`. Unsupported non-invoke events are ignored and
  acknowledged; interactive invokes return `501`. This is in-memory delivery,
  not a durable receipt. A bounded cache deduplicates by conversation and message ID.
- Sending: the daemon posts a text `message` to the official `serviceUrl`, using
  `/v3/conversations/{conversationId}/activities`. It returns an opaque ID from
  the successful response. Teams outbound replies are unsupported: any
  `reply_to` is rejected at the adapter, CLI, MCP, and raw IPC boundaries before
  a transport send. emo caps outgoing text at 28,000 UTF-8 bytes and incoming
  text at 1 MiB. A send is attempted once: on `429`, wait per the service's retry guidance before
  explicitly deciding whether to retry; on timeouts, check Teams first to avoid
  duplicates. The [Teams rate-limit guidance](https://learn.microsoft.com/en-us/microsoftteams/platform/bots/how-to/rate-limit)
  provides changeable estimates (including 50 requests/second per app per tenant
  and per-thread limits), not a quota guarantee.
- emo provisions no Azure resources and charges nothing for this channel.
  Confirm tenant licensing, Azure Bot registration and service pricing with the
  owner before onboarding; Socket Mode preview is not a promise of free service.
  See [Azure Bot Service pricing](https://azure.microsoft.com/en-us/pricing/details/bot-services/).

## Local use and approved live acceptance

The destination is the full `conversation_id` from a received message, such as
`https://smba.trafficmanager.net/amer|conversation:19:example@thread.tacv2`. Copy it
exactly into `EMO_ALLOWED_CONVERSATIONS` (as a single entry), and include `teams` in
`EMO_ALLOWED_CHANNELS`. The service URL is limited to `smba.trafficmanager.net` on
HTTPS port 443, with a supported public Teams path, including Microsoft's
documented `https://smba.trafficmanager.net/amer-client-ss.msg/` form. Other
endpoint shapes fail closed. Do not infer the service URL from display names or
remove its path.

Only the owner (or an operator expressly authorized by the owner) should verify live:

1. Use a private `EMO_HOME`, set `EMO_ALLOW_SEND=0`, configure the test bot,
   and start `emo-daemon run`. Confirm `teams` reports connected and both file
   capabilities disabled. This check alone is not a message delivery test.
2. In the chosen Teams test conversation, send a unique synthetic test message
   to the installed bot. Confirm `emo recv --ids-only` shows the real delivery
   reference; read the body through authorized local IPC and verify it matches.
3. Set `EMO_ALLOW_SEND=1`, restrict the daemon's channel and conversation
   allowlists to the exact approved target, restart it, and wait for readiness.
   Confirm the target and text before issuing an explicit send, for example:

   ```sh
   emo send --channel teams --to 'https://smba.trafficmanager.net/amer|conversation:19:example@thread.tacv2' --text '<approved test text>'
   ```

   Confirm the returned activity ID and the message in the same Teams conversation.
   Teams replies are unsupported; `--reply-to` and MCP `reply_to` are rejected.
   MCP uses the same daemon policy and target syntax for ordinary explicit sends.
4. After a daemon restart, verify old bodies are absent from local reads. Check
   log and store scans without saving test bodies or credentials in evidence. In
   an approved preview window, observe a token renewal and verify receipt still
   works afterward. Record only readiness, timing, outcomes, and redacted errors.

No live tenant acceptance has been performed. The automated fixtures exercise
local protocol handling, lock order, explicit policy gating, and non-persistence
without real credentials or external network access.

## Plugin v1 migration seam

The adapter remains a self-contained `emo-channel-teams` crate behind the existing
`Channel`/`EventSource`/`ChannelSender` interfaces. Current master does not yet
contain the item-88 plugin host, so this slice keeps static daemon registration
and does not add a dependency on unpublished core/plugin contracts. The stable
plugin v1 contract is available on the separate item-88 lane; it is a subprocess
JSON protocol, not a Rust ABI or dynamically loaded library.

When that host is available on the integration base, package this adapter in an
independently built `emo-plugin-teams` executable. Its manifest would use
`id: "teams"`, `display_name: "Microsoft Teams"`, `plugin_type: "channel"`,
API/protocol version 1, the workspace core compatibility range, a hashed
executable entrypoint, `channel.receive_text` and `channel.send_text` with
`send_scope: "conversation"`, and `attachments: false`. Declare only environment
variable names for tenant/client identifiers, region/path options, and the
client-secret credential; list the official Entra, ACS, SignalR and Connector
host domains as review metadata. Use an empty closed config schema until the host
supports schema validation beyond the v1 empty-properties profile. The host
continues to own policy and channel connections; an enabled channel wrapper is
constructed without spawning, and the first channel request starts its child.

Migration changes only packaging and construction/registration: wrap this crate
behind plugin protocol v1, ship/install the executable through the approved local
or bundled-package path, then replace static Teams registration with
`PluginManager` loading. Keep ACS/SignalR handling, endpoint validation, memory-only
body handling, and adapter tests with the Teams implementation. No host contract,
credential values, protocol frames, or message bodies belong in `emo-core`, a
manifest, or plugin diagnostics.

## Official sources

- [Connect an agent without an SDK](https://learn.microsoft.com/en-us/microsoftteams/platform/agents-in-teams/connect-agent-without-sdk)
- [Configure delivery method](https://learn.microsoft.com/en-us/microsoftteams/platform/agents-in-teams/configure-delivery-methods-for-agents)
- [Microsoft Socket Mode sample](https://github.com/OfficeDev/Microsoft-Teams-Samples/tree/main/samples/bot-signalr-default-mode)
- [SignalR JSON hub protocol](https://github.com/dotnet/aspnetcore/blob/main/src/SignalR/docs/specs/HubProtocol.md)
- [SignalR transport negotiation](https://github.com/dotnet/aspnetcore/blob/main/src/SignalR/docs/specs/TransportProtocols.md)
- [Bot Framework Connector REST reference](https://learn.microsoft.com/en-us/azure/bot-service/rest-api/bot-framework-rest-connector-api-reference)
- [Connect a bot to Microsoft Teams](https://learn.microsoft.com/en-us/azure/bot-service/channel-connect-teams)
