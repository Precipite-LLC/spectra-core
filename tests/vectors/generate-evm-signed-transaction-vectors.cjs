// Signed EVM transactions of every type a wallet's send can be, as ethers.js
// signs them, each with its hash, the account viem recovers from it and the
// fields a node gives for it (`eth_getTransactionByHash`, as go-ethereum
// formats them): a legacy EIP-155 transfer, one signed without a chain id,
// EIP-2930 (type 1) with an access list, EIP-1559 (type 2) transfers, a call
// with an access list and a contract creation, an EIP-7702 (type 4)
// authorization and a blob (type 3) transaction. The abandon phrase's first
// Ethereum account signs on Ethereum at nonce 7, except the call and one
// transfer by the key 0x01…01, one on OP Mainnet and one at nonce 9.
// node tests/vectors/generate-evm-signed-transaction-vectors.cjs
const fs = require('node:fs');
const { HDNodeWallet, Transaction, Wallet } = require('ethers');
const { keccak256, parseTransaction, recoverTransactionAddress } = require('viem');

const PHRASE = 'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about';
const PATH = "m/44'/60'/0'/0/0";
const signer = HDNodeWallet.fromPhrase(PHRASE, undefined, PATH);
const other = new Wallet('0x' + '01'.repeat(32));
const recipient = '0x2222222222222222222222222222222222222222';
const GWEI = 10n ** 9n;
const value = 123_456_789_012_000_000n;
const transfer = { chainId: 1, nonce: 7, gasLimit: 21_000n, to: recipient, value, data: '0x' };
const eip1559 = { ...transfer, type: 2, maxFeePerGas: 10n * GWEI, maxPriorityFeePerGas: 3n * GWEI };

const q = (n) => '0x' + BigInt(n).toString(16);

// The fields go-ethereum's `eth_getTransactionByHash` gives a pending
// transaction: quantities in their shortest hex, addresses in lower case,
// `v` beside `yParity` for a typed one.
function fields(raw) {
  const tx = Transaction.from(raw);
  const out = { type: q(tx.type), nonce: q(tx.nonce), gas: q(tx.gasLimit) };
  if (tx.type !== 0 || tx.chainId !== 0n) out.chainId = q(tx.chainId);
  if (tx.type === 0 || tx.type === 1) {
    out.gasPrice = q(tx.gasPrice);
  } else {
    out.gasPrice = q(tx.maxFeePerGas);
    out.maxFeePerGas = q(tx.maxFeePerGas);
    out.maxPriorityFeePerGas = q(tx.maxPriorityFeePerGas);
  }
  if (tx.type === 3) {
    out.maxFeePerBlobGas = q(tx.maxFeePerBlobGas);
    out.blobVersionedHashes = tx.blobVersionedHashes;
  }
  Object.assign(out, {
    to: tx.to ? tx.to.toLowerCase() : null,
    value: q(tx.value),
    input: tx.data,
    hash: tx.hash,
    from: tx.from.toLowerCase(),
  });
  if (tx.type !== 0) {
    out.accessList = tx.accessList.map((entry) => ({
      address: entry.address.toLowerCase(),
      storageKeys: entry.storageKeys,
    }));
  }
  if (tx.type === 4) {
    out.authorizationList = tx.authorizationList.map((auth) => ({
      chainId: q(auth.chainId),
      address: auth.address.toLowerCase(),
      nonce: q(auth.nonce),
      yParity: q(auth.signature.yParity),
      r: q(auth.signature.r),
      s: q(auth.signature.s),
    }));
  }
  const signature = tx.signature;
  if (tx.type !== 0) {
    out.v = q(signature.yParity);
    out.yParity = q(signature.yParity);
  } else if (tx.chainId === 0n) {
    out.v = q(signature.v);
  } else {
    // EIP-155: the chain id × 2 + 35 + the y-parity.
    out.v = q(tx.chainId * 2n + 35n + BigInt(signature.yParity));
  }
  out.r = q(signature.r);
  out.s = q(signature.s);
  return out;
}

async function signed(name, wallet, request) {
  const raw = await wallet.signTransaction(request);
  const hash = keccak256(raw);
  const tx = Transaction.from(raw);
  if (hash !== tx.hash) throw new Error(`${name}: ethers and viem hash it differently`);
  const sender = (await recoverTransactionAddress({ serializedTransaction: raw })).toLowerCase();
  if (sender !== wallet.address.toLowerCase()) throw new Error(`${name}: viem recovers another sender`);
  const parsed = parseTransaction(raw);
  if (BigInt(parsed.nonce) !== BigInt(request.nonce)) throw new Error(`${name}: viem reads another nonce`);
  const legacyPrice = tx.type === 0 || tx.type === 1;
  return {
    name,
    type: tx.type,
    chain_id: Number(tx.chainId),
    nonce: Number(tx.nonce),
    max_fee_per_gas: (legacyPrice ? tx.gasPrice : tx.maxFeePerGas).toString(),
    max_priority_fee_per_gas: (legacyPrice ? tx.gasPrice : tx.maxPriorityFeePerGas).toString(),
    sender,
    raw,
    hash,
    fields: fields(raw),
  };
}

(async () => {
  const authorization = await signer.authorize({
    address: '0x3333333333333333333333333333333333333333', nonce: 8n, chainId: 1n,
  });
  const transactions = [
    await signed('legacy', signer, { ...transfer, type: 0, gasPrice: 10n * GWEI }),
    await signed('legacy-without-chain-id', signer, { ...transfer, type: 0, chainId: 0, gasPrice: 10n * GWEI }),
    await signed('access-list', signer, {
      ...transfer, type: 1, gasPrice: 10n * GWEI, gasLimit: 30_000n,
      accessList: [{ address: '0x4444444444444444444444444444444444444444',
        storageKeys: ['0x' + '00'.repeat(31) + '01', '0x' + 'ab'.repeat(32)] }],
    }),
    await signed('eip1559', signer, eip1559),
    // Three entries: two storage keys, one of them led by zero bytes, none,
    // and one under an address led by zero bytes.
    await signed('eip1559-access-list', other, {
      ...eip1559, gasLimit: 90_000n, data: '0xd0e30db0',
      accessList: [
        { address: '0x4444444444444444444444444444444444444444',
          storageKeys: ['0x' + '00'.repeat(31) + '01', '0x' + 'ab'.repeat(32)] },
        { address: '0x5555555555555555555555555555555555555555', storageKeys: [] },
        { address: '0x' + '00'.repeat(19) + '04', storageKeys: ['0x' + '00'.repeat(32)] },
      ],
    }),
    await signed('eip1559-creation', signer, {
      ...eip1559, to: null, value: 0n, gasLimit: 100_000n, data: '0x6080604052',
      accessList: [{ address: '0x4444444444444444444444444444444444444444', storageKeys: [] }],
    }),
    await signed('set-code', signer, {
      ...eip1559, type: 4, to: signer.address, value: 0n, gasLimit: 60_000n, authorizationList: [authorization],
    }),
    await signed('blob', signer, {
      ...eip1559, type: 3, value: 0n, maxFeePerBlobGas: GWEI, blobVersionedHashes: ['0x01' + '11'.repeat(31)],
    }),
    await signed('eip1559-max-fee-170000-gwei', signer, { ...eip1559, maxFeePerGas: 170_000n * GWEI }),
    await signed('eip1559-tip-450-gwei', signer, { ...eip1559, maxFeePerGas: 1_000n * GWEI, maxPriorityFeePerGas: 450n * GWEI }),
    await signed('eip1559-other-signer', other, eip1559),
    await signed('eip1559-op-mainnet', signer, { ...eip1559, chainId: 10 }),
    await signed('eip1559-nonce-9', signer, { ...eip1559, nonce: 9 }),
  ];
  fs.writeFileSync('core/tests/fixtures/evm-signed-transactions.json', JSON.stringify({
    provenance: 'ethers 6.17.0, recovered and parsed by viem 2.56.9',
    phrase: PHRASE,
    path: PATH,
    signer: signer.address.toLowerCase(),
    transactions,
  }, null, 2) + '\n');
})();
