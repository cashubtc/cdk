# Unreleased changes

Add a Markdown file here with the code that changes what people can do or
what they need to know when upgrading. This includes public Rust and FFI APIs,
CLI behavior, mint configuration, data migrations and user-visible bug fixes.
Skip tests, CI, documentation, tooling, refactors and dependency updates that
have no user-visible effect. Leave `CHANGELOG.md` for release preparation.

## Write a fragment

Pick a unique, descriptive lowercase filename such as `wallet-restore.md`.
Use letters and numbers separated by single hyphens. Start with a category,
leave a blank line, then write one or more bullets describing the impact.

```markdown
Fixed

- cdk: Wallet restore now reports how many proofs it recovered.
```

Use one file per category. Choose `Added` for new features, `Changed` for
behavior changes, `Deprecated` for planned removals, `Removed` for removals,
`Fixed` for bug fixes and `Security` for security fixes. Follow [SECURITY.md](../SECURITY.md)
and keep security notes high-level until coordinated disclosure.

Start each bullet with the affected crate or slash-separated crates. Indent
continuation lines by two spaces. Mark breaking changes and include any
required upgrade steps in the fragment. Leave `docs/migrations/` for release
preparation, even for breaking changes.

```markdown
Changed

- cdk/cdk-ffi: **BREAKING** - Rename `restore_all` to `restore`.
  Update callers to use the new method name.
```

Run `just changelog-check` to validate the files and `just changelog-preview`
to print the combined Unreleased section. CI checks formatting. Authors and
reviewers decide whether a change needs a fragment.

## Prepare a release

Before tagging, review the preview in a clean workspace. If users need to
take action, manually consolidate the upgrade steps into the release's
`docs/migrations/vX.Y.md` guide. The release command does not generate it.

Run
`just changelog-release 0.19.0` with the intended version. This merges entries
in filename order within each category, retains existing Unreleased notes,
adds the release link and UTC date, resets Unreleased and deletes the collected
files. Review the diff and commit the changelog and deletions together.
This command does not change package versions, tag or publish anything.
