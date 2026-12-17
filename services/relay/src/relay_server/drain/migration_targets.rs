use crate::modules::cascading::route_registry::MigrationCandidate;

/// Each session goes to the candidate with the fewest client sessions,
/// counting the ones assigned before it; ties go to the lower relay ID.
/// Returns the public host and session count of each candidate that
/// receives a session, in relay ID order.
pub(super) fn assign_migration_targets(
    candidates: &[MigrationCandidate],
    session_count: usize,
) -> Vec<(&str, usize)> {
    let mut assignments: Vec<(&MigrationCandidate, usize)> =
        candidates.iter().map(|candidate| (candidate, 0)).collect();
    assignments.sort_by(|(a, _), (b, _)| a.relay_id.cmp(&b.relay_id));
    for _ in 0..session_count {
        let Some((_, assigned)) = assignments.iter_mut().min_by_key(|(candidate, assigned)| {
            candidate.client_sessions.saturating_add(*assigned)
        }) else {
            break;
        };
        *assigned += 1;
    }
    assignments
        .into_iter()
        .filter(|&(_, assigned)| assigned > 0)
        .map(|(candidate, assigned)| (candidate.public_host.as_str(), assigned))
        .collect()
}

#[cfg(test)]
mod tests {
    use proptest::{collection::vec, prelude::*};

    use super::assign_migration_targets;
    use crate::modules::cascading::route_registry::MigrationCandidate;

    fn candidate(relay_id: &str, client_sessions: usize) -> MigrationCandidate {
        MigrationCandidate {
            relay_id: relay_id.to_string(),
            public_host: format!("{relay_id}.example:4433"),
            client_sessions,
        }
    }

    #[test]
    fn sessions_go_to_the_least_loaded_candidates_until_their_loads_meet() {
        // Arrange
        let candidates = [
            candidate("relay-a", 2),
            candidate("relay-b", 0),
            candidate("relay-c", 5),
        ];

        // Act
        let targets = assign_migration_targets(&candidates, 6);

        // Assert: relay-b takes 2 to reach relay-a's 2, then the two alternate up to 4, below relay-c's 5
        assert_eq!(
            targets,
            [("relay-a.example:4433", 2), ("relay-b.example:4433", 4)]
        );
    }

    #[test]
    fn an_idle_candidate_takes_every_session_until_it_reaches_the_others() {
        // Arrange
        let candidates = [candidate("relay-a", 4), candidate("relay-b", 0)];

        // Act
        let targets = assign_migration_targets(&candidates, 4);

        // Assert
        assert_eq!(targets, [("relay-b.example:4433", 4)]);
    }

    #[test]
    fn ties_go_to_the_lower_relay_id_whatever_the_candidate_order() {
        // Arrange
        let candidates = [
            candidate("relay-c", 0),
            candidate("relay-a", 0),
            candidate("relay-b", 0),
        ];

        // Act
        let targets = assign_migration_targets(&candidates, 7);

        // Assert
        assert_eq!(
            targets,
            [
                ("relay-a.example:4433", 3),
                ("relay-b.example:4433", 2),
                ("relay-c.example:4433", 2),
            ]
        );
    }

    #[test]
    fn no_candidates_means_no_targets() {
        // Act / Assert
        assert!(assign_migration_targets(&[], 3).is_empty());
    }

    fn candidates() -> impl Strategy<Value = Vec<MigrationCandidate>> {
        vec(prop_oneof![4 => 0..20usize, 1 => Just(usize::MAX)], 0..5).prop_map(|loads| {
            loads
                .into_iter()
                .enumerate()
                .map(|(index, load)| candidate(&format!("relay-{index}"), load))
                .collect()
        })
    }

    proptest! {
        #[test]
        fn every_session_lands_where_the_load_stays_within_one_of_the_lowest(
            candidates in candidates(),
            session_count in 0..40usize,
        ) {
            // Act
            let targets = assign_migration_targets(&candidates, session_count);

            // Assert
            let assigned: usize = targets.iter().map(|(_, sessions)| sessions).sum();
            prop_assert_eq!(assigned, if candidates.is_empty() { 0 } else { session_count });

            let final_load = |candidate: &MigrationCandidate| {
                let received = targets
                    .iter()
                    .find(|(public_host, _)| *public_host == candidate.public_host)
                    .map_or(0, |(_, sessions)| *sessions);
                candidate.client_sessions.saturating_add(received)
            };
            for target in &candidates {
                if targets.iter().any(|(public_host, _)| *public_host == target.public_host) {
                    for other in &candidates {
                        prop_assert!(final_load(target) <= final_load(other).saturating_add(1));
                    }
                }
            }
        }
    }
}
