use crate::modules::{
    data_plane::cache::{
        cached_object::CachedObject,
        subgroup_key::SubgroupKey,
        track_cache::{OpenSubgroupGuard, TrackCache, TrackMalformed},
    },
    domain::session_peer::SessionPeer,
};

/// Egress sends nothing more of a group once it is finished, so a late datagram
/// of an older group must not finish the newest one.
pub(crate) struct DatagramGroup<'a> {
    cache: &'a TrackCache,
    publisher_peer: SessionPeer,
    newest: Option<(u64, OpenSubgroupGuard<'a>)>,
    late: Option<(u64, OpenSubgroupGuard<'a>)>,
}

impl<'a> DatagramGroup<'a> {
    pub(crate) fn new(cache: &'a TrackCache, publisher_peer: SessionPeer) -> Self {
        Self {
            cache,
            publisher_peer,
            newest: None,
            late: None,
        }
    }

    pub(crate) fn insert(&mut self, object: CachedObject) -> Result<(), TrackMalformed> {
        let group_id = object.object.location.group_id;
        let is_late = self
            .newest
            .as_ref()
            .is_some_and(|(newest, _)| group_id < *newest);
        let slot = if is_late {
            &mut self.late
        } else {
            if let Some((_, late)) = self.late.take() {
                late.finish();
            }
            &mut self.newest
        };
        let open = match slot {
            Some((open_group_id, open)) if *open_group_id == group_id => open,
            slot => {
                if let Some((_, previous)) = slot.take() {
                    previous.finish();
                }
                let open = self
                    .cache
                    .open_subgroup_from(SubgroupKey::Datagram { group_id }, self.publisher_peer);
                &mut slot.insert((group_id, open)).1
            }
        };
        open.insert(object)
    }
}
