// Independent TRON account-permission multisig vectors, for core/tests/fixtures/tron-multisig.json.
// node tests/vectors/generate-tron-multisig-vectors.cjs
//
// Three BIP-39 test phrases, each at m/44'/195'/0'/0/0 (TronWeb.fromMnemonic),
// share the first phrase's account: its owner permission is 2-of-3 over all
// three keys and its active permission (id 2) is 2-of-2 over the other two,
// allowed TransferContract, TransferAssetContract and TriggerSmartContract.
// TronWeb's own protobuf (utils.transaction.txJsonToPb) serializes a TRX
// payment under the active and the owner permission and a TRC-20 and a
// TRC-10 transfer under the active one, and each is read back as TronWeb
// reads it (`decoded`); each key signs every transaction with
// utils.crypto.signTransaction (secp256k1 over sha256(raw_data), RFC 6979,
// v 27/28). Nothing touches a node. A hand-written protobuf reader checks
// where Permission_id lands, and ethers' SigningKey re-signs every digest.
// `malformed` holds what an ordinary transfer is not, serialized by the
// same protobuf: other call data (approve, transferFrom, a longer call, an
// address word keeping its 0x41 prefix), TRX or a TRC-10 token sent with
// the call, two contracts, a memo, a provider, a lifetime past a day,
// TronWeb's default 150 TRX fee_limit, and a transfer on a contract no
// token list names.
// The operations bitmap follows java-tron's
// chainbase/src/main/java/org/tron/common/utils/WalletUtil.java
// checkPermissionOperations: contract type n is bit (n % 8) of byte n / 8.
// The account is shaped as java-tron's framework JsonFormat prints a
// visible:true POST /wallet/getaccount (Util.printAccount): fields in field
// number order, proto3 defaults omitted (so the owner permission has no type
// or id), addresses in base58, operations in hex, int64 as JSON numbers.
const fs = require('node:fs');
const crypto = require('node:crypto');
const { TronWeb, utils } = require('tronweb');

const PHRASES = [
  'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about',
  'legal winner thank year wave sausage worth useful legal winner thank yellow',
  'letter advice cage absurd amount doctor acoustic avoid letter advice cage above',
];
const PATH = "m/44'/195'/0'/0/0";
const RECIPIENT = 'TXYZopYRdj2D9XRtbG411XZZ3kM5VkAeBf';
const USDT = 'TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t';
// BTTOLD, a TRC-10 token by its asset ID.
const TRC10_ID = '1002000';
const BLOCK = { number: 66000000, id: '0000000003ef1480' + '7c'.repeat(24), timestamp_ms: 1760000000000 };
const ACTIVE_ID = 2;
const ACTIVE_CONTRACT_TYPES = { TransferContract: 1, TransferAssetContract: 2, TriggerSmartContract: 31 };

function check(condition, message) {
  if (!condition) throw new Error(message);
}

const keys = PHRASES.map((phrase) => {
  const account = TronWeb.fromMnemonic(phrase, PATH);
  check(account.address === TronWeb.address.fromPrivateKey(account.privateKey.slice(2)), 'address');
  return { address: account.address, hex: TronWeb.address.toHex(account.address).toLowerCase(),
    private_key: account.privateKey.replace(/^0x/, '') };
});
const owner = keys[0];

function operations(types) {
  const bytes = Buffer.alloc(32);
  for (const type of types) bytes[type >> 3] |= 1 << (type & 7);
  return bytes.toString('hex');
}
// TRON's own worked example (developers.tron.network/docs/multi-signature):
// TransferContract, VoteWitnessContract and FreezeBalanceV2Contract.
check(operations([1, 4, 54]) === '1200000000004000000000000000000000000000000000000000000000000000', 'operations');

// The block's last two height bytes and the id's bytes 8..16.
const height = Buffer.alloc(8);
height.writeBigUInt64BE(BigInt(BLOCK.number));
check(BLOCK.id.startsWith(height.toString('hex')), 'block id');
const reference = { ref_block_bytes: height.subarray(6).toString('hex'), ref_block_hash: BLOCK.id.slice(16, 32) };

// A protobuf message's top-level fields, enough to read raw_data.
function fields(hex) {
  const bytes = Buffer.from(hex, 'hex');
  let at = 0;
  const varint = () => {
    let value = 0n;
    for (let shift = 0n; ; shift += 7n) {
      const byte = bytes[at++];
      value |= BigInt(byte & 0x7f) << shift;
      if (byte < 0x80) return value;
    }
  };
  const out = [];
  while (at < bytes.length) {
    const tag = Number(varint());
    const [number, wire] = [tag >> 3, tag & 7];
    if (wire === 0) out.push({ number, value: varint() });
    else if (wire === 2) {
      const length = Number(varint());
      out.push({ number, hex: bytes.subarray(at, at + length).toString('hex') });
      at += length;
    } else throw new Error(`wire type ${wire}`);
  }
  return out;
}

function word(hex) {
  return hex.padStart(64, '0');
}
const trc20Data = 'a9059cbb' + word(TronWeb.address.toHex(RECIPIENT).slice(2)) + word((1234567).toString(16));

const CASES = [
  { name: 'trx_active', permission_id: ACTIVE_ID, expiration: BLOCK.timestamp_ms + 3600000,
    contract: { type: 'TransferContract', value: {
      owner_address: owner.hex, to_address: TronWeb.address.toHex(RECIPIENT).toLowerCase(), amount: 1000000 } } },
  { name: 'trx_owner', permission_id: 0, expiration: BLOCK.timestamp_ms + 86400000,
    contract: { type: 'TransferContract', value: {
      owner_address: owner.hex, to_address: TronWeb.address.toHex(RECIPIENT).toLowerCase(), amount: 1000000 } } },
  { name: 'trc20_active', permission_id: ACTIVE_ID, expiration: BLOCK.timestamp_ms + 3600000, fee_limit: 100000000,
    contract: { type: 'TriggerSmartContract', value: {
      owner_address: owner.hex, contract_address: TronWeb.address.toHex(USDT).toLowerCase(), data: trc20Data } } },
  { name: 'trc10_active', permission_id: ACTIVE_ID, expiration: BLOCK.timestamp_ms + 3600000,
    contract: { type: 'TransferAssetContract', value: {
      owner_address: owner.hex, to_address: TronWeb.address.toHex(RECIPIENT).toLowerCase(),
      asset_name: Buffer.from(TRC10_ID).toString('hex'), amount: 5 } } },
];

const transactions = CASES.map((c) => {
  const contract = {
    type: c.contract.type,
    parameter: { value: c.contract.value, type_url: `type.googleapis.com/protocol.${c.contract.type}` },
  };
  // java-tron prints a zero Permission_id by leaving it out.
  if (c.permission_id) contract.Permission_id = c.permission_id;
  const rawData = { ...reference, expiration: c.expiration, contract: [contract], timestamp: BLOCK.timestamp_ms };
  if (c.fee_limit) rawData.fee_limit = c.fee_limit;
  const transaction = { visible: false, raw_data: rawData };
  const protobuf = utils.transaction.txJsonToPb(transaction);
  const rawHex = utils.transaction.txPbToRawDataHex(protobuf).toLowerCase();
  const txID = utils.transaction.txPbToTxID(protobuf).replace(/^0x/, '').toLowerCase();
  check(txID === crypto.createHash('sha256').update(Buffer.from(rawHex, 'hex')).digest('hex'), 'txID');

  // raw_data: 1 ref_block_bytes, 4 ref_block_hash, 8 expiration, 11 contract,
  // 14 timestamp, 18 fee_limit; Contract: 1 type, 2 parameter, 5 Permission_id.
  const raw = fields(rawHex);
  check(JSON.stringify(raw.map((f) => f.number)) === JSON.stringify(c.fee_limit ? [1, 4, 8, 11, 14, 18] : [1, 4, 8, 11, 14]),
    `${c.name}: raw_data fields`);
  check(raw[0].hex === reference.ref_block_bytes && raw[1].hex === reference.ref_block_hash, 'reference');
  check(raw[2].value === BigInt(c.expiration) && raw[4].value === BigInt(BLOCK.timestamp_ms), 'times');
  const inner = fields(raw[3].hex);
  const permission = inner.find((f) => f.number === 5);
  check(c.permission_id ? permission.value === BigInt(c.permission_id) && raw[3].hex.endsWith('28' + c.permission_id.toString(16).padStart(2, '0'))
    : permission === undefined, `${c.name}: Permission_id`);
  if (!c.permission_id) {
    const explicit = utils.transaction.txJsonToPb({ visible: false, raw_data: { ...rawData,
      contract: [{ ...contract, Permission_id: 0 }] } });
    check(utils.transaction.txPbToRawDataHex(explicit).toLowerCase() === rawHex, 'Permission_id 0 is the default');
  }

  const signatures = keys.map((key) => {
    const signed = utils.crypto.signTransaction(key.private_key, { txID, raw_data: rawData, raw_data_hex: rawHex });
    const signature = signed.signature[0].toLowerCase();
    check(signature.length === 130 && ['1b', '1c'].includes(signature.slice(-2)), 'signature shape');
    check(utils.crypto.ecRecover(txID, signature).toLowerCase() === key.hex, 'recovery');
    const again = new utils.ethersUtils.SigningKey('0x' + key.private_key).sign('0x' + txID).serialized;
    check(again.slice(2) === signature, 'ethers signature');
    return { address: key.address, signature };
  });
  return {
    name: c.name,
    permission_id: c.permission_id,
    raw_data: rawData,
    raw_data_hex: rawHex,
    txID,
    signatures,
  };
});

// TronWeb's own ABI encoder writes the TRC-20 transfer's parameters as the
// hand-written word() does: the address with its 0x41 prefix dropped, so
// the word's 12 leading bytes are zero (utils/abi.js _addressToHex).
check('a9059cbb' + utils.abi.encodeParams(['address', 'uint256'], [RECIPIENT, 1234567]).slice(2) === trc20Data,
  'TronWeb encodes transfer(address,uint256) as word() does');
const selector = (signature) => utils.ethersUtils.keccak256(Buffer.from(signature)).slice(2, 10);
check(selector('transfer(address,uint256)') === 'a9059cbb', 'transfer selector');

// What TronWeb decodes each transaction as: its contract
// (utils.transaction.DeserializeTransaction, TriggerSmartContract only)
// and its call's parameters (utils.abi.decodeParams), or for a
// TransferContract, which DeserializeTransaction does not read, the
// TronWebProto message itself.
function tronwebDecoded(rawHex) {
  const raw = globalThis.TronWebProto.Transaction.raw.deserializeBinary(Buffer.from(rawHex, 'hex'));
  check(raw.getContractList().length === 1, 'one contract');
  const contract = raw.getContractList()[0];
  const common = { expiration: raw.getExpiration(), timestamp: raw.getTimestamp(), fee_limit: raw.getFeeLimit(),
    permission_id: contract.getPermissionId() };
  const base58 = (bytes) => TronWeb.address.fromHex(Buffer.from(bytes).toString('hex'));
  if (contract.getType() === 1) {
    const value = globalThis.TronWebProto.TransferContract.deserializeBinary(contract.getParameter().getValue());
    return { ...common, type: 'TransferContract', owner: base58(value.getOwnerAddress_asU8()),
      to: base58(value.getToAddress_asU8()), amount: String(value.getAmount()) };
  }
  if (contract.getType() === 2) {
    const value = globalThis.TronWebProto.TransferAssetContract.deserializeBinary(contract.getParameter().getValue());
    return { ...common, type: 'TransferAssetContract', owner: base58(value.getOwnerAddress_asU8()),
      asset_id: Buffer.from(value.getAssetName_asU8()).toString(), to: base58(value.getToAddress_asU8()),
      amount: String(value.getAmount()) };
  }
  const decoded = utils.transaction.DeserializeTransaction('TriggerSmartContract', rawHex);
  check(decoded.data === '' && decoded.scripts === '' && decoded.auths.length === 0, 'no memo, scripts or auths');
  const value = decoded.contract[0].parameter.value;
  check(value.call_value === 0 && value.call_token_value === 0 && value.token_id === 0, 'no value with the call');
  const data = value.data.toLowerCase();
  check(data.length === 136 && data.slice(0, 8) === 'a9059cbb', 'a transfer');
  const { _to, _value } = utils.abi.decodeParams(['_to', '_value'], ['address', 'uint256'], data, true);
  return { ...common, type: 'TriggerSmartContract', owner: TronWeb.address.fromHex(value.owner_address),
    contract: TronWeb.address.fromHex(value.contract_address), to: TronWeb.address.fromHex(_to), amount: _value.toString() };
}
for (const transaction of transactions) transaction.decoded = tronwebDecoded(transaction.raw_data_hex);

// Transactions that are not one TRX or TRC-20 transfer as an ordinary
// wallet writes it, each serialized by TronWeb's own protobuf
// (txJsonToPb, then the TronWebProto message where the JSON form cannot
// say it), under the active permission an hour before expiring unless
// stated. `refused_by` names where core refuses each: `decode` reads the
// bytes alone, `review` holds them to the account and its token list.
const NOT_A_TOKEN = TronWeb.address.fromHex('41' + crypto.createHash('sha256').update('a contract no token list names').digest('hex').slice(0, 40));
const recipientWord = word(TronWeb.address.toHex(RECIPIENT).slice(2));
const amountWord = word((1234567).toString(16));
const triggerValue = (overrides = {}) => ({
  owner_address: owner.hex, contract_address: TronWeb.address.toHex(USDT).toLowerCase(), data: trc20Data, ...overrides });
const transferValue = (overrides = {}) => ({
  owner_address: owner.hex, to_address: TronWeb.address.toHex(RECIPIENT).toLowerCase(), amount: 1000000, ...overrides });
const assetValue = (overrides = {}) => ({ ...CASES[3].contract.value, ...overrides });
function variant(name, refusedBy, why, { type = 'TriggerSmartContract', value = triggerValue(),
  expiration = BLOCK.timestamp_ms + 3600000, fee_limit = type === 'TriggerSmartContract' ? 100000000 : 0, memo, edit } = {}) {
  const contract = { type, parameter: { value, type_url: `type.googleapis.com/protocol.${type}` }, Permission_id: ACTIVE_ID };
  const rawData = { ...reference, expiration, contract: [contract], timestamp: BLOCK.timestamp_ms };
  if (fee_limit) rawData.fee_limit = fee_limit;
  if (memo) rawData.data = Buffer.from(memo).toString('hex');
  const pb = utils.transaction.txJsonToPb({ visible: false, raw_data: rawData });
  if (edit) {
    const raw = pb.getRawData();
    edit(raw);
    pb.setRawData(raw);
  }
  return { name, refused_by: refusedBy, why, raw_data_hex: utils.transaction.txPbToRawDataHex(pb).toLowerCase() };
}
const secondContract = (raw) => raw.addContract(raw.getContractList()[0].cloneMessage());
const tronwebFeeLimit = new TronWeb({ fullHost: 'http://127.0.0.1:1' }).feeLimit;
check(tronwebFeeLimit === 150000000, 'TronWeb signs a contract call with a 150 TRX fee_limit unless told otherwise');
const prefixedWord = 'a9059cbb' + word(TronWeb.address.toHex(RECIPIENT)) + amountWord;
let prefixedDecodes = true;
try {
  utils.abi.decodeParams(['_to', '_value'], ['address', 'uint256'], prefixedWord, true);
} catch {
  prefixedDecodes = false;
}
check(!prefixedDecodes, "TronWeb's ABI decoder refuses an address word that keeps its 0x41 prefix");
const malformed = [
  variant('extra_word', 'decode', 'call data one word longer than transfer(address,uint256)',
    { value: triggerValue({ data: trc20Data + word('0') }) }),
  variant('extra_byte', 'decode', 'call data one byte longer than transfer(address,uint256)',
    { value: triggerValue({ data: trc20Data + '00' }) }),
  variant('approve', 'decode', 'approve(address,uint256): the same length as a transfer',
    { value: triggerValue({ data: selector('approve(address,uint256)') + recipientWord + amountWord }) }),
  variant('transfer_from', 'decode', 'transferFrom(address,address,uint256)',
    { value: triggerValue({ data: selector('transferFrom(address,address,uint256)') + word(owner.hex.slice(2)) + recipientWord + amountWord }) }),
  variant('prefixed_address_word', 'decode', "the recipient's word keeps the 0x41 prefix, which TronWeb's decoder refuses",
    { value: triggerValue({ data: prefixedWord }) }),
  variant('zero_amount', 'decode', 'a transfer of nothing',
    { value: triggerValue({ data: 'a9059cbb' + recipientWord + word('0') }) }),
  variant('amount_past_u128', 'decode', 'an amount of 2^128',
    { value: triggerValue({ data: 'a9059cbb' + recipientWord + word('1' + '0'.repeat(32)) }) }),
  variant('call_value', 'decode', 'TRX sent with the call', { value: triggerValue({ call_value: 1 }) }),
  variant('call_token_value', 'decode', 'a TRC-10 token sent with the call',
    { value: triggerValue({ call_token_value: 1, token_id: 1002000 }) }),
  variant('two_contracts', 'decode', 'two contracts in one transaction', { edit: secondContract }),
  variant('memo', 'decode', 'raw_data.data, a memo', { memo: 'hi' }),
  variant('provider', 'decode', 'Contract.provider set',
    { edit: (raw) => raw.getContractList()[0].setProvider(Buffer.from(owner.hex, 'hex')) }),
  variant('lifetime_past_a_day', 'decode', 'expiring a day and a millisecond after its timestamp',
    { expiration: BLOCK.timestamp_ms + 86400001 }),
  variant('expires_at_timestamp', 'decode', 'expiring at its own timestamp', { expiration: BLOCK.timestamp_ms }),
  variant('trx_fee_limit', 'decode', 'a TRX transfer carrying a fee_limit',
    { type: 'TransferContract', value: transferValue(), fee_limit: 1 }),
  variant('trx_two_contracts', 'decode', 'two TRX transfers in one transaction',
    { type: 'TransferContract', value: transferValue(), edit: secondContract }),
  variant('trx_zero_amount', 'decode', 'a TRX transfer of nothing',
    { type: 'TransferContract', value: transferValue({ amount: 0 }) }),
  variant('trx_memo', 'decode', 'a TRX transfer with a memo',
    { type: 'TransferContract', value: transferValue(), memo: 'hi' }),
  variant('trc10_fee_limit', 'decode', 'a TRC-10 transfer carrying a fee_limit',
    { type: 'TransferAssetContract', value: assetValue(), fee_limit: 1 }),
  variant('trc10_two_contracts', 'decode', 'two TRC-10 transfers in one transaction',
    { type: 'TransferAssetContract', value: assetValue(), edit: secondContract }),
  variant('trc10_zero_amount', 'decode', 'a TRC-10 transfer of nothing',
    { type: 'TransferAssetContract', value: assetValue({ amount: 0 }) }),
  variant('trc10_memo', 'decode', 'a TRC-10 transfer with a memo',
    { type: 'TransferAssetContract', value: assetValue(), memo: 'hi' }),
  variant('trc10_padded_id', 'decode', 'an asset ID written with a leading zero',
    { type: 'TransferAssetContract', value: assetValue({ asset_name: Buffer.from('0' + TRC10_ID).toString('hex') }) }),
  variant('trc10_to_owner', 'decode', 'a TRC-10 transfer to its sender',
    { type: 'TransferAssetContract', value: assetValue({ to_address: owner.hex }) }),
  variant('tronweb_default_fee_limit', 'review', "TronWeb's default fee_limit, above the 100 TRX an ordinary token transfer is signed with",
    { fee_limit: tronwebFeeLimit }),
  variant('untracked_contract', 'review', 'transfer(address,uint256) on a contract no token list names',
    { value: triggerValue({ contract_address: TronWeb.address.toHex(NOT_A_TOKEN).toLowerCase() }) }),
];
for (const vector of malformed) {
  const raw = fields(vector.raw_data_hex);
  check(raw.filter((f) => f.number === 11).length === (vector.name.includes('two_contracts') ? 2 : 1), `${vector.name}: contracts`);
}
// Read back as TronWeb reads them: the review-refused two are ordinary
// transfers to TronWeb; the decode-refused calls carry what they say.
for (const name of ['tronweb_default_fee_limit', 'untracked_contract']) {
  const decoded = tronwebDecoded(malformed.find((v) => v.name === name).raw_data_hex);
  check(decoded.to === RECIPIENT && decoded.amount === '1234567', `${name}: a transfer`);
}
check(utils.transaction.DeserializeTransaction('TriggerSmartContract', malformed.find((v) => v.name === 'call_value').raw_data_hex)
  .contract[0].parameter.value.call_value === 1, 'call_value read back');

const activeOperations = operations(Object.values(ACTIVE_CONTRACT_TYPES));
const account = {
  address: owner.address,
  balance: 50000000,
  create_time: 1750000000000,
  owner_permission: {
    permission_name: 'owner',
    threshold: 2,
    keys: keys.map((k) => ({ address: k.address, weight: 1 })),
  },
  active_permission: [{
    type: 'Active',
    id: ACTIVE_ID,
    permission_name: 'active',
    threshold: 2,
    operations: activeOperations,
    keys: keys.slice(1).map((k) => ({ address: k.address, weight: 1 })),
  }],
};

fs.writeFileSync('core/tests/fixtures/tron-multisig.json', JSON.stringify({
  provenance: 'tronweb 6.0.4 official protobuf and crypto, generated offline (tests/vectors/generate-tron-multisig-vectors.cjs)',
  sources: [
    'https://github.com/tronprotocol/java-tron/blob/develop/protocol/src/main/protos/core/Tron.proto',
    'https://github.com/tronprotocol/java-tron/blob/develop/chainbase/src/main/java/org/tron/common/utils/WalletUtil.java',
    'https://github.com/tronprotocol/java-tron/blob/develop/chainbase/src/main/java/org/tron/core/capsule/TransactionCapsule.java',
    'https://github.com/tronprotocol/java-tron/blob/develop/framework/src/main/java/org/tron/core/services/http/JsonFormat.java',
    'https://developers.tron.network/docs/multi-signature',
    'https://github.com/tronprotocol/java-tron/blob/develop/protocol/src/main/protos/core/contract/smart_contract.proto',
    'https://github.com/tronprotocol/java-tron/blob/develop/framework/src/main/java/org/tron/core/db/Manager.java',
    'https://github.com/tronprotocol/java-tron/blob/develop/common/src/main/java/org/tron/core/Constant.java',
  ],
  phrases: PHRASES,
  path: PATH,
  keys,
  account: owner.address,
  block: BLOCK,
  reference,
  recipient: RECIPIENT,
  trc20_contract: USDT,
  permission_id_encoding: 'Transaction.Contract field 5 (int32 Permission_id) as a varint after field 2 (parameter): tag 0x28, then the id (0x28 0x02 for 2). Proto3 omits a zero, so Permission_id 0 (owner) serializes exactly as a contract without one.',
  operations: {
    contract_types: ACTIVE_CONTRACT_TYPES,
    rule: 'contract type n is bit (n % 8), least significant first, of byte n / 8 of 32 (java-tron WalletUtil.checkPermissionOperations)',
    hex: activeOperations,
  },
  getaccount_note: 'Only the fields these vectors need; balance and create_time are illustrative. A live response carries more (account_resource, frozenV2, ...), also in field-number order.',
  getaccount: account,
  transactions,
  untracked_contract: NOT_A_TOKEN,
  malformed,
}, null, 2) + '\n');
