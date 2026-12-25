// Independent runestones (the Runes protocol's OP_RETURN OP_13 message) a
// rune transfer carries, and those that etch runes, for
// core/tests/fixtures/runestones.json.
// node tests/vectors/generate-runestone-vectors.cjs
//
// @magiceden-oss/runestone-lib, a port of ord's `ordinals` crate, encodes each
// transfer: one edict moving an amount of one rune to an output, and a
// pointer naming the output every rune the edicts leave unallocated goes to.
// Each script is decoded again by the same library inside a transaction of
// the outputs it names, which must read as a runestone (no cenotaph) with
// exactly that edict and pointer. Each etching's transaction is one of a
// payment and the runestone, whose places are the ones the library decodes
// from it: null where it decodes no etching.
const fs = require('node:fs');
const { encodeRunestone, tryDecodeRunestone, isRunestone } = require('@magiceden-oss/runestone-lib');

const cases = [
  // UNCOMMON•GOODS, the first rune, to the first output; the rest to the second.
  { id: '1:0', amount: '1', output: 0, pointer: 1 },
  { id: '840000:3', amount: '1000', output: 0, pointer: 1 },
  // A block and a transaction index past one byte of LEB128 each.
  { id: '840000:28', amount: '2100000000000000', output: 0, pointer: 1 },
  { id: '865193:4006', amount: '123456789012345678901234567890', output: 0, pointer: 1 },
  // The largest amount a rune can hold, 2^128 - 1.
  { id: '840000:3', amount: '340282366920938463463374607431768211455', output: 0, pointer: 1 },
  // The edict to a later output, the pointer to the first.
  { id: '2585359:1', amount: '500', output: 2, pointer: 0 },
];

const vectors = cases.map((c) => {
  const [block, tx] = c.id.split(':');
  const spec = {
    edicts: [{ id: { block: BigInt(block), tx: Number(tx) }, amount: BigInt(c.amount), output: c.output }],
    pointer: c.pointer,
  };
  const script = encodeRunestone(spec).encodedRunestone;
  // A transaction of three outputs, the runestone last.
  const vout = [
    { scriptPubKey: { hex: '0014' + '11'.repeat(20) } },
    { scriptPubKey: { hex: '0014' + '22'.repeat(20) } },
    { scriptPubKey: { hex: '0014' + '33'.repeat(20) } },
    { scriptPubKey: { hex: script.toString('hex') } },
  ];
  const decoded = tryDecodeRunestone({ vout });
  if (!decoded || !isRunestone(decoded)) throw new Error(`${c.id} does not decode as a runestone`);
  const [edict] = decoded.edicts;
  if (decoded.edicts.length !== 1 || `${edict.id.block}:${edict.id.tx}` !== c.id
    || edict.amount.toString() !== c.amount || edict.output !== c.output
    || decoded.pointer !== c.pointer) {
    throw new Error(`${c.id} decodes as another runestone`);
  }
  return { ...c, script: script.toString('hex') };
});

const terms = { cap: 1000n, amount: 100n };
const etchings = [
  { name: 'every field, two places', spec: { etching: {
    divisibility: 2, premine: 1000000n, runeName: 'SPECTRA•TEST•RUNE', symbol: 'T', terms, turbo: true } } },
  { name: 'five places, an edict and a pointer', spec: { etching: {
    divisibility: 5, premine: 100n, runeName: 'SPECTRA•TEST•RUNE' },
  edicts: [{ id: { block: 0n, tx: 0 }, amount: 100n, output: 0 }], pointer: 0 } },
  { name: 'the most places', spec: { etching: { divisibility: 38, runeName: 'SPECTRATESTRUNE', terms } } },
  { name: 'places named as none', spec: { etching: { divisibility: 0, runeName: 'SPECTRATESTRUNE', terms } } },
  { name: 'no places named', spec: { etching: { runeName: 'SPECTRATESTRUNE', symbol: 'T', premine: 7n } } },
  { name: 'a reserved rune, which names none', spec: { etching: { divisibility: 3, premine: 9n } } },
  // ord reads these places as absent, the field's tag being odd.
  { name: 'more places than there can be', script: '6a5d06020101270601' },
  { name: 'a mint, which etches nothing', spec: { mint: { block: 840000n, tx: 3 }, pointer: 0 } },
  { name: 'a transfer, which etches nothing', script: vectors[1].script },
].map(({ name, spec, script }) => {
  const runestone = script ?? encodeRunestone(spec).encodedRunestone.toString('hex');
  const scripts = ['0014' + '11'.repeat(20), runestone];
  const decoded = tryDecodeRunestone({ vout: scripts.map((hex) => ({ scriptPubKey: { hex } })) });
  if (!decoded || !isRunestone(decoded)) throw new Error(`${name} does not decode as a runestone`);
  if (spec?.etching && !decoded.etching) throw new Error(`${name} decodes without its etching`);
  const divisibility = decoded.etching ? decoded.etching.divisibility ?? 0 : null;
  if (spec?.etching && divisibility !== (spec.etching.divisibility ?? 0)) {
    throw new Error(`${name} decodes with other places`);
  }
  return { name, script: runestone, divisibility };
});

fs.writeFileSync('core/tests/fixtures/runestones.json', JSON.stringify({
  provenance: '@magiceden-oss/runestone-lib 1.0.2 (tests/vectors/generate-runestone-vectors.cjs)',
  transfers: vectors,
  etchings,
}, null, 2) + '\n');
