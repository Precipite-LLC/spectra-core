# Working on Spectra

## Git

Do not run any Git state-modifying command (including commit, add/stage, reset
or checkout) unless explicitly requested. Finish edits and stop; the user will
say when to commit.

## Rule 0

Rule 0 outranks every other rule here: **change behaviour, or remove
functionality, when doing so makes the system simpler or more correct.**
Preserving existing behaviour is not the goal. When the code as it stands and
the code as it should be disagree, write the second and delete the first.

- **Fix an inconsistency instead of preserving it.** If twenty chains do one
  thing and three do another, pick the right one for all of them. Do not write
  a test that pins the split in place.
- **Delete a feature that is not worth its complexity**, and say so.
- **Collapse two models of one thing**, even when both have callers.
- **Change a stored shape, an id format or a schema outright.** Spectra is
  prelaunch with no existing users: change storage formats, schemas, keychain
  keys and serialized structures directly, without migration or
  backward-compatibility shims.

What it does not license:

- **Silence.** Record each behaviour change with before/after,
  rationale, a CLI check and the verification run.
- **Guessing at the safe side.** For funds, keys and addresses, refuse early,
  validate before storing and derive rather than trust caller input.
- **Dropping scope quietly.** Removing a feature is a decision stated in the
  change, not an omission to notice later.

If you find yourself writing "preserved exactly" or a test that asserts
today's oddity, stop and fix the oddity instead.

## Architecture

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains ownership and the
boundary rules; [docs/OPEN-ITEMS.md](docs/OPEN-ITEMS.md) holds remaining work.

- Core owns domain state and decisions; the front ends — the CLI here and the
  apps — render and forward. New domain logic belongs in `core/`, and its
  rules are tested there with `cargo test`, without a platform.
- Per-chain facts belong on `registry::Chain`, not in caller-owned lists.
- Every request to a chain service, broadcasts included, lives in
  `core/src/api/<api>.rs`, one file per `EndpointApi` named after its
  `as_str()`. `api` depends only on its transport and `registry`; `fetch`,
  `send`, `staking` and `service` call it. `send/` builds and signs per chain
  and never implements a client.
- Do not add `core_plan_*` functions; core must own the state it decides about.
- An app may hold view state, not authoritative domain state. If losing data
  on restart would be a bug, core owns it.
- Prefer deleting unnecessary app code over moving it into core.

## Verification

Match verification to the scope and risk of the change. Small, localized edits
(such as documentation) need only relevant targeted
checks; do not run the full suite by default. Run the full suite for major
changes, such as broad refactors, core domain behaviour, persistence, funds/key
handling or FFI changes, unless the user says otherwise:

```sh
make verify
```

That is `make lint test test-cli` — `cargo fmt --check`,
`cargo clippy -- -D warnings` and the unused-code source scans, then `cargo test --workspace` and
`scripts/cli-acceptance.sh`. Run a single one by name when iterating. Report which checks actually ran.

The workspace is clippy-clean at `-D warnings` and rustfmt-clean; `make fmt`
applies the formatting. Both are gates, so a new warning fails the build rather
than accumulating.

CLI acceptance drives the real binary in a throwaway directory without
network. A rule is tested in core; add an acceptance check only for what the
binary alone shows: state across processes, files on disk, exit codes,
confirmation gates, and send or staking flows against loopback nodes. No
test is expected to fail.

## Platform constraints

- Check APIs, syntax and generated bindings against **UniFFI 0.31** before
  changing an export. See [FFI-BOUNDARY.md](docs/FFI-BOUNDARY.md).
- An app never hand-edits its generated bindings. Change the Rust API or
  generator patch here and regenerate the bindings.
- iOS `reqwest` must use `rustls-tls-webpki-roots`. Native roots are empty on
  iOS and cause HTTPS `UnknownIssuer` failures.

## Icons

Edit SVG sources in `icons/`. Each app exports the library into its own assets.

After adding or editing library icons, normalize them:

```sh
scripts/normalize-icons.sh
```

- `crypto/` is a 64×64 SVG library, and each app exports it to a matching
  `crypto` asset group. Keep source and asset group names aligned.
- Use a full-disc `<circle cx="32" cy="32" r="32" fill="…"/>` as the first
  drawable (after any `<defs>`). `usd1` is the exception: its rings form the disc.
- Formatting is owned by `scripts/svgo.config.mjs`; use
  `scripts/normalize-icons.sh --check` to detect drift. Non-square artwork needs
  manual layout; `userSpaceOnUse` gradients may retain transforms.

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
