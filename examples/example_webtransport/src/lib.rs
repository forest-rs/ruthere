// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Unpublished example-only WebTransport presence infrastructure shared by
//! `examples/networked_presence` and `examples/lan_presence`.
//!
//! This package keeps transport framing, TLS certificate pinning, bearer-token
//! authentication, bounded admission accounting, background lease expiry,
//! retained-history compaction, and QUIC keepalive configuration in one place
//! while keeping the three published crates (`ruthere_core`, `ruthere`, and
//! `ruthere_wire`) completely free of networking or async-runtime dependencies.

mod admission;
pub mod client;
pub mod protocol;
pub mod schema;
pub mod server;
