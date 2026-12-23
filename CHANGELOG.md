# Changelog

One version for the three crates (`RELEASING.md`).

## 0.1.0

The first release. An alpha: the API can still break.

- **`libpandoc-sys`**: the raw C ABI of
  [libpandoc](https://github.com/ickc/libpandoc) v0.1.0; finds an installed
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
