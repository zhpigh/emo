# ADR 0020: Google Chat uses the official REST API

- Status: Proposed
- Date: 2026-12-06

## Context

Google Chat integration must preserve emo's single resident daemon, outbound-only network model, references-only persistence, and explicit send confirmation. Google provides an official Chat REST API and OAuth service-account authentication for Chat apps. The adapter must not add a public webhook, unofficial account protocol, or message-body storage.

## Decision

Implement Google Chat as an independent `emo-channel-googlechat` adapter using the official REST API and a local service-account JSON key. Obtain short-lived OAuth access tokens by signing JWT assertions for the fixed Google OAuth token endpoint. Use separate least-privilege scopes for app sends (`chat.bot`) and app message reads (`chat.app.messages.readonly`). Poll only explicitly configured spaces with bounded pages and request sizes; send only through `spaces.messages.create`. Use fixed official hosts, disable redirects, redact all secret-bearing errors, and fail closed on invalid configuration or permission errors. Store only message references and metadata; bodies stay in memory. Files, webhooks, public listeners, private APIs, and personal-account access are out of scope.

## Consequences

- Workspace administrators must deploy/configure the Chat app, authorize its service account and scopes, and provide explicit space resources for receive polling.
- The owner must keep the key file private and outside the repository.
- Polling is bounded and may not deliver high-volume space history; the adapter does not claim live workspace authorization until verified by the owner.
- Automated tests use injected transports and synthetic data, with no credentials or network access.

See the [Google Chat subsystem](../subsystems/emo-channel-googlechat.md).
