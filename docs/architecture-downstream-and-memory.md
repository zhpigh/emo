# Downstream Dual-Engine, Role Layer, 4-Layer Cognitive Memory & O(1) Context Assembler

**Status:** Wave 1 (Pure Rust Core & Store Foundation) implemented in `crates/emo-store` and `crates/emo-core`.

## 1. North Stars & Non-Negotiable Privacy Invariants

This architecture serves two product North Stars without ever weakening `emo`'s zero-message-storage guarantee ([ADR 0002](adr/0002-no-message-storage.md)):

1. **越用越聪明 (Compounding Cognitive Intelligence):** Humans, Bots, and long-lived specialist Agents accumulate crisp, structured, user-editable cognitive facts (preferences, decisions, commitments, rules, lessons) across channels — **never raw chat bodies**.
2. **超长上下文依然越来越快 (O(1) Constant-Time Context Budget):** Whether a conversation holds 5 messages or 50,000 messages and thousands of stored facts, context assembly runs in **sub-millisecond time** in pure Rust and emits a strictly token-bounded, relevance-ranked prompt block so downstream AI TTFT and token burn stay constant.

### Privacy & Storage Guarantees (`emo-store`)
- **Zero raw chat bodies or transcripts on disk:** `cognitive_memories` stores strictly bounded (`<= 280` chars) single-line distilled cognitive facts in `fact_digest` (`fact_summary` in Rust) and rejects multi-line or speaker-turn raw transcripts (`User: ... Assistant: ...`). All existing `emo-store/tests/architecture.rs` forbidden-identifier and zero-avatar gates remain intact.
- **Zero plaintext API keys in SQLite:** `downstream_engines.api_key_ref` stores keychain/environment pointers only (e.g., `keychain:emo/openai_default`); raw key prefixes (`sk-`, `AIza`, `Bearer `, etc.) are rejected fail-closed.
- **One-click Incognito (`无痕模式`):** Entities with `entity_identities.incognito = 1` reject every memory write (`StoreError::IncognitoBlocked`) across both `entity_id` and linked `channel:external_id` addresses, and always yield zero persisted memories during lookup and context assembly.
- **Strict multi-account isolation:** Every new table carries `account_id TEXT NOT NULL DEFAULT 'local'`. Account A cannot read, mutate, or delete Account B's engines, roles, entities, or memories.

---

## 2. Downstream Engine Layer (`crates/emo-core/src/engine.rs` + `downstream_engines`)

`emo` decouples conversation routing and memory from any single model vendor through a unified `DownstreamEngineSpec`:

| Kind | Examples | Key Guarantees |
| --- | --- | --- |
| `local_cli` | `claude-code`, `codex`, `gemini`, `opencode`, `deepseek-cli`, `antigravity`, `workbuddy`, `qoder` | Auto-discovered on `PATH` (`detect_local_clis`). Executed directly via `std::process::Command` (never a shell) with strict timeout kill and bounded stdout/stderr caps (`2 MiB` / `64 KiB`). When `model_override` is `None`, **no model flag is passed** so the CLI automatically follows its own configured default model. |
| `external_api` | OpenAI, Anthropic, DeepSeek, Ollama, OpenAI-compatible endpoints | Pure-Rust `build_external_api_request` + `parse_external_api_response` for both `OpenAiCompatible` (`/chat/completions`) and `AnthropicMessages` (`/v1/messages`). Enforces `https://` (loopback `http://` allowed only for local hosts like Ollama). `HttpRequestSpec`'s `Debug` impl always redacts `authorization` / `x-api-key` headers to `[REDACTED]`. |
| `external_bot` | `orca-bot`, local agent bridges | Validated `ExternalBotBridgeDescriptor` declaring socket/endpoint, capabilities, streaming, and memory rollup support. |

---

## 3. Bot & Agent Role Layer (`crates/emo-core/src/roles.rs` + `role_profiles`)

```text
User (account_id)
  └─ Default Bot: "emo 助理" (id = "default-emo-bot", persistent, require_approval)
       ├─ Custom Bot (persistent, owns Role memory, binds Engine or auto-default)
       │    ├─ Persistent Specialist Agent (retains its own Role memory; inherits parent Engine)
       │    └─ Ephemeral Worker Agent (RAM-only Zeroizing working notes; rolls up Role learnings
       │                               back to parent Bot as `agent_rollup` on completion)
```

- **Zero-friction Day 1 UX:** `FactStore::ensure_default_bot(account_id, now_ms)` idempotently seeds **`emo 助理`** (`default-emo-bot`) so first-time users never have to configure Bot or Agent concepts before getting value.
- **Engine resolution precedence:** `Role.engine_id > ParentBot.engine_id > Account Default Engine`.
- **Clean ephemeral teardown:** `RoleOrchestrator::complete_agent_task` wipes RAM-only `ephemeral_working_notes` (`Zeroizing<String>`) and routes distilled `Role`-layer lessons from `Ephemeral` agents up to `parent_bot_id` while routing `Persistent` specialist lessons to the specialist agent itself. `Entity`-layer findings are dropped automatically when `entity_incognito == true`.

---

## 4. 4-Layer Structured Cognitive Memory Vault (`crates/emo-store/src/vault.rs`)

| Layer | `owner_id` | Persistence | Purpose |
| --- | --- | --- | --- |
| **L1: `user_self`** | `account_id` | SQLite (`cognitive_memories`) | Owner's stable preferences, reply style, working hours, decision principles |
| **L2: `role`** | `role_id` | SQLite (`cognitive_memories`) | Bot or persistent specialist Agent rules, SOPs, and distilled lessons |
| **L3: `entity`** | `entity_id` (canonicalized from linked channels) | SQLite (`cognitive_memories`) | Cross-channel facts, decisions, and expiring commitments per Contact/Group (disabled when `incognito = 1`) |
| **L4: `RamTurn`** | Live conversation | **RAM only (`Zeroizing<String>`)** | Ephemeral tail window of recent live turns — **never touches disk** |

### Core Vault Mechanics
- **Cross-Channel Entity Merge (`entity_identities` + `entity_channel_links`):** Links multiple `(channel, external_id)` addresses (e.g., `wechat:wxid_zhang`, `feishu:ou_zhang`, `email:zhang@example.com`) under one unified `entity_id`. Writes through any linked address canonicalize to `entity_id`; switching channels, Bots, or Downstream Engines retains 100% of that person's cognitive memory.
- **Deterministic Conflict-Overwrite:** Enforced via `UNIQUE (account_id, layer, owner_id, fact_key)` with normalized `fact_key` (`normalize_fact_key`). Newer updates (e.g., meeting rescheduled from Wednesday to Friday) update the existing row in place rather than accumulating contradictory duplicates.
- **Automatic Commitment Decay:** Temporary commitments carry `expires_at_ms`; `FactStore::archive_expired_memories(account_id, now_ms)` archives expired active entries cleanly, and `assemble_context` skips expired entries immediately even prior to sweep.
- **Distillation Guard (`MemoryDistiller`):** Parses structured JSON arrays emitted by any downstream CLI/API, rejects raw transcript dumps, caps concise facts to `<= 280` chars, deduplicates within batch, and applies conflict-overwrite cleanly.

---

## 5. Sub-Millisecond O(1) Token-Budgeted Context Assembler (`crates/emo-core/src/memory.rs`)

`assemble_context(req, budget)` enforces strict constant bounds (`ContextBudget` defaults: `max_est_tokens = 1200`, `max_total_chars = 3600`, `max_user_facts = 5`, `max_role_rules = 5`, `max_entity_facts = 6`, `max_ram_turns = 8`):

1. **Zero per-memory heap allocation scoring:** Extracts up to 12 ASCII lowercase words + 16 CJK bigrams/unigrams into a `QueryMatcher` with a 64-bit first-char Bloom mask, scoring each candidate in a single pass with BM25-inspired saturated lexical overlap + 30-day hyperbolic recency decay + importance + confidence + `human_edit` authority boost + hit count.
2. **Fixed-cap Top-K collectors:** Maintains tiny bounded Top-K buffers per layer (`<= 2x` layer cap) with cached `min_score` rejection instead of sorting thousands of memories.
3. **O(1) RAM tail slice:** Slices `&ram_recent_turns[len.saturating_sub(max_ram_turns)..]` directly — a 50,000-message chat inspects only the newest 8 turns.
4. **Hard mathematical budget guarantee:** Every appended line is checked against both `max_total_chars` and `max_est_tokens` (mixed CJK + ASCII estimator), guaranteeing `assembled.est_tokens <= budget.max_est_tokens` and `assembled.total_chars <= budget.max_total_chars` on every invocation.

---

## 6. Local-First + Optional Google / Cloud E2EE Sync Contract

1. **Local-first by default:** All local state starts under `account_id = 'local'` with zero account or cloud requirement.
2. **Seamless first-login merge:** `FactStore::merge_local_account_into(target_account_id, now_ms)` transactionally migrates local engines, roles, entities, channel links, and cognitive memories into the signed-in account ID (rewriting `user_self.owner_id`, preserving target defaults, keeping `incognito = existing || incoming`, and resolving conflicts newest-wins).
3. **Zero-knowledge E2EE vault envelope:** `FactStore::export_encrypted_vault_payload(account_id, master_key, now_ms)` derives a per-export key via **HKDF-SHA256** (16-byte CSPRNG salt, info `emo-cognitive-vault-e2ee-v1`) and encrypts the metadata-only `VaultSnapshot` using **ChaCha20-Poly1305** with a fresh 12-byte CSPRNG nonce and AAD bound to `account_id`. Incognito entity memories, raw message bodies, avatars, and plaintext API keys are never included. `decrypt_vault_payload` verifies AEAD authenticity and SHA-256 digest before `import_vault_snapshot` merges into a target device.

---

## 7. Implementation Map (Wave 1 → Wave 2 Seam)

- **Wave 1 (this change):**
  - `crates/emo-store/src/lib.rs`, `crates/emo-store/src/vault.rs`: SQLite schema, allowlist constants, CRUD, incognito/conflict/decay invariants, account merge, and E2EE vault export/import.
  - `crates/emo-core/src/engine.rs`, `crates/emo-core/src/roles.rs`, `crates/emo-core/src/memory.rs`: Pure-Rust Downstream Engine abstraction, Bot/Agent orchestrator, `MemoryDistiller`, and O(1) Context Assembler.
  - Tests: `crates/emo-store/tests/architecture.rs`, `crates/emo-store/tests/vault_cognitive_memory.rs`, `crates/emo-core/tests/downstream_roles_memory.rs`.
- **Wave 2 (upcoming daemon / IPC / UI wiring):**
  - Wire `FactStore` vault CRUD and `assemble_context` into `emo-daemon`, expose IPC/MCP/UI controls for Downstream Engines, Bot/Agent profiles, cross-channel Entity merge, and editable Cognitive Memory inspection.
