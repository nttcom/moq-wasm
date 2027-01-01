# [M] Decide whether a resume sends an object that arrives late below the Largest Object

Next: decide, then change or document `DeliveryControl::resume_object_id` (`services/relay/src/modules/domain/delivery_control.rs:178`).

## Goal

A viewer that turns Forward on gets what arrives afterwards, or the architecture doc says why not. Today a resume starts after the Largest Object, so an object that arrives after the resume but lies below it is never sent, for example the end of a group that arrives after the next group began (reproduced 2027-01-01 for draft-14 and draft-18).
draft-14 §9.10: with Forward 1, objects matching the subscription are forwarded. A draft-18 viewer is told the Largest Object and can FETCH; a draft-14 viewer is told nothing.

## Plan

Open: send by arrival instead of by Location, or keep the rule and document it. Sending more can repeat objects the viewer got before the pause.
