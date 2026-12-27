// Bitcoin Cash account spends signed with every spent output committed
// (SIGHASH_ALL|FORKID|UTXOS, CHIP-2022-02), for
// core/tests/fixtures/bitcoin-cash-transactions.json.
// node tests/vectors/generate-bitcoin-cash-vectors.cjs
//
// libauth writes each input's preimage, signs it (RFC 6979, low-S ECDSA) and
// runs the finished transaction in its own Bitcoin Cash and eCash virtual
// machines: valid on the first, with the outputs it spends, and refused on
// the second, which has no such hash type, as Bitcoin SV has none. The same
// spend signed SIGHASH_ALL|FORKID runs on both.
//
// `tokens` are spends of outputs that carry fungible CashTokens: each runs
// with the outputs it spends, is refused with one of them holding another
// amount of the token, and still runs with an output that pays less of it,
// which is how a wallet destroys tokens. A script field is written as the
// output holds it, the token's prefix before the script. `multisig` is such a
// spend from the 2-of-3 P2SH account of p2sh-multisig.json's phrases, signed
// SIGHASH_ALL|FORKID by its first two cosigners, with its PSBT in BCHN's
// layout, whose spent outputs libauth encodes.
const crypto = require('node:crypto');
const fs = require('node:fs');

const sha256 = (bytes) => crypto.createHash('sha256').update(bytes).digest();
const hex = (bytes) => Buffer.from(bytes).toString('hex');
const ALL_FORKID = 0x41;
const ALL_FORKID_UTXOS = 0x61;

(async () => {
  const lib = await import('@bitauth/libauth');
  const keys = [0, 1, 2].map((index) => new Uint8Array(sha256(`spectra account key ${index}`)));
  const publicKeys = keys.map((key) => lib.secp256k1.derivePublicKeyCompressed(key));
  const p2pkh = (index) => lib.encodeLockingBytecodeP2pkh(lib.hash160(publicKeys[index]));
  const txid = (index) => hex(sha256(`spectra account input ${index}`));

  const category = (name) => new Uint8Array(sha256(`spectra token category ${name}`));
  const token = (name, amount) => ({ category: category(name), amount: BigInt(amount) });
  // An output of `value` to `script`, carrying `carried` where given.
  const output = (script, value, carried) => ({
    lockingBytecode: script, valueSatoshis: BigInt(value), ...(carried ? { token: carried } : {}),
  });
  // The script field an output holds: its token's prefix, then its script.
  const field = ({ lockingBytecode, token: carried }) => hex(lib.flattenBinArray([lib.encodeTokenPrefix(carried), lockingBytecode]));

  // `owners` names each input's key, or its key and the token it carries.
  function spend(owners, payments, type) {
    const inputs = owners.map((owned, index) => {
      const [owner, carried] = [owned].flat();
      return { txid: txid(index), vout: index, value: 100_000 + 10_000 * index, owner, carried };
    });
    const sourceOutputs = inputs.map((input) => output(p2pkh(input.owner), input.value, input.carried));
    const transaction = {
      version: 1,
      locktime: 0,
      inputs: inputs.map((input) => ({
        outpointTransactionHash: lib.hexToBin(input.txid), outpointIndex: input.vout,
        sequenceNumber: 0xffffffff, unlockingBytecode: new Uint8Array(),
      })),
      outputs: payments.map(([owner, value, carried]) => output(p2pkh(owner), value, carried)),
    };
    const signed = inputs.map((input, inputIndex) => {
      const preimage = lib.generateSigningSerializationBCH(
        { inputIndex, sourceOutputs, transaction },
        { coveredBytecode: p2pkh(input.owner), signingSerializationType: Uint8Array.of(type) },
      );
      const signature = lib.secp256k1.signMessageHashDER(keys[input.owner], lib.hash256(preimage));
      if (typeof signature === 'string') throw new Error(signature);
      return lib.flattenBinArray([
        lib.encodeDataPush(Uint8Array.of(...signature, type)), lib.encodeDataPush(publicKeys[input.owner]),
      ]);
    });
    transaction.inputs.forEach((input, index) => { input.unlockingBytecode = signed[index]; });
    return { inputs, sourceOutputs, transaction };
  }

  const cash = lib.createVirtualMachineBCH(true);
  const ecash = lib.createVirtualMachineXEC(true);
  const runs = (machine, { sourceOutputs, transaction }) => machine.verify({ sourceOutputs, transaction }) === true;

  const written = (bound) => {
    const raw = lib.encodeTransactionBCH(bound.transaction);
    return {
      inputs: bound.inputs.map(({ owner, carried, ...input }, index) => ({
        ...input, script: field(bound.sourceOutputs[index]), key: hex(keys[owner]),
      })),
      outputs: bound.transaction.outputs.map((paid) => ({ script: field(paid), value: Number(paid.valueSatoshis) })),
      sequence: 0xffffffff,
      raw: hex(raw),
      txid: lib.hashTransaction(raw),
    };
  };
  const accepts = (name, bound) => {
    const verdict = cash.verify({ sourceOutputs: bound.sourceOutputs, transaction: bound.transaction });
    if (verdict !== true) throw new Error(`${name}: ${verdict}`);
  };

  const vectors = [];
  for (const [name, owners, payments] of [
    ['one input', [0], [[2, 60_000], [0, 39_000]]],
    ['three inputs on two keys', [0, 1, 0], [[2, 150_000], [0, 177_000]]],
  ]) {
    const plain = spend(owners, payments, ALL_FORKID);
    if (!runs(cash, plain) || !runs(ecash, plain)) throw new Error(`${name}: a plain fork-id spend is valid on both`);
    const bound = spend(owners, payments, ALL_FORKID_UTXOS);
    accepts(name, bound);
    if (runs(ecash, bound)) throw new Error(`${name}: valid on eCash too`);
    const understated = bound.sourceOutputs.map((output, index) => (index === owners.length - 1
      ? { ...output, valueSatoshis: output.valueSatoshis - 1n } : output));
    if (runs(cash, { ...bound, sourceOutputs: understated })) throw new Error(`${name}: an amount is not committed`);
    vectors.push({ name, ...written(bound) });
  }

  // The first output spent, holding one more of its token than it does.
  const misstated = ({ sourceOutputs, transaction }) => ({
    transaction,
    sourceOutputs: sourceOutputs.map((spent, index) => (index === 0
      ? { ...spent, token: { ...spent.token, amount: spent.token.amount + 1n } } : spent)),
  });
  const tokens = [];
  for (const [name, owners, payments] of [
    ['part of one output, the rest back', [[0, token('a', 1_000)], 0],
      [[2, 1_000, token('a', 250)], [0, 1_000, token('a', 750)], [0, 206_000]]],
    ['all of two outputs on two keys', [[0, token('a', 70_000)], [1, token('a', 5)], 1],
      [[2, 1_000, token('a', 70_005)], [0, 327_000]]],
    ['the most a category holds', [[0, token('b', 9_223_372_036_854_775_807n)]],
      [[2, 1_000, token('b', 9_223_372_036_854_775_806n)], [0, 1_000, token('b', 1)], [0, 96_000]]],
  ]) {
    const bound = spend(owners, payments, ALL_FORKID_UTXOS);
    accepts(name, bound);
    if (runs(cash, misstated(bound))) throw new Error(`${name}: the token spent is not committed`);
    tokens.push({ name, ...written(bound) });
  }
  // Consensus takes a spend that pays out less than it spends.
  accepts('a burn', spend([[0, token('a', 1_000)]], [[2, 1_000, token('a', 250)], [0, 97_000]], ALL_FORKID_UTXOS));

  const { phrases } = JSON.parse(fs.readFileSync('core/tests/fixtures/p2sh-multisig.json', 'utf8'));
  const accounts = phrases.map((phrase) => {
    const root = lib.deriveHdPrivateNodeFromBip39Mnemonic(phrase);
    return { root, node: lib.deriveHdPath(root, "m/44'/145'/0'") };
  });
  const push = (bytes) => lib.encodeDataPush(bytes);
  // The account's keys, redeem script and output script at a place.
  function place(branch, index) {
    const cosigners = accounts.map(({ root, node }) => {
      const key = lib.deriveHdPathRelative(node, `${branch}/${index}`).privateKey;
      return { key, publicKey: lib.secp256k1.derivePublicKeyCompressed(key), fingerprint: lib.hash160(lib.secp256k1.derivePublicKeyCompressed(root.privateKey)).slice(0, 4) };
    });
    const sorted = cosigners.map((cosigner) => cosigner.publicKey).sort((a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b)));
    const redeem = lib.flattenBinArray([Uint8Array.of(0x52), ...sorted.map(push), Uint8Array.of(0x53, 0xae)]);
    return { branch, index, cosigners, redeem, script: lib.encodeLockingBytecodeP2sh20(lib.hash160(redeem)) };
  }
  const spent = [
    { at: place(0, 0), value: 1_000, carried: token('a', 600) },
    { at: place(0, 1), value: 1_200, carried: token('a', 300) },
    { at: place(0, 2), value: 50_000 },
  ].map((coin, index) => ({ ...coin, txid: txid(index), vout: index }));
  const change = place(1, 0);
  const sourceOutputs = spent.map((coin) => output(coin.at.script, coin.value, coin.carried));
  const transaction = {
    version: 2,
    locktime: 0,
    inputs: spent.map((coin) => ({
      outpointTransactionHash: lib.hexToBin(coin.txid), outpointIndex: coin.vout,
      sequenceNumber: 0xffffffff, unlockingBytecode: new Uint8Array(),
    })),
    outputs: [
      output(p2pkh(2), 1_000, token('a', 800)),
      output(change.script, 1_000, token('a', 100)),
      output(change.script, 48_000),
    ],
  };
  const unsigned = lib.encodeTransactionBCH(transaction);
  const signatures = spent.map((coin, inputIndex) => {
    const digest = lib.hash256(lib.generateSigningSerializationBCH(
      { inputIndex, sourceOutputs, transaction },
      { coveredBytecode: coin.at.redeem, signingSerializationType: Uint8Array.of(ALL_FORKID) },
    ));
    return coin.at.cosigners.slice(0, 2).map(({ key, publicKey }) => ({
      publicKey, signature: Uint8Array.of(...lib.secp256k1.signMessageHashDER(key, digest), ALL_FORKID),
    }));
  });
  const byKey = (a, b) => Buffer.compare(Buffer.from(a.publicKey), Buffer.from(b.publicKey));
  const finished = {
    ...transaction,
    inputs: transaction.inputs.map((input, index) => ({
      ...input,
      unlockingBytecode: lib.flattenBinArray([
        Uint8Array.of(0x00), ...[...signatures[index]].sort(byKey).map(({ signature }) => push(signature)), push(spent[index].at.redeem),
      ]),
    })),
  };
  accepts('multisig', { sourceOutputs, transaction: finished });
  if (runs(cash, misstated({ sourceOutputs, transaction: finished }))) throw new Error('multisig: the token spent is not committed');

  // BCHN's PSBT (src/psbt.h): each input's spent output under key 0, the
  // redeem script under 4 and each key's origin under 6; an own output's
  // redeem script under 0 and origins under 2.
  const sized = (bytes) => lib.flattenBinArray([lib.bigIntToCompactUint(BigInt(bytes.length)), bytes]);
  const record = (kind, key, value) => [sized(Uint8Array.of(kind, ...key)), sized(value)];
  const origins = (kind, at) => [...at.cosigners].sort(byKey).flatMap(({ publicKey, fingerprint }) => record(kind, publicKey, lib.flattenBinArray([
    fingerprint, ...[0x8000002c, 0x80000091, 0x80000000, at.branch, at.index].map((step) => lib.numberToBinUint32LE(step)),
  ])));
  const end = Uint8Array.of(0x00);
  const psbt = lib.flattenBinArray([
    Buffer.from('psbt\xff', 'latin1'), ...record(0x00, [], unsigned), end,
    ...spent.flatMap((coin, index) => [
      ...record(0x00, [], lib.encodeTransactionOutput(sourceOutputs[index])),
      ...record(0x04, [], coin.at.redeem), ...origins(0x06, coin.at), end,
    ]),
    end,
    ...[change, change].flatMap((at) => [...record(0x00, [], at.redeem), ...origins(0x02, at), end]),
  ]);
  const raw = lib.encodeTransactionBCH(finished);
  const multisig = {
    inputs: spent.map((coin, index) => ({
      txid: coin.txid, vout: coin.vout, value: coin.value, branch: coin.at.branch, index: coin.at.index, script: field(sourceOutputs[index]),
    })),
    recipient: { script: field(transaction.outputs[0]), value: 1_000 },
    change: transaction.outputs.slice(1).map((paid) => ({
      branch: change.branch, index: change.index, script: field(paid), value: Number(paid.valueSatoshis),
    })),
    unsigned_tx: hex(unsigned),
    psbt_unsigned: Buffer.from(psbt).toString('base64'),
    final_p0_p1: hex(raw),
    txid: lib.hashTransaction(raw),
  };

  const { version } = JSON.parse(fs.readFileSync(`${__dirname}/node_modules/@bitauth/libauth/package.json`, 'utf8'));
  fs.writeFileSync('core/tests/fixtures/bitcoin-cash-transactions.json', `${JSON.stringify({
    provenance: `@bitauth/libauth ${version}, run in its Bitcoin Cash and eCash virtual machines`, vectors, tokens, multisig,
  }, null, 2)}\n`);
})();
