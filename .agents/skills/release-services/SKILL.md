---
name: release-services
description: Release the services (relay, VTS and the other services, with the Helm chart). Collects 運用者向けの注意 sections since the last services-v* tag into deploy/UPGRADING.md, picks the version, opens the release PR, and tags after merge to tag the images and publish the GitHub Release.
---

# Release the Services

The owner decides when. A `services-v<version>` tag marks what is deployed: the compatibility tests take the newest tag as the previous relay, so tag only a commit that is deployed right after.

## Steps

1. Get the last release: `git fetch origin --tags && git tag --list 'services-v*' --sort=-v:refname | head -1`. With no tag yet, the version is `0.2.0` and `<last tag>` below is the commit that added `deploy/UPGRADING.md` (`git log --diff-filter=A --format=%H origin/master -- deploy/UPGRADING.md`).
2. List the PRs merged since then that can change what is deployed (squash-merged subjects end in `(#<number>)`):
   `git log --format='%s' <last tag>..origin/master -- services deploy docker crates`
3. Read each PR's title and body (prefer the PR read tool; fallback: `gh pr view <number> --json title,body`) and collect `## 運用者向けの注意`.
4. Show the user the PRs without that section that change a flag, environment variable, chart value, stored data or Redis format, service API, or relay behavior toward SDKs; ask which need a note and write it per *Writing the Section*.
5. Pick the version: minor bump (`0.x` → `0.(x+1).0`) if any entry starts with `Breaking:`, else patch bump. With no tag yet it stays `0.2.0`. Tell the user the version and reason.
6. Create branch `chore/services-release-<version>` from `origin/master`:
   - Add `## <version>` above the newest release in `deploy/UPGRADING.md`; fold in and remove `## Unreleased`.
   - Set both `version` and `appVersion` to `<version>` in `deploy/helm/moq-wasm/Chart.yaml`.
   - Verify `node sdk/js/scripts/release-notes.mjs deploy/UPGRADING.md <version>` prints the section.
   - Commit: `chore(helm): release services <version>`.
7. Open the release PR via `create-pull-request`:
   - Title: `chore(helm): services <version> をリリースする`
   - Body: list included PRs; omit `## 運用者向けの注意`.
8. After the user merges, wait until `Publish Images` succeeded for the merge commit (`gh run list --workflow publish-images.yml --commit <merge commit>`). Then confirm with the user and tag it:
   `git tag services-v<version> <merge commit> && git push origin services-v<version>`
9. Wait for `Services release` (`gh run list --workflow services-release.yml`), then report the GitHub Release URL.
10. Deploy the tag as *Versions* in `deploy/helm/moq-wasm/README.md` says.

## Writing the Section

- Only what an operator must do or know; features belong in the service READMEs.
- `Breaking:` entries first; `.github/pull_request_template.md` defines the prefix.
- Name the flag, environment variable or value, and what to set it to. Say how to roll back when rolling back the images is not enough.
- Name actions, not step numbers of another document, because the section is never rewritten.
- The section is also the GitHub Release body, so links are full `https://` URLs, and links into this repository use the tag (`/blob/services-v<version>/`).
- With nothing to do, write `No operator action needed.`
