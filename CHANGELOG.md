# Changelog

One version for the three crates (`RELEASING.md`).

## 0.1.0

The first release. An alpha: the API can still break.

- **`libpandoc-sys`**: the raw C ABI of
  [libpandoc](https://github.com/ickc/libpandoc) v0.1.1; finds an installed
  library, or (feature `download`) fetches the release's, each file checked
  against a pinned SHA-256.
- **`libpandoc`**: pandoc in process: conversions, documents as
  [panir](https://github.com/ickc/panir) values, filters in Rust, the include
  step, time limits and cancelling,
  [pandadown](https://github.com/ickc/pandadown) as a second engine (`pfm`);
  with the feature `wasm`, wasm filters and conversions in a directory
  sandbox.
- **`pandocrs`**: the pandoc command in process, running filters itself,
  compiled in or as `.wasm`.
- libpandoc.wasm is found, without `LIBPANDOC_WASM`, where it is installed
  with the program: `share/libpandoc/` beside its `bin` (as a conda or pixi
  environment has it), before the path built in.
- `RUST-NOTICES.txt` and `pandadown-THIRD-PARTY-NOTICES.md`: the notices of
  what the programs link.
