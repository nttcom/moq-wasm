# [S] Set the FIRST_OBJECT bit on draft-18 subgroup streams

Next: give `SubgroupEncoder::header` (`crates/moqt/src/modules/moqt/version/draft18/objects.rs:798`) whether its first object is the first of the subgroup, and set 0x40.

## Goal

draft-18 §2.2: the Original Publisher MUST set the bit when it opens a new subgroup, and a relay MUST when it forwards one from its first object. No stream carries it today, so a receiver tells a group joined midway only from the first Object ID.
