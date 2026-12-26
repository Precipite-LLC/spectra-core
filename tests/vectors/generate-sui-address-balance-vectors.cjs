// Sui transactions that draw on the sender's address balance, as
// @mysten/sui 3.2.0 builds them against a node that holds the balances each
// case names. SUI that pays gas or is split from the gas coin is a coin
// reservation at the head of the gas payment, which the SDK's own resolver
// writes; another coin is a withdrawal redeemed into a coin, whose rest goes
// back (its CoinWithBalance intent). Each expires at the end of the epoch
// after the one it reserves in, by a ValidDuring that names the network and
// a nonce.
// node tests/vectors/generate-sui-address-balance-vectors.cjs
const fs = require('node:fs');
const path = require('node:path');
const hex = value => Buffer.from(value).toString('hex');
const address = n => '0x' + n.repeat(32);
const CHAIN = '4btiuiMPvEENsttpZC7CZ53DruC3MAgfznDbASZ7DR6S';
const SUI = '0x2::sui::SUI';
const TOKEN = address('66') + '::coins::USD';
const EPOCH = 10;
const NONCE = 0x01020304;
const DIGEST = '11111111111111111111111111111111';
// One coin object, as the SDK's client lists it.
const coin = (n, version, balance) => ({ objectId: address(n), version: String(version), digest: DIGEST, balance: String(balance) });

async function main() {
  const { Transaction, coinWithBalance, Inputs } = await import('mysten-sui-3/transactions');
  const { Ed25519Keypair } = await import('mysten-sui-3/keypairs/ed25519');
  // Neither is part of the package's entry points.
  const inside = file => import(path.join(__dirname, 'node_modules/mysten-sui-3/dist', file));
  const { coreClientResolveTransactionPlugin } = await inside('client/core-resolver.mjs');
  const { createCoinReservationRef } = await inside('utils/coin-reservation.mjs');
  const { normalizeStructTag } = await inside('utils/sui-types.mjs');
  const key = Ed25519Keypair.fromSecretKey(Buffer.alloc(32, 1));
  const sender = key.toSuiAddress();
  const cases = [];
  // `held` is what the node answers of each coin type: its coin objects and
  // the address balance beside them.
  async function push(name, budget, held, build) {
    const of = type => held[Object.keys(held).find(name => normalizeStructTag(name) === normalizeStructTag(type ?? SUI))] ?? { coins: [], drawn: 0 };
    const client = { core: {
      resolveTransactionPlugin: () => coreClientResolveTransactionPlugin,
      getBalance: async ({ coinType }) => {
        const { coins, drawn } = of(coinType);
        const objects = coins.reduce((sum, { balance }) => sum + BigInt(balance), 0n);
        return { balance: { coinType, balance: String(objects + BigInt(drawn)), coinBalance: String(objects), addressBalance: String(drawn) } };
      },
      listCoins: async ({ coinType }) => ({ objects: of(coinType).coins, hasNextPage: false, cursor: null }),
      getCurrentSystemState: async () => ({ systemState: { epoch: String(EPOCH), referenceGasPrice: '1000' } }),
      getChainIdentifier: async () => ({ chainIdentifier: CHAIN }),
    } };
    const tx = new Transaction();
    tx.setSender(sender); tx.setGasPrice(1000); tx.setGasBudget(budget);
    tx.setExpiration({ ValidDuring: { minEpoch: String(EPOCH), maxEpoch: String(EPOCH + 1), minTimestamp: null, maxTimestamp: null, chain: CHAIN, nonce: NONCE } });
    const gas = held[SUI];
    build(tx, () => tx.setGasPayment([
      createCoinReservationRef(BigInt(gas.drawn), sender, CHAIN, String(EPOCH)),
      ...gas.coins.map(({ objectId, version, digest }) => ({ objectId, version, digest })),
    ]));
    const bytes = await tx.build({ client });
    const signed = await key.signTransaction(bytes);
    cases.push({ name, raw: hex(bytes), signature: signed.signature, transaction_digest: await tx.getDigest() });
  }
  const send = (tx) => {
    const amount = tx.pure.u64(123456789); const recipient = tx.pure.address(address('22'));
    const [paid] = tx.splitCoins(tx.gas, [amount]); tx.transferObjects([paid], recipient);
  };
  // 123456789 MIST and a budget of 10000000, of the address balance alone
  // and of a coin object of 100000000 with the rest from it.
  await push('sui', 10000000, { [SUI]: { coins: [], drawn: 133456789 } }, send);
  await push('sui_topped_up', 10000000, { [SUI]: { coins: [coin('33', 7, 100000000)], drawn: 33456789 } }, send);
  const token = (tx, reserve) => {
    tx.transferObjects([tx.add(coinWithBalance({ type: TOKEN, balance: 123456789n }))], address('22'));
    // A transaction that does not split its gas coin is one the SDK pays
    // with no payment at all; the reservation pays it here too.
    if (reserve) reserve();
  };
  const gasCoin = { coins: [coin('33', 7, 10000000)], drawn: 0 };
  const fromCoin = tx => {
    token(tx); tx.setGasPayment([{ objectId: address('33'), version: '7', digest: DIGEST }]);
  };
  await push('token', 10000000, { [SUI]: { coins: [], drawn: 10000000 }, [TOKEN]: { coins: [], drawn: 123456789 } }, token);
  await push('token_topped_up', 10000000, { [SUI]: gasCoin, [TOKEN]: { coins: [coin('44', 8, 60000000), coin('55', 9, 60000000)], drawn: 3456789 } }, fromCoin);
  await push('merge', 5000000, { [SUI]: { coins: [coin('33', 7, 1000000)], drawn: 4000000 } }, (tx, reserve) => {
    const [first, second] = [['44', 8], ['55', 9]].map(([n, version]) => tx.object(Inputs.ObjectRef({ objectId: address(n), version: String(version), digest: DIGEST })));
    tx.mergeCoins(first, [second]); reserve();
  });
  await push('stake', 10000000, { [SUI]: { coins: [], drawn: 2010000000 } }, tx => {
    const system = tx.object(Inputs.SharedObjectRef({ objectId: '0x5', initialSharedVersion: '1', mutable: true }));
    const amount = tx.pure.u64(2000000000); const validator = tx.pure.address(address('22'));
    const [stake] = tx.splitCoins(tx.gas, [amount]);
    tx.moveCall({ target: '0x3::sui_system::request_add_stake', arguments: [system, stake, validator] });
  });
  fs.writeFileSync('core/tests/fixtures/sui-address-balance.json', JSON.stringify({
    provenance: '@mysten/sui 3.2.0', seed: hex(Buffer.alloc(32, 1)), sender, token: TOKEN, first_epoch: EPOCH, nonce: NONCE, cases,
  }, null, 2) + '\n');
}
main().catch(error => { console.error(error); process.exitCode = 1; });
