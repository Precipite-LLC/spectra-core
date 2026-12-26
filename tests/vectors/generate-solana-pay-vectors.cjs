// Transfers that pay a Solana Pay code, laid out as @solana/pay's
// createTransfer lays them out: the memo as an instruction of the Memo
// program right before the transfer, and the references as the last of the
// transfer's accounts, neither signed nor written. Built from
// @solana/web3.js and @solana/spl-token and compiled by the former.
// node tests/vectors/generate-solana-pay-vectors.cjs
const fs = require('node:fs');
const web3 = require('@solana/web3.js');
const spl = require('@solana/spl-token');
const bs58 = require('bs58').default;

const owner = web3.Keypair.fromSeed(Buffer.alloc(32, 1));
const recipient = new web3.PublicKey(Buffer.alloc(32, 0x22));
const mint = new web3.PublicKey(Buffer.alloc(32, 0x44));
const references = [0x99, 0x33].map(byte => new web3.PublicKey(Buffer.alloc(32, byte)));
const blockhash = new web3.PublicKey(Buffer.alloc(32, 5)).toBase58();
const MEMO_PROGRAM_ID = new web3.PublicKey('MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr');
const memo = 'Order #42: café';
const amount = 1_500_000;
const decimals = 6;

const sol = () => web3.SystemProgram.transfer({ fromPubkey: owner.publicKey, toPubkey: recipient, lamports: amount });
const source = spl.getAssociatedTokenAddressSync(mint, owner.publicKey);
const destination = spl.getAssociatedTokenAddressSync(mint, recipient, true);
const token = () => spl.createTransferCheckedInstruction(source, mint, destination, owner.publicKey, amount, decimals);
const create = () => spl.createAssociatedTokenAccountIdempotentInstruction(owner.publicKey, destination, recipient, mint);

function transaction({ before = [], transfer, keys = [], text }) {
  for (const pubkey of keys) transfer.keys.push({ pubkey, isSigner: false, isWritable: false });
  const tx = new web3.Transaction({ feePayer: owner.publicKey, recentBlockhash: blockhash });
  if (before.length) tx.add(...before);
  if (text !== undefined) tx.add(new web3.TransactionInstruction({ programId: MEMO_PROGRAM_ID, keys: [], data: Buffer.from(text, 'utf8') }));
  tx.add(transfer);
  const message = tx.compileMessage();
  // The accounts of a message are the compiler's to order: each instruction
  // is given by its keys, as the message says they sign and are written.
  return {
    header: [message.header.numRequiredSignatures, message.header.numReadonlySignedAccounts, message.header.numReadonlyUnsignedAccounts],
    accounts: message.accountKeys.length,
    message_bytes: message.serialize().length,
    instructions: message.instructions.map(instruction => ({
      program: message.accountKeys[instruction.programIdIndex].toBase58(),
      keys: instruction.accounts.map(index => ({
        pubkey: message.accountKeys[index].toBase58(),
        signer: message.isAccountSigner(index),
        writable: message.isAccountWritable(index),
      })),
      data: Buffer.from(bs58.decode(instruction.data)).toString('hex'),
    })),
  };
}

fs.writeFileSync('core/tests/fixtures/solana-pay.json', JSON.stringify({
  provenance: '@solana/web3.js 1.98.4; @solana/spl-token 0.4.14; the layout of @solana/pay 0.2.6 createTransfer',
  owner: owner.publicKey.toBase58(),
  recipient: recipient.toBase58(),
  mint: mint.toBase58(),
  decimals,
  amount,
  blockhash,
  memo,
  references: references.map(key => key.toBase58()),
  cases: {
    sol: transaction({ transfer: sol() }),
    sol_memo_references: transaction({ transfer: sol(), keys: references, text: memo }),
    sol_reference_to_recipient: transaction({ transfer: sol(), keys: [recipient] }),
    token_memo_references: transaction({ before: [create()], transfer: token(), keys: references, text: memo }),
  },
}, null, 2) + '\n');
