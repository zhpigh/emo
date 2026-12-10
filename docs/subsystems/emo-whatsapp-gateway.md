# emo-whatsapp-gateway

The **owner-operated** WhatsApp Cloud callback edge. It is a separate
binary (`emo-whatsapp-gateway`, also reachable as `emo whatsapp gateway`), not
the daemon and not part of the resident process.

## Why it exists

Meta delivers WhatsApp Cloud webhooks by pushing to a public HTTPS URL that the
business owns. There is no polling API and no desktop-client path, so a public
edge cannot be removed from the design — only who operates it.

emo's product boundary forbids emo from owning a public listener, a relay, a
tunnel, or a cloud endpoint. The daemon therefore keeps its private `0600`
Unix-domain socket and never opens a TCP port. This crate is the missing
middle: it lets the owner run the public edge themselves without writing one,
while emo stays a client of a local socket.

## What it does

- Binds a **loopback** TLS listener. A non-loopback address is refused by the
  configuration, so emo never becomes the operator of a public listener. The
  owner reaches it through their own edge: a reverse proxy they operate, a
  tunnel they start, or a host-level port forward.
- Serves one public path (`--public-path`, default `/whatsapp`) and returns
  `404` for anything else, so an unrelated request never reaches the daemon.
- Verifies Meta's `X-Hub-Signature-256` over the **untouched raw body**
  before forwarding. A forged or tampered callback never reaches the daemon,
  so it cannot occupy the daemon's queue or trigger a replay attempt.
- Rewrites the public path into the daemon's private route. The daemon's
  socket serves `/v1/webhooks/<channel>/<connection-id>` and nothing else, so
  the gateway turns `POST /whatsapp?...` into
  `POST /v1/webhooks/whatsapp/<connection-id>?...`, where `<connection-id>`
  comes from `--connection-id` / `EMO_WHATSAPP_GATEWAY_CONNECTION_ID`. The
  connection id is **required** and has **no default**: supply it with one
  of those two, and if both are omitted the gateway exits with
  `MissingRequiredArgument` before it binds. The owner's public path is the
  owner's choice and never reaches the daemon.
- Owns the hop-by-hop headers instead of copying them. `content-length`,
  `connection`, `transfer-encoding`, `keep-alive`, `expect`, `te`, `trailer`,
  `upgrade`, and the two `proxy-*` headers describe one connection, not the
  message. The daemon's socket refuses a request that carries the same header
  twice and refuses `transfer-encoding` outright, so copying Meta's own
  `content-length` and adding another one would make every real callback fail
  as a malformed request. The gateway writes exactly one `content-length`,
  describing the body it forwards.
- Forwards the original method, the complete query string, the untouched body
  bytes, and the signature header to the daemon's private socket, adding
  `X-Emo-Gateway-Token` as the local forwarder's own credential. The body is
  byte-for-byte identical, so Meta's signature still verifies at the daemon.
- Answers Meta only after the daemon accepted the request. A missing daemon, a
  refused request, or a queue-full answer is a retryable non-2xx, never a
  success.

## What it does not do

- It does not start a tunnel, launch a subprocess, or open a network client.
  A `cloudflared` recipe is documentation only and is never started
  automatically.
- It does not register a webhook with Meta, manage DNS, or obtain a
  certificate. The owner supplies the TLS material.
- It does not relay outbound. It holds no Graph API credential and cannot send
  a message.
- It does not write a body, phone number, token, cookie, or query value
  anywhere. Its diagnostics are metadata only: method, status, byte count.
- It does not link any channel adapter, the store, or the daemon. It is a
  forwarder.

## Configuration

| Variable | Purpose |
| --- | --- |
| `EMO_WEBHOOK_GATEWAY_TOKEN` | The local forwarder token shared with the daemon. Required. |
| `EMO_WHATSAPP_APP_SECRET` | The Meta app secret used to verify `X-Hub-Signature-256`. Required. |
| `EMO_WEBHOOK_SOCKET` | The daemon's private socket path. Defaults to the resolved home's `run/webhook.sock`. |
| `EMO_WHATSAPP_GATEWAY_CERT` | Path to the owner's PEM certificate chain. |
| `EMO_WHATSAPP_GATEWAY_KEY` | Path to the owner's PEM private key. |
| `EMO_WHATSAPP_GATEWAY_PATH` | The public path served. Default `/whatsapp`. |
| `EMO_WHATSAPP_GATEWAY_CONNECTION_ID` | The webhook connection id the gateway's callbacks belong to. It becomes the `<connection-id>` of the daemon's private route. Required, with no default: supply it with this variable or `--connection-id`; if both are omitted the gateway exits with `MissingRequiredArgument` before it binds. |
| `EMO_WHATSAPP_GATEWAY_PORT` | The loopback port. Default `8443`. |

The certificate may be a CA-issued certificate for the owner's own domain, or
a Cloudflare Origin CA certificate when the owner's edge is Cloudflare. The
gateway never generates one and never ships one.

## The owner's public edge

The gateway is the loopback endpoint of an edge the owner operates. Two
shapes the repository documents but never starts:

```sh
# A reverse proxy the owner operates, forwarding to 127.0.0.1:8443.
# Or a tunnel the owner starts themselves:
cloudflared tunnel --url https://127.0.0.1:8443
```

Meta's webhook callback URL points at that edge. The daemon-side route is
`/v1/webhooks/whatsapp/<connection-id>`, and the gateway rewrites the owner's
public path into it.

### The public path is not the daemon's route

The public path is the owner's choice; the private route is the daemon's. The
gateway is the only place the two meet, and it maps one to the other:

| Public request | Forwarded to the daemon's socket |
| --- | --- |
| `POST /whatsapp?hub.mode=subscribe` | `POST /v1/webhooks/whatsapp/<connection-id>?hub.mode=subscribe` |
| `GET /whatsapp?hub.mode=subscribe&hub.challenge=…` | `GET /v1/webhooks/whatsapp/<connection-id>?hub.mode=subscribe&hub.challenge=…` |
| `POST /anything-else` | refused with `404`, nothing is forwarded |

`<connection-id>` is `--connection-id` / `EMO_WHATSAPP_GATEWAY_CONNECTION_ID`,
which is **required** and has **no default**: supply it with one of those
two, and if both are omitted the gateway exits with
`MissingRequiredArgument` before it binds. It must equal the `connection_id`
of the WhatsApp profile registered in `EMO_WEBHOOK_CONNECTIONS_JSON` (the
repository's documented example registers `wa-main`), otherwise the daemon's
router cannot find the connection and the callback is refused. The query
string is carried across unchanged, because Meta's challenge parameters live
in it.

## Privacy

The request body exists in the gateway only for the duration of one forward,
in a zeroizing buffer. The gateway writes no file, keeps no spool, and logs no
body, phone number, token, cookie, or query value. Its `Debug` render redacts
the token and the app secret.

## Tests

`tests/forwarding.rs` proves the untouched-bytes contract with a recording
Unix-socket stand-in: the forwarded body is byte-for-byte identical, the
public path is rewritten into the daemon's private route, the query survives
exactly, the Meta signature survives, exactly one gateway token is injected,
the forwarded head carries exactly one `content-length` and no hop-by-hop
header, a request for another public path is refused, a forged signature is
refused before any forward, a GET challenge is forwarded without a signature, a
missing daemon socket is a retryable `503`, malformed framing is refused, and
the diagnostics carry no body, query value, or token.

`tests/boundary.rs` proves the split: the daemon's production source contains
no `TcpListener` and does not link the gateway crate; the gateway links no
channel adapter, store, or daemon internals; the gateway rewrites the public
path into the daemon's route instead of forwarding it unchanged; the gateway
never forwards a duplicated header; the gateway binds loopback only and
contains no tunnel, relay, or process launch; the gateway writes nothing to
disk.

No test uses real credentials, a public callback, or external network access.
