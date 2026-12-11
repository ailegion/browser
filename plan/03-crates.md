# Crates

Every crate here passes the rule in `00-README.md`: standalone, pure Rust,
fast. Adding a crate means adding a row here with the reason (D14). Removing
one means recording why in `01-decisions.md` if it changes a decision.

All versions below are what `Cargo.lock` resolved on 2026-09-26 in Phase 0
with cargo 1.93. The lockfile is committed; these numbers are documentation.
Re-resolve the whole set at the start of every phase and update this table.

LICENCE RULE (owner, 2026-12-10): a dependency may only have a
do-whatever-you-want licence: MIT, Apache-2.0, BSD, ISC, Zlib, Unlicense,
CC0. No MPL, LGPL, GPL, AGPL, no source-available or commercial licence.
Crates in the workspace before that date meet it and are not checked again;
a crate is checked when it is about to be added.

Media decoders chosen on 2026-12-10, to be added block by block (the
record is "ROAD TO YOUTUBE, third part" in `04-roadmap.md`): `rust_h264`
(MIT/Apache), `rusty_vp9` (Apache-2.0), `rusty_aac` (Apache-2.0),
`opus-pure` (BSD-3-Clause). Each has no dependencies and no build script.
They contain `unsafe` for SIMD, which the owner accepted for decoders.

In the workspace since 2026-12-11 (blocks 2 and 3 of that record), used by
`crates/media` only:

| Crate | Version | Role | Notes |
|-------|---------|------|-------|
| `rust_h264` | 0.6.1 | H.264 decoding | MIT/Apache. No dependencies. `OrderedDecoder` gives frames in display order |
| `rusty_aac` | 2.3.0 | AAC decoding (LC, HE) | Apache-2.0. No dependencies |
| `cpal` | 0.18.2 | Audio output | Apache-2.0. PROPOSED by the AI and built on that proposal; the owner has not confirmed it in so many words. Windows: WASAPI through the `windows` crate, cargo alone. Linux: needs the ALSA development package (the owner accepted a system development package on Linux). macOS: CoreAudio bindings, not built here. Its dependencies' licences were read from cargo metadata on 2026-12-10: all MIT/Apache/BSD/ISC/Zlib class. Not built or run on Linux or macOS |

`rusty_vp9` and `opus-pure` are not in the workspace yet.

## Approved

### Window and GPU

| Crate | Version | Role | Notes |
|-------|---------|------|-------|
| `winit` | 0.30.13 | Window, input, scale factor | 0.31 is in beta; move at a phase boundary |
| `wgpu` | 29.0.4 | GPU abstraction | Pinned to vello's version. wgpu 30 exists; do not bump ahead of vello. DX12 via `windows`, Vulkan via `ash`, Metal via `objc2-metal`; shaders via `naga` |
| `vello` | 0.10.0 | 2D renderer for pages and chrome | Re-exports `wgpu`, `peniko`, `kurbo`; use those re-exports |
| `peniko` | 0.6.1 | Brushes, colors, images | via vello |
| `kurbo` | 0.13.1 | Geometry | via vello |
| `pollster` | 0.4.0 | Block on wgpu futures during startup | |
| `vello_cpu` / `vello_hybrid` | not added | Fallback without compute shaders | Phase 5 |

### Text and fonts

| Crate | Version | Role | Notes |
|-------|---------|------|-------|
| `parley` | 0.11.1 | Line breaking, shaping, bidi | **Patched** (2026-10-12, owner's choice, for the inline box model of roadmap 4a block 3): `vendor/parley/` is 0.11.1 as published plus two additions the line breaker needs and has no API for. (1) `InlineBoxKind::AttachedToNext`/`AttachedToPrevious`: in-flow boxes glued to the content next to them, the start and end edges of a CSS inline element: they create no break opportunity, the opportunity found at the next cluster is recorded before an `AttachedToNext` box (so a start edge moves to the next line with its word), an `AttachedToPrevious` box that does not fit takes the previous opportunity like a cluster (so an end edge moves with its word) and stays on the line after a hanging space, and `finish_line` measures trailing white space looking through them (`src/layout/line_break.rs`, `inline_box.rs`, `data.rs`, `line.rs`). (2) `ClonedDecoration` (`RangedBuilder::push_cloned_decoration`): widths reserved at the start and end of every line that begins or ends strictly inside a text stretch, for `box-decoration-break: clone`; `Line::cloned_start` reports the start reserve. (3) (2026-10-18, "Working sites first" line 6) A web face's `size-adjust` and metric overrides (`QueryFont::face_metrics`, from the vendored fontique): shaping and the run's size use the style's size times `size-adjust`, `push_run` sets ascent/descent/line gap from the overrides (fractions of that size), and a numeric `line-height` stays relative to the style's own size (`src/shape/mod.rs`, `src/layout/data.rs`). Fix to (1), 2026-10-18: a box that does not fit after attached boxes that begin the line, and an `AttachedToPrevious` box whose break opportunity is the line's start (or the one it broke back to before), overflow instead of breaking back: breaking there started the same line again forever (Wikipedia's header dropdowns at min-content width; memory without bound). **Fourth addition** (2026-10-18, `text-indent`): `IndentOptions::continuation` (`src/layout/mod.rs`, read in `line_break.rs` `resolve_indent`): the layout's first line continues a paragraph begun in an earlier layout (the engine lays out a block's text one forced-break paragraph per layout), so it is not a line the indent is scoped to; default `false`, upstream behaviour. **Fifth addition** (2026-11-07, "Working sites first" 6h, `word-spacing`): `LayoutData::finish` (`src/layout/data.rs`) adds the word spacing to every word-separator character of CSS Text 3 §7.1 (`is_word_separator`: U+0020, U+00A0, U+1361, U+10100, U+10101, U+1039F, U+1091F; upstream only the first two) and not to one whose cluster has no advance (§7.1: a zero-advance separator gets no spacing). `[patch.crates-io]` in the workspace `Cargo.toml` points at it; re-apply the five additions when the Linebender group is bumped, or drop them if parley gains the equivalent |
| `fontique` | 0.11.1 | System font enumeration and fallback | Direct dep to set `fontconfig-dlopen` (see "OS bindings on Linux") and to register web fonts. **Patched** (2026-10-18, owner's go, "Working sites first" line 6): `vendor/fontique/` is 0.11.1 as published plus (1) `FontInfoOverride::face` / `FaceDescriptors` / `FaceStyle`: a font registered with its `@font-face` descriptors (weight, width, style ranges; `None` is `auto`) is matched within its family by those ranges (CSS Fonts 4 §5.2, `matching.rs` `match_faces`, the same steps as `browser_style::fontface::best_face`), its `wght`/`wdth`/`slnt`/`ital` variations are the requested values clamped to the ranges and the font's axes, and faux bold (a 600+ text in a face whose weights stop below 600) and faux slant (a slanted text in an upright face) apply only where the descriptors say the face lacks it (`font.rs` `face_synthesis`; `Synthesis` holds four variations); fonts without descriptors are untouched; (2) `Collection::declare_family`: a family name registered with no fonts, which hides an installed family of that name (an `@font-face` family does from the moment it is declared) and matches nothing, so text falls through to the next family; (3) `unicode-range`: `FaceDescriptors::unicode_range` and `order` (the rule's position); the query offers every face of the matched face's composite (faces equal in descriptors), the latest rule first and no other face of the family (`collection/query.rs`), and a web face's `Charmap` maps nothing outside its range (`charmap.rs` `limited_to`), so parley's per-character fallback takes the right part; ties between equal faces go to the latest rule; (4) `size-adjust` and `ascent-`/`descent-`/`line-gap-override` (`FaceDescriptors`, `FaceMetrics`, `QueryFont::face_metrics`), which the vendored parley applies; (5) `FontInfoOverride::index`: register one font of a collection file (a `local()` face). `[patch.crates-io]` points at it; re-apply when the Linebender group is bumped |
| `wuff` | 0.2.9 | WOFF 1.0 and WOFF2 decoding | Direct dep of `layout` since 2026-10-18 ("Working sites first" line 6): web fonts arrive as WOFF/WOFF2 and are decoded to the sfnt that fontique registers. Pure Rust, no `unsafe` in its source (it does not declare `forbid`). Brings `brotli-decompressor` 5.0.3 (WOFF2) beside the 6.0.1 the HTTP stack uses (see "Duplicate versions present"), and `flate2` (WOFF1, already in the tree) |
| `icu_properties` | 2.3.0 | Unicode character properties | Direct dep of `dom` since 2026-10-11 (D14): bidi classes for HTML's directionality (`dir=auto`, `bdi`, `:dir()`) and for the layout's paragraph marks. Already in the tree under parley; same version, `compiled_data` only |
| `skrifa` | 0.44.0 | Font parsing, glyph outlines | Direct dep of `paint` since 2026-10-13 (glyph outlines as the clip path of `background-clip: text`) and of `layout` since 2026-10-11 (D14): a decorating box's font metrics place its decoration lines on any text under it, and glyph outlines give the ranges where an underline skips ink (`text-decoration-skip-ink`). Already in the tree under vello and parley; same version |
| `harfrust` | 0.12.0 | Shaping (pure-Rust HarfBuzz port) | via parley; parley 0.11 no longer uses `swash` |
| `parlance` | 0.1.0 | Font family list parsing (`FontFamily::Source` takes the CSS list text) | via parley |
| `read-fonts` | 0.41.0 | Font table parsing (Fontations) | Direct dep of `layout` since 2026-10-11 (D14) to read a font's GSUB feature list: `font-variant: small-caps` uses the `smcp` feature of the font each run was shaped with when it has one and is synthesized for that run otherwise. Already in the tree under `skrifa`; pinned to the same version so no second copy is compiled |

### Content

| Crate | Version | Role | Notes |
|-------|---------|------|-------|
| `html5ever` | 0.40.1 | HTML tokenizer and tree builder | We implement `TreeSink` |
| `xml5ever` | not added | XHTML, inline SVG | Phase 5; match html5ever's version |
| `cssparser` | 0.37.0 | CSS tokens and parser framework | Pinned to `0.37` because `selectors` 0.40 requires it. 0.38 exists; bump both together |
| `selectors` | 0.40.0 | Selector parsing, matching, specificity | |
| `taffy` | 0.14.0 | Block, flex, grid layout | Has `float`/`clear` support for block-level boxes; no tables. Line-box shortening around floats is ours to do (O12). **Patched** (2026-10-10, owner's choice): `vendor/taffy/` is 0.14.0 as published plus the one-token fix from taffy's main branch in `src/compute/block.rs` `generate_item_list` (children's percentage padding and border resolve against the container's width, not its size: vertical `5%` was 0 for an auto-height parent while the child's own pass used the width, so the child was sized and reported wrong). `[patch.crates-io]` in the workspace `Cargo.toml` points at it; remove both when a taffy release carries the fix. **Second addition** (2026-10-14, roadmap 4a (4s) block 2): `Style::scrollbar_gutter_start` / `CoreStyle::scrollbar_gutter_start()`, the mirrored scrollbar gutter at the inline-start edge for CSS `scrollbar-gutter: stable both-edges`, added to the content-box inset of block, flex, grid and leaf containers beside the end-side gutter (`src/style/mod.rs`, `src/compute/{block,flexbox,leaf}.rs`, `src/compute/grid/mod.rs`); the items' `scrollbar_size` used only by taffy's own `content_size` bookkeeping is unchanged, since the engine computes scrollable overflow from its fragments. **Third addition** (2026-10-18, "Working sites first" line 5): `src/tree/taffy_tree.rs` dispatches a `Display::Grid` node without children (and without a measure context) to `compute_grid_layout` instead of the leaf path, so an empty grid container has its explicit tracks (its height their sum, its used tracks for the CSSOM), as in browsers. **Fourth addition** (2026-10-18, "Working sites first" line 6f): taffy's `calc` feature is on, and `src/tree/taffy_tree.rs` `TaffyTree::resolve_calc_value` (upstream: always 0) calls a process-wide resolver set once through the new `taffy::tree::set_calc_resolver` (`crates/layout` `convert::install_calc_resolver`: the value is our interned `CalcHandle`'s token, resolved against the basis taffy passes). **Fifth addition** (2026-10-18, "Working sites first" 6e): `src/compute/block.rs` never collapses through a box that establishes its own formatting context (`can_be_collapsed_through` also needs `is_in_same_bfc`; upstream lets an empty table or flow-root collapse through), so an empty `display: table`/`flow-root` box with `clear` keeps its place below the floats and its container's height takes it in, as in browsers (the clearfix `::after { content: ""; display: table; clear: both }`). **Sixth addition** (2026-11-01, incremental layout B2, kept taffy trees): `src/tree/taffy_tree.rs` `compute_child_layout`: a final layout actually computed for a node with children clears the cached final layout of every ancestor (`Cache::clear_final_layout`, `src/tree/cache.rs`), since a block measured at another width lays its floats out in full and their children's layouts change while the ancestors' cached final layouts would keep them on a hit; ancestors laying out at the time store theirs again after (test `cached_final_layout_does_not_keep_layouts_a_measure_left`). **Seventh addition** (2026-11-01, same block): a float cache. A node laid out inside a block formatting context (`block_ctx`) while floats are involved (the context has some, or the node placed some the last time: `NodeData::float_dependent`) is answered only from `NodeData::float_cache`, never from the plain cache, since the plain key does not see the floats a cached block would neither avoid nor place: each entry holds the inputs, the context state the layout started from and the one it left (`compute/block.rs` `BlockContext::state`/`restore`, `BlockContextState`: offset, insets, the parent's flags, the whole `FloatContext`, which now derives `PartialEq`), and is reused only from an equal state, the state it left put back so its floats are placed again; one final layout entry, the latest, as the plain cache keeps; the first addition's walk drops the ancestors' final entries there too; `mark_dirty` clears it; results are stored in the plain cache as well, so `mark_dirty` keeps reaching the ancestors, and those plain entries go once floats are no longer involved (tests `a_cached_block_still_places_its_floats`, `kept_results_around_floats_equal_a_fresh_layout`; found on iana.org/protocols, whose `h1` lost the side navigation's float). Re-apply when taffy is bumped |
| `slotmap` | 1.1.1 | DOM node arena | |
| `boa_engine` | 0.22.0 | JavaScript | Interpreter, no JIT; accepted |
| `boa_gc` | 0.22.0 | GC traits for DOM wrappers | |
| `boa_runtime` | 0.22.0 | `console` and basics | Starting point for bindings |
| `image` | 0.25.10 | Image decoding | `default-features = false`, features `png`, `jpeg`, `gif`, `webp`. Decoders: `png` 0.18.1, `zune-jpeg` 0.5.15, `gif` 0.14.2, `image-webp` 0.2.4. Final: `zune-jpeg` kept for speed (O1 resolved 2026-10-16) |
| `usvg` | 0.48.1 | SVG parse to a tree we paint with vello | Added 2026-10-18 for "Working sites first" line 6b (SVG images; moved up from Phase 5 by the owner). Default features: `text` (through `fontdb`, which reads the installed fonts once, memory-mapped, on the first SVG with text), `system-fonts`, `memmap-fonts`. `resvg`'s raster path is not pulled. Brings `roxmltree`, `simplecss`, `svgtypes`, `tiny-skia-path` (paths only, no rasterizer), `fontdb`, `strict-num`, `imagesize`, `data-url`, `flate2` (SVGZ, already in the tree) |
| `vello_svg` | 0.11.0 | A `usvg` tree as vello drawing | Added 2026-10-18 with `usvg`: Linebender's own adapter, on our vello 0.10 / peniko 0.6.1 / kurbo 0.13.1. An SVG image is turned into a vello scene once and appended, scaled, wherever it is drawn (`<img>`, background and mask layers) |
| `url` | 2.5.8 | URL parsing (with `idna`) | `serde` feature on in `ipc-types` |
| `psl` | 2.1.253 | The public suffix list, compiled in (with `psl-types` 2.0.11): registrable domains for "same site" (the referrer cap, cookies' `Domain`, CORP) | Added 2026-11-13 (O16 b, O23). Pure Rust generated code, no build script or native code; `cargo deny check bans` passes. Unsafe count not taken; take it at the next phase boundary (`06-unsafe-baseline.md`). The list is as of the crate's release: bump with releases |
| `turso_core` | 0.8.3 | The browser's database (history first, more later): Turso's engine, a Rust rewrite of SQLite (its SQL and file format) | Added 2026-11-14 (owner: SQL, one database for several uses, no C). Not `turso` (the wrapper crate): every feature set of it builds C (`mimalloc`, `zstd-sys`, `simsimd`, `aegis`) and needs `bindgen`/libclang. `turso_core` with its defaults minus `simd` (C) plus `pure-rust-crypto` builds no C (checked: a build produced no C objects); `pure-rust-crypto` must stay on, as `aegis` compiles C without it. `deny.toml` lets `aegis` declare `cc` on that condition (its build.rs read on docs.rs, owner's approval); `cargo deny check bans` passes on its tree. Used by `browser-store` (history, 2026-11-14): the cipher and key are set by `PRAGMA cipher` / `PRAGMA hexkey` on the connection before any page is read or written (given only to `open_file_with_flags`, a reopened file failed to decrypt); statements step with `IO` driven by `io.step()`. Unsafe count not taken; take it at the next phase boundary |
| `encoding_rs` | 0.8.42 | Legacy encodings | |
| `data-url` | 0.3.2 | `data:` URLs | |
| `mime` | 0.3.17 | Content-type parsing | |

### Network

| Crate | Version | Role | Notes |
|-------|---------|------|-------|
| `tokio` | 1.53.1 | Async runtime for I/O only | Tabs do not run on it |
| `hyper` | 1.11.1 | HTTP/1.1 and HTTP/2 client | Chosen over `reqwest` for per-origin connection control and request interception for the ad filter |
| `hyper-util` | 0.1.21 | Client connection pool | |
| `hyper-rustls` | 0.27.10 | TLS connector | `default-features = false`; features `http1`, `http2`, `tls12`, `webpki-roots`, `logging` |
| `rustls` | 0.23.45 | TLS 1.2/1.3 | `default-features = false`; features `std`, `tls12`, `logging`. Never `ring` or `aws-lc-rs` |
| `rustls-rustcrypto` | 0.0.2-alpha | Crypto provider | Pure Rust, unaudited, accepted (D09). Pre-release: version string must stay exact |
| `webpki-roots` | 1.0.9 | Root certificates | Bundled, not from the OS store |
| `hickory-resolver` | 0.26.3 | DNS | `default-features = false`, feature `tokio`; enables DoH later |
| `flate2` | 1.1.10 | gzip, deflate | Backend `miniz_oxide` 0.9.1; never enable `zlib` features |
| `brotli` | 9.0.0 | br | |
| `ruzstd` | not added | zstd if ever needed | Never the `zstd` crate |
| `cookie` | 0.18.2 | Cookie parsing | Jar and policy are ours (`crates/net/src/cookies.rs`) |
| `httpdate` | 1.0.3 | HTTP date parsing for the cache (`Date`, `Expires`, `Last-Modified`) | Added 2026-09-27 (D14). No dependencies, pure Rust |
| `http`, `http-body-util`, `bytes` | 1.x, 0.1, 1.x | HTTP types | |
| `sha2` | 0.10.9 | SHA-256/384/512 for subresource integrity | Direct dep of `tab` since 2026-11-12 (D14, "Working sites first" line 7): `fetch(url, { integrity })` checks the body against its hash before the response is handed over. RustCrypto, pure Rust; already in the tree under `rustls-rustcrypto`, same version, so nothing new is compiled |
| `adblock` | not added | Filter engine | Phase 4 |

### Store and shell

| Crate | Version | Role | Notes |
|-------|---------|------|-------|
| `argon2` | 0.6.0 | Key derivation from passphrase | RustCrypto |
| `chacha20poly1305` | 0.11.0 | Store encryption | RustCrypto. `rustls-rustcrypto` pulls the 0.10 series too; two copies until it updates |
| `rand` | 0.10.3 | Random keys and nonces | `rand` 0.8 also present via `rustls-rustcrypto` |
| `serde` | 1.0.229 | Messages and store records | |
| `postcard` | 1.1.3 | Compact serialization | |
| `rfd` | 0.17.2 | Native save and open dialogs | Default features are `xdg-portal` + `wayland` (pure Rust). Never enable `gtk3` |
| `arboard` | 3.6.1 | Clipboard | OS bindings |
| `accesskit` | not added | Accessibility tree | Phase 5 |

### Common

| Crate | Version | Role |
|-------|---------|------|
| `anyhow` | 1.0.104 | Error context in the shell binary |
| `thiserror` | 2.0.21 | Typed errors in library crates |
| `tracing`, `tracing-subscriber` | 0.1.44, 0.3 | Logging |

### Tooling

| Tool | Role |
|------|------|
| `cargo-deny` | Enforces the ban list below in CI (`cargo deny check bans`) |
| `cargo-geiger` | Counts unsafe in dependencies; baseline in `06-unsafe-baseline.md` |
| `cargo-nextest` | Test runner (not yet required) |
| Web Platform Tests | Conformance runs from Phase 3 |

## OS bindings on Linux

The rule allows crates that call OS libraries through bindings, because there
is no other way to reach hardware and the OS. On Windows that is the `windows`
crate and on macOS `objc2`, both pure Rust. On Linux the equivalents are
`-sys` crates whose build scripts *can* run pkg-config or compile a C shim,
but do not with the features we resolve. Verified 2026-09-26 by reading each
build script and the resolved feature set for `x86_64-unknown-linux-gnu`:

| Crate | Binds to | Resolved features | Build script behavior with those features |
|-------|----------|-------------------|--------------------------------------------|
| `wayland-backend` 0.3.17 | libwayland-client | `client_system`, `dlopen` | Compiles a C shim only with its `log` feature, which nothing enables. Library is loaded at runtime |
| `wayland-sys` 0.31.11 | libwayland | `client`, `dlopen`, `egl` | Returns before any pkg-config probe when `dlopen` is set |
| `khronos-egl` 6.0.0 | libEGL | `dynamic`, `libloading` | Probes pkg-config only with `static`; loads at runtime |
| `x11-dl` 2.21.0 | libX11 and friends | (default) | Asks pkg-config for library directories, ignores failure, always loads at runtime |
| `x11rb` 0.13.2 | libxcb | `dl-libxcb` | Pure Rust protocol; loads libxcb at runtime |
| `yeslogic-fontconfig-sys` 6.0.1 | libfontconfig | `dlopen` (set by fontique's `fontconfig-dlopen`) | Skips pkg-config when `dlopen` is set; loads at runtime |

`deny.toml` bans `cc` and `pkg-config` outright but lists these crates as the
only permitted `wrappers`. Any new crate that pulls either fails the check
until its build script is read and, if it qualifies, added to the wrapper
list with a comment.

## Banned

`deny.toml` lists these. CI fails if any appears in the tree.

| Banned | Why | Use instead |
|--------|-----|-------------|
| `ring`, `aws-lc-rs`, `aws-lc-sys` | C and assembly | `rustls-rustcrypto` |
| `openssl`, `openssl-sys`, `native-tls`, `schannel`, `security-framework` | C or OS TLS | `rustls` |
| `zstd`, `zstd-sys` | C | `ruzstd` |
| `libz-sys`, `libz-ng-sys`, `libz-rs-sys`, `cloudflare-zlib-sys` | C or replaces miniz_oxide | `miniz_oxide` via flate2 default |
| `dav1d`, `libwebp-sys`, `mozjpeg-sys`, `turbojpeg`, `ravif` | C | `image` built-in decoders; no AVIF |
| `freetype-sys`, `harfbuzz-sys`, `fontconfig-sys`, `servo-fontconfig-sys` | C | `skrifa`, `harfrust`, `fontique` |
| `skia-safe`, `skia-bindings` | C++ | `vello` |
| `v8`, `rusty_v8`, `rquickjs`, `mozjs`, `deno_core` | C++ | `boa_engine` |
| `stylo`, `stylo_*` | Not standalone (D06) | Our `style` crate |
| `iced`, `iced_wgpu`, `iced_core` | wgpu version conflict; chrome is hand-drawn (D05) | Our `chrome` crate |
| `vfs` | Not an isolation mechanism (D13) | Nothing |
| `webview2`, `webview2-com`, `wry`, `tao` | System WebView | Never |
| `gtk`, `gtk-sys`, `gdk-sys`, `glib-sys`, `gobject-sys` | C | `rfd` default features |
| `cc`, `cmake`, `pkg-config`, `vcpkg`, `bindgen` | Native build steps | Only the wrappers above may declare `cc` or `pkg-config` |

## Version groups that move together

- Linebender: `vello`, `parley`, `fontique`, `peniko`, `kurbo`, `skrifa`,
  `wgpu`. Bump all at once.
- Servo parsing: `html5ever`, `xml5ever`, `markup5ever`, `cssparser`,
  `selectors`. Bump together and confirm `cssparser` resolves to one version.
- Boa: `boa_engine`, `boa_gc`, `boa_runtime`.
- RustCrypto: `argon2`, `chacha20poly1305`, `rand`, and whatever
  `rustls-rustcrypto` pins. Today they are on different trait generations,
  which is why several RustCrypto crates appear twice. Harmless, warned by
  `cargo deny`, and it clears when `rustls-rustcrypto` moves to the new
  traits.

## Duplicate versions present (warnings, not errors)

`cargo deny check bans` reports about forty crates present in two versions.
They fall into three groups: RustCrypto trait generations (above),
`windows-sys`/`windows-targets` generations pulled by different OS-binding
crates, and `hashbrown`/`phf`/`syn`/`thiserror` generations pulled by
different dependencies. None affects the pure-Rust rule. Revisit at each
phase boundary; do not chase them now.

Since 2026-10-18 `brotli-decompressor` is also present twice: 5.0.3 through
`wuff` (WOFF2) and 6.0.1 through the HTTP stack. Both pure Rust; it clears
when `wuff` moves to 6.
