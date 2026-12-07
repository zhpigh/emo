# emo-plugin-feishu

`crates/emo-plugin-feishu` is the reference channel plugin for the existing
[`emo-channel-feishu`](emo-channel-feishu.md) adapter.

It is an independent executable named `emo-plugin-feishu`. It lazily constructs
the adapter from declared environment variables, connects only for receive, and
translates text events and sends to the
[versioned host protocol](../plugins/contract.md).

The plugin supports:

- `channel.next_event`;
- `channel.send_text`;
- `shutdown`.

Non-text events are dropped in v1. Attachments are not exposed. The executable
never logs bodies or credentials and zeroizes encoded frame buffers where
practical.

Build and package it with:

```sh
cargo build --release -p emo-plugin-feishu
scripts/package-plugins.sh ./target/plugin-packages
emo plugin install ./target/plugin-packages/feishu
emo-daemon stop
emo plugin enable feishu
emo setup
```

The package installs disabled. Sending also requires `EMO_ALLOW_SEND=1` and any
desired daemon allowlists.
