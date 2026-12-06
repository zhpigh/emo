# Matrix fixtures

`sync_page.json` is a synthetic, body-free Matrix `/sync` response fixture. It
contains three timeline events so the transport parser can be exercised without
persisting message content. Tests inject a runtime-only canary into `content.body`
in memory; no message text belongs in this directory or in test artifacts.
