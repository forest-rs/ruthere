# `lan_presence`

Optional zero-configuration LAN service discovery (`_ruthere._udp.local.` via mDNS/DNS-SD) paired with authenticated, certificate-pinned WebTransport presence over [`ruthere`](../../crates/ruthere) and [`ruthere_wire`](../../crates/ruthere_wire).

Transport framing, incremental bounded admission accounting, background `next_expiry()` lease scheduling, QUIC keepalives, and retained-history compaction live in the unpublished example support package [`example_webtransport`](../example_webtransport), keeping the three published crates free of networking or async-runtime dependencies.

## Architectural boundary

`lan_presence` enforces three strictly independent responsibilities:

1. **Discovery (`_ruthere._udp.local.`)** locates candidate endpoints on the local network and advertises only minimal, non-sensitive service metadata (`v=1`, `transport=webtransport`, `caps=publish,watch,roster`) scoped strictly to the bound socket's interface and address family. It never broadcasts personal presence, workspace names, rosters, or credentials, and an advertisement never establishes trust.
2. **Authentication & trust** happen after connecting over WebTransport using out-of-band SHA-256 certificate pinning (`--cert-sha256`) and application bearer tokens (`--token`).
3. **Presence** flows through `ruthere` + `ruthere_wire` (`WatchHost`, `AsyncWatcher`, `RemoteReplica`) identically whether the peer was located via mDNS or supplied via an explicit `--endpoint` URL.

## Commands

Run the self-contained local walkthrough (no arguments required):

```sh
cargo run -p lan_presence
```

List Ruthere presence services currently advertised on your LAN:

```sh
cargo run -p lan_presence -- list
cargo run -p lan_presence -- list --timeout-ms 3000
```

Start a LAN-advertised presence server (prints its endpoint URL, SHA-256 certificate fingerprint, and demo tokens):

```sh
cargo run -p lan_presence -- serve --name studio-presence
cargo run -p lan_presence -- serve --name studio-presence --bind 127.0.0.1 --lease-ms 60000 --retained-window 256
```

Watch or publish against a discovered service name or an explicit endpoint URL (bypassing mDNS):

```sh
cargo run -p lan_presence -- watch --service studio-presence --cert-sha256 <HEX> --token tok-bob --room eng-room
cargo run -p lan_presence -- publish --service studio-presence --cert-sha256 <HEX> --token tok-alice --room eng-room --resource laptop --activity editing --focus "lan-collab"
cargo run -p lan_presence -- watch --endpoint https://127.0.0.1:<PORT> --cert-sha256 <HEX> --token tok-auditor --room eng-room
```

Run tests (and optionally the live multicast mDNS round-trip test):

```sh
cargo test -p lan_presence
cargo test -p lan_presence -- --ignored
```
