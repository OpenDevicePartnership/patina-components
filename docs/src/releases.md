# Releasing a Component

This guide is for repository maintainers with permission to run the release preparation workflow and merge release PRs.
Contributors do not need to perform these steps when submitting changes.

## Independent Crates

Components are independently versioned and published to crates.io. Each crate must declare an explicit
`[package].version` in its manifest rather than inheriting a workspace version. Each crate also declares its own
dependencies and dependency versions; do not use `[workspace.dependencies]`.
Crates must not depend on other workspace components. Crates with `publish = false`, including the placeholder,
cannot be released.

## Stabilization Plan

Each pre-1.0 crate must document its requirements for reaching an initial `1.0.0` release in its README, or link from
its README to that documentation. Describe the remaining stabilization work, such as planned API changes, platform
validation, or testing, and include an anticipated timeline or milestones when known.

Keep this information current as the crate evolves so users can understand its path to stability, rather than leaving
it on `0.x.y` indefinitely. This is a documentation expectation, not an additional approval gate for `0.x.y` releases.

## Preparing and Publishing a Release

For a crate's first publication, set its `version` to `0.0.0` in the `[package]` section of its `Cargo.toml` on `main`.
Choose `minor` when running the workflow to produce the first published version, `0.1.0`.

1. Run **Create Crate Version Update PR** from the Actions tab, selecting the default (`main`) branch.
2. Enter the Cargo **package name**, not its directory, and choose `patch`, `minor`, or `major`.
   `cargo-release` calculates the new version from that crate's current manifest version. This workflow supports
   stable versions only; it does not infer a bump from PR labels or create prereleases.
3. The workflow opens a PR initially changing only that crate's manifest. Each run updates one crate, and only one
   release PR per crate may be open.
4. Edit the **Release Notes** section of the PR description, following [Release Notes](#release-notes).
   The **Crate Release Notes** workflow commits those notes to the crate's README on the same release branch.
5. Wait for the **Release Notes** check and normal CI checks on the latest commit, then review and approve the PR.
6. Merge the PR into `main`. The separate **Publish Component Release** workflow starts automatically, publishes
   that crate at the exact merged commit, and creates a `<crate-name>-v<version>` tag.

Do not manually manipulate the generated release branch.

## Release Notes

Every published version must have release notes in the crate's own `README.md`, under a `## Changelog` section.
The crate must already have a `README.md`; the workflow fails rather than creating a missing README.
You do not need to create the changelog section or version heading manually, including for a crate's first release.
After you fill in the PR's release notes, the workflow creates the section if missing and adds a `### <version>` entry
matching the crate's manifest version. New release entries are inserted first, and previous entries are preserved.

For example:

````markdown
## Changelog

### 1.3.0

- Added support for configuring the component's timeout.
- Fixed initialization when optional configuration is absent.

### 1.2.3

- Fixed an error when shutting down the component.
````

Summarize user-visible changes, including fixes and new functionality. Document breaking changes and migration steps
when applicable, and identify the initial release for a crate's first publication. Links to relevant PRs or issues
can provide additional context but do not replace the summary.

Write the release notes in the generated PR description, between the following markers. Replace the placeholder
comment with the actual notes, but keep both marker comments:

````markdown
## Release Notes

<!-- release-notes:start -->
- Added support for configuring the component's timeout.
- Fixed initialization when optional configuration is absent.
<!-- release-notes:end -->
````

Editing the PR description triggers **Crate Release Notes**, which adds or updates the matching version's entry in
the crate README and commits it to the same PR branch. Unrelated README sections are preserved.
Use bullets or headings at level four or below within the notes; the workflow supplies the version heading.

The PR description is the source of truth for this release's notes. To revise them, edit that section again rather
than editing the generated README entry directly. The workflow also runs when commits are pushed or the PR is
reopened, and does not create another commit when the entry already matches.

The **Release Notes** check fails until meaningful notes are supplied. It also fails for missing or malformed markers,
a missing README, a manifest version that does not match the release branch, or a failed synchronization. The initial
release PR is expected to fail this check while its notes are empty.

Review the resulting README diff and wait for checks on the latest automation commit before approving. Editing the
notes creates a new commit and may dismiss previous approvals, depending on branch protection settings.

## Retrying a Release

If publication or tagging fails, rerun the failed jobs on the original **Publish Component Release** run after
correcting credentials or registry access. The workflow checks crates.io to skip an already published version, and
accepts an existing tag only when it points to the same merged commit. Do not move release tags or bump the version
just to retry a failed tag push.
If source changes are necessary, prepare a new release PR.
