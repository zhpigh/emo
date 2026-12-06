# ADR 0012: Microsoft Teams via ACS Socket Mode

**Status:** Accepted for a single-geo public-preview slice; live tenant acceptance pending.

## Context

Microsoft Teams bots normally receive Connector activities at a public HTTPS
messaging endpoint. This channel must preserve the [resident process model](0001-process-model.md)
and [no message storage](0002-no-message-storage.md) without introducing a listener,
tunnel, or relay. Microsoft documents outbound Agent Communication Service (ACS)
Socket Mode for newly created eligible bots. Microsoft still recommends HTTPS
delivery for production, and the Teams Store requires it.

## Decision

Only the resident daemon uses the bot's Microsoft Entra application credentials.
It opens one outbound ACS/SignalR session in a configured public geo and accepts
only text messages. It implements the SignalR JSON client-result protocol; the
result is not a content reply. Explicit CLI/MCP text sends use the official
Connector REST API under the daemon policy. The user selects the full target; no
automatic replies, registration changes, Graph polling, or HTTPS delivery fallback.

Use the official Microsoft sample's region-prefixed connect path, with its
separate tenant-path option for eligible tenants. Microsoft Learn documents a
shorter path. Do not probe the alternatives or treat sample evidence as proof
of availability in a given tenant. See the [subsystem guide](../subsystems/emo-channel-teams.md)
for configuration, source documents, limitations, and owner verification steps.

## Consequences

This is not a Teams Store or global production integration. An owner must supply
an eligible app in an approved tenant to verify actual availability and delivery.
Attachments, history, interactive invokes, and other geos are outside this slice.
Messages exist only in bounded memory and authorized local responses; fact storage
continues to contain references and metadata only. The connector uses exact public
service authorities and does not follow redirects with credentials or payloads.
