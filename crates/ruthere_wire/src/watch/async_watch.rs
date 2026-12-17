// Copyright 2026 the ruthere Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use alloc::vec::Vec;
use core::fmt::{self, Debug};
use core::future::Future;

use ruthere::{SchemaWatchScope, StoreChange};
use ruthere_core::PresenceSchema;

use super::{ApplyOutcome, RemoteReplica, ReplicaError};
use crate::WireLimits;
use crate::v1::{ResyncReason, WatchPosition, WireWatchEvent, WireWatchRequest};

/// Runtime-agnostic async transport seam for a presence watch stream.
///
/// Concrete transports (WebTransport, `WebSocket`, gRPC, in-memory channels,
/// or WASM browser sockets) implement these two methods to drive
/// [`AsyncWatcher`] without pulling any async runtime dependency into
/// `ruthere_wire`.
///
/// # Delivery Ordering Contract
///
/// For any [`WireWatchRequest::Subscribe`] generation, the server/transport
/// must deliver the initial [`WireWatchEvent::Baseline`] before delivering
/// [`WireWatchEvent::Delta`] batches for that same generation (otherwise
/// [`AsyncWatcher::step`] returns [`ReplicaError::DeltaBeforeBaseline`]).
/// A [`WireWatchRequest::Resume`] generation delivers [`WireWatchEvent::Delta`]
/// or [`WireWatchEvent::ResyncRequired`] directly.
pub trait WatchTransport<Sc>
where
    Sc: PresenceSchema,
{
    /// Transport-specific I/O, framing, or codec error.
    type Error;

    /// Sends a subscription or resume request to the remote server.
    fn send_request(
        &mut self,
        request: WireWatchRequest<Sc>,
    ) -> impl Future<Output = Result<(), Self::Error>>;

    /// Awaits the next [`WireWatchEvent`] from the server, or `Ok(None)` when
    /// the stream closes cleanly.
    fn next_event(
        &mut self,
    ) -> impl Future<Output = Result<Option<WireWatchEvent<Sc>>, Self::Error>>;
}

/// Outcome of one [`AsyncWatcher::step`] turn.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum WatchStepOutcome {
    /// A full baseline was applied to the local [`RemoteReplica`].
    BaselineApplied {
        /// Authoritative position of the baseline.
        position: WatchPosition,
        /// Number of materialized snapshots in the baseline.
        snapshot_count: usize,
    },
    /// An incremental delta batch advanced the local [`RemoteReplica`].
    DeltaApplied {
        /// New authoritative position.
        position: WatchPosition,
        /// Number of individual store changes applied.
        applied_changes: usize,
    },
    /// A duplicate/retried delta batch was ignored idempotently.
    DuplicateIgnored,
    /// A delayed event from a prior subscription generation or older baseline
    /// position was ignored without rolling back local state.
    StaleEventIgnored,
    /// Resynchronization was triggered; local state was cleared and the next
    /// [`AsyncWatcher::step`] will automatically issue a fresh `Subscribe`
    /// with a new subscription generation.
    ResyncRequired(ResyncReason),
    /// The underlying transport stream closed cleanly. After reconnecting and
    /// calling [`AsyncWatcher::replace_transport`], the next step will
    /// automatically issue `Resume` (if synced) or `Subscribe` with a fresh
    /// subscription generation.
    StreamClosed,
}

/// Error returned by [`AsyncWatcher::step`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WatchDriverError<E> {
    /// The underlying [`WatchTransport`] returned an I/O or codec error.
    Transport(E),
    /// The received wire event violated [`WireLimits`] or watch state
    /// invariants.
    Replica(ReplicaError),
}

impl<E: fmt::Display> fmt::Display for WatchDriverError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(err) => write!(f, "watch transport error: {err}"),
            Self::Replica(err) => write!(f, "watch replica error: {err}"),
        }
    }
}

impl<E: core::error::Error + 'static> core::error::Error for WatchDriverError<E> {}

/// Runtime-agnostic async driver combining a [`RemoteReplica`] with a
/// [`WatchTransport`].
///
/// `AsyncWatcher` automates the full remote watch lifecycle:
///
/// 1. Sends `WireWatchRequest::Subscribe` with a fresh subscription generation
///    on initial connection.
/// 2. Applies the baseline and subsequent incremental delta batches, ignoring
///    stale events from earlier generations or older baseline positions.
/// 3. On disconnect, callers swap in a reconnected transport via
///    [`Self::replace_transport`], and the next [`Self::step`] automatically
///    sends `WireWatchRequest::Resume` with a fresh generation from the last
///    acknowledged position.
/// 4. If the server reports `ResyncRequired` (restart epoch mismatch, view
///    policy/scope mismatch, retained gap, or slow consumer), local state is
///    invalidated and the next [`Self::step`] automatically sends a fresh
///    `Subscribe`.
pub struct AsyncWatcher<Sc, T>
where
    Sc: PresenceSchema,
{
    replica: RemoteReplica<Sc>,
    scope: SchemaWatchScope<Sc>,
    limits: WireLimits,
    transport: T,
    needs_request: bool,
}

impl<Sc, T> AsyncWatcher<Sc, T>
where
    Sc: PresenceSchema,
{
    /// Creates a new async watcher for `scope` over `transport`.
    #[must_use]
    pub fn new(transport: T, scope: SchemaWatchScope<Sc>, limits: WireLimits) -> Self {
        Self {
            replica: RemoteReplica::new(),
            scope,
            limits,
            transport,
            needs_request: true,
        }
    }

    /// Returns a read-only reference to the local [`RemoteReplica`].
    #[must_use]
    pub const fn replica(&self) -> &RemoteReplica<Sc> {
        &self.replica
    }

    /// Returns the active watch scope.
    #[must_use]
    pub const fn scope(&self) -> &SchemaWatchScope<Sc> {
        &self.scope
    }

    /// Returns a read-only reference to the underlying transport.
    #[must_use]
    pub const fn transport(&self) -> &T {
        &self.transport
    }

    /// Returns a mutable reference to the underlying transport.
    #[must_use]
    pub const fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Consumes the driver and returns `(replica, transport)`.
    #[must_use]
    pub fn into_parts(self) -> (RemoteReplica<Sc>, T) {
        (self.replica, self.transport)
    }

    /// Replaces the underlying transport after a disconnect.
    ///
    /// Preserves the replica's last synchronized [`WatchPosition`] so the next
    /// [`Self::step`] issues `WireWatchRequest::Resume` with a fresh
    /// subscription generation (or `Subscribe` if the replica was not yet synced
    /// or needed resync).
    pub fn replace_transport(&mut self, transport: T) -> T {
        self.needs_request = true;
        core::mem::replace(&mut self.transport, transport)
    }

    /// Changes the watch scope, invalidating the existing baseline with
    /// [`ResyncReason::ScopeOrPolicyChanged`] and bumping the subscription
    /// generation so delayed baselines from the old scope cannot be reapplied.
    pub fn set_scope(&mut self, scope: SchemaWatchScope<Sc>) {
        self.scope = scope;
        self.replica.invalidate(ResyncReason::ScopeOrPolicyChanged);
        self.needs_request = true;
    }

    /// Advances the watch stream by one protocol turn.
    ///
    /// Sends `Subscribe` or `Resume` first whenever needed (initial start,
    /// after [`Self::replace_transport`], after [`Self::set_scope`], or after
    /// a `ResyncRequired` event), then awaits and applies the next server
    /// event.
    ///
    /// Use [`Self::step_with_changes`] when you also need the exact canonical
    /// [`StoreChange`] records applied during a [`WatchStepOutcome::DeltaApplied`]
    /// turn.
    pub async fn step(&mut self) -> Result<WatchStepOutcome, WatchDriverError<T::Error>>
    where
        T: WatchTransport<Sc>,
    {
        let (outcome, _) = self.step_inner(false).await?;
        Ok(outcome)
    }

    /// Advances the watch stream by one protocol turn and returns both the
    /// [`WatchStepOutcome`] and the exact canonical [`StoreChange`] records
    /// applied from a [`WatchStepOutcome::DeltaApplied`] turn.
    ///
    /// For non-delta outcomes (`BaselineApplied`, `DuplicateIgnored`,
    /// `StaleEventIgnored`, `ResyncRequired`, `StreamClosed`), the returned
    /// change vector is empty.
    pub async fn step_with_changes(
        &mut self,
    ) -> Result<(WatchStepOutcome, Vec<StoreChange<Sc>>), WatchDriverError<T::Error>>
    where
        T: WatchTransport<Sc>,
    {
        self.step_inner(true).await
    }

    async fn step_inner(
        &mut self,
        collect_changes: bool,
    ) -> Result<(WatchStepOutcome, Vec<StoreChange<Sc>>), WatchDriverError<T::Error>>
    where
        T: WatchTransport<Sc>,
    {
        if self.needs_request {
            let request = self.replica.begin_request(&self.scope);
            self.transport
                .send_request(request)
                .await
                .map_err(WatchDriverError::Transport)?;
            self.needs_request = false;
        }

        let Some(event) = self
            .transport
            .next_event()
            .await
            .map_err(WatchDriverError::Transport)?
        else {
            self.needs_request = true;
            return Ok((WatchStepOutcome::StreamClosed, Vec::new()));
        };

        let (apply_outcome, changes) = if collect_changes {
            self.replica
                .apply_event_with_changes(event, &self.limits)
                .map_err(WatchDriverError::Replica)?
        } else {
            (
                self.replica
                    .apply_event(event, &self.limits)
                    .map_err(WatchDriverError::Replica)?,
                Vec::new(),
            )
        };

        let outcome = match apply_outcome {
            ApplyOutcome::BaselineApplied {
                position,
                snapshot_count,
            } => WatchStepOutcome::BaselineApplied {
                position,
                snapshot_count,
            },
            ApplyOutcome::DeltaApplied {
                position,
                applied_changes,
            } => WatchStepOutcome::DeltaApplied {
                position,
                applied_changes,
            },
            ApplyOutcome::DuplicateIgnored => WatchStepOutcome::DuplicateIgnored,
            ApplyOutcome::StaleEventIgnored => WatchStepOutcome::StaleEventIgnored,
            ApplyOutcome::ResyncRequired(reason) => {
                self.needs_request = true;
                WatchStepOutcome::ResyncRequired(reason)
            }
        };

        Ok((outcome, changes))
    }
}

impl<Sc, T> Debug for AsyncWatcher<Sc, T>
where
    Sc: PresenceSchema,
    Sc::Visibility: Debug,
    Sc::Extension: Debug,
    T: Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncWatcher")
            .field("replica", &self.replica)
            .field("scope", &self.scope)
            .field("limits", &self.limits)
            .field("transport", &self.transport)
            .field("needs_request", &self.needs_request)
            .finish()
    }
}
