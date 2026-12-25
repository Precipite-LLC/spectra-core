// An ICP transfer as Rosetta's /construction/submit takes it: the ledger's
// `send_pb` argument encoded by protobufjs from the ledger's own message
// definitions, the ingress request IDs and secp256k1 signatures of the
// DFINITY SDKs, and the update and read_state envelopes in CBOR.
// node tests/vectors/generate-icp-transfer-vector.cjs
const fs = require('node:fs');
const { Cbor, requestIdOf } = require('@dfinity/agent');
const { Secp256k1KeyIdentity } = require('@dfinity/identity-secp256k1');
const { Principal } = require('@dfinity/principal');
const { accountIdentifier } = require('./icp/accounts.cjs');
// Hedera's SDK depends on it; no installed package carries the ledger's types.
const protobuf = require(require.resolve('protobufjs', { paths: [require.resolve('@hashgraph/sdk')] }));
const hex = value => Buffer.from(value).toString('hex');

// The messages of `send_pb`, without their display options:
// rs/ledger_suite/icp/proto/ic_ledger/pb/v1/types.proto in dfinity/ic at
// d068ce09863ba096a10d2adde01d6205cb68e13d.
const SendRequest = protobuf.parse(`
syntax = "proto3";
message SendRequest {
  Memo memo = 1;
  Payment payment = 2;
  Tokens max_fee = 3;
  Subaccount from_subaccount = 4;
  AccountIdentifier to = 5;
  BlockIndex created_at = 6;
  TimeStamp created_at_time = 7;
}
message Tokens { uint64 e8s = 1; }
message Payment { Tokens receiver_gets = 1; }
message BlockIndex { uint64 height = 1; }
message AccountIdentifier { bytes hash = 1; }
message Subaccount { bytes sub_account = 1; }
message Memo { uint64 memo = 1; }
message TimeStamp { uint64 timestamp_nanos = 1; }
`, { keepCase: true }).root.lookupType('SendRequest');

// Canonical CBOR key order (RFC 7049, section 3.9): shorter keys first, then
// bytewise. Rosetta reads a map in any order.
function canonical(value) {
  if (Array.isArray(value)) return value.map(canonical);
  if (value === null || typeof value !== 'object' || value instanceof Uint8Array) return value;
  return Object.fromEntries(Object.entries(value)
    .sort(([a], [b]) => a.length - b.length || (a < b ? -1 : 1))
    .map(([key, inner]) => [key, canonical(inner)]));
}

async function main() {
  const identity = Secp256k1KeyIdentity.fromSecretKey(new Uint8Array(32).fill(1));
  const owner = identity.getPrincipal();
  const transfer = {
    sender: hex(accountIdentifier(owner)),
    recipient: hex(accountIdentifier(Secp256k1KeyIdentity.fromSecretKey(new Uint8Array(32).fill(2)).getPrincipal())),
    amount: '123456789', fee: '10000', memo: '5432845643782906771',
    created_at_time_ns: '1800000000000000000', ingress_expiry_ns: '1800000240000000000',
  };
  const message = SendRequest.fromObject({
    memo: { memo: transfer.memo },
    payment: { receiver_gets: { e8s: transfer.amount } },
    max_fee: { e8s: transfer.fee },
    to: { hash: Buffer.from(transfer.recipient, 'hex') },
    created_at_time: { timestamp_nanos: transfer.created_at_time_ns },
  });
  const arg = new Uint8Array(SendRequest.encode(message).finish());

  // An IC envelope: rs/types/types/src/messages/http.rs, HttpRequestEnvelope.
  const envelope = async content => ({
    content,
    sender_pubkey: new Uint8Array(identity.getPublicKey().toDer()),
    sender_sig: new Uint8Array(await identity.sign(new Uint8Array([
      ...new TextEncoder().encode('\x0aic-request'), ...requestIdOf(content),
    ]))),
  });
  const common = { sender: owner.toUint8Array(), ingress_expiry: BigInt(transfer.ingress_expiry_ns) };
  const update = {
    request_type: 'call', canister_id: Principal.fromText('ryjl3-tyaaa-aaaaa-aaaba-cai').toUint8Array(),
    method_name: 'send_pb', arg, ...common,
  };
  const read = {
    request_type: 'read_state', ...common,
    paths: [[new TextEncoder().encode('request_status'), requestIdOf(update)]],
  };
  // SignedTransaction, Request and EnvelopePair in rs/rosetta-api/icp/src/models.rs.
  const signed = { requests: [['TRANSACTION', [{ update: await envelope(update), read_state: await envelope(read) }]]] };
  const tagged = Buffer.from(Cbor.encode(canonical(signed)));
  // The agent writes CBOR's self-description tag first; Rosetta's own bytes
  // carry none.
  if (tagged.subarray(0, 3).toString('hex') !== 'd9d9f7') throw new Error('no self-description tag');
  const fixture = {
    provenance: '@dfinity/agent, principal, identity-secp256k1 3.4.3, protobufjs 8.0.0; ledger messages of dfinity/ic d068ce09',
    private_key: '01'.repeat(32), ...transfer, argument: hex(arg), signed: hex(tagged.subarray(3)),
  };
  fs.writeFileSync('core/tests/fixtures/icp-transfer.json', JSON.stringify(fixture, null, 2) + '\n');
}
main().catch(error => { process.stderr.write(String(error) + '\n'); process.exitCode = 1; });
