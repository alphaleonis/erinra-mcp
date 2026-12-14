# Releasing

Releases are built by a GitHub Actions workflow and published as GitHub Releases. A second workflow publishes the crate to crates.io.

In Claude Code, `/release v0.4.0` walks through all of the steps below. It asks before it publishes anything.

## Prerequisites

- Push access to the repository
- A changelog entry for the version being released (stable releases only)
- For license generation, `cargo-about` (`cargo install cargo-about --features cli`) and Python 3

## Steps

### 1. Prepare the release commit

Move items from `## Unreleased` into a new version section in `CHANGELOG.md` (stable releases only):

```markdown
## v0.1.0 - 2026-01-31

### Added
- ...
```

Set the new version in `Cargo.toml`, without the `v`, and update the lock file and the license notices:

```bash
cargo update --workspace --offline
mise run licenses
```

Commit all of this to the main branch, push, and wait until CI passes. The release workflow does not check the CI result.

### 2. Trigger the release workflow

Go to **Actions > Release > Run workflow** on GitHub and enter the version. Accepted formats:

- `v0.1.0` — stable release (requires changelog entry)
- `v0.1.0-alpha.1`, `v0.1.0-rc.1` — pre-release (changelog not required)

The workflow will:

1. Validate the version format
2. Verify that the tag does not exist yet, and that `Cargo.toml` has the same version
3. Verify a matching changelog entry exists (stable releases only)
4. Create and push a git tag
5. Run the full CI pipeline (`mise run ci`) on Linux, macOS, and Windows:
   - Install npm dependencies (`npm ci`)
   - Lint and type-check (cargo fmt, clippy, svelte-check)
   - Run tests (cargo test, vitest)
   - Build the frontend SPA
   - Regenerate third-party license notices
   - Build the release binary
6. Package binaries into platform-specific archives
7. Extract release notes from the changelog (or generate a placeholder for pre-releases)
8. Create a GitHub Release with the archives attached. It is public at once, not a draft.

If a step fails after the tag was created, the workflow deletes the tag and the release again. A canceled run leaves them, and a new run refuses a version whose tag exists.

### 3. Review

Check the [Releases page](https://github.com/alphaleonis/erinra-mcp/releases) to verify the release was created correctly.

### 4. Publish to crates.io

Go to **Actions > Publish to crates.io > Run workflow** and enter the same version. The workflow publishes the crate from the release's tag. crates.io never accepts a version twice, so check the GitHub release first.

The workflow does not build the crate, so check afterwards that it installs: `cargo install erinra --version 0.1.0 --locked`.

## What's in the archives

Each release archive contains a single `erinra` binary (or `erinra.exe` on Windows). Third-party license notices are embedded in the binary and accessible via `erinra licenses`.

## Platforms

| Archive | Target |
|---------|--------|
| `erinra-vX.Y.Z-x86_64-unknown-linux-gnu.tar.gz` | Linux x86_64 |
| `erinra-vX.Y.Z-aarch64-apple-darwin.tar.gz` | macOS Apple Silicon |
| `erinra-vX.Y.Z-x86_64-pc-windows-msvc.zip` | Windows x86_64 |

## Local testing

To test the release build locally:

```bash
# Full CI pipeline (install, check, test, build release)
mise run ci

# Or just the release build (skip checks/tests)
mise run build:release

# Regenerate license file after dependency changes
mise run licenses
```
