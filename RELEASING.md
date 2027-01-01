# Releasing libpandoc-rs

`libpandoc-sys`, `libpandoc` and `pandocrs` go to crates.io under one version,
SemVer. It is written twice in `Cargo.toml`: `workspace.package`, and
`workspace.dependencies` for the two crates others here require;
`scripts/version.sh` prints it and fails if they disagree.

The GitHub release is source only. A `pandocrs` built by CI is linked to the
libpandoc of the machine that built it, so it does not run elsewhere;
`cargo install pandocrs` fetches the library itself.

## panir and pandadown come first

Both are taken by commit, with a `version` beside it: here the commit is
built, a published crate uses that version from crates.io. So before a release,
crates.io must have both versions, made from those commits (or from ones this
repository's CI passes with: move `rev` and `version` together).

## One-time setup (needs a crates.io account)

crates.io's trusted publishing needs the crate to exist, so the first release
of each is published by hand, with a token from crates.io and an installed
libpandoc (`LIBPANDOC_PREFIX`):

```sh
bash scripts/package.sh --require-registry
cargo publish --workspace
```

Then, in each of the three crates' settings, "Trusted Publishing": repository
`ickc/libpandoc-rs`, workflow `release.yml`, environment `crates`. In the
GitHub repository's settings, create the environment `crates` (optionally with
required reviewers, to approve each release).

## Each release

1. Set the version in `Cargo.toml`, run `cargo metadata > /dev/null` to bring
   `Cargo.lock` up to date, run `scripts/notices` (after any change of
   `Cargo.lock`; CI checks it), write its entry in `CHANGELOG.md`, commit, push;
   wait for CI.
2. A rehearsal: run the "Release" workflow by hand (`gh workflow run
   release.yml`). It runs all of CI and builds each crate from its package;
   nothing is published.
3. `git tag v0.1.0 && git push origin v0.1.0`. The workflow checks that the tag
   is the crates' version, runs CI, builds the packages against crates.io's
   panir and pandadown, publishes the crates (one already there is left), and
   makes the GitHub release with the CHANGELOG's entry.
