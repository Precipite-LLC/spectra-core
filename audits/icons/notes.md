# Icon checks: notes

What each icon check found, newest first. Per-icon data is in [icons.json](icons.json).

## cbBTC's ring, 2026-12-02

Checked: 2026-12-02.

Coinbase's two wrapped assets share one style: a white disc in a #0052FF
ring. `cbeth`'s white disc is r 29.05, 90.8% of the disc, as Coinbase's own
cbETH icon; `cbbtc`, which has no official icon, has the same r 29.05, and
the two rings measure the same width in CoreSVG.

## Chain icon sizes: Avalanche, Kaspa and Babylon, 2026-12-02

Checked: 2026-12-02.

Each icon was drawn beside the official artwork, at full size and at 40
points among the library on white and #1C1C1E with the apps' hairline.
CoreSVG and Chromium measure the same box for each.

- `chain/avalanche`: the mark is at 85% of the official touch icon's
  proportion, 65.1% × 57.1% of the tile, its box centred as in the official
  icon. At the official proportion the mark looks too large beside the
  library.
- `chain/kaspa`: Kaspa has no square icon. The tile stands in for the logo's
  teal blob and the K is drawn white on it by itself: 40.6% × 57.1% of the
  tile, its proportion to the blob in the official logo.
- `chain/babylon`: babylonlabs.io's icon draws its square symbol at 75.0% ×
  72.8%, which fills the tile beside the library. Ours is at 80% of that:
  60.0% × 58.2%.

## Structure against the official artwork, 2026-12-01

Checked: 2026-12-01.

All 316 icons were compared with the issuer's own artwork:
- a coin or token with the issuer's round token icon, or its logomark where it has none;
- a chain with the project's own square icon: a brand-kit app icon or avatar, the official GitHub organisation avatar, or the site's touch icon.

For each icon the record in [icons.json](icons.json) holds the official files and their URLs and the anatomy of ours: which layers are the logo, and whether the container colour is part of it, as Bitcoin Gold's gold ring is. It also holds the mark's width, height and offset as a share of the container, measured the same way in CoreSVG for the official file and for ours, and for an icon drawn from an official file, that file, its SHA-256 and where it came from. Each icon was viewed beside the official artwork, at full size and at 40 points on light and dark backgrounds.

**Findings.**
- Coin icons: 158 of 224 match the issuer's round token, 2 differ and 60 have no official container to compare. 4 could not be verified, because the official site refused automated access or offers only a 3D render.
- Chain icons: 64 of 92 match the project's own square icon, 5 differ and 23 have none.

**Single icons.**
- `chain/unichain` draws Unichain's own network icon, not Uniswap's unicorn.
- Both Polkadot icons draw the current mark.
- Both Akash icons draw the red sign on white: the 2026 brand book says Akash Red is "never used as a full background".
- `chain/optimism` draws the OP Mainnet symbol; Optimism's brand reserves the OP token icon for avatars and tokens.
- `crypto/allora` draws the ALLO token's squid, not the ring-and-squid logo.
- `crypto/immutable` draws our symbol's paths, set white on black as its own token draws it, because that token exists only as PNG.
- `chain/world-chain` draws the logomark with its ring on the black tile.

**Sizes.**
- Avalanche's and Dash's chain icons and 1inch's coin icon are smaller than the official proportion: 85%, 90% and 90% of it.
- 7 icons differ from the official artwork, among them:
  - `chain/digibyte`: the official square is the round symbol on white, which the chain library does not draw.
  - `crypto/axieinfinity`: Sky Mavis's own token icon exists only as PNG and is not traced.

**Edges.** Many icons have a container edge that nearly disappears on one app background, with an edge contrast under 1.3: 67 on white and 90 on #1C1C1E. Each record in [icons.json](icons.json) holds that contrast as `edge_contrast`. The artwork keeps the issuers' colours. Instead, both apps draw a 0.5-point hairline inside every badge, in the text colour at 8%. 8% was chosen over 12% from a preview of the whole library on white, #F2F2F7, #1C1C1E and black.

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
