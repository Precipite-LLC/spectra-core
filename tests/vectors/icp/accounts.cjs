// ICP account identifiers and neuron subaccounts for the generators, checked
// on load against the values dfinity/icp-js-canisters' own tests expect
// (packages/canisters/src at 844e6a6ccb95d4576c483186a9404f3abfce12c3:
// ledger/icp/account_identifier.spec.ts and nns/utils/neurons.utils.spec.ts).
// None of the installed @dfinity packages computes either.
const crypto = require('node:crypto');
const { crc32 } = require('node:zlib');
const { Principal } = require('@dfinity/principal');

const GOVERNANCE = Principal.fromText('rrkah-fqaaa-aaaaa-aaaaq-cai');

// CRC-32 of the hash, then SHA-224 of "\x0aaccount-id", the principal and the
// subaccount.
function accountIdentifier(principal, subaccount = Buffer.alloc(32)) {
  const hash = crypto.createHash('sha224')
    .update('\x0aaccount-id').update(principal.toUint8Array()).update(subaccount).digest();
  const checksum = Buffer.alloc(4);
  checksum.writeUInt32BE(crc32(hash));
  return Buffer.concat([checksum, hash]);
}

// SHA-256 of "\x0cneuron-stake", the controller and the nonce, big-endian.
function neuronSubaccount(controller, nonce) {
  const index = Buffer.alloc(8);
  index.writeBigUInt64BE(nonce);
  return crypto.createHash('sha256')
    .update('\x0cneuron-stake').update(controller.toUint8Array()).update(index).digest();
}

const numbered = (index) => Buffer.concat([Buffer.alloc(31), Buffer.from([index])]);
const PRINCIPAL = Principal.fromText('bwz3t-ercuj-owo6s-4adfr-sbu4o-l72hg-kfhc5-5sapm-tj6bn-3scho-uqe');
for (const [bytes, expected] of [
  [accountIdentifier(PRINCIPAL), 'df4ad42194201b15ecbbe66ff68559a126854d8141fd935c5bd53433c2fb28d4'],
  [accountIdentifier(PRINCIPAL, numbered(1)), '16c3ca805340f0e426023bea907488100f93d5e2a654644d5d6881c7a7b2071e'],
  [accountIdentifier(PRINCIPAL, numbered(255)), 'f9d8833b97d142d888d00606e2cadec4e70b9798d71c35091a20daaa14082e67'],
  [neuronSubaccount(Principal.fromText('6czrj-7isge-rrema'), 123123123n), '21c6b6f1c9be307a956fd950687037203c6ceb3557ae5cc49b52010d4497b2d3'],
  [accountIdentifier(GOVERNANCE, neuronSubaccount(Principal.fromText('jl4mq-2sfmr-lekya'), 456456456n)), '2a8523d6488286c937f25a855cc74e640da7115824eb6c78d89d503a37e6b3d8'],
]) {
  if (bytes.toString('hex') !== expected) throw new Error(`ICP account ${expected}`);
}

module.exports = { GOVERNANCE, accountIdentifier, neuronSubaccount };
