# Icon checks: notes

What each icon check found, newest first. Per-icon data is in [icons.json](icons.json).

## Layout and letter marks, 2026-11-30

Checked: 2026-11-30.

- A mark is placed by the midpoint of its box and its ink centroid, so a mark heavier at one end does not look high or low. Across the 150 coin icons whose mark sits on a plain disc, the median mark spans 66% of the disc on its longer side (quartiles 59% and 71%): LEO spans 65% and SUI 64%.
- VeChain's and Sui's chain icons carry their coin's mark on their tile. Across the chain icons the median mark spans 62.5% of the tile (quartiles 56% and 69%).
- BERA's icon is right: Berachain's brand assets give the bear-and-chains logo it draws. The bear face is only the icon in Berachain's app token list.
- Meme coins draw the letter mark: SHIB, SNEK, PEPE and FLOKI; DOGE keeps its mark, and BTT, NOT and PUMP, which the catalog also tags meme, keep theirs.

## Icon library audit, 2026-11-27

Checked: 2026-11-27.

Each of the 185 icons in `icons/crypto/` at Beta 258 was compared with
the mark its project publishes now: the brand, press or media kit, an official
GitHub media repository, the logo or token icon the official site serves, or
the issuer's token list. web3icons
(`0xa3k5/web3icons@172f57f38fca75007002a4d707e08f33d82ba3a5`) was a reference
only; it lags several rebrands. Every source file was downloaded again and its
SHA-256 checked against the one recorded. Icons were rendered in WebKit
(Quick Look) and in CoreSVG (`NSImage`, the renderer behind spectra-apple's
asset catalog) and compared with the official artwork.

**The icons show their project's current mark, except Bitcoin SV's. The
normalization keeps curves as they are: rewritten as arcs, the ASI Alliance
mark breaks.**

### Evidence

- [Review](icons.json): all 185 icons, with the batch verdict (`current`,
  `outdated`, `unverified`), what the project publishes and the pages checked.
- [Icon sources](icons.json): the source file or zip member, the page it was
  found on, its terms, its SHA-256 and how it is laid on the disc.

### Single icons

- **Bitcoin SV keeps the gold B.** The BSV Association shows a "BSV" wordmark
  tile; exchanges keep the gold B.
- **Aerodrome is right for the catalog's token.** The catalog lists Aerodrome's
  AERO (`0x940181a94a35a4569e4529a3cdfb74e38fd98631` on Base). Aero, launched
  2026-10-21, is a new AERO that AERO and VELO holders upgrade to; its mark
  belongs to that token.
- **BERA** shares Berachain's network logo; BERA's own token-list icon (PNG) is
  a bear face.
- **Blast and USDB** show Blast's last mark. Blast took its L2 down on
  2026-11-04; blast.io is a fund-recovery page without a logo.
- **WETH** has no issuer; ours matches the icon Uniswap's token list uses.

### Renderers

- CoreSVG ignores `mix-blend-mode`. Astar's official symbol relies on it: in
  ours its multiply shadows are drawn as black at the opacity that composites
  the same, and its overlay highlights, which have no such equivalent, are
  left out.
- CoreSVG ignores `transform` on `<mask>`, which SVG does not define; no icon
  relies on it.
- ImageMagick's built-in SVG renderer drops gradients and mask transforms, so
  it is no guide to how an icon looks in the apps.
