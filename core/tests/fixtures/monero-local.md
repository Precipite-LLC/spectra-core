# Monero local-signing fixture

Written by `tests/vectors/generate-monero-offline-vectors.py` with the official
Monero v0.18.5.5 (`--regtest --offline --fixed-difficulty 1`), whose archive
matched the official hashes.txt SHA256:
`4a485d50ffe30bcf1db92e841c554b00ef2a1eec5b134eacec5281aff00bf16c`.

This is **public test material with no value**, derived from the BIP39 phrase
`abandon` repeated eleven times followed by `about`. The cache holds the
outputs of 20 regtest blocks mined to the wallet, below 200 mined elsewhere.
Spectra built and signed the transaction locally; monerod accepted
`accepted_raw` via `send_raw_transaction`. No wallet RPC was used. A loopback
proxy changes only get_info.nettype from fakechain to mainnet, allowing
production validation to run without adding a fakechain escape hatch.

The core regression test decrypts the cache, signs the frozen plan again,
compares its public transaction prefix with the daemon-accepted transaction,
and rejects a changed recipient, amount or account, bad encryption keys, locked
and spent inputs. The plan pays one recipient, the wallet's own address, from
account 0. The fixture is not a claim of mainnet inclusion or an independent
audit of monero-wallet. The supported spend format is RingCT with HF16 CLSAG
and Bulletproof+; legacy pre-RingCT outputs are not supported.
