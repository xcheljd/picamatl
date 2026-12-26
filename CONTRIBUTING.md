# Contributing

## Build

Rust 1.88 or later, a C compiler, and NASM (mozjpeg compiles libjpeg-turbo).

```sh
cargo build --release
```

## Check a change

These are what CI runs, on the latest stable Rust:

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features fuzzing -- -D warnings
cargo fmt --check
cargo +1.88.0 build                       # the oldest supported version
cargo check --manifest-path fuzz/Cargo.toml --bins
cargo deny check                          # advisories and licenses
```

The rendering tests need `pdftoppm` (poppler-utils) and `gs` (Ghostscript).
Without them those tests skip on your machine and fail in CI.

Some tests are `#[ignore]`d because they need the benchmark corpus, which is
not in the repository. `scripts/fetch-corpus.sh` and
[docs/CORPUS.md](docs/CORPUS.md) say how to get it; then run
`cargo test --release -- --ignored <name>`.

## What a change must keep true

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) lists the invariants and the
order of the passes. In short:

- The output is never larger than the input, and a second run changes
  nothing.
- Default options never change how a page looks, beyond resampling images
  that are over-resolved for the size they are drawn at.
- Any doubt leaves the object, or the whole file, as it was.
- Input is untrusted. A panic is caught, but running out of memory or never
  finishing is not: bound both.
- Dependencies carry permissive licenses only (`deny.toml`).

A fix comes with a test that fails without it. A PDF that comes out wrong
makes a good fixture: see `tests/hard_cases.rs`. A size claim comes with the
command that measured it.

To report a vulnerability, follow [SECURITY.md](SECURITY.md) instead of
opening an issue.
