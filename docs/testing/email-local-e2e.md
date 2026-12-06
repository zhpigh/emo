# Email loopback TLS E2E (test-only incremental)

This note describes the isolated test increment based on reviewed email head
`fb22a8d`. It does not change the production crate, shared workflow,
`verify-*.sh`, host trust, or the reviewed branch.

## What the increment contains

- `crates/emo-testkit/tests/email_local_e2e.rs` starts minimal IMAP and SMTP
  fixtures on container-local `127.0.0.1:993` and `127.0.0.1:465`.
- The fixture generates an ephemeral in-memory CA and a server certificate with
  DNS SAN `localhost`. The client trusts that CA only by passing a
  `rustls::RootCertStore` into the already-public
  `TlsImapConnector::with_oauth_and_roots` and
  `TlsSmtpConnector::with_oauth_and_roots` constructors.
- The real rustls client, real daemon IPC, and real `emo` CLI are used. No
  plaintext body is written by the fixture; evidence lines contain only
  SHA-256 digests, counts, and opaque conversation/draft references.
- Two negative controls use different in-memory CAs: a wrong CA and a
  certificate whose SAN does not match `localhost`; both must fail the TLS
  handshake. There is no `production_roots()` call and no host trust mutation.

## Assertions

1. Receive: a fixture message with a unique marker is delivered over IMAP;
   `emo recv --conversation <id> --json` returns that marker.
2. Send: `emo send --channel email` first prepares a draft, then a delivery
   attempt without approval fails with `human_approval_unavailable` and records
   zero SMTP submissions; only after a test-only in-process approval hook does
   delivery succeed with exactly one SMTP submission, explicit envelope sender
   and recipients, and the unique outbound marker in the fixture's in-memory
   message.
3. No persistence: every regular file under the temporary `EMO_HOME` is scanned
   for the inbound/outbound markers and their base64 forms; both hit counts must
   be zero. Evidence records only number of files scanned and hit counts.
4. TLS controls: wrong CA and hostname-mismatched certificates are rejected by
   the real client verifier.

The test-only approval hook is not human approval. It is not reachable from
production IPC, CLI, MCP, or the daemon binary. A real owner-provenance broker
does not exist in this baseline, so real human approval remains unverified.

## Hosted run (not executed locally)

Run the test in an ephemeral, unprivileged Linux container with no external
network:

```sh
docker run --rm --network none \
  -v "$PWD:/work:ro" -w /work \
  -e EMO_BIN=/work/target/debug/emo \
  rust:1.89 \
  sh -c 'cargo test -p emo-testkit --test email_local_e2e --locked'
```

Use the workspace Rust version in the hosted image. `--network none` gives the
container only its isolated loopback interface; it does not publish ports or
connect to the host network. The default container user is root with
`CAP_NET_BIND_SERVICE`, so binding 993 and 465 inside the container does not
touch host ports. Do not pass `--privileged`, do not change sysctls, and do not
modify system CA stores.

The test binary must be able to find the `emo` CLI. The hosted job should build
the workspace first, then set `EMO_BIN` to the built binary; the test also tries
a sibling binary path for convenience. Capture stdout evidence lines beginning
with `[email-local-e2e]` and the process exit code. A failure is a failing E2E
assertion, not a reason to weaken verification.

## Unverified

- Real public email providers and their protocol quirks.
- STARTTLS and any non-implicit-TLS deployment.
- Large attachments and the 25 MiB SMTP body ceiling.
- Non-ASCII header/body and charset-boundary behavior.
- Real human approval: the production path still fails closed.
- This increment has not been run locally or in hosted CI; no pass result is
  claimed.
