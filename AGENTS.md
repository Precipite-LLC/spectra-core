When a request could reasonably be interpreted as applying beyond the immediate file or flow, first consider whether a global repository-wide change would be more coherent.

Before applying a change globally across the repository, ask for permission unless the user explicitly requested a global pass.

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
