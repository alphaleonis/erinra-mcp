---
name: release
description: Cut an Erinra release end to end. Stamp the changelog and the version, push to main, wait for green CI, confirm with the maintainer, start the Release workflow, check the GitHub release, then publish to crates.io after a second confirmation.
argument-hint: "[version, such as v0.4.0 or v0.4.0-rc.1]"
disable-model-invocation: true
---

You are cutting an Erinra release. `RELEASING.md` describes the process; `.github/workflows/release.yml` and `.github/workflows/publish-crate.yml` carry it out. Follow the steps below in order.

The version to release: `$ARGUMENTS`. If it is empty, propose one in step 1. Below, `<version>` has its `v` and `<number>` is the same version without it, such as `v0.4.0` and `0.4.0`.

## Hard rules

- **Starting a workflow publishes.** Neither workflow has a draft or an approval gate. `release.yml` tags the commit and publishes the GitHub release. `publish-crate.yml` publishes to crates.io, which never accepts a version twice: a published version can only be yanked. Start each one only after the maintainer said go for that one, in steps 6 and 9.
- **Release only a commit on `main` whose CI passed.** `release.yml` does not check CI, so you must.
- **Nothing irreversible without asking.** Never delete or move a tag, delete or edit a published release, yank a crate version, force-push, or re-run a failed release without the maintainer's go-ahead.
- **No nib IDs in public text.** The nib store is private. `CHANGELOG.md`, the release notes and the release commit hold no `erin-xxxx` reference.
- **Halt on any error.** When a `git`, `gh`, `cargo`, `mise` or workflow step fails, stop and report the cause. Don't retry blindly or work around a refusal.

## 1. Version

Use the argument if it is `vX.Y.Z` or `vX.Y.Z-<suffix>`, such as `v0.4.0-rc.1`. Otherwise read the latest tag (`git tag --sort=-v:refname | head -1`), the `## Unreleased` section of `CHANGELOG.md` and the commits since that tag, propose the next version, and confirm it with the maintainer. Below 1.0, a breaking change raises the minor version. A version with a `-` is a pre-release.

Check that the version is free. All three commands print nothing:

```sh
git ls-remote --tags origin "refs/tags/<version>"
gh release view <version> 2>/dev/null
curl -s https://index.crates.io/er/in/erinra | jq -r .vers | grep -Fx "<number>"
```

List the open bugs (`nibs list -t bug`). If there are any, ask the maintainer whether to release anyway.

## 2. Sync

```sh
git fetch origin && git -C .nibs pull
git status --short
git log --oneline origin/main..main
```

Be on `main` with a clean tree, and not behind `origin/main`. When local `main` holds commits that `origin/main` lacks, list them and confirm with the maintainer that they belong in this release. If the tree is dirty or `main` is behind, stop and ask: don't stash, rebase or merge on your own.

## 3. Documentation

Run `/decaf-quality:coherence-audit` over what a release publishes: `README.md` (it is also the crate's readme on crates.io), `RELEASING.md`, and what the server tells every client, the instructions in `src/mcp/mod.rs` and the tool descriptions in `src/mcp/handlers.rs`. Fix what it finds, or record with the maintainer why a finding ships as it is.

## 4. Changelog (stable releases only)

A pre-release needs no changelog section: the workflow publishes "Pre-release build from <commit>." as its notes. Skip to step 5.

For a stable release, move the entries under `## Unreleased` into a new section `## <version> - <YYYY-MM-DD>` below it, and leave `## Unreleased` empty above. Then read the commits since the last tag (`git log --oneline <last tag>..main`), and add an entry for each user-facing change that no entry covers. Read every entry as a user would:

- Each entry says what changed for someone who uses Erinra, not how the code changed.
- `### Fixed`, `### Added` and `### Changed` group the entries. A fix to a feature that is new in this release is no fix: fold it into the feature's entry.
- American English, and no nib IDs: `grep -nE 'erin-[a-z0-9]{4}\b' CHANGELOG.md` prints nothing.

The workflow finds the section with `grep "^## <version>"` and takes everything up to the next `## ` heading, so no other heading may start with the version (a `## <version>-rc.1` section would). Check that, then print the notes the workflow will publish:

```sh
grep -c "^## <version>" CHANGELOG.md          # 1
awk '/^## <version>/{f=1;next} /^## /{if(f)exit} f' CHANGELOG.md
```

## 5. Version bump, licenses, push and CI

Set `version` under `[package]` in `Cargo.toml` to `<number>`, then update the lock file. The diff of both files holds the version and nothing else:

```sh
cargo update --workspace --offline
git diff --text -- Cargo.toml Cargo.lock
```

Regenerate the third-party licenses. The crate ships the committed `THIRD_PARTY_LICENSES.txt`, so a stale file reaches everyone who installs from crates.io. It needs `cargo-about` and a command named `python`. When either is missing, stop and ask the maintainer how to provide it.

```sh
mise run licenses
git diff --stat -- THIRD_PARTY_LICENSES.txt
```

Then run `mise run check` and `cargo test`, commit what steps 3 to 5 changed in one commit, such as `Release v0.4.0`, and `git push origin main`.

Find the CI run of the pushed commit. The run appears a few seconds after the push, so retry the lookup a few times:

```sh
SHA=$(git rev-parse HEAD)
gh run list --workflow ci.yml --commit "$SHA" --json databaseId,status,conclusion
```

CI runs on Linux, macOS and Windows and takes about 15 minutes. Wait for it with `gh run watch <id> --exit-status` in a background Bash call, so the harness tells you when it ends. Then read the result itself:

```sh
gh run view <id> --json status,conclusion,jobs --jq '{status, conclusion, jobs: [.jobs[] | {name, conclusion}]}'
```

Anything but `success` stops the release. Report the failed jobs with `gh run view <id> --log-failed | tail -60`.

## 6. Confirm, then start the release

Show the maintainer, and ask them to confirm:

- the version, and whether it is a pre-release;
- the commit (`git rev-parse --short HEAD`) and its CI run's URL;
- for a stable release, the notes that step 4 printed;
- that the run publishes the GitHub release as soon as its builds pass.

Start the run only after they say go. First check that `origin/main` is still the commit CI passed on, because the workflow releases the tip of `main`:

```sh
git fetch -q origin && git rev-parse HEAD origin/main          # the same commit twice
gh workflow run release.yml --ref main -f version=<version>
gh run list --workflow release.yml --limit 1 --json databaseId,status,url,createdAt
```

## 7. Wait for the run to end

Wait with `gh run watch <id> --exit-status` in a background Bash call, and read the result with `gh run view <id>` as in step 5. The run repeats the whole CI pipeline on each platform.

When it fails, report the failed step and its log, then check what it left behind, and ask the maintainer before you change anything:

```sh
git ls-remote --tags origin "refs/tags/<version>"
gh release view <version> --json isDraft,assets
```

The workflow's `cleanup` job deletes the tag and the release that the run created. It does not run when the run is canceled, and a new run refuses a version whose tag exists.

## 8. Check the GitHub release

Run each check and report the result. Stop at the first wrong one and report it.

```sh
git fetch --tags && git rev-parse "<version>^{commit}"
gh release view <version> --json isDraft,isPrerelease,body,assets \
  --jq '{isDraft, isPrerelease, assets: [.assets[].name] | sort, body}'
```

- The tag names the commit from step 6.
- The release is no draft, and `isPrerelease` matches the version's suffix.
- Its assets are `erinra-<version>-aarch64-apple-darwin.tar.gz`, `erinra-<version>-x86_64-pc-windows-msvc.zip` and `erinra-<version>-x86_64-unknown-linux-gnu.tar.gz`.
- A stable release's body equals the notes step 4 printed.

Download the Linux archive into a new directory in the scratchpad and run the program. It prints `erinra <number>`:

```sh
gh release download <version> -p '*linux*' -D <dir> && tar xzf <dir>/*.tar.gz -C <dir>
<dir>/erinra --version
```

## 9. Confirm, then publish to crates.io

Ask the maintainer whether to publish this version to crates.io. Tell them the result of step 8, and that a published version can never be replaced. For a pre-release, ask whether it belongs on crates.io at all. Only after they say go:

```sh
gh workflow run publish-crate.yml --ref main -f version=<version>
gh run list --workflow publish-crate.yml --limit 1 --json databaseId,status,url,createdAt
```

Wait for the run as in step 7. Then check that the index lists the version. Allow it a few minutes:

```sh
curl -s https://index.crates.io/er/in/erinra | jq -r .vers | grep -Fx "<number>"
```

Last, install the published crate into a new directory in the scratchpad, in a background Bash call and from a working directory outside the repository. The workflow publishes with `--no-verify`, so this is the only check that the crate builds:

```sh
cargo install erinra --version <number> --locked --root <dir>
<dir>/bin/erinra --version
```

## 10. Report

Report the URLs of the release and of the crate (`https://crates.io/crates/erinra/<number>`), and the result of each check in steps 8 and 9. Say what nobody checked: the macOS and Windows binaries were built and tested in CI, but not started.

When the notes need a correction after the release, fix the section in `CHANGELOG.md` first, then ask the maintainer before you change the published notes with `gh release edit <version> --notes-file <file>`.
