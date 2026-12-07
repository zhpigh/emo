# emo-channel-dingtalk

DingTalk robot adapter. Inbound bot callbacks use the official **Stream mode**
long connection; outbound text and files use the DingTalk OpenAPI. The daemon
connects outbound only, so there is no webhook URL, public address, or relay.

## Connection model

The adapter implements two official flows:

1. `POST /v1.0/gateway/connections/open` registers one `CALLBACK` subscription
   for `/v1.0/im/bot/messages/get`. The response contains a WebSocket
   `endpoint` and a **single-use** `ticket`.
2. The adapter connects to `{endpoint}?ticket=...` and reads Stream frames.

`emo_channel_dingtalk::from_env` performs no network I/O. Registration and the
WebSocket start from `Channel::connect`, which the daemon invokes only after it
holds the exclusive per-home lock. A second `emo-daemon run` with the same
credentials therefore fails its lock attempt before touching the platform.

Each callback frame is acknowledged immediately after it is decoded. Parsing,
normalization, dedupe, queueing, task facts, and subscriber delivery happen
after the acknowledgement. The in-process queue is bounded; a full queue drops
the event rather than delaying the ack.

Because tickets cannot be reused, every disconnect performs fresh registration
before reconnecting. Retries use bounded exponential backoff (1, 2, 4, ... up
to 30 seconds). A `SYSTEM` frame whose topic is `disconnect` is acknowledged
and triggers the same reconnect path. WebSocket ping frames receive pong
responses.

## Inbound rules

- Accept only `CALLBACK` frames for `/v1.0/im/bot/messages/get`.
- Reject messages whose sender is the bot itself.
- One-to-one messages (`conversationType` `1`) use `user:<senderStaffId>` as the
  conversation id. `senderId` is the fallback when no staff id is supplied.
- Group messages (`conversationType` `2`) use `group:<conversationId>`.
- Group messages fail closed unless **both** `isInAtList` is true and `atUsers`
  contains the callback's `chatbotUserId`. Without that proof the adapter drops
  the message, so ordinary group traffic is not ingested.
- Text bodies are retained as `SecretBytes`. File, picture, audio, and video
  callbacks retain only references (`downloadCode`, filename, message id, type).
- Rich-text callbacks concatenate their text fragments and retain picture
  download codes as attachment references.
- Duplicate `msgId` values are suppressed in memory. Repeated suppression logs
  use the `Seen N×` convention from `LESSONS.md`.
- Sender identity is hashed; raw sender ids are not put in the envelope.
- Bodies, download codes, and callback JSON are never logged.

## Outbound

Conversation ids must carry an explicit destination kind:

| Prefix | OpenAPI endpoint | Target |
| --- | --- | --- |
| `user:` | `/v1.0/robot/oToMessages/batchSend` | Staff user id |
| `group:` | `/v1.0/robot/groupMessages/send` | `openConversationId` |

Raw ids are rejected rather than guessed, because routing a group id to the
one-to-one API (or the reverse) would fail confusingly.

The transport caches the v1.0 `accessToken` until shortly before expiry and:

- sends text with `sampleText` and a JSON-string `msgParam`;
- uploads files with the legacy `oapi.dingtalk.com` media endpoint, then sends
  `sampleFile` with `mediaId`, `fileName`, and `fileType`;
- downloads an inbound attachment by exchanging `downloadCode` at
  `/v1.0/robot/messageFiles/download` and reading the returned provider-signed
  HTTP(S) URL through a bounded stream capped at 32 MiB. The signed URL may
  contain query parameters and may use HTTP; emo validates only that it is an
  absolute URL without embedded credentials, and keeps the stricter HTTPS API
  base validation separate.
- strips request URLs from transport error messages so app secrets, access
  tokens, and signed download queries cannot reach logs or IPC.

Downloads reject an existing destination and remove a partial file if writing
fails. Filenames are sanitized for terminal safety before upload. `reply_to` is
currently ignored because these bot send endpoints do not accept a reply
reference.

## Owner-supplied requirements

Real-tenant verification has **not** been performed in this repository. The
implementation follows the official Stream and robot APIs, but the app owner
must supply credentials and confirm the flow in their tenant:

1. Create an internal enterprise app with a robot in the DingTalk developer
   console.
2. Enable **Stream mode** for robot message reception. Do not configure an HTTP
   callback URL.
3. Subscribe the robot to bot message callbacks
   (`/v1.0/im/bot/messages/get`).
4. Grant the app the console permissions needed to receive robot messages, send
   robot messages, and upload/download robot message files. Permission names
   vary by console version; grant the narrowest set that enables those actions.
5. Publish the app version and make it available to the intended users and
   groups. Add the robot to any group where it must receive @-mentions.
6. Supply environment variables **out of band** to the daemon process. Never
   commit them:

   | Variable | Required | Meaning |
   | --- | --- | --- |
   | `EMO_DINGTALK_CLIENT_ID` | yes | App client id (AppKey) |
   | `EMO_DINGTALK_CLIENT_SECRET` | yes | App client secret (AppSecret) |
   | `EMO_DINGTALK_ROBOT_CODE` | no | Robot code; defaults to the client id |
   | `EMO_DINGTALK_API_BASE` | no | Defaults to `https://api.dingtalk.com`; only the official HTTPS host is accepted |

7. Confirm that the robot can send one-to-one messages to the intended staff
   users and group messages to the intended `openConversationId` values.
8. If external contacts are expected, verify whether callbacks include
   `senderStaffId`; active OpenAPI sends target staff user ids.

If credentials are absent, the daemon starts with no DingTalk channel and all
other functionality still works. Tests never read real credentials and use
recorded callback fixtures plus fake transport and stream connectors.

## Format assumptions and API constraints

- The inbound `conversationId` for a one-to-one chat is not the outbound user
  id. That is why one-to-one envelopes use the sender staff id instead.
- Group outbound sends need the `openConversationId` returned in callbacks; a
  plain chat name is not accepted.
- The v1.0 access token and the legacy `gettoken` token are distinct. File
  upload uses the legacy token and media endpoint.
- `msgParam` is a JSON **string**, not a nested JSON object.
- Provider-side size limits and exact permission labels must be verified in a
  real tenant; emo's own inbound and download limits are lower.

## Tests

Fixture tests cover direct text, group file with mention filtering, self-sender
and unknown-conversation rejection, rich text, duplicate suppression, text and
file send, destination parsing, safe filenames, download behavior, Stream frame
decoding, immediate-ack shape, reconnect after disconnect, and retry after
registration failure. An e2e canary test sends and receives through a fake
DingTalk channel, restarts the daemon, and scans every isolated file and the
captured log for plaintext.
