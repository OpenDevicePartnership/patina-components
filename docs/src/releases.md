# Releasing a Component

Crate versions and changelogs are maintained manually in pull requests. CI checks for version changes and release
notes; merging a version update into `main` publishes the crate using cargo-release.

## Independent Crates

Components are independently versioned and published to crates.io. Each crate must declare an explicit
`[package].version` in its manifest rather than inheriting a workspace version. Each crate also declares its own
dependencies and dependency versions; do not use `[workspace.dependencies]`.

Component crates in this repository must not depend on one another, including through their published crates.io
versions. This prohibits cross-component dependencies regardless of whether they use a registry, Git, or a workspace
path; it is not just a restriction on local path dependencies. Dependencies on crates outside this repository are
allowed.

Put shared service API definitions in a common location, such as the
[Patina SDK](https://github.com/OpenDevicePartnership/patina/tree/main/sdk), so service providers and consumers can
depend on the API without depending on one another's component crates. Keep service implementations in their
respective component crates.

Crates with `publish = false`, including the placeholder, cannot be released.

## Stabilization Plan

Each pre-1.0 crate must document its requirements for reaching an initial `1.0.0` release in its README, or link from
its README to that documentation. Describe the remaining stabilization work, such as planned API changes, platform
validation, or testing, and include an anticipated timeline or milestones when known.

Keep this information current as the crate evolves so users can understand its path to stability, rather than leaving
it on `0.x.y` indefinitely. This is a documentation expectation, not an additional approval gate for `0.x.y` releases.

## Maintaining a Changelog

Each publishable crate must have its own `CHANGELOG.md`. Its README must link to it, for example
`[Changelog](CHANGELOG.md)`. Update the changelog manually in the same PR that changes the crate, recording user-visible
changes under `## Since Last Release`. Include breaking changes and migration steps when applicable.

When preparing a release, move the pending notes into a `## <version>` section matching the new manifest version.
Leave a `## Since Last Release` section for future changes, and keep previous version entries newest first:

```markdown
# Changelog

## Since Last Release

## 0.2.0

- Added support for configuring the component's timeout.
- Fixed initialization when optional configuration is absent.

## 0.1.0

- Initial release.
```

Automation does not edit the changelog or README. CI requires exactly one `## Since Last Release` section and exactly
one nonempty entry for the version being published. Changelog-only changes do not trigger publication. Keeping notes
current for ordinary code changes is a contributor and reviewer responsibility, not an additional CI gate.

## Preparing and Publishing a Release

1. Manually update the crate's version in its `Cargo.toml` and prepare its matching changelog entry in the same PR.
   At most one publishable crate may have a version change per PR.
2. Wait for the **Crate Release** check and normal CI checks, then review and approve the PR.
3. Merge the PR into `main`. **Publish Component Release** revalidates the changes, publishes the crate at the exact
   merged commit, and creates a `<crate-name>-v<version>` tag.

Crates past the `0.0.0` placeholder must advance by exactly one patch, minor, or major increment relative to the
manifest on `main`.
Minor bumps reset the patch to zero; major bumps reset both the minor and patch to zero. For example, from `13.0.1`:

* `13.0.2`, `13.1.0`, and `14.0.0` are valid.
* `13.1.1`, `13.0.3`, skipped minor or major versions, and version decreases are rejected.

Only stable `major.minor.patch` versions are supported. Version validation uses the manifests, not the latest version
in crates.io.

A `0.0.0` version can be used to add a crate without publishing it. Adding a publishable crate at any other stable
version publishes it when the PR merges, provided the changelog contains the matching release notes.

The first release from `0.0.0` may use any nonzero stable version. Use `0.1.0`, for example, for a crate that has never
been published. For a crate previously published from another repository, choose a version newer than the latest version
on crates.io and account for any breaking changes since that release. There is still a limit of one-release-per-PR and
the changelog check still applies. After the first release, normal one-step version increments can be used.

The publishing workflow runs on pushes to `main`, comparing the exact before-and-after commits. This supports merge,
squash, and rebase merges. Require pull requests and the **Crate Release** check in branch protection so version updates
are reviewed before publication; a direct version-changing push to `main` would also trigger publishing.

## Retrying a Release

If publication or tagging fails, rerun the failed jobs on the original **Publish Component Release** run after
correcting credentials or registry access. The workflow checks crates.io to skip an already published version, and
accepts an existing tag only when it points to the same merged commit. Do not move release tags or bump the version
just to retry a failed tag push.

If source changes are necessary, prepare a new version-bump PR.

## GitHub Releases

This repository does not publish GitHub Releases or maintain release drafts. Crates are published independently to
crates.io, release notes live in each crate's `CHANGELOG.md`, and Git tags identify released versions.
