// Independent BRC-20 transfer inscriptions (an Ordinals inscription made by a
// commit transaction and the reveal spending it), for
// core/tests/fixtures/brc20-inscriptions.json.
// node tests/vectors/generate-brc20-vectors.cjs
//
// micro-ordinals writes the envelope and its tapscript, and
// @scure/btc-signer the commit output, its control block, the commit
// transaction and the signed reveal. The script's key and the output's
// internal key are both the Taproot output key of the wallet's own address,
// so the commit address follows from that address and the inscribed text
// alone. Every Schnorr signature takes 32 zero bytes of auxiliary
// randomness, so each is one deterministic string.
//
// bitcoinjs-lib checks each case again: it derives the same commit output
// and control block from the script, computes the reveal's script-path
// signature hash, under which the signature must verify, and computes the
// key-path hashes of a transaction taking the commit output back, beside a
// second payment to the same address, whose signatures by the same wallet
// key must verify under the commit output's key. micro-ordinals reads the inscription back out of the signed reveal's
// witness, and it must not be cursed.
//
// The texts are BRC-20's own JSON
// (https://layer1.gitbook.io/layer1-foundation/protocols/brc-20/documentation):
// a ticker of four bytes, one of five, one that is a single four-byte
// character, one JSON escapes and one with a space, and an amount with places.
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const btc = require('@scure/btc-signer');
const { OutOrdinalReveal, p2tr_ord_reveal, parseWitness } = require('micro-ordinals');
const bitcoin = require('bitcoinjs-lib');
const ecc = require('tiny-secp256k1');
const bip39 = require('bip39');
const { BIP32Factory } = require('bip32');

bitcoin.initEccLib(ecc);
const FIXTURE = path.join(__dirname, '..', '..', 'core', 'tests', 'fixtures', 'brc20-inscriptions.json');
const MNEMONIC = 'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about';
const PATH = "m/86'/0'/0'/0/0";
const POSTAGE = 546n;
const SEQUENCE = 0xfffffffd;
const NO_AUX = new Uint8Array(32);
const hex = (bytes) => Buffer.from(bytes).toString('hex');
const same = (left, right, what) => {
  if (hex(left) !== hex(right)) throw new Error(`${what}: ${hex(left)} is not ${hex(right)}`);
};

const node = BIP32Factory(ecc).fromSeed(bip39.mnemonicToSeedSync(MNEMONIC)).derivePath(PATH);
const internal = node.publicKey.subarray(1, 33);
const holder = bitcoin.payments.p2tr({ internalPubkey: internal });
const holderKey = holder.pubkey;
// The secret of the address's output key: BIP-341's tweak of the wallet's.
const tweak = bitcoin.crypto.taggedHash('TapTweak', internal);
const even = node.publicKey[0] === 2 ? node.privateKey : ecc.privateNegate(node.privateKey);
const holderSecret = ecc.privateAdd(even, tweak);
same(ecc.pointFromScalar(holderSecret, true).subarray(1, 33), holderKey, 'output key');

const cases = [
  { tick: 'ordi', amt: '100' },
  { tick: 'SATS', amt: '0.000000000000000001' },
  { tick: 'plata', amt: '18446744073709551615' },
  { tick: '\u{1F34A}', amt: '1.5' },
  { tick: 'a"\\b', amt: '7' },
  { tick: 'GDP ', amt: '21000000' },
];

const vectors = cases.map(({ tick, amt }, index) => {
  const content = JSON.stringify({ p: 'brc-20', op: 'transfer', tick, amt });
  const body = Buffer.from(content, 'utf8');
  const leaf = p2tr_ord_reveal(holderKey, [
    { tags: { contentType: 'text/plain;charset=utf-8' }, body },
  ]);
  const payment = btc.p2tr(holderKey, leaf, btc.NETWORK, false, [OutOrdinalReveal]);
  const revealFee = 300n + BigInt(index);

  // The commit: one Taproot coin of the wallet's, the commit output, change.
  const coin = { txid: Buffer.alloc(32, index + 1).toString('hex'), vout: index, value: 100000 };
  const commitFee = 400n;
  const committed = POSTAGE + revealFee;
  const change = BigInt(coin.value) - committed - commitFee;
  const commit = new btc.Transaction({ version: 2 });
  commit.addInput({
    txid: coin.txid, index: coin.vout, sequence: SEQUENCE,
    witnessUtxo: { script: holder.output, amount: BigInt(coin.value) },
    tapInternalKey: internal,
  });
  commit.addOutput({ script: payment.script, amount: committed });
  commit.addOutput({ script: holder.output, amount: change });
  commit.sign(node.privateKey, undefined, NO_AUX);
  commit.finalize();

  // The reveal. The internal key is left out: it is the script's key too,
  // and the signer would take the key path with it.
  const reveal = new btc.Transaction({ version: 2, customScripts: [OutOrdinalReveal] });
  reveal.addInput({
    txid: commit.id, index: 0, sequence: SEQUENCE,
    witnessUtxo: { script: payment.script, amount: committed },
    tapLeafScript: payment.tapLeafScript,
  });
  reveal.addOutput({ script: holder.output, amount: POSTAGE });
  reveal.sign(holderSecret, undefined, NO_AUX);
  reveal.finalize();
  const raw = reveal.extract();

  // bitcoinjs-lib, from the script alone.
  const tapleaf = { output: Buffer.from(leaf.script), version: 0xc0 };
  const again = bitcoin.payments.p2tr({
    internalPubkey: holderKey, scriptTree: tapleaf, redeem: { output: tapleaf.output, redeemVersion: 0xc0 },
  });
  same(again.output, payment.script, 'commit output');
  const tx = bitcoin.Transaction.fromHex(hex(raw));
  const [signature, script, controlBlock] = tx.ins[0].witness;
  if (tx.ins[0].witness.length !== 3) throw new Error('the reveal does not spend by its script');
  same(script, leaf.script, 'revealed script');
  same(controlBlock, again.witness[again.witness.length - 1], 'control block');
  const leafHash = bitcoin.crypto.taggedHash('TapLeaf', Buffer.concat([
    Buffer.from([0xc0]), compact(tapleaf.output.length), tapleaf.output,
  ]));
  const sighash = tx.hashForWitnessV1(0, [again.output], [committed], bitcoin.Transaction.SIGHASH_DEFAULT, leafHash);
  if (!ecc.verifySchnorr(sighash, holderKey, signature)) throw new Error('the reveal is not signed');

  // Taking the commit output back by its key path instead, beside another
  // payment to the same address.
  const backFee = 200n;
  const other = { txid: Buffer.alloc(32, 0x80 + index).toString('hex'), vout: 1, value: 900 + index };
  const paid = [committed, BigInt(other.value)];
  const back = new btc.Transaction({ version: 2 });
  [{ txid: commit.id, vout: 0 }, other].forEach(({ txid, vout }, input) => back.addInput({
    txid, index: vout, sequence: SEQUENCE,
    witnessUtxo: { script: payment.script, amount: paid[input] },
    tapInternalKey: holderKey, tapMerkleRoot: payment.tapMerkleRoot,
  }));
  back.addOutput({ script: holder.output, amount: paid[0] + paid[1] - backFee });
  back.sign(holderSecret, undefined, NO_AUX);
  back.finalize();
  const taken = back.extract();
  const returned = bitcoin.Transaction.fromHex(hex(taken));
  returned.ins.forEach((input, at) => {
    if (input.witness.length !== 1) throw new Error('not a key-path spend');
    const hash = returned.hashForWitnessV1(at, [again.output, again.output], paid, bitcoin.Transaction.SIGHASH_DEFAULT);
    if (!ecc.verifySchnorr(hash, again.pubkey, input.witness[0])) throw new Error('not taken back');
  });

  const read = parseWitness(tx.ins[0].witness);
  if (read.length !== 1 || read[0].cursed || read[0].tags.contentType !== 'text/plain;charset=utf-8'
    || Buffer.from(read[0].body).toString('utf8') !== content) {
    throw new Error(`${tick} reads back as another inscription`);
  }
  return {
    ticker: tick, amount: amt, content,
    script: hex(leaf.script), leaf_hash: hex(leafHash), control_block: hex(controlBlock),
    commit_address: payment.address, commit_script: hex(payment.script),
    coin, commit_fee: Number(commitFee), reveal_fee: Number(revealFee), postage: Number(POSTAGE),
    change: Number(change), commit_txid: commit.id,
    reveal_txid: reveal.id, reveal_vsize: tx.virtualSize(), reveal_sighash: hex(sighash), reveal: hex(raw),
    other_payment: other, return_fee: Number(backFee), return_txid: back.id, returned: hex(taken),
  };
});

function compact(length) {
  return length < 253 ? Buffer.from([length]) : Buffer.from([253, length & 0xff, length >> 8]);
}

fs.writeFileSync(FIXTURE, `${JSON.stringify({
  mnemonic: MNEMONIC, path: PATH, holder: holder.address, holder_script: hex(holder.output),
  private_key: hex(node.privateKey), vectors,
}, null, 2)}\n`);
