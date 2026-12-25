// What the Bitcoin-format networks no installed package describes put in an
// address and in a signature hash, for the generators. Each row is read from
// the network's own node at the commit beside it: PUBKEY_ADDRESS,
// SCRIPT_ADDRESS and bech32_hrp of `CMainParams` and `CTestNetParams`.
// Bitcoin's own, which its forks Bitcoin Cash (legacy addresses), Bitcoin SV
// and Fractal Bitcoin keep, are bitcoinjs-lib's.
const bitcoin = require('bitcoinjs-lib');

// bitcoinjs-lib's network shape. An address uses neither the BIP-32 versions
// nor the WIF byte, which stay Bitcoin's.
const net = (bech32, pubKeyHash, scriptHash) => ({
  messagePrefix: '', bech32, bip32: { public: 0x0488b21e, private: 0x0488ade4 }, pubKeyHash, scriptHash, wif: 0x80,
});

const NETWORKS = {
  'bitcoin': bitcoin.networks.bitcoin,
  'bitcoin-testnet': bitcoin.networks.testnet,
  'bitcoin-testnet-4': bitcoin.networks.testnet,
  'bitcoin-signet': bitcoin.networks.testnet,
  // bitcoin-sv/bitcoin-sv src/chainparams.cpp at
  // 6504a3aff65ba97c0f6c80962b033e35ecbfed4b.
  'bitcoin-sv': bitcoin.networks.bitcoin,
  'bitcoin-sv-testnet': bitcoin.networks.testnet,
  // fractal-bitcoin/fractald src/kernel/chainparams.cpp at
  // 8c22167f04250c7dd03afe46af4158bd08001183.
  'fractal-bitcoin': bitcoin.networks.bitcoin,
  // litecoin-project/litecoin src/chainparams.cpp at
  // 1b59293a19fddbfabbdc918319393065dfc09b0f. The script version is
  // SCRIPT_ADDRESS2, the one Litecoin Core writes.
  'litecoin': net('ltc', 48, 50),
  'litecoin-testnet': net('tltc', 111, 58),
  // peercoin/peercoin src/kernel/chainparams.cpp at
  // 5de7471cba3e0244fa31346639f50a25f0b101f1.
  'peercoin': net('pc', 55, 117),
  'peercoin-testnet': net('tpc', 111, 196),
  // dogecoin/dogecoin src/chainparams.cpp at
  // 13ab626ec4d18fdf4e6c82eac8b84e8831cbc667.
  'dogecoin': net(undefined, 30, 22),
  'dogecoin-testnet': net(undefined, 113, 196),
  // dashpay/dash src/kernel/chainparams.cpp at
  // b4bb84a271507f6339eff5748d4d079d3226f57e.
  'dash': net(undefined, 76, 16),
  'dash-testnet': net(undefined, 140, 19),
  // BTCGPU/BTCGPU src/chainparams.cpp at
  // 1b85f0953725812dedcfc5a7ac077c16d419e4ba.
  'bitcoin-gold': net('btg', 38, 23),
  // qtumproject/qtum src/kernel/chainparams.cpp at
  // 493ab77f64425887c8a806fe57bbcdbd8eebfac6.
  'qtum': net('qc', 58, 50),
  // DigiByte-Core/digibyte src/kernel/chainparams.cpp at
  // c5449487c59e09171847255213d2d7b90122207b.
  'digibyte': net('dgb', 30, 63),
};

// The two-byte P2PKH prefixes. Zcash: PUBKEY_ADDRESS in zcash/zcash
// src/chainparams.cpp at 558f686599586f55def3db86955d74d3be44605e. Decred:
// PubKeyHashAddrID in decred/dcrd chaincfg/mainnetparams.go and
// testnetparams.go at fb1f4b708dc40e67070aef3dcc0008c31491e8a3.
const P2PKH_PREFIXES = {
  'zcash': [0x1c, 0xb8],
  'zcash-testnet': [0x1d, 0x25],
  'decred': [0x07, 0x3f],
  'decred-testnet': [0x0f, 0x21],
};

// FORKID_BTG, which FORKID_IN_USE names, in BTCGPU/BTCGPU
// src/script/interpreter.h at 1b85f0953725812dedcfc5a7ac077c16d419e4ba: the
// value above the hash type's low byte in Bitcoin Gold's BIP143 preimage.
const BITCOIN_GOLD_FORK_ID = 79;

module.exports = { NETWORKS, P2PKH_PREFIXES, BITCOIN_GOLD_FORK_ID };
