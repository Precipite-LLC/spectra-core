// Independent Cardano native-script multisig accounts and transactions, for
// core/tests/fixtures/cardano-multisig.json.
// node tests/vectors/generate-cardano-multisig-vectors.cjs
//
// Three BIP-39 test phrases are the cosigners, each with its CIP-1854 shared
// payment key at m/1854'/1815'/0'/0/0 (Icarus root from the phrase's entropy,
// empty password). cardano-serialization-lib builds three native scripts from
// those key hashes — 2-of-3, all-of-two-keys-before-a-slot, and any-of-two —
// from its constructors, each recorded beside its cardano-cli JSON with its
// hash and its enterprise address on mainnet and Preprod. (CSL's own
// cardano-cli JSON reader, ScriptSchema.Node, is unimplemented and panics.)
// It then builds a spend from the 2-of-3 address and one from the
// time-locked address, signs each body hash with the cosigners' leaf keys and
// attaches the script to the witness set. Ed25519 is deterministic, so the
// signed transactions compare byte for byte. @noble/hashes recomputes every
// key hash, script hash (blake2b-224 over 0x00 || script CBOR) and body hash
// as a check on CSL's.
//
// `evaluation` holds native scripts, each built by CSL into its CBOR and
// hash, with sets of signing keys and validity intervals. CSL evaluates no
// native script (`NativeScript.get_required_signers` lists the keys a script
// names), so whether each holds is taken from cardano-ledger: the key-only
// cases are the multi-signature cases of its Shelley test suite
// (eras/shelley/test-suite/test/Test/Cardano/Ledger/Shelley/RulesTests.hs and
// MultiSigExamples.hs, the Alice/Bob/Carl/Daria scripts as k0-k3), each
// recorded with the outcome that test asserts; the rest are judged by
// `evalTimelock` below, transcribed from cardano-ledger's
// eras/allegra/impl/src/Cardano/Ledger/Allegra/Scripts.hs, which also checks
// the test-suite outcomes. `fewest` is the smallest set of distinct keys
// whose signatures satisfy the script within the interval, found by trying
// every set.
//
// `addresses` holds every CIP-19 Shelley address type (0-7), the reward
// types (14, 15) and Icarus Byron addresses, on mainnet and Preprod (Byron
// protocol magic 764824073, which CSL writes as no magic attribute, and 1),
// each as CSL encodes it, its header, CSL's network id and, for Byron, its
// protocol magic.
//
// `asset_spend` is a spend from the 2-of-3 address whose input holds native
// assets of two policies, the change returning every one to the script, and
// `asset_payment` one that pays part of one asset out with the least ADA its
// output holds, the change returning the rest; each with CSL's minimum ADA
// for the outputs that hold assets.
const fs = require('node:fs');
const bip39 = require('bip39');
const { blake2b } = require('@noble/hashes/blake2b');
const C = require('@emurgo/cardano-serialization-lib-nodejs');

const PHRASES = [
  'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about',
  'legal winner thank year wave sausage worth useful legal winner thank yellow',
  'letter advice cage absurd amount doctor acoustic avoid letter advice cage above',
];
const RECIPIENT = 'addr1qx2fxv2umyhttkxyxp8x0dlpdt3k6cwng5pxj3jhsydzer3n0d3vllmyqwsx5wktcd8cc3sq835lu7drv2xwl2wywfgse35a3x';
const NETWORKS = [['cardano', 1], ['cardano-preprod', 0]];

const hex = (bytes) => Buffer.from(bytes).toString('hex');
const harden = (n) => 0x80000000 + n;
const check = (condition, message) => { if (!condition) throw new Error(message); };
const blake224 = (bytes) => hex(blake2b(bytes, { dkLen: 28 }));
const blake256 = (bytes) => hex(blake2b(bytes, { dkLen: 32 }));

const cosigners = PHRASES.map((phrase) => {
  const root = C.Bip32PrivateKey.from_bip39_entropy(Buffer.from(bip39.mnemonicToEntropy(phrase), 'hex'), Buffer.alloc(0));
  const account = root.derive(harden(1854)).derive(harden(1815)).derive(harden(0));
  const leaf = account.derive(0).derive(0);
  const publicKey = leaf.to_public().to_raw_key();
  const keyHash = publicKey.hash().to_hex();
  check(keyHash === blake224(publicKey.as_bytes()), 'key hash');
  const accountPublic = account.to_public();
  return {
    phrase,
    account_path: "m/1854'/1815'/0'",
    // CSL has no acct_shared_xvk bech32 encoder: the 64-byte extended public
    // key (public key || chain code).
    account_xvk: hex(accountPublic.as_bytes()),
    path: "m/1854'/1815'/0'/0/0",
    public_key: hex(publicKey.as_bytes()),
    key_hash: keyHash,
    // The 64-byte extended private key kL || kR, without the chain code.
    private_key: hex(leaf.to_raw_key().as_bytes()),
    signer: leaf.to_raw_key(),
  };
});

const sig = (index) => ({ type: 'sig', keyHash: cosigners[index].key_hash });
const SCRIPTS = [
  ['s1', { type: 'atLeast', required: 2, scripts: [sig(0), sig(1), sig(2)] }],
  ['s2', { type: 'all', scripts: [sig(0), sig(1), { type: 'before', slot: 90000000 }] }],
  ['s3', { type: 'any', scripts: [sig(2), sig(1)] }],
];

// The script from CSL's constructors, read off its cardano-cli JSON.
function construct(json) {
  const list = (scripts) => {
    const native = C.NativeScripts.new();
    for (const script of scripts) native.add(construct(script));
    return native;
  };
  switch (json.type) {
    case 'sig': return C.NativeScript.new_script_pubkey(C.ScriptPubkey.new(C.Ed25519KeyHash.from_hex(json.keyHash)));
    case 'all': return C.NativeScript.new_script_all(C.ScriptAll.new(list(json.scripts)));
    case 'any': return C.NativeScript.new_script_any(C.ScriptAny.new(list(json.scripts)));
    case 'atLeast': return C.NativeScript.new_script_n_of_k(C.ScriptNOfK.new(json.required, list(json.scripts)));
    case 'before': return C.NativeScript.new_timelock_expiry(C.TimelockExpiry.new_timelockexpiry(C.BigNum.from_str(String(json.slot))));
    case 'after': return C.NativeScript.new_timelock_start(C.TimelockStart.new_timelockstart(C.BigNum.from_str(String(json.slot))));
    default: throw new Error(`unknown script type ${json.type}`);
  }
}

const scripts = Object.fromEntries(SCRIPTS.map(([name, json]) => {
  const native = construct(json);
  const cbor = hex(native.to_bytes());
  check(cbor === hex(C.NativeScript.from_bytes(native.to_bytes()).to_bytes()), `${name}: CBOR round trip`);
  const hash = native.hash().to_hex();
  check(hash === blake224(Buffer.concat([Buffer.from([0x00]), native.to_bytes()])), `${name}: script hash`);
  const addresses = Object.fromEntries(NETWORKS.map(([chain, network]) => {
    const address = C.EnterpriseAddress.new(network, C.Credential.from_scripthash(native.hash())).to_address();
    check(address.to_bytes()[0] === (0x70 | network), `${name}: enterprise script header`);
    return [chain, { address: address.to_bech32(), bytes: hex(address.to_bytes()) }];
  }));
  return [name, { json, cbor, hash, addresses, native }];
}));

function spend(name, scriptName, input, outputs, fee, ttl, signerSets) {
  const script = scripts[scriptName];
  const inputs = C.TransactionInputs.new();
  inputs.add(C.TransactionInput.new(C.TransactionHash.from_hex(input.tx_hash), input.tx_index));
  const txOutputs = C.TransactionOutputs.new();
  for (const out of outputs) {
    txOutputs.add(C.TransactionOutput.new(C.Address.from_bech32(out.address), C.Value.new(C.BigNum.from_str(out.lovelace))));
  }
  const total = outputs.reduce((sum, out) => sum + BigInt(out.lovelace), BigInt(fee));
  check(total === BigInt(input.lovelace), `${name}: inputs and outputs do not balance`);
  const body = C.TransactionBody.new_tx_body(inputs, txOutputs, C.BigNum.from_str(fee));
  body.set_ttl(C.BigNum.from_str(String(ttl)));
  const bodyBytes = body.to_bytes();
  const fixed = C.FixedTransaction.new_from_body_bytes(bodyBytes);
  const txHash = fixed.transaction_hash();
  check(txHash.to_hex() === blake256(bodyBytes), `${name}: body hash`);

  const witnesses = {};
  const signed = signerSets.map((signers) => {
    const vkeys = C.Vkeywitnesses.new();
    for (const index of signers) {
      const witness = C.make_vkey_witness(txHash, cosigners[index].signer);
      const vkey = witness.vkey().public_key();
      check(vkey.verify(txHash.to_bytes(), witness.signature()), `${name}: signature`);
      witnesses[`k${index}`] = { public_key: hex(vkey.as_bytes()), signature: witness.signature().to_hex() };
      vkeys.add(witness);
    }
    const nativeScripts = C.NativeScripts.new();
    nativeScripts.add(script.native);
    const witnessSet = C.TransactionWitnessSet.new();
    witnessSet.set_vkeys(vkeys);
    witnessSet.set_native_scripts(nativeScripts);
    const transaction = C.Transaction.new(body, witnessSet, undefined);
    const bytes = transaction.to_bytes();
    check(C.FixedTransaction.from_bytes(bytes).transaction_hash().to_hex() === txHash.to_hex(), `${name}: hash after signing`);
    check(hex(C.FixedTransaction.from_bytes(bytes).raw_body()) === hex(bodyBytes), `${name}: body bytes after signing`);
    return {
      signers: signers.map((index) => `k${index}`),
      witness_set: hex(witnessSet.to_bytes()),
      transaction: hex(bytes),
    };
  });
  return {
    name,
    script: scriptName,
    inputs: [input],
    outputs,
    fee,
    ttl,
    validity_start: null,
    body: hex(bodyBytes),
    hash: txHash.to_hex(),
    witnesses,
    signed,
  };
}

const s1Address = scripts.s1.addresses.cardano.address;
const s2Address = scripts.s2.addresses.cardano.address;
const transactions = [
  spend('s1_spend', 's1', { tx_hash: 'aa'.repeat(32), tx_index: 0, lovelace: '10000000' }, [
    { address: RECIPIENT, lovelace: '2000000' },
    { address: s1Address, lovelace: '7800000' },
  ], '200000', 50000000, [[0, 2], [0]]),
  // The script expires at slot 90000000, so the transaction's TTL must not
  // pass it.
  spend('s2_spend', 's2', { tx_hash: 'bb'.repeat(32), tx_index: 1, lovelace: '10000000' }, [
    { address: RECIPIENT, lovelace: '2000000' },
    { address: s2Address, lovelace: '7800000' },
  ], '200000', 80000000, [[0, 1]]),
];

// Whether CSL writes a set with the CBOR tag 258 (`d9 0102`): checked on a
// body and on witness sets holding only vkeys or only native scripts.
const tagged = (bytes, offset) => hex(bytes.slice(offset, offset + 3)) === 'd90102';
const onlyVkeys = C.TransactionWitnessSet.new();
const vkeys = C.Vkeywitnesses.new();
vkeys.add(C.make_vkey_witness(C.TransactionHash.from_hex(transactions[0].hash), cosigners[0].signer));
onlyVkeys.set_vkeys(vkeys);
const onlyScripts = C.TransactionWitnessSet.new();
const nativeScripts = C.NativeScripts.new();
nativeScripts.add(scripts.s1.native);
onlyScripts.set_native_scripts(nativeScripts);
const body = Buffer.from(transactions[0].body, 'hex');
check(body[0] === 0xa4 && body[1] === 0x00, 'body layout');
const encoding = {
  body_inputs_tag_258: tagged(body, 2),
  vkey_witnesses_tag_258: tagged(onlyVkeys.to_bytes(), 2),
  native_scripts_tag_258: tagged(onlyScripts.to_bytes(), 2),
};

// ── Evaluation

// cardano-ledger's evalTimelock (Allegra Scripts.hs): a set of witnessing
// key hashes and a validity interval [start, end), each end open when null.
// `lteNegInfty`: an open start fails RequireTimeStart; `ltePosInfty`: an open
// end fails RequireTimeExpire; RequireMOf stops once m parts hold, and holds
// for m <= 0.
function evalTimelock(keys, [start, end], script) {
  const go = (s) => evalTimelock(keys, [start, end], s);
  switch (script.type) {
    case 'after': return start !== null && script.slot <= start;
    case 'before': return end !== null && end <= script.slot;
    case 'sig': return keys.has(script.keyHash);
    case 'all': return script.scripts.every(go);
    case 'any': return script.scripts.some(go);
    case 'atLeast': {
      let n = script.required;
      for (const s of script.scripts) {
        if (n <= 0) break;
        if (go(s)) n -= 1;
      }
      return n <= 0;
    }
    default: throw new Error(`unknown script type ${script.type}`);
  }
}

const named = (script, found = []) => {
  if (script.type === 'sig' && !found.includes(script.keyHash)) found.push(script.keyHash);
  for (const inner of script.scripts || []) named(inner, found);
  return found;
};

// The fewest distinct keys whose signatures satisfy the script within the
// interval, every set tried; null when none does.
function fewest(script, interval) {
  const keys = named(script);
  let best = null;
  for (let mask = 0; mask < 1 << keys.length; mask += 1) {
    const set = new Set(keys.filter((_, i) => mask & (1 << i)));
    if (evalTimelock(set, interval, script) && (best === null || set.size < best)) best = set.size;
  }
  return best;
}

// Four key hashes standing for the ledger test suite's Alice, Bob, Carl and
// Daria: the cosigners' and a fourth from a fixed public key.
const K = [...cosigners.map((c) => c.key_hash), blake224(Buffer.alloc(32, 7))];
const k = (i) => ({ type: 'sig', keyHash: K[i] });
const all = (...scripts) => ({ type: 'all', scripts });
const any = (...scripts) => ({ type: 'any', scripts });
const atLeast = (required, ...scripts) => ({ type: 'atLeast', required, scripts });
const after = (slot) => ({ type: 'after', slot });
const before = (slot) => ({ type: 'before', slot });
const OPEN = [null, null];

// [name, source, script, [[signers, interval, ledger outcome or undefined]]]
const LEDGER = 'cardano-ledger Shelley RulesTests.hs';
const EVALUATIONS = [
  ['alice_only', `${LEDGER} testAliceSignsAlone, testAliceDoesntSign, testEverybodySigns`, k(0), [
    [[0], OPEN, true], [[1, 2, 3], OPEN, false], [[0, 1, 2, 3], OPEN, true]]],
  ['alice_or_bob', `${LEDGER} testAliceOrBob, testAliceOrBob'`, any(k(0), k(1)), [
    [[0], OPEN, true], [[1], OPEN, true]]],
  ['alice_and_bob', `${LEDGER} testAliceAndBob, testAliceAndBob', testAliceAndBob''`, all(k(0), k(1)), [
    [[0, 1], OPEN, true], [[0], OPEN, false], [[1], OPEN, false]]],
  ['alice_and_bob_or_carl', `${LEDGER} testAliceAndBobOrCarl, testAliceAndBobOrCarl'`,
    atLeast(1, all(k(0), k(1)), k(2)), [[[0, 1], OPEN, true], [[2], OPEN, true]]],
  ['alice_and_bob_or_carl_and_daria', `${LEDGER} testAliceAndBobOrCarlAndDaria, testAliceAndBobOrCarlAndDaria'`,
    any(all(k(0), k(1)), all(k(2), k(3))), [[[0, 1], OPEN, true], [[2, 3], OPEN, true]]],
  ['alice_and_bob_or_carl_or_daria', `${LEDGER} testAliceAndBobOrCarlOrDaria, ', ''`,
    atLeast(1, all(k(0), k(1)), any(k(2), k(3))), [[[0, 1], OPEN, true], [[2], OPEN, true], [[3], OPEN, true]]],
  // One signature satisfies every sig naming its key.
  ['shared_key', 'evalTimelock', all(any(k(0), k(1)), any(k(0), k(2))), [
    [[0], OPEN], [[1], OPEN], [[1, 2], OPEN]]],
  ['pairs_of_three', 'evalTimelock', atLeast(2, all(k(0), k(1)), all(k(0), k(2)), all(k(1), k(2))), [
    [[0, 1], OPEN], [[0, 1, 2], OPEN]]],
  ['nested_at_least', 'evalTimelock',
    atLeast(2, atLeast(2, k(0), k(1), k(2)), atLeast(1, k(2), k(3)), all(k(0), k(3))), [
      [[0, 2], OPEN], [[0, 1, 3], OPEN], [[2, 3], OPEN], [[0, 3], OPEN]]],
  ['at_least_none', 'evalTimelock', any(atLeast(0, k(0)), k(1)), [[[], OPEN]]],
  ['any_of_none', 'evalTimelock', all(k(0), any()), [[[0], OPEN]]],
  // Time bounds against closed and open intervals.
  ['expired_branch', 'evalTimelock', any(all(k(0), before(100)), k(1)), [
    [[0], [null, 100]], [[0], [null, 101]], [[0], [50, null]], [[0], OPEN], [[1], OPEN]]],
  ['start_lowers_threshold', 'evalTimelock', atLeast(2, k(0), k(1), after(50)), [
    [[0], [50, 60]], [[0], [49, 60]], [[0], [null, 60]], [[0], [50, null]], [[0, 1], OPEN]]],
  ['shared_key_across_bounds', 'evalTimelock', any(all(k(0), before(100)), all(k(0), k(1), after(200))), [
    [[0], [10, 100]], [[0], [10, 300]], [[0, 1], [200, 300]], [[0, 1], [199, 300]]]],
  ['nested_bounds', 'evalTimelock',
    atLeast(2, any(k(0), all(k(1), before(100))), all(k(0), after(50)), atLeast(1, k(1), k(2))), [
      [[0], [50, 100]], [[1], [50, 100]], [[0, 2], [null, 100]], [[1], [10, 90]], [[0], [60, null]]]],
  ['contradiction', 'evalTimelock', all(k(0), after(100), before(50)), [[[0], [100, 50]], [[0], OPEN]]],
];

const evaluation = EVALUATIONS.map(([name, source, json, cases]) => {
  const native = construct(json);
  return {
    name,
    source,
    json,
    cbor: hex(native.to_bytes()),
    hash: native.hash().to_hex(),
    cases: cases.map(([signers, interval, ledger]) => {
      const holds = evalTimelock(new Set(signers.map((i) => K[i])), interval, json);
      if (ledger !== undefined) check(holds === ledger, `${name}: ${signers} against the ledger's test`);
      return { signers: signers.map((i) => `k${i}`), start: interval[0], end: interval[1], holds, fewest: fewest(json, interval) };
    }),
  };
});

// ── Addresses

const credential = {
  key: C.Credential.from_keyhash(C.Ed25519KeyHash.from_hex(cosigners[0].key_hash)),
  stake_key: C.Credential.from_keyhash(C.Ed25519KeyHash.from_hex(cosigners[1].key_hash)),
  script: C.Credential.from_scripthash(scripts.s1.native.hash()),
  stake_script: C.Credential.from_scripthash(scripts.s3.native.hash()),
};
// CIP-19's own pointer.
const pointer = C.Pointer.new_pointer(C.BigNum.from_str('2498243'), C.BigNum.from_str('27'), C.BigNum.from_str('3'));
const byronKey = C.Bip32PrivateKey.from_bip39_entropy(Buffer.from(bip39.mnemonicToEntropy(PHRASES[0]), 'hex'), Buffer.alloc(0))
  .derive(harden(44)).derive(harden(1815)).derive(harden(0)).derive(0).derive(0).to_public();
const MAGIC = { cardano: 764824073, 'cardano-preprod': 1 };
const addresses = NETWORKS.flatMap(([chain, network]) => {
  const shelley = [
    ['base_key_key', C.BaseAddress.new(network, credential.key, credential.stake_key)],
    ['base_script_key', C.BaseAddress.new(network, credential.script, credential.stake_key)],
    ['base_key_script', C.BaseAddress.new(network, credential.key, credential.stake_script)],
    ['base_script_script', C.BaseAddress.new(network, credential.script, credential.stake_script)],
    ['pointer_key', C.PointerAddress.new(network, credential.key, pointer)],
    ['pointer_script', C.PointerAddress.new(network, credential.script, pointer)],
    ['enterprise_key', C.EnterpriseAddress.new(network, credential.key)],
    ['enterprise_script', C.EnterpriseAddress.new(network, credential.script)],
    ['reward_key', C.RewardAddress.new(network, credential.key)],
    ['reward_script', C.RewardAddress.new(network, credential.script)],
  ].map(([kind, address]) => {
    const bytes = address.to_address().to_bytes();
    const text = address.to_address().to_bech32();
    check(hex(C.Address.from_bech32(text).to_bytes()) === hex(bytes), `${kind}: bech32 round trip`);
    return { chain, kind, header: bytes[0] >> 4, network_id: address.to_address().network_id(), text, bytes: hex(bytes) };
  });
  const byron = C.ByronAddress.icarus_from_key(byronKey, MAGIC[chain]);
  const text = byron.to_base58();
  check(hex(C.ByronAddress.from_base58(text).to_bytes()) === hex(byron.to_bytes()), 'byron: base58 round trip');
  check(byron.byron_protocol_magic() === MAGIC[chain], 'byron: protocol magic');
  return [...shelley, {
    chain,
    kind: 'byron',
    header: byron.to_bytes()[0] >> 4,
    network_id: byron.network_id(),
    protocol_magic: byron.byron_protocol_magic(),
    text,
    bytes: hex(byron.to_bytes()),
  }];
});

// ── Spends of an input holding native assets

const POLICIES = ['ab'.repeat(28), '0c'.repeat(28)];
// Names of differing lengths, so that their canonical order (shorter
// first) is not their bytes' order; an empty name too.
const HELD = [[POLICIES[0], '746f6b656e', '5'], [POLICIES[0], '', '7'], [POLICIES[0], '61', '1000000'],
  [POLICIES[1], '6e667431', '1']];
// Part of the first asset held.
const PAID = [[POLICIES[0], '746f6b656e', '3']];
const multiasset = (held) => {
  const value = C.MultiAsset.new();
  for (const [policy, name, quantity] of held) {
    const policyHash = C.ScriptHash.from_hex(policy);
    const assets = value.get(policyHash) || C.Assets.new();
    assets.insert(C.AssetName.new(Buffer.from(name, 'hex')), C.BigNum.from_str(quantity));
    value.insert(policyHash, assets);
  }
  return value;
};
const minimumAda = (address, held) => {
  const value = C.Value.new(C.BigNum.from_str('0'));
  value.set_multiasset(multiasset(held));
  return C.min_ada_for_output(
    C.TransactionOutput.new(C.Address.from_bech32(address), value),
    C.DataCost.new_coins_per_byte(C.BigNum.from_str('4310')),
  ).to_str();
};
// A spend of the input holding HELD paying `lovelace` and `paid` to the
// recipient, the change returning `returned`.
function assetSpend(lovelace, paid, returned) {
  const s1 = scripts.s1;
  const own = s1.addresses.cardano.address;
  const input = { tx_hash: 'cc'.repeat(32), tx_index: 2, lovelace: '10000000' };
  const inputs = C.TransactionInputs.new();
  inputs.add(C.TransactionInput.new(C.TransactionHash.from_hex(input.tx_hash), input.tx_index));
  const fee = '200000';
  const rest = String(BigInt(input.lovelace) - BigInt(fee) - BigInt(lovelace));
  const outputs = C.TransactionOutputs.new();
  const paidValue = C.Value.new(C.BigNum.from_str(lovelace));
  if (paid.length) paidValue.set_multiasset(multiasset(paid));
  outputs.add(C.TransactionOutput.new(C.Address.from_bech32(RECIPIENT), paidValue));
  const changeValue = C.Value.new(C.BigNum.from_str(rest));
  changeValue.set_multiasset(multiasset(returned));
  const change = C.TransactionOutput.new(C.Address.from_bech32(own), changeValue);
  outputs.add(change);
  const body = C.TransactionBody.new_tx_body(inputs, outputs, C.BigNum.from_str(fee));
  body.set_ttl(C.BigNum.from_str('50000000'));
  const bodyBytes = body.to_bytes();
  const txHash = C.FixedTransaction.new_from_body_bytes(bodyBytes).transaction_hash();
  check(txHash.to_hex() === blake256(bodyBytes), 'asset spend: body hash');
  const vkeys = C.Vkeywitnesses.new();
  for (const index of [0, 2]) vkeys.add(C.make_vkey_witness(txHash, cosigners[index].signer));
  const nativeScripts = C.NativeScripts.new();
  nativeScripts.add(s1.native);
  const witnessSet = C.TransactionWitnessSet.new();
  witnessSet.set_vkeys(vkeys);
  witnessSet.set_native_scripts(nativeScripts);
  const transaction = C.Transaction.new(body, witnessSet, undefined);
  const rows = (held) => held.map(([policy, name, quantity]) => ({ policy, name, quantity }));
  return {
    script: 's1',
    inputs: [{ ...input, assets: rows(HELD) }],
    outputs: [
      { address: RECIPIENT, lovelace, assets: rows(paid) },
      { address: own, lovelace: rest, assets: rows(returned) },
    ],
    fee,
    ttl: 50000000,
    coins_per_utxo_byte: '4310',
    ...(paid.length ? { payment_minimum_ada: minimumAda(RECIPIENT, paid) } : {}),
    change_minimum_ada: minimumAda(own, returned),
    body: hex(bodyBytes),
    hash: txHash.to_hex(),
    signers: ['k0', 'k2'],
    witness_set: hex(witnessSet.to_bytes()),
    transaction: hex(transaction.to_bytes()),
  };
}

fs.writeFileSync('core/tests/fixtures/cardano-multisig.json', JSON.stringify({
  provenance: '@emurgo/cardano-serialization-lib-nodejs 17.0.0, bip39 3.1.0, @noble/hashes 1.8.0 (tests/vectors/generate-cardano-multisig-vectors.cjs)',
  encoding,
  cosigners: cosigners.map(({ signer, ...rest }) => rest),
  scripts: Object.fromEntries(Object.entries(scripts).map(([name, { native, ...rest }]) => [name, rest])),
  recipient: { address: RECIPIENT, bytes: hex(C.Address.from_bech32(RECIPIENT).to_bytes()) },
  transactions,
  evaluation: { keys: Object.fromEntries(K.map((key, i) => [`k${i}`, key])), scripts: evaluation },
  addresses,
  asset_spend: assetSpend('2000000', [], HELD),
  asset_payment: assetSpend(minimumAda(RECIPIENT, PAID), PAID, HELD.map(([policy, name, quantity]) => (
    [policy, name, name === PAID[0][1] ? String(BigInt(quantity) - BigInt(PAID[0][2])) : quantity]))),
}, null, 2) + '\n');
