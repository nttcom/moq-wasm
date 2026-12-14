use std::collections::HashMap;

/// The session-wide ids that the request ids and track aliases of a
/// session's connections go by. Each connection picks its own (draft-14
/// §9.1), up to `u64::MAX` on draft-18 (§10.1), so a session that follows
/// GOAWAY records the connection generation and wire id of every id. An id
/// keeps its wire value unless an id of another connection took that value
/// first. A session that never moves has one connection: its ids are their
/// wire values, and nothing is recorded.
pub(crate) struct LogicalIds(Option<std::sync::Mutex<IdTable>>);

/// One entry per id the session's connections gave, kept for the session's
/// lifetime.
#[derive(Default)]
struct IdTable {
    by_wire: HashMap<(u64, u64), u64>,
    by_logical: HashMap<u64, (u64, u64)>,
    /// Where the search for a value no id has resumes.
    next_free: u64,
}

impl LogicalIds {
    pub(crate) fn new(follows_go_away: bool) -> Self {
        Self(follows_go_away.then(std::sync::Mutex::default))
    }

    /// The logical id of `wire_id` on the connection of `generation`: the
    /// same on every call with this pair, and no other pair's.
    pub(crate) fn logical_id(&self, generation: u64, wire_id: u64) -> u64 {
        match &self.0 {
            None => {
                debug_assert_eq!(
                    generation, 0,
                    "a session that never moves has one connection"
                );
                wire_id
            }
            Some(table) => table
                .lock()
                .expect("logical ids poisoned")
                .logical_id(generation, wire_id),
        }
    }

    /// The generation and wire id `logical_id` was given for; `None` when no
    /// id has it.
    pub(crate) fn origin(&self, logical_id: u64) -> Option<(u64, u64)> {
        match &self.0 {
            None => Some((0, logical_id)),
            Some(table) => table
                .lock()
                .expect("logical ids poisoned")
                .by_logical
                .get(&logical_id)
                .copied(),
        }
    }
}

impl IdTable {
    fn logical_id(&mut self, generation: u64, wire_id: u64) -> u64 {
        if let Some(&logical_id) = self.by_wire.get(&(generation, wire_id)) {
            return logical_id;
        }
        let mut logical_id = wire_id;
        while self.by_logical.contains_key(&logical_id) {
            logical_id = self.next_free;
            self.next_free = self.next_free.wrapping_add(1);
        }
        self.by_wire.insert((generation, wire_id), logical_id);
        self.by_logical.insert(logical_id, (generation, wire_id));
        logical_id
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::{collection::vec, prelude::*, sample::select};

    use super::LogicalIds;

    #[test]
    fn an_id_of_generation_256_does_not_take_the_logical_id_of_generation_0() {
        // Arrange
        let ids = LogicalIds::new(true);
        let first = ids.logical_id(0, 5);

        // Act
        let later = ids.logical_id(256, 5);

        // Assert
        assert_ne!(later, first);
        assert_eq!(ids.origin(first), Some((0, 5)));
        assert_eq!(ids.origin(later), Some((256, 5)));
    }

    #[test]
    fn a_wire_id_at_or_above_2_56_keeps_its_value_and_its_generation() {
        // Arrange
        let ids = LogicalIds::new(true);

        // Act
        let logical_id = ids.logical_id(0, 1 << 56);

        // Assert
        assert_eq!(logical_id, 1 << 56);
        assert_eq!(ids.origin(logical_id), Some((0, 1 << 56)));
    }

    #[test]
    fn a_session_that_never_moves_goes_by_its_wire_ids() {
        // Arrange
        let ids = LogicalIds::new(false);

        for wire_id in [0, 1 << 56, (1 << 62) - 1, u64::MAX] {
            // Act
            let logical_id = ids.logical_id(0, wire_id);

            // Assert
            assert_eq!(logical_id, wire_id);
            assert_eq!(ids.origin(logical_id), Some((0, wire_id)));
        }
    }

    /// The first generations, where the old 8-bit generation wrapped, and
    /// any other.
    fn generation() -> impl Strategy<Value = u64> {
        prop_oneof![0..4u64, select(vec![255, 256, 257, u64::MAX]), any::<u64>(),]
    }

    /// Small ids that repeat across generations, the 2^56 boundary of the
    /// old packing, the draft-14 varint limit, `u64::MAX`, and any other.
    fn wire_id() -> impl Strategy<Value = u64> {
        prop_oneof![
            0..8u64,
            select(vec![
                (1 << 56) - 1,
                1 << 56,
                (1 << 56) + 1,
                (1 << 62) - 1,
                1 << 62,
                u64::MAX - 1,
                u64::MAX,
            ]),
            any::<u64>(),
        ]
    }

    proptest! {
        #[test]
        fn every_connection_id_gets_a_logical_id_of_its_own_that_routes_back(
            ids_given in vec((generation(), wire_id()), 1..64)
        ) {
            // Arrange
            let ids = LogicalIds::new(true);
            // (generation, wire id) → logical id
            let mut model: HashMap<(u64, u64), u64> = HashMap::new();

            for (generation, wire_id) in ids_given {
                let known = model.get(&(generation, wire_id)).copied();
                let wire_value_free = !model.values().any(|taken| *taken == wire_id);

                // Act
                let logical_id = ids.logical_id(generation, wire_id);

                // Assert: a pair keeps its id, takes its wire value while no
                // other pair has it, never shares its id, and routes back
                match known {
                    Some(known) => prop_assert_eq!(logical_id, known),
                    None => {
                        prop_assert!(!model.values().any(|taken| *taken == logical_id));
                        if wire_value_free {
                            prop_assert_eq!(logical_id, wire_id);
                        }
                        model.insert((generation, wire_id), logical_id);
                    }
                }
                prop_assert_eq!(ids.origin(logical_id), Some((generation, wire_id)));
            }
        }
    }
}
