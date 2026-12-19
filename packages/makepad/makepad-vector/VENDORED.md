# makepad-vector — import notes

Based on `makepad-vector-1.0.0.crate`, SHA-256
`cdc7f49b4be2f20c94c3bddaca1bdad02ca2b18687d0b3cb5f574b8a52aae3ee`.
Passession maintains this crate directly. See `../UPSTREAM.json` for the original
revision and `LICENSE` for Makepad’s MIT license (manifest: MIT OR Apache-2.0).

## SVG glyphs and ttf-parser

The framework uses `resvg` 0.45.1 without default features to parse SVG glyphs
and the standard `ttf-parser` 0.25 shared with makepad-draw. These replace
`resvg` 0.42 and `makepad-ttf-parser` 0.21.1. The GUI independently uses
`resvg` 0.47.

## Source changes

- `src/ttf_parser/mod.rs` drops `use makepad_ttf_parser as ttf_parser;`, so its
  `ttf_parser::` paths and the reexported `Face`, `FaceParsingError` and
  `GlyphId` name the standard crate.
- `src/path/path.rs` and `src/path/line_path.rs` (`Commands<'_>`) and
  `src/trapezoidator/mod.rs` (`Trapezoidate<'_>`) spell elided return
  lifetimes, as Rust's `mismatched_lifetime_syntaxes` lint asks; behavior is
  unchanged.
- `src/ttf_parser/tests/test.rs` is removed. No module declares it, so it was
  never compiled, and it named the removed fork.

All other source files match the published archive.
