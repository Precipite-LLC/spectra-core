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

  function spend(owners, payments, type) {
    const inputs = owners.map((owner, index) => ({ txid: txid(index), vout: index, value: 100_000 + 10_000 * index, owner }));
    const sourceOutputs = inputs.map((input) => ({
      lockingBytecode: p2pkh(input.owner), valueSatoshis: BigInt(input.value),
    }));
    const transaction = {
      version: 1,
      locktime: 0,
      inputs: inputs.map((input) => ({
        outpointTransactionHash: lib.hexToBin(input.txid), outpointIndex: input.vout,
        sequenceNumber: 0xffffffff, unlockingBytecode: new Uint8Array(),
      })),
      outputs: payments.map(([owner, value]) => ({ lockingBytecode: p2pkh(owner), valueSatoshis: BigInt(value) })),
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

  const vectors = [];
  for (const [name, owners, payments] of [
    ['one input', [0], [[2, 60_000], [0, 39_000]]],
    ['three inputs on two keys', [0, 1, 0], [[2, 150_000], [0, 177_000]]],
  ]) {
    const plain = spend(owners, payments, ALL_FORKID);
    if (!runs(cash, plain) || !runs(ecash, plain)) throw new Error(`${name}: a plain fork-id spend is valid on both`);
    const bound = spend(owners, payments, ALL_FORKID_UTXOS);
    const verdict = cash.verify({ sourceOutputs: bound.sourceOutputs, transaction: bound.transaction });
    if (verdict !== true) throw new Error(`${name}: ${verdict}`);
    if (runs(ecash, bound)) throw new Error(`${name}: valid on eCash too`);
    const understated = bound.sourceOutputs.map((output, index) => (index === owners.length - 1
      ? { ...output, valueSatoshis: output.valueSatoshis - 1n } : output));
    if (runs(cash, { ...bound, sourceOutputs: understated })) throw new Error(`${name}: an amount is not committed`);
    const raw = lib.encodeTransactionBCH(bound.transaction);
    vectors.push({
      name,
      inputs: bound.inputs.map(({ owner, ...input }) => ({ ...input, script: hex(p2pkh(owner)), key: hex(keys[owner]) })),
      outputs: payments.map(([owner, value]) => ({ script: hex(p2pkh(owner)), value })),
      sequence: 0xffffffff,
      raw: hex(raw),
      txid: lib.hashTransaction(raw),
    });
  }
  const { version } = JSON.parse(fs.readFileSync(`${__dirname}/node_modules/@bitauth/libauth/package.json`, 'utf8'));
  fs.writeFileSync('core/tests/fixtures/bitcoin-cash-transactions.json', `${JSON.stringify({
    provenance: `@bitauth/libauth ${version}, run in its Bitcoin Cash and eCash virtual machines`, vectors,
  }, null, 2)}\n`);
})();
