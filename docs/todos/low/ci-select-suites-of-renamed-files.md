# [XS] Select the test suites of a renamed file's old path

Next: add `--no-renames` to `git diff --name-only` in `.github/actions/list-changed-files/action.yml:27`, as `.github/scripts/check-repo-rules.py` does.

## Goal

Moving a file out of a crate runs the tests of the crate it left. Git lists only the new path of a rename.
