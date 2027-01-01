# [M] Keep a PUBLISH's subscriber from missing objects written before PUBLISH_OK

Next: in `crates/moqt/src/modules/moqt/domains/original_publisher.rs`, `publish` adds the outlet only once PUBLISH_OK arrived; send what was written meanwhile, or start the outlet at the next group as `skip_unreported_objects` does for a moved PUBLISH.

## Goal

An object written while a PUBLISH is unanswered is never sent to that subscription. The rest of its group then starts mid-group, and a Joining FETCH, which ends at the Largest Location the PUBLISH carried, does not return it either.
