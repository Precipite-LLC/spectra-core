// Independent TON mnemonic fixtures for core/tests/fixtures/ton-mnemonics.json.
// node tests/vectors/generate-ton-mnemonic-vectors.cjs
// The phrases already in that file are kept: ton-w5.json and the TON multisig
// fixtures describe their wallets.
const fs = require('node:fs');
const { mnemonicNew, mnemonicValidate, mnemonicToPrivateKey } = require('@ton/crypto');
const { WalletContractV4 } = require('@ton/ton');

const FIXTURES = 'core/tests/fixtures/ton-mnemonics.json';

async function vector(words, password) {
  const key = await mnemonicToPrivateKey(words, password);
  const wallet = WalletContractV4.create({ workchain: 0, publicKey: key.publicKey });
  return {
    mnemonic: words.join(' '),
    password: password || '',
    public_key: key.publicKey.toString('hex'),
    private_key: key.secretKey.subarray(0, 32).toString('hex'),
    address: wallet.address.toString({ bounceable: true, urlSafe: true }),
  };
}

(async () => {
  const recorded = fs.existsSync(FIXTURES) ? JSON.parse(fs.readFileSync(FIXTURES, 'utf8')) : null;
  const plain = [];
  for (let i = 0; i < 3; i++) {
    plain.push(await vector(recorded?.mnemonics[i].mnemonic.split(' ') ?? await mnemonicNew(24)));
  }
  // The first phrase as it might be typed, which ton-crypto spells itself.
  const respelled = plain[0].mnemonic.split(' ')
    .map((word, i) => (i % 2 ? ` ${word.toUpperCase()}\t` : word));
  const protectedWords = recorded?.password_protected.mnemonic.split(' ')
    ?? await mnemonicNew(24, 'spectra fixture');
  const bip39 = 'abandon '.repeat(23) + 'art';
  const fixtures = {
    provenance: '@ton/ton 16.3.0, @ton/core 0.63.1, @ton/crypto 3.3.0',
    mnemonics: plain,
    respelled: await vector(respelled),
    password_protected: await vector(protectedWords, 'spectra fixture'),
    password_protected_valid_without_password: await mnemonicValidate(protectedWords),
    bip39_phrase: bip39,
    bip39_phrase_is_ton_mnemonic: await mnemonicValidate(bip39.split(' ')),
  };
  fs.writeFileSync(FIXTURES, JSON.stringify(fixtures, null, 2) + '\n');
})();
