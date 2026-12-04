# jmap-client proxy patch

`jmap-client` 0.4.2 builds a new `reqwest` client for every request and offers
no way to name a proxy, so a JMAP account could not go through its account
proxy. `0001-proxy.patch` adds `ClientBuilder::proxy(url)`. The URL is kept in
the `Client` and applied to every request client the library builds (session,
API calls, blob upload and download, event source). The WebSocket client
(`websockets` feature) is not patched; Rustmail does not enable it.

`upstream.json` pins the crates.io archive checksum. `crates/jmap-client` is the
published source plus this patch (the standalone `Cargo.lock` is omitted).
Run `python3 scripts/verify-jmap-client.py` to rebuild it from the archive and
compare every file. Never edit `crates/jmap-client` by hand: change the patch.

Remove the patch and the `[patch.crates-io]` entry when upstream accepts a
proxy option.
