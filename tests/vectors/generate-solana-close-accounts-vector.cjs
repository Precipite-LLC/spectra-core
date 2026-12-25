// Closing empty SPL and Token-2022 accounts: one CloseAccount per account from
// @solana/spl-token, rent to the owner, compiled and signed by @solana/web3.js.
// node tests/vectors/generate-solana-close-accounts-vector.cjs
const fs = require('node:fs');
const web3 = require('@solana/web3.js');
const { TOKEN_2022_PROGRAM_ID, TOKEN_PROGRAM_ID, createCloseAccountInstruction } = require('@solana/spl-token');

const owner = web3.Keypair.fromSeed(Buffer.alloc(32, 1));
const accounts = [
  [new web3.PublicKey(Buffer.alloc(32, 0x11)), TOKEN_PROGRAM_ID],
  [new web3.PublicKey(Buffer.alloc(32, 0x22)), TOKEN_2022_PROGRAM_ID],
];
const blockhash = new web3.PublicKey(Buffer.alloc(32, 5)).toBase58();
const tx = new web3.Transaction({ feePayer: owner.publicKey, recentBlockhash: blockhash });
for (const [account, program] of accounts) {
  tx.add(createCloseAccountInstruction(account, owner.publicKey, owner.publicKey, [], program));
}
tx.sign(owner);
fs.writeFileSync('core/tests/fixtures/solana-close-accounts.json', JSON.stringify({
  provenance: '@solana/web3.js 1.98.4, @solana/spl-token 0.4.14',
  seed: Buffer.alloc(32, 1).toString('hex'),
  owner: owner.publicKey.toBase58(),
  accounts: accounts.map(([account, program]) => ({ account: account.toBase58(), program: program.toBase58() })),
  blockhash,
  message: tx.serializeMessage().toString('hex'),
  signed: tx.serialize().toString('hex'),
}, null, 2) + '\n');
