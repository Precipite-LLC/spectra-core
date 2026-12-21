// Independent TEP-74 get-method fixtures for core/tests/fixtures/ton-get-method.json.
// node tests/vectors/generate-ton-get-method-vectors.cjs
//
// @ton/ton's own client asks TON Center v2's `runGetMethod`: each request is
// captured from its HTTP adapter as the SDK sends it, and each answer, written
// as TON Center returns a stack, is read back by the SDK's own parser.
//
// - `arguments`: the owner `JettonMaster.getWalletAddress` passes to
//   `get_wallet_address`, a slice holding the address, `["tvm.Slice", <BoC>]`.
// - `wallet_address`: a `get_wallet_address` answer, `["cell", {"bytes": <BoC>}]`,
//   and the address `TupleReader.readAddress` reads from it.
// - `wallet_data`: a `get_wallet_data` answer and what the SDK reads from it in
//   TEP-74's order: balance, owner, jetton master, wallet code.
// - `refused`: answers the SDK throws on.
const fs = require('node:fs');
const ton = require('@ton/core');
const { TonClient, JettonMaster, WalletContractV5R1 } = require('@ton/ton');
const { keyPairFromSeed } = require('@ton/crypto');

const ENDPOINT = 'https://toncenter.invalid/api/v2/jsonRPC';
const raw = (address) => address.toRawString();
const answer = (stack, exit_code = 0) => ({ ok: true, result: { '@type': 'smc.runResult', gas_used: 3143, stack, exit_code } });
const slice = (cell) => ['cell', { bytes: cell.toBoc().toString('base64') }];
const addressCell = (address) => ton.beginCell().storeAddress(address).endCell();

// A client whose every request is recorded and answered with `reply`.
function client(reply) {
  const requests = [];
  const httpAdapter = async (config) => {
    const body = JSON.parse(config.data);
    requests.push(body.params);
    return { data: reply(body.params), status: 200, statusText: 'OK', headers: {}, config };
  };
  return { requests, ton: new TonClient({ endpoint: ENDPOINT, httpAdapter }) };
}

async function main() {
  const key = keyPairFromSeed(Buffer.alloc(32, 1));
  const w5 = WalletContractV5R1.create({ workchain: 0, publicKey: key.publicKey, walletId: { networkGlobalId: -239 } });
  const master = new ton.Address(0, Buffer.alloc(32, 0x44));
  const owners = [
    w5.address.toString({ bounceable: true, urlSafe: true }),
    w5.address.toString({ bounceable: false, urlSafe: true }),
    new ton.Address(0, Buffer.alloc(32, 0x22)).toString({ bounceable: true, urlSafe: true, testOnly: true }),
    raw(new ton.Address(0, Buffer.alloc(32, 0))),
    raw(new ton.Address(0, Buffer.alloc(32, 0xff))),
    raw(new ton.Address(-1, Buffer.alloc(32, 0xab))),
  ];
  const wallet = new ton.Address(0, Buffer.alloc(32, 0x33));

  const args = [];
  for (const owner of owners) {
    const parsed = ton.Address.parse(owner);
    const { requests, ton: api } = client(() => answer([slice(addressCell(wallet))]));
    await api.open(JettonMaster.create(master)).getWalletAddress(parsed);
    const [request] = requests;
    if (request.method !== 'get_wallet_address' || request.stack.length !== 1) throw new Error('unexpected request');
    const [type, boc] = request.stack[0];
    args.push({ owner, raw: raw(parsed), stack: request.stack, cell_hash: ton.Cell.fromBase64(boc).hash().toString('hex'), type });
  }

  const wallet_address = [];
  const edges = Buffer.from('80' + '00'.repeat(30) + '01', 'hex');
  for (const address of [wallet, new ton.Address(-1, Buffer.alloc(32, 0x5a)), new ton.Address(0, edges)]) {
    const response = answer([slice(addressCell(address))]);
    const { ton: api } = client(() => response);
    const read = await api.open(JettonMaster.create(master)).getWalletAddress(w5.address);
    wallet_address.push({ stack: response.result.stack, address: raw(read) });
  }

  const wallet_data = [];
  const code = ton.beginCell().storeUint(0xff00f4a4, 32).endCell();
  for (const balance of [0n, 10000n, (1n << 120n) - 1n]) {
    const stack = [['num', '0x' + balance.toString(16)], slice(addressCell(w5.address)), slice(addressCell(master)), ['cell', { bytes: code.toBoc().toString('base64') }]];
    const { ton: api } = client(() => answer(stack));
    const read = (await api.runMethod(wallet, 'get_wallet_data')).stack;
    wallet_data.push({ stack, balance: read.readBigNumber().toString(), owner: raw(read.readAddress()), jetton: raw(read.readAddress()), code_hash: read.readCell().hash().toString('hex') });
  }

  const refused = [];
  for (const [name, response] of [
    ['exit code', answer([['num', '0x17b02']], -13)],
    ['no address', answer([slice(ton.beginCell().storeUint(0, 2).endCell())])],
    ['a number', answer([['num', '0x33']])],
    ['empty stack', answer([])],
  ]) {
    const { ton: api } = client(() => response);
    const thrown = await api.open(JettonMaster.create(master)).getWalletAddress(w5.address).then(() => false, () => true);
    if (!thrown) throw new Error(`the SDK reads ${name}`);
    refused.push({ name, response });
  }

  const fixtures = {
    provenance: '@ton/ton 16.3.0, @ton/core 0.63.1, @ton/crypto 3.3.0',
    master: raw(master),
    arguments: args,
    wallet_address,
    wallet_data,
    refused,
  };
  fs.writeFileSync('core/tests/fixtures/ton-get-method.json', JSON.stringify(fixtures, null, 2) + '\n');
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
