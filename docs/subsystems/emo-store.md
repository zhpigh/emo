# emo-store

`crates/emo-store` stores task facts in SQLite. It is intentionally unable to
store message bodies.

## Schema

`task_facts` columns, exactly:

| Column | Meaning |
| --- | --- |
| `id` | Local row id |
| `message_id` | Platform message reference |
| `source` | Channel id |
| `conversation_id` | Platform conversation reference |
| `sender_hash` | SHA-256 of the sender reference |
| `direction` | `inbound` or `outbound` |
| `status` | `received`, `sent`, or `failed` |
| `size` | Body byte length |
| `kind` | `text`, `file`, `image`, or `unsupported` |
| `occurred_at` | Unix milliseconds |

There is no `body`, `text`, `content`, `payload`, or `raw_message` column. There
is no API that accepts a message body. SQLite runs in WAL mode; WAL pages and
backups still contain only these facts.

## Intended queries

- Was this message id seen?
- Which conversation produced recent traffic, by count?
- Did an outbound send succeed or fail?
- How many bytes crossed the bridge?

It cannot answer what a message said, and must not be extended to do so without
a new product decision and ADR.

## Tests

Unit tests record and list facts. `tests/architecture.rs` enforces the exact
column allowlist, the exact public field allowlist, and absence of
content-bearing identifiers in the schema. The canary test additionally scans
the database file.
