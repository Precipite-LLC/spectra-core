// Keys scrypt derives from a wallet password, for
// core/tests/fixtures/wallet-passwords.json.
// node tests/vectors/generate-wallet-password-vectors.cjs
//
// The key is @noble/hashes' scrypt, checked against OpenSSL's through
// node:crypto. The first vector is at the cost core seals a wallet at, the
// second at another, and the last has a password outside ASCII.
const fs = require('node:fs');
const assert = require('node:assert');
const crypto = require('node:crypto');
const { scrypt } = require('@noble/hashes/scrypt');

const version = JSON.parse(fs.readFileSync(`${__dirname}/node_modules/@noble/hashes/package.json`, 'utf8')).version;

const CASES = [
  { password: 'correct horse battery staple', log_n: 17, r: 8, p: 1, salt: '000102030405060708090a0b0c0d0e0f' },
  { password: 'correct horse battery staple', log_n: 12, r: 4, p: 1, salt: '000102030405060708090a0b0c0d0e0f' },
  { password: 'пароль ñandú 🔑', log_n: 14, r: 8, p: 1, salt: 'f0e1d2c3b4a5968778695a4b3c2d1e0f' },
];

const vectors = CASES.map(({ password, log_n, r, p, salt }) => {
  const N = 2 ** log_n;
  const bytes = Buffer.from(salt, 'hex');
  const key = Buffer.from(scrypt(password, bytes, { N, r, p, dkLen: 32 })).toString('hex');
  const openssl = crypto.scryptSync(password, bytes, 32, { N, r, p, maxmem: 256 * N * r });
  assert.strictEqual(openssl.toString('hex'), key);
  return { password, log_n, r, p, salt_hex: salt, key_hex: key };
});

fs.writeFileSync('core/tests/fixtures/wallet-passwords.json', JSON.stringify({
  provenance: `@noble/hashes ${version} (tests/vectors/generate-wallet-password-vectors.cjs)`,
  vectors,
}, null, 2) + '\n');
