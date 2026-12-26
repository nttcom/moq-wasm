# [S] Close an episode's group with its `end` record

Next: send End of Group after `Episode::End` in `end_episode` (`crates/robotics/src/robot/robot_task.rs:253`).

## Goal

A program can call `Robot::end_episode` and close the session at once without losing the `end` record.
`end_episode` waits until the record is written, but the group's stream stays open until the next `start`, and closing the session resets an open stream.

## Plan

This adds an object to the `episodes` track, so check that released readers ignore it.
