# [XS] Test that a non-member cannot list a project's members

Next: add the case beside `list_members_shows_every_member_and_the_callers_role` (`services/console/src/server/project_routes.rs:860`).

## Goal

`GET /api/projects/{id}/members` from an account outside the project answers `404 no_project`. The code does so today, but no test fails if that check is lost.
