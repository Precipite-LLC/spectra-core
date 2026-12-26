// Independent Safe{Wallet} multisig vectors, for core/tests/fixtures/safe-multisig.json.
// node tests/vectors/generate-safe-multisig-vectors.cjs
//
// Three BIP-39 test phrases own a Safe at a fixed address, each through its
// EVM account at m/44'/60'/0'/0/0 (viem's mnemonicToAccount). For a native
// payment, an ERC-20 transfer, a DELEGATECALL and a MultiSendCallOnly batch
// (protocol-kit's encodeMultiSendData; its ERC-20 and Permit2 calls encoded by
// viem from the functions' signatures), on Sepolia and Ethereum:
// the EIP-712 domain separator, the SafeTx struct hash and the safeTxHash,
// each owner's EIP-712 signature (v 27/28) and eth_sign signature (v 31/32),
// the owner-ascending signature bytes for two and three owners and the
// execTransaction calldata for two. Nothing touches a network: protocol-kit's
// SafeProvider gets an in-process EIP-1193 stub that answers eth_chainId and
// throws on anything else. Every hash is computed three ways (protocol-kit's
// preimageSafeTransactionHash, its generateTypedData through viem's
// hashTypedData, and a Solidity-shaped encoding of Safe.sol's
// encodeTransactionData) for 1.3.0 and 1.4.1, which hash alike; every
// signature is RFC 6979 and is recovered the way checkNSignatures recovers it.
// The singleton addresses are safe-deployments' Safe and SafeL2 for 1.3.0 and
// 1.4.1, every deployment type, per chain id, and the batch contracts its
// MultiSend and MultiSendCallOnly for the same, with the hash of the code
// each has.
//
// Changes of owners and threshold are protocol-kit's own: a Safe it reads
// from the stub gives each call's data, `prevOwner` included, and the stub
// runs each call on a model of OwnerManager.sol's linked list before the
// next, so a batch's later calls name the list its earlier ones leave.
// Deployments are protocol-kit's createSafeDeploymentTransaction and
// predicted address, both computed again with ethers. The stub answers with
// the code of core/tests/fixtures/safe-contracts.json, checked here to be
// what safe-deployments gives the hash of.
const fs = require('node:fs');
const protocolKit = require('@safe-global/protocol-kit');
const deployments = require('@safe-global/safe-deployments');
const viem = require('viem');
const ethers = require('ethers');
const { mnemonicToAccount } = require('viem/accounts');

const {
  EthSafeSignature, SafeProvider, buildSignatureBytes, encodeMultiSendData, generateEIP712Signature, generateSignature,
  generateTypedData, preimageSafeTransactionHash,
} = protocolKit;
const SafeKit = protocolKit.default;
const {
  concat, encodeAbiParameters, encodeFunctionData, erc20Abi, getAddress, hashMessage, hashTypedData, keccak256,
  parseAbi, recoverAddress, toHex,
} = viem;

const PHRASES = [
  'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about',
  'legal winner thank year wave sausage worth useful legal winner thank yellow',
  'letter advice cage absurd amount doctor acoustic avoid letter advice cage above',
];
const PATH = "m/44'/60'/0'/0/0";
const SAFE = getAddress('0x5afe000000000000000000000000000000005afe');
const CHAIN_IDS = [11155111, 1];
const VERSIONS = ['1.3.0', '1.4.1'];
const SINGLETON_CHAIN_IDS = [1, 11155111, 10, 8453, 42161, 137, 56, 324];
const ZERO = '0x0000000000000000000000000000000000000000';
const DEAD = '0x000000000000000000000000000000000000dEaD';
// Safe.sol (1.3.0 and later) DOMAIN_SEPARATOR_TYPEHASH and SAFE_TX_TYPEHASH.
const DOMAIN_TYPEHASH = keccak256(toHex('EIP712Domain(uint256 chainId,address verifyingContract)'));
const SAFE_TX_TYPEHASH = keccak256(toHex(
  'SafeTx(address to,uint256 value,bytes data,uint8 operation,uint256 safeTxGas,uint256 baseGas,uint256 gasPrice,address gasToken,address refundReceiver,uint256 nonce)',
));

// SafeTx's fields in its type's order; no gas refund.
function transaction({ to, value, data, operation, nonce }) {
  return { to, value, data, operation, safeTxGas: '0', baseGas: '0', gasPrice: '0', gasToken: ZERO,
    refundReceiver: ZERO, nonce };
}

// A batch's calls: coin, an ERC-20 approval of Permit2, and what Permit2 then
// lets a spender take (Uniswap/permit2 src/interfaces/IAllowanceTransfer.sol).
const TOKEN = getAddress('0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238');
const OTHER_TOKEN = getAddress('0x6666666666666666666666666666666666666666');
const SPENDER = getAddress('0x7777777777777777777777777777777777777777');
const PERMIT2 = getAddress('0x000000000022D473030F116dDEE9F6B43aC78BA3');
const PERMIT2_ABI = parseAbi([
  'struct PermitDetails { address token; uint160 amount; uint48 expiration; uint48 nonce; }',
  'struct PermitSingle { PermitDetails details; address spender; uint256 sigDeadline; }',
  'struct PermitBatch { PermitDetails[] details; address spender; uint256 sigDeadline; }',
  'function approve(address token, address spender, uint160 amount, uint48 expiration)',
  'function permit(address owner, PermitSingle permitSingle, bytes signature)',
  'function permit(address owner, PermitBatch permitBatch, bytes signature)',
]);
const MAX_UINT160 = 2n ** 160n - 1n;
const MAX_UINT48 = 2 ** 48 - 1;
const permit2 = (functionName, args) => encodeFunctionData({ abi: PERMIT2_ABI, functionName, args });
const BATCH = [
  { to: DEAD, value: '10000000000000000', data: '0x' },
  { to: TOKEN, value: '0',
    data: encodeFunctionData({ abi: erc20Abi, functionName: 'approve', args: [PERMIT2, 2n ** 256n - 1n] }) },
  { to: PERMIT2, value: '0', data: permit2('approve', [TOKEN, SPENDER, 1234567n, 1900000000]) },
  { to: PERMIT2, value: '0', data: permit2('permit', [SAFE,
    { details: { token: TOKEN, amount: MAX_UINT160, expiration: MAX_UINT48, nonce: 0 }, spender: SPENDER,
      sigDeadline: 1900000000n }, '0x1234']) },
  { to: PERMIT2, value: '0', data: permit2('permit', [SAFE,
    { details: [{ token: TOKEN, amount: 5n, expiration: 0, nonce: 1 },
      { token: OTHER_TOKEN, amount: 6n, expiration: 1900000001, nonce: 0 }], spender: SPENDER,
    sigDeadline: 1900000000n }, '0x']) },
  { to: OTHER_TOKEN, value: '7', data: '0x010203' },
].map((call) => ({ ...call, operation: 0 }));

const batchContract = deployments.getMultiSendCallOnlyDeployment({ version: '1.4.1', network: '1' }).defaultAddress;
const TRANSACTIONS = [
  { name: 'native', signed: true,
    tx: transaction({ to: DEAD, value: '10000000000000000', data: '0x', operation: 0, nonce: 7 }) },
  { name: 'erc20', signed: true,
    tx: transaction({ to: getAddress('0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238'), value: '0',
      data: encodeFunctionData({ abi: erc20Abi, functionName: 'transfer', args: [DEAD, 1234567n] }),
      operation: 0, nonce: 8 }) },
  { name: 'delegatecall', signed: false,
    tx: transaction({ to: DEAD, value: '10000000000000000', data: '0x', operation: 1, nonce: 7 }) },
  { name: 'batch', signed: true, calls: BATCH,
    tx: transaction({ to: getAddress(batchContract), value: '0', data: encodeFunctionData({
      abi: parseAbi(['function multiSend(bytes transactions)']), functionName: 'multiSend',
      args: [encodeMultiSendData(BATCH)] }), operation: 1, nonce: 7 }) },
];

// Safe.sol's getTransactionHash, written out.
function solidityHash(chainId, tx) {
  const domainSeparator = keccak256(encodeAbiParameters(
    [{ type: 'bytes32' }, { type: 'uint256' }, { type: 'address' }], [DOMAIN_TYPEHASH, BigInt(chainId), SAFE]));
  const structHash = keccak256(encodeAbiParameters(
    ['bytes32', 'address', 'uint256', 'bytes32', 'uint8', 'uint256', 'uint256', 'uint256', 'address', 'address', 'uint256']
      .map((type) => ({ type })),
    [SAFE_TX_TYPEHASH, tx.to, BigInt(tx.value), keccak256(tx.data), tx.operation, BigInt(tx.safeTxGas),
      BigInt(tx.baseGas), BigInt(tx.gasPrice), tx.gasToken, tx.refundReceiver, BigInt(tx.nonce)]));
  return { domainSeparator, structHash, safeTxHash: keccak256(concat(['0x1901', domainSeparator, structHash])) };
}

// checkNSignatures' recovery of one 65-byte ECDSA or eth_sign signature.
async function recover(safeTxHash, signature) {
  const v = parseInt(signature.slice(-2), 16);
  if (v > 30) {
    return recoverAddress({ hash: hashMessage({ raw: safeTxHash }), signature: signature.slice(0, -2) + (v - 4).toString(16) });
  }
  return recoverAddress({ hash: safeTxHash, signature });
}

function check(condition, message) {
  if (!condition) throw new Error(message);
}

const owners = PHRASES.map((phrase) => {
  const account = mnemonicToAccount(phrase, { path: PATH });
  return { account, address: account.address, privateKey: toHex(account.getHdKey().privateKey) };
});
const ascending = (list) => [...list].sort((a, b) => (BigInt(a.address) < BigInt(b.address) ? -1 : 1));

function stub(chainId, answers = {}) {
  return {
    request: async ({ method, params }) => {
      if (method === 'eth_chainId') return toHex(chainId);
      if (answers[method]) return answers[method](params);
      throw new Error(`offline stub: unexpected RPC ${method}`);
    },
  };
}

const CONTRACTS = JSON.parse(fs.readFileSync('core/tests/fixtures/safe-contracts.json', 'utf8'));
const DEPLOYED = {
  safe_proxy_factory: deployments.getProxyFactoryDeployment,
  safe_l2: deployments.getSafeL2SingletonDeployment,
  compatibility_fallback_handler: deployments.getCompatibilityFallbackHandlerDeployment,
  multi_send_call_only: deployments.getMultiSendCallOnlyDeployment,
};
const canonical = (accessor) => accessor({ version: '1.4.1', released: true }).deployments.canonical;
for (const [name, accessor] of Object.entries(DEPLOYED)) {
  const { address, code_hash: codeHash, code } = CONTRACTS[name];
  const official = canonical(accessor);
  check(address === official.address && codeHash === official.codeHash && keccak256(code) === codeHash, `${name}: code`);
}
check(CONTRACTS.safe_proxy_factory.code.includes(CONTRACTS.proxy_creation_code.slice(2)), 'proxy creation code');
const singletonAbi = deployments.getSafeSingletonDeployment({ version: '1.4.1', released: true }).abi;
const factoryAbi = deployments.getProxyFactoryDeployment({ version: '1.4.1', released: true }).abi;

// OwnerManager.sol's storage: each owner points at the next, from the
// sentinel round to it.
const SENTINEL = '0x0000000000000000000000000000000000000001';
class OwnerManager {
  constructor(list, threshold) {
    this.next = {};
    [SENTINEL, ...list].forEach((owner, index, all) => { this.next[owner] = all[index + 1] ?? SENTINEL; });
    this.count = list.length;
    this.threshold = threshold;
  }

  list() {
    const list = [];
    for (let at = this.next[SENTINEL]; at !== SENTINEL; at = this.next[at]) list.push(at);
    return list;
  }

  setThreshold(threshold) {
    check(threshold >= 1 && threshold <= this.count, `threshold ${threshold} of ${this.count}`);
    this.threshold = threshold;
  }

  newOwner(owner) {
    check(![ZERO, SENTINEL, SAFE].includes(owner) && this.next[owner] === undefined, `new owner ${owner}`);
  }

  run(data) {
    const { functionName, args } = viem.decodeFunctionData({ abi: singletonAbi, data });
    const [first, second, third] = args;
    if (functionName === 'changeThreshold') {
      this.setThreshold(Number(first));
    } else if (functionName === 'addOwnerWithThreshold') {
      this.newOwner(first);
      this.next[first] = this.next[SENTINEL];
      this.next[SENTINEL] = first;
      this.count += 1;
      this.setThreshold(Number(second));
    } else if (functionName === 'removeOwner') {
      check(this.next[first] === second && second !== SENTINEL, 'prevOwner');
      this.next[first] = this.next[second];
      delete this.next[second];
      this.count -= 1;
      this.setThreshold(Number(third));
    } else if (functionName === 'swapOwner') {
      this.newOwner(third);
      check(this.next[first] === second && second !== SENTINEL, 'prevOwner');
      this.next[third] = this.next[second];
      this.next[first] = third;
      delete this.next[second];
    } else {
      throw new Error(functionName);
    }
    return { function: functionName, data };
  }
}

// Of the two contracts the fixture holds no code of, protocol-kit asks only
// that there is some.
const CODES = Object.fromEntries([
  ...[deployments.getSafeSingletonDeployment, deployments.getMultiSendDeployment]
    .map((accessor) => [canonical(accessor).address, '0x01']),
  ...Object.keys(DEPLOYED).map((name) => [CONTRACTS[name].address, CONTRACTS[name].code]),
]);
const codeOf = (address) => CODES[getAddress(address)] ?? '0x';

// protocol-kit's Safe, read from a stub that answers as `manager` stands.
function safeOver(chainId, manager) {
  const reads = {
    VERSION: () => '1.4.1',
    getOwners: () => manager.list(),
    getThreshold: () => BigInt(manager.threshold),
    isOwner: ([owner]) => manager.next[owner] !== undefined && owner !== SENTINEL,
    nonce: () => 7n,
  };
  return SafeKit.init({ safeAddress: SAFE, provider: stub(chainId, {
    eth_getCode: ([address]) => (getAddress(address) === SAFE ? '0x01' : codeOf(address)),
    eth_call: ([{ to, data }]) => {
      check(getAddress(to) === SAFE, `eth_call ${to}`);
      const { functionName, args } = viem.decodeFunctionData({ abi: singletonAbi, data });
      return viem.encodeFunctionResult({ abi: singletonAbi, functionName, result: reads[functionName](args ?? []) });
    },
  }) });
}

// From P0, P1 and P2 with two of them needed: what is asked for, and the
// calls that make it so, in the order they run.
const [N0, N1] = ['0x9999999999999999999999999999999999999999', '0x8888888888888888888888888888888888888888'].map(getAddress);
const add = (ownerAddress, threshold) => (kit) => kit.createAddOwnerTx({ ownerAddress, threshold });
const remove = (ownerAddress, threshold) => (kit) => kit.createRemoveOwnerTx({ ownerAddress, threshold });
const swap = (oldOwnerAddress, newOwnerAddress) => (kit) => kit.createSwapOwnerTx({ oldOwnerAddress, newOwnerAddress });
const changeThreshold = (threshold) => (kit) => kit.createChangeThresholdTx(threshold);
const CHANGES = ([p0, p1, p2]) => [
  { name: 'threshold', owners: [p0, p1, p2], threshold: 3, steps: [changeThreshold(3)] },
  { name: 'add', owners: [p0, p1, p2, N0], threshold: 2, steps: [add(N0, 2)] },
  { name: 'add_with_threshold', owners: [N0, p0, p1, p2], threshold: 4, steps: [add(N0, 4)] },
  { name: 'remove_first', owners: [p1, p2], threshold: 1, steps: [remove(p0, 1)] },
  { name: 'remove_last', owners: [p0, p1], threshold: 2, steps: [remove(p2, 2)] },
  { name: 'swap_first', owners: [N0, p1, p2], threshold: 2, steps: [swap(p0, N0)] },
  { name: 'swap_middle', owners: [p0, N0, p2], threshold: 2, steps: [swap(p1, N0)] },
  { name: 'swap_and_threshold', owners: [p0, N0, N1], threshold: 1,
    steps: [swap(p1, N0), swap(p2, N1), changeThreshold(1)] },
  { name: 'swap_and_add', owners: [N0, N1, p1, p2], threshold: 4, steps: [swap(p0, N0), add(N1, 4)] },
  { name: 'add_two', owners: [p0, p1, p2, N0, N1], threshold: 5, steps: [add(N0, 2), add(N1, 5)] },
  { name: 'keep_one', owners: [N0], threshold: 1, steps: [swap(p0, N0), remove(p1, 1), remove(p2, 1)] },
];

async function ownerChanges(list) {
  const changes = [];
  for (const { name, owners: wanted, threshold, steps } of CHANGES(list)) {
    const vector = { name, owners: wanted, threshold, chains: [] };
    for (const chainId of CHAIN_IDS) {
      const manager = new OwnerManager(list, 2);
      const kit = await safeOver(chainId, manager);
      const calls = [];
      for (const step of steps) {
        const { data } = await step(kit);
        check(data.to === SAFE && data.value === '0' && data.operation === 0, `${name}: call`);
        calls.push(manager.run(data.data));
      }
      check([...wanted].sort().join() === manager.list().sort().join() && manager.threshold === threshold, `${name}: end`);
      const { data: tx } = await kit.createTransaction({
        transactions: calls.map(({ data }) => ({ to: SAFE, value: '0', data, operation: 0 })), onlyCalls: true,
        options: { nonce: 7 },
      });
      const { safeTxHash } = solidityHash(chainId, tx);
      check(safeTxHash === keccak256(preimageSafeTransactionHash(SAFE, tx, '1.4.1', BigInt(chainId))), `${name}: hash`);
      check(tx.nonce === 7 && [tx.safeTxGas, tx.baseGas, tx.gasPrice].every((gas) => gas === '0'), `${name}: gas`);
      Object.assign(vector, { calls, owners_after: manager.list(), to: tx.to, operation: tx.operation, data: tx.data });
      vector.chains.push({ chain_id: chainId, safe_tx_hash: safeTxHash });
    }
    changes.push(vector);
  }
  return changes;
}

// protocol-kit's deployment of a new Safe of `list`, and ethers' of the same.
async function deployment(chainId, list, threshold) {
  const factory = canonical(DEPLOYED.safe_proxy_factory).address;
  const kit = await SafeKit.init({
    predictedSafe: { safeAccountConfig: { owners: list, threshold }, safeDeploymentConfig: { safeVersion: '1.4.1' } },
    provider: stub(chainId, {
      eth_getCode: ([address]) => codeOf(address),
      eth_call: ([{ to, data }]) => {
        check(getAddress(to) === factory, `eth_call ${to}`);
        const { functionName } = viem.decodeFunctionData({ abi: factoryAbi, data });
        check(functionName === 'proxyCreationCode', functionName);
        return viem.encodeFunctionResult({ abi: factoryAbi, functionName, result: CONTRACTS.proxy_creation_code });
      },
    }),
  });
  const tx = await kit.createSafeDeploymentTransaction();
  const address = await kit.getAddress();
  check(tx.to === factory && tx.value === '0', 'deployment');

  const factoryInterface = new ethers.Interface(factoryAbi);
  const [singleton, initializer, saltNonce] = factoryInterface.decodeFunctionData('createProxyWithNonce', tx.data);
  check(factoryInterface.encodeFunctionData('createProxyWithNonce', [singleton, initializer, saltNonce]) === tx.data, 'factory call');
  const setup = new ethers.Interface(singletonAbi).encodeFunctionData('setup', [list, threshold, ZERO, '0x',
    canonical(DEPLOYED.compatibility_fallback_handler).address, ZERO, 0, ZERO]);
  check(setup === initializer, 'setup');
  const coder = ethers.AbiCoder.defaultAbiCoder();
  const initCodeHash = ethers.keccak256(ethers.concat([CONTRACTS.proxy_creation_code, coder.encode(['address'], [singleton])]));
  const salt = ethers.solidityPackedKeccak256(['bytes32', 'uint256'], [ethers.keccak256(setup), saltNonce]);
  check(ethers.getCreate2Address(factory, salt, initCodeHash) === address, 'address');
  return { chain_id: chainId, owners: list, threshold, factory, singleton, salt_nonce: toHex(saltNonce, { size: 32 }),
    init_code_hash: initCodeHash, initializer, data: tx.data, address };
}

function singletons() {
  const byChain = {};
  const kinds = {};
  for (const chainId of SINGLETON_CHAIN_IDS) {
    const network = String(chainId);
    const addresses = [];
    for (const version of VERSIONS) {
      for (const [contract, accessor] of [['Safe', deployments.getSafeSingletonDeployments],
        ['SafeL2', deployments.getSafeL2SingletonDeployments]]) {
        const deployment = accessor({ version, network, released: true });
        const listed = deployment && deployment.networkAddresses[network];
        if (listed === undefined) continue;
        for (const address of [].concat(listed)) {
          const type = Object.keys(deployment.deployments).find((t) => deployment.deployments[t].address === address);
          check(type, `${address} has no deployment type`);
          const checksummed = getAddress(address);
          check(checksummed === address, `${address} is not checksummed`);
          if (!addresses.includes(address)) addresses.push(address);
          kinds[address] = { version, contract, type };
        }
      }
    }
    byChain[network] = addresses;
  }
  return { byChain, kinds };
}

function batchContracts() {
  const kinds = {};
  for (const version of VERSIONS) {
    for (const [contract, accessor] of [['MultiSend', deployments.getMultiSendDeployment],
      ['MultiSendCallOnly', deployments.getMultiSendCallOnlyDeployment]]) {
      for (const [type, { address, codeHash }] of Object.entries(accessor({ version, released: true }).deployments)) {
        check(getAddress(address) === address, `${address} is not checksummed`);
        kinds[address] = { version, contract, type, code_hash: codeHash };
      }
    }
  }
  return kinds;
}

async function main() {
  const abis = Object.fromEntries(VERSIONS.map((version) => [version,
    deployments.getSafeSingletonDeployment({ version, released: true }).abi]));
  const transactions = [];
  for (const { name, signed, calls, tx } of TRANSACTIONS) {
    const entry = { name, ...Object.fromEntries(Object.entries(tx).map(([key, value]) =>
      [key.replace(/[A-Z]/g, (c) => `_${c.toLowerCase()}`), value])), ...(calls && { calls }), chains: [] };
    for (const chainId of CHAIN_IDS) {
      const manual = solidityHash(chainId, tx);
      const byVersion = {};
      for (const version of VERSIONS) {
        const preimage = keccak256(preimageSafeTransactionHash(SAFE, tx, version, BigInt(chainId)));
        const typed = generateTypedData({ safeAddress: SAFE, safeVersion: version, chainId: BigInt(chainId), data: tx });
        const viaTyped = hashTypedData({
          domain: typed.domain, types: { SafeTx: typed.types.SafeTx }, primaryType: 'SafeTx', message: typed.message,
        });
        check(preimage === manual.safeTxHash && viaTyped === manual.safeTxHash, `${name} ${chainId} ${version}: hash`);
        byVersion[version] = preimage;
      }
      const vector = {
        chain_id: chainId,
        domain_separator: manual.domainSeparator,
        struct_hash: manual.structHash,
        safe_tx_hash: manual.safeTxHash,
        safe_tx_hash_by_version: byVersion,
      };
      if (signed) {
        const safeTxHash = manual.safeTxHash;
        const signatures = [];
        for (const owner of owners) {
          const provider = new SafeProvider({ provider: stub(chainId), signer: owner.privateKey });
          const perVersion = [];
          for (const version of VERSIONS) {
            perVersion.push((await generateEIP712Signature(provider,
              { safeAddress: SAFE, safeVersion: version, chainId: BigInt(chainId), data: tx }, 'v4')).data);
          }
          check(perVersion.every((s) => s === perVersion[0]), `${name}: EIP-712 signature varies by version`);
          const ecdsa = perVersion[0];
          const ethSign = (await generateSignature(provider, safeTxHash)).data;
          check(ecdsa === await owner.account.sign({ hash: safeTxHash }), `${name}: EIP-712 is not the raw hash signature`);
          const personal = await owner.account.signMessage({ message: { raw: safeTxHash } });
          check(ethSign === personal.slice(0, -2) + (parseInt(personal.slice(-2), 16) + 4).toString(16),
            `${name}: eth_sign is not personal_sign with v + 4`);
          for (const signature of [ecdsa, ethSign]) {
            check(await recover(safeTxHash, signature) === owner.address, `${name}: recovery`);
          }
          check([27, 28].includes(parseInt(ecdsa.slice(-2), 16)), 'ECDSA v');
          check([31, 32].includes(parseInt(ethSign.slice(-2), 16)), 'eth_sign v');
          signatures.push({ owner: owner.address, ecdsa, eth_sign: ethSign });
        }
        vector.signatures = signatures;
        for (const [key, set] of [['signatures_p0_p1', [0, 1]], ['signatures_p0_p1_p2', [0, 1, 2]]]) {
          const chosen = set.map((i) => ({ address: owners[i].address, signature: signatures[i].ecdsa }));
          const bytes = buildSignatureBytes(chosen.map((c) => new EthSafeSignature(c.address, c.signature)));
          check(bytes === concat(ascending(chosen).map((c) => c.signature)), `${key}: not owner-ascending`);
          vector[key] = bytes;
        }
        const calldata = VERSIONS.map((version) => encodeFunctionData({
          abi: abis[version], functionName: 'execTransaction',
          args: [tx.to, BigInt(tx.value), tx.data, tx.operation, BigInt(tx.safeTxGas), BigInt(tx.baseGas),
            BigInt(tx.gasPrice), tx.gasToken, tx.refundReceiver, vector.signatures_p0_p1],
        }));
        check(calldata.every((c) => c === calldata[0]) && calldata[0].startsWith('0x6a761202'), 'execTransaction');
        vector.exec_transaction_p0_p1 = calldata[0];
      }
      entry.chains.push(vector);
    }
    transactions.push(entry);
  }
  const { byChain, kinds } = singletons();
  const list = owners.map((o) => o.address);
  fs.writeFileSync('core/tests/fixtures/safe-multisig.json', JSON.stringify({
    provenance: '@safe-global/protocol-kit 6.1.2, @safe-global/safe-deployments 1.37.63, @safe-global/types-kit 3.1.0, viem 2.56.9, ethers 6.17.0 (tests/vectors/generate-safe-multisig-vectors.cjs)',
    phrases: PHRASES,
    path: PATH,
    owners: owners.map((o) => ({ address: o.address, private_key: o.privateKey })),
    owners_ascending: ascending(owners).map((o) => o.address),
    safe: SAFE,
    versions: VERSIONS,
    domain_typehash: DOMAIN_TYPEHASH,
    safe_tx_typehash: SAFE_TX_TYPEHASH,
    exec_transaction_selector: '0x6a761202',
    transactions,
    singletons: byChain,
    singleton_kinds: kinds,
    batch_contracts: batchContracts(),
    owner_changes: await ownerChanges(list),
    deployments: [
      await deployment(11155111, list, 2),
      await deployment(1, list, 2),
      await deployment(11155111, [list[2], N0], 1),
    ],
  }, null, 2) + '\n');
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
