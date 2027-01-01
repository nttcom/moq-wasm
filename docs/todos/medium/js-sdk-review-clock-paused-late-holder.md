# [XS] Do not hold a ReviewClock for a follower that joins as it resumes

Next: add a `reviewClock.test.ts` case: anchor paused, follow, resume, then `hold` from a second follower (`sdk/js/src/media/player/reviewClock.ts`, `hold`).

## Goal

The second follower does not hold the clock. Today, after a seek while paused and a resume, one joining within the 150 ms lead holds it, and the position stands still while the first plays.
