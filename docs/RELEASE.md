# Releasing arcform

A release is a pushed version tag. `.github/workflows/release.yml` does the rest: it builds `arc` for four targets, publishes a GitHub release whose notes are the tag's section of `CHANGELOG.md`, publishes the crates to crates.io and sends the install script to the install site. Nothing is published from a laptop.

The agent-facing walkthrough is the release skill, `.claude/skills/release/SKILL.md`. This page says what the machinery does and what it requires.

## Before the first release: three repository secrets

Hugh adds these under the arcform repository's Settings → Secrets and variables → Actions. An agent cannot.

- **`INSTALL_SITE_TOKEN`**: a GitHub token that can send a repository dispatch to `meridian-online/install` (a fine-grained token with Contents read and write on that repository, the same kind finetype uses). The `update-install-site` job sends `scripts/install.sh` with it. The install repository must also list arcform in its `update.yml` matrix and serve `/arc`, or the dispatch is accepted and ignored.
- **`CARGO_REGISTRY_TOKEN`**: a crates.io API token with the `publish-new` and `publish-update` scopes. The `publish-crates` job publishes `arcform` with it. Without it the job fails with a message naming the secret, after the GitHub release is already out; add it and re-run that job.
- **`SKILLS_REPO_TOKEN`**: a fine-grained GitHub token with Contents read and write on `meridian-online/data-analysis-skills`. The `publish-skills` job copies the tag's `skills/` into that repository with it. Without it the job fails with a message naming the secret, after the GitHub release is already out; add it and re-run that job.

## What a release tag must be

A pushed tag starts a release only when it is `v` followed by three dot-separated numbers, such as `v0.2.0`. `release.yml` filters its tag trigger on `v[0-9]+.[0-9]+.[0-9]+`, so a tag such as `v0.3.0-rc1` or `v19-train-state` starts nothing.

A version tag then has to pass `release.yml`'s first job, `tag-guard`, before anything else runs. Every other job waits on it, directly or through another job, none carries an `if:` that would run it after a failure, and `publish-crates`, `update-install-site` and `publish-skills` also wait on the `release` job, so a refusal stops the run before a binary is built, a release is created or a crate is published. `scripts/check_release_tag.py` refuses when:

- the tag is not a version (exit 3), which is the second line of defence behind the trigger filter;
- the tag's number differs from `version` under `[package]` in `Cargo.toml` (exit 4);
- `CHANGELOG.md` has no `## [X.Y.Z]` heading for that number (exit 5);
- the heading has nothing under it, or its section is longer than 120,000 characters (exit 6). GitHub cuts a release body at 125,000 characters, so a longer section would be published cut off mid-sentence; shorten it instead.

The release body is that heading's section of `CHANGELOG.md`, passed from `tag-guard` to the `release` job as a job output. GitHub's generated notes are off. So the changelog section is what readers of the release page see: write it before tagging, not after.

Pull requests check this without a tag. `ci.yml`'s `release-guard` job runs `check_release_tag.py --wiring`, which reads the tag filter, the guard step, the job graph and the release body out of `release.yml`, and `--release-rehearsal`, which executes the `tag-guard` job's own `run:` line against a copy of the tree with this tree's version and with each refusal. Both run on every pull request, so a version bump without its changelog heading fails before it can be tagged. `--self-test` mutates each of those and requires the check to refuse. What no check here can run is GitHub's own tag matching: `--wiring` reads the filter's text, and the guard's exit 3 sits behind it.

The script reads `release.yml` without a YAML library, so it understands only the block style the file is written in (jobs at two spaces, job keys at four, `needs:` written inline, steps as `- ` items with keys at eight). A shape it does not recognise fails with exit 2 rather than being guessed at; rewrite the line in the file's style.

## What the workflow publishes

| Job | Needs | What it does |
| --- | --- | --- |
| `tag-guard` | | Runs the check above and outputs `notes`. |
| `build` | `tag-guard` | Builds `cargo build --release --locked --features mcp,bundled-duckdb` for `aarch64-apple-darwin` and `x86_64-apple-darwin` (on `macos-latest`), `x86_64-unknown-linux-gnu` (`ubuntu-22.04`) and `aarch64-unknown-linux-gnu` (`ubuntu-22.04-arm`), all native. Checks that `arc --version` prints `arc X.Y.Z` and that `arc mcp` answers an `initialize` with protocol version `2025-11-25`. Packages `arc-<tag>-<target>.tar.gz`, with `arc` at the archive's root, and `arc-<tag>-<target>.tar.gz.sha256` in `hash  filename` form. |
| `finetype-community` | `tag-guard` | Installs finetype's DuckDB extension from the community registry, as a released `arc` does, and runs the finetype extension tests against it (`--lib finetype`, `tests/finetype_validate.rs`, `tests/table_profile.rs` and `tests/skills.rs`), the three `#[ignore]`d tests that read that build from DuckDB's cache among them. CI pins the extension instead, so this is where a community build arc no longer matches is caught. |
| `release` | `tag-guard`, `build`, `finetype-community` | Requires all eight files and checks each checksum, then creates the GitHub release with `body: ${{ needs.tag-guard.outputs.notes }}` and `fail_on_unmatched_files: true`. |
| `publish-crates` | `release` | Publishes `arcform` (`cargo publish --locked --no-verify`, since the `build` legs have already built and tested this source and verifying would need a system libduckdb the runner lacks) when crates.io's API answers 404 for its version, and skips it when the version is already there. Any answer other than 200 or 404 stops the job. |
| `update-install-site` | `release` | Sends `scripts/install.sh` to `meridian-online/install` as an `update-install-script` dispatch carrying the tag and repository. |
| `publish-skills` | `tag-guard`, `release` | Replaces `skills/` in `meridian-online/data-analysis-skills` with the tag's `skills/` and commits "Skills from arc <tag>". It commits nothing when the skills are unchanged, and does nothing when the newest such commit there names a higher version than the tag (it searches the target's full history, not just its tip), so re-running an older tag cannot roll the skills back. Runs one at a time. |

The Linux binaries are built on Ubuntu 22.04, so they need glibc 2.35 or later. Older systems build from source with `CXXFLAGS='-DDUCKDB_VERSION="v2.0.0"' cargo install arcform --locked --features mcp,bundled-duckdb`. The `CXXFLAGS` setting is needed until duckdb-rs fixes [#917](https://github.com/duckdb/duckdb-rs/issues/917); without it the bundled DuckDB reports a development version.

## The release, step by step

1. **On a branch**, bump `version` in `Cargo.toml` (and the `**Version:**` line in `CLAUDE.md`, and the exact `=X.Y.Z` library snippet in `README.md`, `src/lib.rs` and `src/spec.rs`, which `tests/public_surface.rs` checks), then refresh `Cargo.lock` with `cargo metadata --format-version 1 > /dev/null` and check it with `cargo metadata --locked --format-version 1 > /dev/null`: every build leg uses `--locked`, so a stale lock fails the tag. Move `CHANGELOG.md`'s `[Unreleased]` items under `## [X.Y.Z] - YYYY-MM-DD`, leaving an empty `[Unreleased]` above it, and update the link definitions at the foot of the file: `[Unreleased]: https://github.com/meridian-online/arcform/compare/vX.Y.Z...HEAD`, and a new `[X.Y.Z]: https://github.com/meridian-online/arcform/releases/tag/vX.Y.Z` above the previous version's. Set `metadata.arc_version` in each `skills/*/SKILL.md` to the new version and run `python3 scripts/generate-plugins.py`, which writes it into each agent's plugin manifest; `tests/skills.rs` and `tests/plugin_manifests.rs` fail CI until both match. Run `python3 scripts/check_release_tag.py --tag vX.Y.Z` to see the guard accept it.
2. **Open a pull request** and wait for CI. `release-guard` rehearses the tag against the bumped tree; the `bundled` and `package` jobs build the release binary and package both crates.
3. **Hugh merges it and pushes the tag** from `main`: `git tag vX.Y.Z && git push origin vX.Y.Z`.
4. **Watch the release workflow** (`gh run watch`) until all seven jobs are green, then check the release page lists eight assets.
5. **Open a pull request in the web repository** adding the `releases.json` row dated to the release's publish date, `content/changelog/arcform-vX-Y-Z.mdx`, and any change to the docs page's install section.

## When a release fails partway

- **`tag-guard` refused:** nothing was published. Fix the tree on a branch and merge it, then Hugh moves the tag to the fixed `main` (below).
- **A `build` leg failed:** nothing was published, because `release` needs every leg. Re-run the failed jobs if the failure was the runner's; otherwise fix and merge, then Hugh moves the tag.
- **`finetype-community` failed:** nothing was published, because `release` needs it. The community registry's finetype build no longer matches what arc expects of it, or served nothing for `DUCKDB_VERSION`. Re-run it if the registry was down; otherwise read which test failed, fix arc (or wait for a finetype build that matches) on a branch and merge it, then Hugh moves the tag. Moving `FINETYPE_EXT_VERSION` in `ci.yml` to that build brings pull-request CI in line.
- **`publish-crates`, `update-install-site` or `publish-skills` failed:** the GitHub release is out. Fix the cause (usually a missing secret) and re-run the failed job. `publish-crates` skips a crate whose version is already on crates.io, so a re-run publishes only what is missing. A crate version, once published, cannot be replaced; a fix to it is a new patch release.
- **`publish-skills` was cancelled:** a later-queued run replaced it. If that later run was for an older tag, re-run this one; the rollback guard makes a re-run safe either way.

Moving the tag is Hugh's step, as pushing it was. Delete it on GitHub and locally, then tag the fixed `main` and push again:

```bash
git push --delete origin vX.Y.Z && git tag -d vX.Y.Z
git switch main && git pull --ff-only
git tag vX.Y.Z && git push origin vX.Y.Z
```

Move a tag only while nothing has been published from it. Once the GitHub release or a crate is out, fix forward with a new patch release.
