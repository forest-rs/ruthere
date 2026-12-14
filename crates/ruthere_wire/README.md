# ruthere_wire

Portable, versioned wire representations and serialization for `ruthere`.

`ruthere_wire` sits at the process boundary outside `ruthere_core`,
`ruthere_store`, `ruthere_beacon`, and `ruthere_server` so the four foundational
crates stay free of serialization and framing dependencies.

## Key Properties

- `#![no_std]` with `alloc` (`serde` with `default-features = false`).
- Format-agnostic (`serde::Serialize` / `serde::Deserialize` work with JSON,
  postcard, CBOR, or custom binary protocols without locking callers to one
  codec).
- Explicitly versioned (`PROTOCOL_VERSION_V1`, `WireEnvelope`, `v1::*`).
- Marker-independent `PresenceSchema` bounds: schema marker types never need to
  implement `Serialize`, `Deserialize`, `Clone`, `Debug`, `Send`, or `Sync`.
- Out-of-the-box support for `ruthere_core::Never` extensions via
  `WireExtension`, plus `impl_wire_extension!` for passthrough custom facets or
  manual `WireExtension` implementations for decoupled extension wire DTOs.
- Bounded validation (`WireLimits`) when converting untrusted wire payloads into
  canonical `ruthere_core` / `ruthere_store` types.
