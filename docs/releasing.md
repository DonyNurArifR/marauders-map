# Releasing

A release is made by `.github/workflows/release.yml`. Pushing a tag `v<version>`
runs these steps in order, and a failure stops everything after it:

1. Check that the tag, `Cargo.toml`, `Cargo.lock` and `CHANGELOG.md` agree on the
   version, and that the tagged commit is on `main`.
2. Build the wheels and the source distribution, and dry-run the crate package.
3. Upload to TestPyPI.
4. Download from TestPyPI on Linux x86_64, Linux aarch64, Linux musl and Windows,
   compare with the build, install and smoke-test.
5. Publish `marauders-core` to crates.io.
6. Publish `marauders-map` to PyPI.

macOS has no CI runners and no wheels. Check a source install on a Mac by hand.

## One-time setup (repository owner)

### GitHub

- Create an environment named `pypi` (Settings, Environments). Add required
  reviewers, so that each publishing job waits for approval. Limit its deployment
  branches and tags to the branch `main` (for dry runs) and the tags `v*`.
- Add a tag ruleset for `v*`, so that only the owner can create, move or delete
  release tags.

### PyPI and TestPyPI

On <https://pypi.org> and again on <https://test.pypi.org> (separate accounts),
add a trusted publisher. While the project does not exist yet, this is a
"pending publisher" under your account's publishing settings.

| Field | Value |
|---|---|
| Project name | `marauders-map` |
| Owner | `DonyNurArifR` |
| Repository | `marauders-map` |
| Workflow | `release.yml` |
| Environment | `pypi` |

No PyPI token is needed. A pending publisher does not reserve the name.

### crates.io

The first publish of a crate needs an API token, because crates.io trusted
publishing can only be set up for a crate that exists.

1. Create a token with the `publish-new` and `publish-update` scopes, limited to
   `marauders-core`, with a short expiry.
2. Store it as the secret `CARGO_REGISTRY_TOKEN` of the `pypi` environment.

After the first release, either keep a `publish-update` token there, or move to
crates.io trusted publishing and change the `crates-io` job to use it.

## Before the first tag

- Add the MIT licence text as `LICENSE-MIT`, with the copyright holder. The
  package metadata says `MIT OR Apache-2.0`, and only the Apache text is in the
  repository. Copy it to `crates/marauders-core/` too, and list it in
  `license-files` in `pyproject.toml`.
- Check that `marauders-map` (PyPI and TestPyPI) and `marauders-core` (crates.io)
  are still free.
- Update the status and install text in `README.md`. It becomes the PyPI project
  page, and it currently says the package is not on PyPI.

## Dry run

Run the "Release" workflow by hand from `main` (Actions, Release, Run workflow, or
`gh workflow run release.yml`). It builds `<version>.dev<run number>`, uploads it
to TestPyPI and tests it from there. It never publishes to crates.io or PyPI.
Do one before the first tag.

## Release

1. Set the version in `Cargo.toml`, both `[workspace.package]` and the
   `marauders-core` dependency, and run `cargo check` to update `Cargo.lock`.
2. In `CHANGELOG.md`, set the date of the entry for that version.
3. Run `python scripts/release_version.py check`, then merge to `main` with CI green.
4. Tag that commit and push the tag:

   ```sh
   git switch main && git pull
   git tag -a v0.1.0 -m "v0.1.0"
   git push origin v0.1.0
   ```

5. Approve the publishing jobs. Record the published URLs and file hashes.

## When a run fails

- Use "Re-run failed jobs". It reuses the files already built. "Re-run all jobs"
  builds new files, which will not match what TestPyPI already holds.
- A version that reached crates.io or PyPI cannot be replaced. Fix the problem
  and release a new version.
