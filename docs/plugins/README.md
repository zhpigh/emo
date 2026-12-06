# Plugin architecture

- [ADR 0015: independent executable plugins](../adr/0015-plugin-process-architecture.md)
- [Contract](contract.md)
- [Installation and lifecycle](lifecycle.md)
- [Security and privacy](security.md)
- [Performance comparison plan](performance.md)
- [Default profile](../../plugins/default-profile.json)

The host package is [`emo-plugin-host`](../subsystems/emo-plugin-host.md).
See [ADR 0016](../adr/0016-frozen-channel-loading.md) for the five native channel exceptions in this loader-only candidate. The reference executables remain on the plugin branch.
