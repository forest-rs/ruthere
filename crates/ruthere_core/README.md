# ruthere_core

`ruthere_core` is the dependency-free `#![no_std]` + `alloc` semantic core for
`ruthere`.

It defines types for scoped, time-sensitive presence facts — schemas, addresses,
timestamps, expiry, visibility labels, built-in facets, extension facets,
updates, snapshots — along with write-side [`beacon`] helpers
(`PresenceBeacon`, `ExpiryPolicy`) for lightweight publishers.

`PresenceAddress` scopes truth by `subject`, `context`, and optional
`resource`, while `origin` remains a distinct publisher axis on updates and
snapshots. That separation is deliberate: one subject may have multiple
resources and multiple concurrent publishers without collapsing into one
headline status.

`resource` is intentionally broader than "one of my devices." A resource may be
a direct endpoint, an associated object, a shared tracker, a shipment, or
another contributor to the subject's presence view in a given context. `origin`
is provenance for the asserted facts, not an ownership claim.

Store reduction, projections, visibility evaluation, and process-local serving
live in `ruthere`; versioned wire representations and remote replication live
in `ruthere_wire`.
