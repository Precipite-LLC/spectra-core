# Working on Spectra

## Git

Do not run any Git state-modifying command (including commit, add/stage, reset
or checkout) unless explicitly requested. Finish edits and stop; the user will
say when to commit.

## Architecture

**Rule 0** outranks the rules
below: rewrite for simplicity and correctness rather than reproduce existing
behaviour. Record each behaviour change with before/after,
rationale and a CLI check. For funds, keys and addresses,
refuse early, validate before storing and derive rather than trust caller input.

Spectra is prelaunch with no existing users. Change storage formats, schemas,
keychain keys and serialized structures directly; do not add migration or
backward-compatibility shims.

- Core owns domain state and decisions; the CLI proves they need no platform;
  the apps render and forward. New domain logic belongs in `core/` and must be
  drivable from `spectra`.
- Per-chain facts belong on `registry::Chain`, not in caller-owned lists.
- Do not add `core_plan_*` functions; core must own the state it decides about.
- An app may hold view state, not authoritative domain state. If losing data
  on restart would be a bug, core owns it.
- Prefer deleting unnecessary app files over porting them.

## Verification

All three suites must pass before calling a change done:

```sh
make verify
```

That is `make lint test test-cli` — `cargo fmt --check` and
`cargo clippy -- -D warnings`, then `cargo test --workspace` and
`scripts/cli-acceptance.sh`. Run a single one by name when iterating; run `make verify` before calling it done.

The workspace is clippy-clean at `-D warnings` and rustfmt-clean; `make fmt`
applies the formatting. Both are gates, so a new warning fails the build rather
than accumulating.

CLI acceptance uses a throwaway directory without network. Prove a moved rule
there before deleting its app implementation. No test is expected to fail.

## Platform constraints

- Check APIs, syntax and generated bindings against **UniFFI 0.31** before
  changing an export. See [FFI-BOUNDARY.md](docs/FFI-BOUNDARY.md).
- An app never hand-edits its generated bindings. Change the Rust API or
  generator patch here and regenerate the bindings.
- iOS `reqwest` must use `rustls-tls-webpki-roots`. Native roots are empty on
  iOS and cause HTTPS `UnknownIssuer` failures.

## Icons

Edit SVGs in `icons/`. Each app exports the library into its own assets.

### House style

`icons/crypto/` is one 64×64 icon library, not a pile of exporter
output. `scripts/normalize-icons.sh` rewrites every icon into that
shape through `scripts/svgo.config.mjs`; `--check` fails when one has drifted.
The pass is idempotent, so run it after adding an icon:

```sh
scripts/normalize-icons.sh
```

Most of the style is svgo's own doing; the parts worth stating:

- `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">` — no `width`,
  `height` or root `fill`, two-space indent, trailing newline.
- A square viewBox at some other size is rescaled onto `0 0 64 64` for you. A
  non-square one is left alone: fitting that artwork onto a disc is a design
  decision, not a rewrite.
- A full-bleed `<circle cx="32" cy="32" r="32" fill="…"/>` as the first drawable,
  after `<defs>` when the icon needs a gradient. Never a path that draws that
  circle. `usd1` is the one exception: its artwork is concentric rings that paint
  the disc themselves.
- Lowercase hex, `#fff` short form, no colour names, and the disc names its fill
  even when it is black — svgo drops `fill="#000"` as a default, so a config
  plugin puts it back.
- Nothing that draws nothing: no `clip-rule` outside `<clipPath>`, no
  `fill="none"` on the root, no editor metadata.

Artwork lands in the 0–64 coordinate space wherever svgo can bake the transform.
Icons whose gradients are `userSpaceOnUse` keep their `<g transform>`, which is
why "no transforms" is not one of the rules.

## CHANGELOG

[CHANGELOG.md](docs/CHANGELOG.md) records what each commit changed and why,
newest first. Record a change under `## Uncommitted` as it is made. A section
covers only this repository's part of that commit;
spectra-apple and spectra-android keep their own.

**Tidy it before a commit.** When I am about to commit, or ask for the
CHANGELOG to be tidied, check `## Uncommitted` against the actual change
(`git diff`). Every sub-item matches one change in the diff: delete one that
does not, which is usually an unchanged part, the whole picture after the
change, or process. Add what the diff has and the entries lack. Numbers match
the code, and no claim goes beyond what was done. Then rename the heading to
the commit's title, such as
`## Beta 0: Add README and contributor guidance`.

How to write it:

- **Voice.** An objective record. Do not address the reader, and write no
  asides. A decision for me goes in the conversation or in `OPEN-ITEMS.md`.
- **The result, not the process.** Write what the changed part is now, with
  the before or the reason in one parenthesised sentence when it helps. No
  process ("first … then", "found … so", "tried …", debugging), and no whole
  picture after the change: the docs hold that, so point there in a few words.
- **One sub-item per change.** Each change is a bullet whose bold headline
  states the result, with where in parentheses (files, exports, commands).
  Under it, one sub-item per change, in one or two sentences. A change is one
  thing `git diff` shows: a behaviour, a number or default, an export or file
  that moved, whether stored data still loads. A change with only one such
  thing is the headline alone, with no sub-items.
- **No padding.** Leave out unchanged parts, unless a reader would think they
  changed; per-item visual or algorithm detail, which the docs and code
  comments hold; lists of functions and call sites; mechanical edits such as
  an added field or a rename; anything that repeats the headline. A refactor
  that keeps behaviour is one line naming what moved where.
- **Names as they were.** A section names files and symbols as they were at
  that commit, even after they move or go.
- **Each section ends with these, in order, when they apply:**
  - `Measured:` one line per run: date, conditions, result, key numbers only,
    before → after.
  - `Tests: N new`: one line per area, "area N: what it guards against". Not
    what each test checks. An existing test that was only updated is left out
    unless what it guards changed.
  - `Docs:` which doc, and which sections.
  - `Total:` always, last: N .rs files changed (M new), +X −Y lines; data and
    config files by name, or none; dependencies unchanged, or what was added
    or removed; `cargo test` passing before → after. "No code changed" when
    the change is docs alone.
