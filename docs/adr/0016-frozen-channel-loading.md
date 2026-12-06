# ADR 0016: Preserve five native routes at the plugin migration boundary

**Status:** proposed in a local compatibility candidate, not a master integration.
**Inputs:** plugin loader `6efdf6e` (#28); channel implementations `4ef5bee` (#53).

After acquiring the exclusive home lock, the daemon constructs enabled plugin channels and also calls the frozen `from_env` constructors for `email`, `teams`, `x`, `line` and `whatsapp`. It hands the resulting channel objects to daemon startup; a doctor entry, manifest or staged-adapter warning does **not** count as loading. Unconfigured routes remain absent. A configured object is not proof of platform connectivity.

These five IDs are reserved even when unconfigured. An enabled channel plugin claiming one of them, or duplicate IDs from any channel source, fails startup before connection or routing. All other native adapters remain outside this loader. This bounded exception to [ADR 0015](0015-plugin-process-architecture.md) avoids replacing native email drafts, X approvals, LINE confirmations or WhatsApp recipient checks with a generic text sender. Loading grants no send permission. Remove an exception only when a plugin preserves the corresponding native contract.

**Offline regression:** `cargo test --locked -p emo-daemon --bin emo-daemon frozen_channel_loading_contract` constructs the real objects in fresh processes with synthetic settings and no inherited credentials. LINE also exercises channel listing and policy denial over the private Unix socket. No test requires a platform connection or successful delivery.
