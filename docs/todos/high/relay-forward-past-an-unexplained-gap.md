# [M] Do not forward an object past a gap that no upstream stream explains

Next: in `send_stream` (`services/relay/src/modules/data_plane/egress/group_sender.rs`), tell an ID gap that one upstream stream skipped from one that only another stream may still fill.

## Goal

With two upstream streams in a subgroup, one brings object 0 and another starts at 2: the relay sends 2 after 0 on the same stream while 1 is still to come (seen in `a_stream_joining_midway_does_not_finish_a_subgroup_whose_first_object_is_arriving`).
A relay MUST NOT forward an object that it does not know to be the next one (draft-14 §10.4.3). The stream is reset at its end if the gap was filled, so no FIN is wrong.

## Plan

Open: wait for the object, or reset and go on with a new stream. The cache does not record which upstream stream brought an object.
