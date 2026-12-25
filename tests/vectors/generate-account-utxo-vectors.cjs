// Independent signed transactions spending a wallet account's addresses, each
// input with its own key, for core/tests/fixtures/account-utxo-transactions.json.
// node tests/vectors/generate-account-utxo-vectors.cjs
//
// bitcoinjs-lib computes every Bitcoin-format sighash: legacy (Dogecoin,
// Dash), BIP143 (SegWit v0 and, with SIGHASH_FORKID in the hash type, Bitcoin
// Cash, Bitcoin SV and Bitcoin Gold's fork id 79) and BIP341 (Taproot).
// Per network, a spend between the network's own addresses: bitcoinjs-lib
// with Qtum's, Fractal Bitcoin's and DigiByte's address parameters
// (utxo-networks.cjs), and ecash-lib's own builder and BIP143 preimage
// (SIGHASH_ALL|FORKID, fork id 0) with eCash's CashAddr. ecash-lib's P2PKH
// signatory signs Schnorr; the one here signs the same preimage ECDSA, as
// Spectra does.
// ECDSA signatures are RFC 6979 and low-S on both sides, so those
// transactions are compared byte for byte. A Schnorr signature carries
// auxiliary randomness, so a Taproot vector gives its unsigned transaction and
// its sighashes, which a signature must verify against. kaspa-wasm gives
// Kaspa's per-input sighashes the same way, and the transaction's id, which
// leaves the signature scripts out. Per script type, a spend with and
// without change gives the virtual size and weight a fee is priced over, and
// kaspa-wasm's MassCalculator the compute mass of signed Kaspa spends.
const crypto = require('node:crypto');
const fs = require('node:fs');
const bitcoin = require('bitcoinjs-lib');
const ecc = require('tiny-secp256k1');
const { ECPairFactory } = require('ecpair');
const kaspa = require('kaspa-wasm');
const ecash = require('ecash-lib');
const { BITCOIN_GOLD_FORK_ID, NETWORKS } = require('./utxo-networks.cjs');

bitcoin.initEccLib(ecc);
const ECPair = ECPairFactory(ecc);
const hex = (bytes) => Buffer.from(bytes).toString('hex');
// Three keys: two the account's inputs are spent with, one the recipient's.
const key = (index) => ECPair.fromPrivateKey(crypto.createHash('sha256').update(`spectra account key ${index}`).digest());
const keys = [key(0), key(1), key(2)];
const txid = (index) => crypto.createHash('sha256').update(`spectra account input ${index}`).digest('hex');

function p2pkh(pair) { return bitcoin.payments.p2pkh({ pubkey: pair.publicKey }).output; }
function p2wpkh(pair) { return bitcoin.payments.p2wpkh({ pubkey: pair.publicKey }).output; }
function nested(pair) { return bitcoin.payments.p2sh({ redeem: bitcoin.payments.p2wpkh({ pubkey: pair.publicKey }) }).output; }
function internal(pair) { return Buffer.from(pair.publicKey.subarray(1, 33)); }
function p2tr(pair) { return bitcoin.payments.p2tr({ internalPubkey: internal(pair) }).output; }

// Inputs on keys 0 and 1 (one each, then one more on key 0), paying key 2
// and returning change to key 0's script.
function spend(script, version, sequence) {
  const inputs = [0, 1, 0].map((owner, index) => ({
    txid: txid(index), vout: index, value: 100_000 + 10_000 * index, owner,
    script: hex(script(keys[owner])),
  }));
  const outputs = [
    { script: hex(script(keys[2])), value: 150_000 },
    { script: hex(script(keys[0])), value: 177_000 },
  ];
  const tx = new bitcoin.Transaction();
  tx.version = version;
  for (const input of inputs) tx.addInput(Buffer.from(input.txid, 'hex').reverse(), input.vout, sequence);
  for (const output of outputs) tx.addOutput(Buffer.from(output.script, 'hex'), BigInt(output.value));
  return { inputs, outputs, tx };
}

function signature(pair, digest, hashTypeByte) {
  return Buffer.concat([bitcoin.script.signature.encode(Buffer.from(pair.sign(digest)), 0x01).subarray(0, -1), Buffer.from([hashTypeByte])]);
}

function vector(name, inputs, outputs, extra) {
  return { name, inputs: inputs.map(({ owner, ...input }) => ({ ...input, key: hex(keys[owner].privateKey) })), outputs, ...extra };
}

const bitcoinVectors = [];
for (const [name, script] of [['p2pkh', p2pkh], ['p2wpkh', p2wpkh], ['p2sh-p2wpkh', nested]]) {
  const { inputs, outputs, tx } = spend(script, 2, 0xfffffffd);
  const unsigned = tx.clone();
  inputs.forEach((input, index) => {
    const pair = keys[input.owner];
    if (name === 'p2pkh') {
      const digest = tx.hashForSignature(index, Buffer.from(input.script, 'hex'), 0x01);
      tx.setInputScript(index, bitcoin.script.compile([signature(pair, digest, 0x01), pair.publicKey]));
    } else {
      const digest = tx.hashForWitnessV0(index, p2pkh(pair), BigInt(input.value), 0x01);
      tx.setWitness(index, [signature(pair, digest, 0x01), Buffer.from(pair.publicKey)]);
      if (name === 'p2sh-p2wpkh') tx.setInputScript(index, bitcoin.script.compile([p2wpkh(pair)]));
    }
  });
  bitcoinVectors.push(vector(name, inputs, outputs, { version: 2, sequence: 0xfffffffd, unsigned: unsigned.toHex(), raw: tx.toHex(), txid: tx.getId() }));
}
// A P2WPKH spend paying two recipients and a text memo in an OP_RETURN
// output (bitcoinjs-lib's embed payment) before the change.
{
  const memo = 'Invoice 42: thanks for the coffee';
  const inputs = [0, 1, 0].map((owner, index) => ({
    txid: txid(index), vout: index, value: 100_000 + 10_000 * index, owner,
    script: hex(p2wpkh(keys[owner])),
  }));
  const outputs = [
    { script: hex(p2wpkh(keys[2])), value: 120_000 },
    { script: hex(p2wpkh(keys[1])), value: 30_000 },
    { script: hex(bitcoin.payments.embed({ data: [Buffer.from(memo, 'utf8')] }).output), value: 0 },
    { script: hex(p2wpkh(keys[0])), value: 177_000 },
  ];
  const tx = new bitcoin.Transaction();
  tx.version = 2;
  for (const input of inputs) tx.addInput(Buffer.from(input.txid, 'hex').reverse(), input.vout, 0xfffffffd);
  for (const output of outputs) tx.addOutput(Buffer.from(output.script, 'hex'), BigInt(output.value));
  inputs.forEach((input, index) => {
    const pair = keys[input.owner];
    const digest = tx.hashForWitnessV0(index, p2pkh(pair), BigInt(input.value), 0x01);
    tx.setWitness(index, [signature(pair, digest, 0x01), Buffer.from(pair.publicKey)]);
  });
  bitcoinVectors.push(vector('p2wpkh-memo-two-recipients', inputs, outputs, { version: 2, sequence: 0xfffffffd, memo, raw: tx.toHex(), txid: tx.getId() }));
}
{
  const { inputs, outputs, tx } = spend(p2tr, 2, 0xfffffffd);
  const scripts = inputs.map((input) => Buffer.from(input.script, 'hex'));
  const values = inputs.map((input) => BigInt(input.value));
  const sighashes = inputs.map((_, index) => hex(tx.hashForWitnessV1(index, scripts, values, bitcoin.Transaction.SIGHASH_DEFAULT)));
  bitcoinVectors.push(vector('p2tr', inputs, outputs, { version: 2, sequence: 0xfffffffd, unsigned: tx.toHex(), sighashes }));
}

// The size a spend is priced at: per script type an account spends, and
// with a P2PKH input beside a P2WPKH one, two inputs on keys 0 and 1 paying
// key 2 alone, then again with change to key 0, each signed by bitcoinjs-lib
// with its virtual size and weight. A Taproot input's Schnorr signature is
// 64 bytes whatever its auxiliary randomness, so its sizes are exact too.
const sizeVectors = [];
for (const [name, scripts] of [
  ['p2pkh', [p2pkh, p2pkh]],
  ['p2sh-p2wpkh', [nested, nested]],
  ['p2wpkh', [p2wpkh, p2wpkh]],
  ['p2tr', [p2tr, p2tr]],
  ['p2pkh-p2wpkh', [p2pkh, p2wpkh]],
]) {
  for (const change of [false, true]) {
    const inputs = [0, 1].map((owner, index) => ({
      txid: txid(10 + index), vout: index, value: 100_000 + 10_000 * index, owner,
      script: hex(scripts[index](keys[owner])),
    }));
    const outputs = change
      ? [{ script: hex(scripts[0](keys[2])), value: 150_000 }, { script: hex(scripts[0](keys[0])), value: 59_000 }]
      : [{ script: hex(scripts[0](keys[2])), value: 209_000 }];
    const tx = new bitcoin.Transaction();
    tx.version = 2;
    for (const input of inputs) tx.addInput(Buffer.from(input.txid, 'hex').reverse(), input.vout, 0xfffffffd);
    for (const output of outputs) tx.addOutput(Buffer.from(output.script, 'hex'), BigInt(output.value));
    const prevScripts = inputs.map((input) => Buffer.from(input.script, 'hex'));
    const values = inputs.map((input) => BigInt(input.value));
    inputs.forEach((input, index) => {
      const pair = keys[input.owner];
      const script = prevScripts[index];
      if (script.length === 25 && script[0] === 0x76) {
        const digest = tx.hashForSignature(index, script, 0x01);
        tx.setInputScript(index, bitcoin.script.compile([signature(pair, digest, 0x01), pair.publicKey]));
      } else if (script.length === 34 && script[0] === 0x51) {
        const digest = tx.hashForWitnessV1(index, prevScripts, values, bitcoin.Transaction.SIGHASH_DEFAULT);
        const tweaked = pair.tweak(bitcoin.crypto.taggedHash('TapTweak', internal(pair)));
        tx.setWitness(index, [Buffer.from(tweaked.signSchnorr(digest))]);
      } else {
        const digest = tx.hashForWitnessV0(index, p2pkh(pair), BigInt(input.value), 0x01);
        tx.setWitness(index, [signature(pair, digest, 0x01), Buffer.from(pair.publicKey)]);
        if (script[0] === 0xa9) tx.setInputScript(index, bitcoin.script.compile([p2wpkh(pair)]));
      }
    });
    const taproot = name === 'p2tr';
    sizeVectors.push(vector(`${name}-${change ? 'change' : 'changeless'}`, inputs, outputs, {
      ...(taproot ? {} : { raw: tx.toHex() }), vsize: tx.virtualSize(), weight: tx.weight(),
    }));
  }
}

// Version 1 P2PKH spends: legacy SIGHASH_ALL, or BIP143 with SIGHASH_FORKID
// (0x41) and the fork id in the hash type's upper bits. Dogecoin's and
// Bitcoin Gold's inputs signal replace-by-fee; Dash's and Bitcoin Cash's are
// final.
const legacyVectors = [];
for (const [name, forkId, sequence] of [
  ['legacy', null, 0xffffffff], ['legacy-replaceable', null, 0xfffffffd],
  ['forkid-0', 0, 0xffffffff], [`forkid-${BITCOIN_GOLD_FORK_ID}`, BITCOIN_GOLD_FORK_ID, 0xfffffffd],
]) {
  const { inputs, outputs, tx } = spend(p2pkh, 1, sequence);
  inputs.forEach((input, index) => {
    const pair = keys[input.owner];
    const digest = forkId === null
      ? tx.hashForSignature(index, Buffer.from(input.script, 'hex'), 0x01)
      : tx.hashForWitnessV0(index, Buffer.from(input.script, 'hex'), BigInt(input.value), (forkId << 8) | 0x41);
    tx.setInputScript(index, bitcoin.script.compile([signature(pair, digest, forkId === null ? 0x01 : 0x41), pair.publicKey]));
  });
  legacyVectors.push(vector(name, inputs, outputs, { fork_id: forkId, sequence, raw: tx.toHex(), txid: tx.getId() }));
}

// The networks that sign Bitcoin's own hashes, between their addresses:
// version 2, every input signalling replace-by-fee, as Bitcoin's spends.
const networkVectors = [];
for (const chain of ['qtum', 'fractal-bitcoin', 'digibyte']) {
  const network = NETWORKS[chain];
  for (const kind of ['p2pkh', 'p2wpkh']) {
    const payment = (pair) => bitcoin.payments[kind]({ pubkey: Buffer.from(pair.publicKey), network });
    const { inputs, outputs, tx } = spend((pair) => payment(pair).output, 2, 0xfffffffd);
    inputs.forEach((input, index) => {
      const pair = keys[input.owner];
      if (kind === 'p2pkh') {
        const digest = tx.hashForSignature(index, Buffer.from(input.script, 'hex'), 0x01);
        tx.setInputScript(index, bitcoin.script.compile([signature(pair, digest, 0x01), pair.publicKey]));
      } else {
        const digest = tx.hashForWitnessV0(index, p2pkh(pair), BigInt(input.value), 0x01);
        tx.setWitness(index, [signature(pair, digest, 0x01), Buffer.from(pair.publicKey)]);
      }
    });
    const addressed = vector(`${chain}-${kind}`, inputs, outputs, { raw: tx.toHex(), txid: tx.getId() });
    addressed.chain = chain;
    addressed.inputs.forEach((input, index) => { input.address = payment(keys[inputs[index].owner]).address; });
    addressed.outputs = outputs.map((output, index) => ({ ...output, address: payment(keys[index === 0 ? 2 : 0]).address }));
    networkVectors.push(addressed);
  }
}
// eCash: ecash-lib builds and signs a version-1 spend of P2PKH inputs.
{
  const ecc = new ecash.Ecc();
  // ecash-lib's preimage, signed RFC 6979 with tiny-secp256k1 like the rest.
  const ecdsaP2pkh = (pair) => (_signer, input) => {
    const sighash = ecash.sha256d(input.sigHashPreimage(ecash.ALL_BIP143).bytes);
    return ecash.Script.p2pkhSpend(pair.publicKey, signature(pair, Buffer.from(sighash), 0x41));
  };
  const cashaddr = (pair) => ecash.Address.p2pkh(ecash.shaRmd160(pair.publicKey)).toString();
  const inputs = [0, 1, 0].map((owner, index) => ({
    txid: txid(index), vout: index, value: 100_000 + 10_000 * index, owner,
    script: hex(ecash.Script.fromAddress(cashaddr(keys[owner])).bytecode), address: cashaddr(keys[owner]),
  }));
  const outputs = [
    { address: cashaddr(keys[2]), value: 150_000 },
    { address: cashaddr(keys[0]), value: 177_000 },
  ].map((output) => ({ ...output, script: hex(ecash.Script.fromAddress(output.address).bytecode) }));
  const tx = new ecash.TxBuilder({
    version: 1,
    inputs: inputs.map((input) => ({
      input: {
        prevOut: { txid: input.txid, outIdx: input.vout },
        signData: { sats: BigInt(input.value), outputScript: ecash.Script.fromAddress(input.address) },
        sequence: 0xffffffff,
      },
      signatory: ecdsaP2pkh(keys[input.owner]),
    })),
    outputs: outputs.map((output) => ({ sats: BigInt(output.value), script: ecash.Script.fromAddress(output.address) })),
  }).sign({ ecc });
  const signed = vector('ecash-p2pkh', inputs, outputs, { raw: tx.toHex(), txid: tx.txid() });
  signed.chain = 'ecash';
  networkVectors.push(signed);
}

// Kaspa: Schnorr P2PK scripts (`<x-only key> OP_CHECKSIG`), version 0.
function kaspaScript(pair) { return '20' + hex(internal(pair)) + 'ac'; }
const kaspaInputs = [0, 1, 0].map((owner, index) => ({
  txid: txid(index), vout: index, value: 100_000_000 + 10_000_000 * index, owner, script: kaspaScript(keys[owner]),
}));
const kaspaOutputs = [
  { script: kaspaScript(keys[2]), value: 150_000_000 },
  { script: kaspaScript(keys[0]), value: 179_990_000 },
];
const kaspaTx = new kaspa.Transaction({
  version: 0,
  inputs: kaspaInputs.map((input) => new kaspa.TransactionInput({
    previousOutpoint: new kaspa.TransactionOutpoint(new kaspa.Hash(input.txid), input.vout),
    signatureScript: '', sequence: 0n, sigOpCount: 1,
  })),
  outputs: kaspaOutputs.map((output) => new kaspa.TransactionOutput(BigInt(output.value), new kaspa.ScriptPublicKey(0, output.script))),
  lockTime: 0n, subnetworkId: '0000000000000000000000000000000000000000', gas: 0n, payload: '',
});
const entries = new kaspa.UtxoEntries(kaspaInputs.map((input) => ({
  address: kaspa.createAddress(hex(keys[input.owner].publicKey), kaspa.NetworkType.Mainnet).toString(),
  outpoint: { transactionId: input.txid, index: input.vout },
  utxoEntry: { amount: BigInt(input.value), scriptPublicKey: new kaspa.ScriptPublicKey(0, input.script), blockDaaScore: 0n, isCoinbase: false },
})));
const signable = new kaspa.SignableTransaction(kaspaTx, entries);
const kaspaSighashes = signable.getScriptHashes().map((hash) => String(hash));
const kaspaTxid = kaspaTx.finalize().toString();

// The compute mass a Kaspa fee is counted over, under mainnet's consensus
// parameters: spends of Schnorr P2PK outputs, each input carrying the 66-byte
// script one signature takes (a push of 64 bytes and the hash type), paying
// one recipient of each kind of address (Schnorr and ECDSA P2PK, P2SH),
// without change and with change to a Schnorr key.
const calculator = new kaspa.MassCalculator(kaspa.getConsensusParametersByNetwork(kaspa.NetworkType.Mainnet));
const recipients = {
  schnorr: kaspaScript(keys[2]),
  ecdsa: '21' + hex(keys[2].publicKey) + 'ab',
  'script-hash': 'aa20' + '11'.repeat(32) + '87',
};
const kaspaMasses = [];
for (const [recipient, script] of Object.entries(recipients)) {
  for (const inputs of [1, 2, 3, 20]) {
    for (const outputs of [[script], [script, kaspaScript(keys[0])]]) {
      const signed = new kaspa.Transaction({
        version: 0,
        inputs: Array.from({ length: inputs }, (_, index) => new kaspa.TransactionInput({
          previousOutpoint: new kaspa.TransactionOutpoint(new kaspa.Hash(txid(index)), index),
          signatureScript: '41' + '22'.repeat(64) + '01', sequence: 0n, sigOpCount: 1,
        })),
        outputs: outputs.map((output) => new kaspa.TransactionOutput(1_000_000_000n, new kaspa.ScriptPublicKey(0, output))),
        lockTime: 0n, subnetworkId: '0000000000000000000000000000000000000000', gas: 0n, payload: '',
      });
      kaspaMasses.push({ recipient, inputs, outputs, mass: calculator.calcMassForTransaction(signed) });
    }
  }
}

fs.writeFileSync('core/tests/fixtures/account-utxo-transactions.json', JSON.stringify({
  provenance: 'bitcoinjs-lib 7.0.2, ecpair 3.0.1, tiny-secp256k1 2.2.4, kaspa-wasm 0.13.0, ecash-lib 4.12.0 (tests/vectors/generate-account-utxo-vectors.cjs)',
  bitcoin: bitcoinVectors,
  sizes: sizeVectors,
  legacy: legacyVectors,
  networks: networkVectors,
  kaspa: vector('kaspa', kaspaInputs, kaspaOutputs, { sighashes: kaspaSighashes, txid: kaspaTxid }),
  kaspa_masses: kaspaMasses,
}, null, 2) + '\n');
