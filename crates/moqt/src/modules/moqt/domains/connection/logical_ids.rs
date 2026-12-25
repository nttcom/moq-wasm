//! Logical ids: the request ids and track aliases the application sees for
//! the whole session, while each connection of a session that follows
//! GOAWAY numbers its own on the wire (draft-14 §9.1, draft-18 §10.1).
//!
//! The first connection's wire ids are their own logical ids, so a session
//! that never moves sees the draft's ids. A later connection takes its
//! logical ids from counters every connection of the session shares, from
//! `LATER_START` up: request ids `BLOCK_LEN` at a time, and each track alias
//! the peer assigns on its own. The aliases this side assigns come from one
//! counter for every connection, so each is its own logical alias.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::modules::moqt::control_plane::control_messages::messages::parameters::location::Location;

/// Where the logical ids of later connections start. Wire request ids never
/// reach it: each side counts its requests up from 0 or 1. A track alias the
/// peer assigns can: a draft-18 varint holds any 64-bit value (§1.4.1).
const LATER_START: u64 = 1 << 62;
/// Number of consecutive wire request IDs mapped by one block.
const BLOCK_LEN: u64 = 1 << 32;

/// A request id as one connection numbers it on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct WireRequestId(u64);

impl WireRequestId {
    pub(crate) const fn new(id: u64) -> Self {
        Self(id)
    }

    pub(crate) const fn get(self) -> u64 {
        self.0
    }
}

/// A track alias as one connection carries it on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct WireTrackAlias(u64);

impl WireTrackAlias {
    pub(crate) const fn new(alias: u64) -> Self {
        Self(alias)
    }

    pub(crate) const fn get(self) -> u64 {
        self.0
    }
}

/// A request id as the application sees it. The public API carries it as `u64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct LogicalRequestId(u64);

impl LogicalRequestId {
    /// What a wire request id no block of its connection holds maps to; no
    /// block holds this value either, so it names no request.
    pub(crate) const UNKNOWN: Self = Self(u64::MAX);

    pub(crate) const fn new(id: u64) -> Self {
        Self(id)
    }

    pub(crate) const fn get(self) -> u64 {
        self.0
    }
}

/// A track alias as the application sees it. The public API carries it as `u64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct LogicalTrackAlias(u64);

impl LogicalTrackAlias {
    pub(crate) const fn new(alias: u64) -> Self {
        Self(alias)
    }

    pub(crate) const fn get(self) -> u64 {
        self.0
    }
}

/// The request an event names. The receive tasks name it by its wire id,
/// which the router of a session that follows GOAWAY resolves to the logical
/// id. Without a router, wire ids are the logical ids.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RequestRef {
    Wire(WireRequestId),
    Logical(LogicalRequestId),
}

impl RequestRef {
    /// The logical id as far as this side of a router goes: on a session
    /// without one, wire ids are the logical ids, and a session with one
    /// resolves the request before the application sees it.
    pub(crate) fn logical_without_router(self) -> LogicalRequestId {
        match self {
            Self::Wire(id) => LogicalRequestId::new(id.get()),
            Self::Logical(id) => id,
        }
    }

    /// `None` once resolved.
    pub(crate) fn wire(self) -> Option<WireRequestId> {
        match self {
            Self::Wire(id) => Some(id),
            Self::Logical(_) => None,
        }
    }
}

/// The counters the connections of one session share.
pub(crate) struct SessionIds {
    follows_go_away: bool,
    /// The next track alias this side assigns, on any connection.
    next_track_alias: AtomicU64,
    /// The next block of request ids, counted from `LATER_START`.
    next_request_block: AtomicU64,
    /// The next logical alias of a track the peer assigned an alias to.
    next_peer_track_alias: AtomicU64,
}

impl SessionIds {
    /// The logical id of the first id of a new block. `None` once the blocks
    /// run out, after 3 * 2^30 of them; the block holding `UNKNOWN` is never
    /// handed out.
    fn request_block(&self) -> Option<u64> {
        let block = self.next_request_block.fetch_add(1, Ordering::Relaxed);
        block
            .checked_mul(BLOCK_LEN)
            .and_then(|offset| LATER_START.checked_add(offset))
            .filter(|base| base.checked_add(BLOCK_LEN).is_some())
    }
}

/// Which connection of its session a connection is.
#[derive(Clone)]
pub(crate) struct Lineage {
    pub(crate) generation: u64,
    ids: Arc<SessionIds>,
}

impl Lineage {
    pub(crate) fn first(follows_go_away: bool) -> Self {
        Self {
            generation: 0,
            ids: Arc::new(SessionIds {
                follows_go_away,
                next_track_alias: AtomicU64::new(0),
                next_request_block: AtomicU64::new(0),
                next_peer_track_alias: AtomicU64::new(LATER_START),
            }),
        }
    }

    pub(crate) fn next(&self) -> Self {
        Self {
            generation: self.generation + 1,
            ids: self.ids.clone(),
        }
    }

    fn keeps(&self, wire_id: u64) -> bool {
        self.generation == 0 && (!self.ids.follows_go_away || wire_id < LATER_START)
    }
}

/// How one connection maps its wire ids to the session's logical ids.
pub(crate) struct ConnectionIds {
    lineage: Lineage,
    /// The first logical id of each block of wire request ids, by block
    /// number (wire id / `BLOCK_LEN`), and back.
    block_bases: HashMap<u64, u64>,
    block_numbers: HashMap<u64, u64>,
    /// Requests of earlier connections sent again here: they keep their
    /// logical id.
    wire_by_carried: HashMap<LogicalRequestId, WireRequestId>,
    carried_by_wire: HashMap<WireRequestId, LogicalRequestId>,
    /// The Start Location each SUBSCRIBE sent again here established.
    subscription_starts: HashMap<LogicalRequestId, Option<Location>>,
}

impl ConnectionIds {
    pub(crate) fn new(lineage: Lineage) -> Self {
        let mut ids = Self {
            lineage,
            block_bases: HashMap::new(),
            block_numbers: HashMap::new(),
            wire_by_carried: HashMap::new(),
            carried_by_wire: HashMap::new(),
            subscription_starts: HashMap::new(),
        };
        if ids.lineage.generation > 0 {
            ids.add_block(0);
        }
        ids
    }

    /// The lineage of the connection that replaces this one.
    pub(crate) fn successor(&self) -> Lineage {
        self.lineage.next()
    }

    /// Gives the request `wire_id`, first sent or received here, its logical
    /// id. Call it only for a request id the draft's numbering has admitted,
    /// since an id past the blocks held takes a new block.
    pub(crate) fn register_request(&mut self, wire_id: WireRequestId) -> LogicalRequestId {
        if !self.lineage.keeps(wire_id.get()) {
            self.add_block(wire_id.get() / BLOCK_LEN);
        }
        self.logical_request_id(wire_id)
    }

    /// The logical id of the request `wire_id` names here: a request sent
    /// again here keeps the one it had. `LogicalRequestId::UNKNOWN` when no block
    /// holds `wire_id`, as for a reference to a request never made.
    pub(crate) fn logical_request_id(&self, wire_id: WireRequestId) -> LogicalRequestId {
        if let Some(logical_id) = self.carried_by_wire.get(&wire_id) {
            return *logical_id;
        }
        let wire_id = wire_id.get();
        if self.lineage.keeps(wire_id) {
            return LogicalRequestId(wire_id);
        }
        self.block_bases
            .get(&(wire_id / BLOCK_LEN))
            .map_or(LogicalRequestId::UNKNOWN, |base| {
                LogicalRequestId(base + wire_id % BLOCK_LEN)
            })
    }

    /// The wire id of the request `logical_id` when it was first sent or
    /// received here, not sent again from an earlier connection.
    pub(crate) fn issued_request_id(&self, logical_id: LogicalRequestId) -> Option<WireRequestId> {
        let id = logical_id.get();
        if self.lineage.keeps(id) {
            return Some(WireRequestId::new(id));
        }
        let offset = id.checked_sub(LATER_START)? % BLOCK_LEN;
        let number = self.block_numbers.get(&(id - offset))?;
        Some(WireRequestId::new(number * BLOCK_LEN + offset))
    }

    /// `None` when the request was never sent on this connection.
    pub(crate) fn wire_request_id(&self, logical_id: LogicalRequestId) -> Option<WireRequestId> {
        self.issued_request_id(logical_id)
            .or_else(|| self.wire_by_carried.get(&logical_id).copied())
    }

    /// Records that the request `logical_id` was sent again here as `wire_id`.
    pub(crate) fn carry(&mut self, logical_id: LogicalRequestId, wire_id: WireRequestId) {
        self.wire_by_carried.insert(logical_id, wire_id);
        self.carried_by_wire.insert(wire_id, logical_id);
    }

    /// `carry` for a SUBSCRIBE whose SUBSCRIBE_OK here established `start`;
    /// `None` when it delivers nothing.
    pub(crate) fn carry_subscription(
        &mut self,
        logical_id: LogicalRequestId,
        wire_id: WireRequestId,
        start: Option<Location>,
    ) {
        self.carry(logical_id, wire_id);
        self.subscription_starts.insert(logical_id, start);
    }

    /// The Start Location `carry_subscription` recorded for `logical_id`
    /// (`Some(None)` when it delivers nothing); `None` when it was first sent
    /// here, so the application's `Subscription` holds it.
    pub(crate) fn carried_start(&self, logical_id: LogicalRequestId) -> Option<Option<Location>> {
        self.subscription_starts.get(&logical_id).copied()
    }

    pub(crate) fn allocate_track_alias(&self) -> WireTrackAlias {
        WireTrackAlias::new(
            self.lineage
                .ids
                .next_track_alias
                .fetch_add(1, Ordering::Relaxed),
        )
    }

    pub(crate) fn assign_peer_track_alias(&self, wire_alias: WireTrackAlias) -> LogicalTrackAlias {
        let wire_alias = wire_alias.get();
        if self.lineage.keeps(wire_alias) {
            return LogicalTrackAlias(wire_alias);
        }
        LogicalTrackAlias(
            self.lineage
                .ids
                .next_peer_track_alias
                .fetch_add(1, Ordering::Relaxed),
        )
    }

    fn add_block(&mut self, number: u64) {
        if self.block_bases.contains_key(&number) {
            return;
        }
        if let Some(base) = self.lineage.ids.request_block() {
            self.block_bases.insert(number, base);
            self.block_numbers.insert(base, number);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        BLOCK_LEN, ConnectionIds, LATER_START, Lineage, LogicalRequestId, LogicalTrackAlias,
        WireRequestId, WireTrackAlias,
    };

    /// The first connection of a session that follows GOAWAY and `later`
    /// connections after it.
    fn connections(later: usize) -> Vec<ConnectionIds> {
        let mut lineage = Lineage::first(true);
        let mut connections = Vec::new();
        for _ in 0..=later {
            connections.push(ConnectionIds::new(lineage.clone()));
            lineage = lineage.next();
        }
        connections
    }

    #[test]
    fn the_only_connection_keeps_every_wire_id() {
        // Arrange
        let mut ids = ConnectionIds::new(Lineage::first(false));

        // Act
        let request_ids = [0, 7, LATER_START, u64::MAX]
            .map(|wire| ids.register_request(WireRequestId::new(wire)));
        let track_alias = ids.assign_peer_track_alias(WireTrackAlias::new(u64::MAX - 1));

        // Assert
        assert_eq!(
            request_ids,
            [0, 7, LATER_START, u64::MAX].map(LogicalRequestId::new)
        );
        assert_eq!(track_alias, LogicalTrackAlias::new(u64::MAX - 1));
    }

    #[test]
    fn connections_past_the_256th_take_ids_no_other_connection_has() {
        // Arrange: the 257th connection is the first with generation 256
        let mut connections = connections(300);

        // Act
        let request_ids: Vec<LogicalRequestId> = connections
            .iter_mut()
            .map(|ids| ids.register_request(WireRequestId::new(0)))
            .collect();

        // Assert
        let distinct: HashSet<LogicalRequestId> = request_ids.iter().copied().collect();
        assert_eq!(distinct.len(), request_ids.len());
        assert_eq!(request_ids[0], LogicalRequestId::new(0));
        assert_eq!(
            connections[256].wire_request_id(request_ids[256]),
            Some(WireRequestId::new(0))
        );
        assert_eq!(connections[256].wire_request_id(request_ids[0]), None);
    }

    #[test]
    fn a_high_wire_id_on_a_later_connection_keeps_its_value() {
        // Arrange
        let mut connections = connections(1);
        let later = &mut connections[1];

        // Act
        let low = later.register_request(WireRequestId::new(0));
        let high = later.register_request(WireRequestId::new(1 << 56));

        // Assert
        assert_ne!(low, high);
        assert_eq!(
            later.wire_request_id(high),
            Some(WireRequestId::new(1 << 56))
        );
    }

    #[test]
    fn peer_track_aliases_never_meet_across_connections() {
        // Arrange
        let connections = connections(2);

        // Act
        let aliases = [
            connections[0].assign_peer_track_alias(WireTrackAlias::new(0)),
            connections[0].assign_peer_track_alias(WireTrackAlias::new(LATER_START)),
            connections[1].assign_peer_track_alias(WireTrackAlias::new(0)),
            connections[1].assign_peer_track_alias(WireTrackAlias::new(1 << 56)),
            connections[2].assign_peer_track_alias(WireTrackAlias::new(0)),
        ];

        // Assert
        assert_eq!(aliases[0], LogicalTrackAlias::new(0));
        let distinct: HashSet<LogicalTrackAlias> = aliases.iter().copied().collect();
        assert_eq!(distinct.len(), aliases.len());
    }

    #[test]
    fn a_request_sent_again_keeps_its_logical_id() {
        // Arrange
        let mut connections = connections(1);
        let logical_id = connections[0].register_request(WireRequestId::new(4));
        let later = &mut connections[1];
        later.register_request(WireRequestId::new(0));

        // Act
        later.carry_subscription(logical_id, WireRequestId::new(0), None);

        // Assert
        assert_eq!(later.logical_request_id(WireRequestId::new(0)), logical_id);
        assert_eq!(
            later.wire_request_id(logical_id),
            Some(WireRequestId::new(0))
        );
        assert_eq!(later.issued_request_id(logical_id), None);
        assert_eq!(later.carried_start(logical_id), Some(None));
    }

    #[test]
    fn a_reference_past_the_blocks_held_names_no_request() {
        // Arrange
        let connections = connections(1);

        // Act
        let referenced = connections[1].logical_request_id(WireRequestId::new(BLOCK_LEN));

        // Assert
        assert_eq!(referenced, LogicalRequestId::UNKNOWN);
        assert_eq!(
            connections[1].issued_request_id(LogicalRequestId::UNKNOWN),
            None
        );
    }

    #[test]
    fn track_aliases_this_side_assigns_continue_across_connections() {
        // Arrange
        let connections = connections(1);
        let first = connections[0].allocate_track_alias();

        // Act
        let later = connections[1].allocate_track_alias();

        // Assert
        assert_eq!((first.get(), later.get()), (0, 1));
    }

    mod properties {
        use std::collections::HashMap;

        use proptest::{collection::vec, prelude::*};

        use super::{super::*, connections};

        /// Wire ids at the edges a numbering can get wrong: block and
        /// `LATER_START` boundaries, the old 2^56 generation shift and the
        /// 64-bit end.
        fn wire_id() -> impl Strategy<Value = u64> {
            prop_oneof![
                0..4u64,
                BLOCK_LEN - 2..BLOCK_LEN + 2,
                (1u64 << 56) - 2..(1u64 << 56) + 2,
                LATER_START - 2..LATER_START + 2,
                u64::MAX - 3..=u64::MAX,
                any::<u64>(),
            ]
        }

        proptest! {
            /// Each (connection, wire id) a request is registered under gets
            /// its own logical id, which maps back to that wire id on that
            /// connection only; on the first connection an id below
            /// `LATER_START` is its own.
            #[test]
            fn registered_requests_get_distinct_reversible_logical_ids(
                requests in vec((0..300usize, wire_id()), 1..64),
            ) {
                let mut connections = connections(299);
                let mut registered: HashMap<LogicalRequestId, (usize, u64)> = HashMap::new();
                for (connection, wire) in requests {
                    let logical_id = connections[connection].register_request(WireRequestId::new(wire));
                    if let Some(earlier) = registered.insert(logical_id, (connection, wire)) {
                        prop_assert_eq!(earlier, (connection, wire));
                    }
                }
                for (logical_id, (connection, wire)) in registered {
                    if connection == 0 && wire < LATER_START {
                        prop_assert_eq!(logical_id, LogicalRequestId::new(wire));
                    }
                    prop_assert_eq!(connections[connection].logical_request_id(WireRequestId::new(wire)), logical_id);
                    for (other, ids) in connections.iter().enumerate() {
                        let expected = (other == connection).then_some(WireRequestId::new(wire));
                        prop_assert_eq!(ids.wire_request_id(logical_id), expected);
                    }
                }
            }

            /// No two tracks the peer assigned aliases to share a logical
            /// alias, whatever the connections and wire aliases.
            #[test]
            fn peer_track_aliases_are_distinct(
                aliases in vec((0..300usize, wire_id()), 1..64),
            ) {
                let connections = connections(299);
                let mut seen: HashMap<LogicalTrackAlias, (usize, u64)> = HashMap::new();
                for (connection, wire) in aliases {
                    if connection == 0 && seen.values().any(|earlier| *earlier == (0, wire)) {
                        continue;
                    }
                    let logical_alias = connections[connection].assign_peer_track_alias(WireTrackAlias::new(wire));
                    prop_assert!(seen.insert(logical_alias, (connection, wire)).is_none());
                }
            }
        }
    }
}
