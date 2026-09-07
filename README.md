# Spectra

Spectra is a prelaunch, multi-chain self-custodial crypto wallet focused on
custody, payments, recovery and staking. It aims to be approachable for everyday
use while exposing the network settings, diagnostics and logs advanced users need.

## Product direction

- Local-first, privacy-conscious software that keeps users in control of their
  keys and wallet data.
- Consistent send, receive, history and backup flows across chains.
- Broad import and recovery support, including legacy wallet conventions and
  watch-only wallets.
- Configurable endpoints and providers, exportable diagnostics, and clear
  transaction verification states.
- Biometric protection, optional wallet passwords, customizable dashboards and
  staking where chain support makes sense.

Spectra does not aim to become a trading terminal or a swap-first product;
custody and payments take priority over speculative features and purchase
upsells.

## Development

This repository is the Rust wallet core and the `spectra` CLI. The apps live
in their own repositories and build core from a checkout of this one:
[spectra-apple](https://github.com/Precipite-LLC/spectra-apple), the SwiftUI
iOS app, and `spectra-android`, a skeleton. The iOS app predates the core; work
is underway to finish moving domain state and decisions into Rust.

- [Architecture](docs/ARCHITECTURE.md): design decisions and ownership boundaries.
- [FFI boundary](docs/FFI-BOUNDARY.md): what core exports to the apps through
  UniFFI 0.31.

To inspect the command-line interface:

```sh
cargo run -p spectra-cli -- --help
```

## License

Spectra is free software under the [GNU General Public License v3.0](LICENSE).
It comes with no warranty. A wallet you cannot inspect is a wallet you are
trusting on someone else's word, so the terms that keep modified versions open
are part of the point rather than an afterthought.
