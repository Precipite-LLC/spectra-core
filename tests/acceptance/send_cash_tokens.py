#!/usr/bin/env python3
"""CashTokens sent from Bitcoin Cash wallets against a loopback Blockbook and
token registry, across processes. A phrase wallet states the address its
tokens are received at, lists what it holds, is refused a recipient whose
address does not say it takes tokens, and sends part of a holding, signed in
one process and broadcast once as signed by the next, which pays out every
token it spends. A 2-of-3 account does the same between two cosigners in
their own data directories, who read the same payment of the token.

Core's tests own the rules: the bytes against libauth
(core/src/send/tests/legacy_p2pkh.rs, p2sh_multisig.rs) and what is spent,
paid back and refused (core/src/service/tests/send_stage_cash_tokens.rs,
multisig_psbt.rs)."""
from urllib.parse import unquote, urlsplit

from harness import Handler, Spectra, b58decode, coin, fixture, scratch, serve, signed_by, txid

FIXTURE = fixture('p2sh-multisig.json')
PHRASES = FIXTURE['phrases']
NETWORK = next(entry for entry in FIXTURE['networks'] if entry['chain'] == 'bitcoin-cash')
CATEGORY = 'b38a33f750f84c5c169a6f23cb873e6e79605021585d4f3408789689ed87f366'
SPLIT_BLOCK = '0000000000000000029e471c41818d24b8b74c911071c4ef0b4a0509f9b5a8ce'
CHARSET = 'qpzry9x8gf2tvdw0s3jn54khce6mua7l'


def script_of(address):
    """The locking script (hex) of a Base58 or a CashAddr address, and
    whether the address says it takes CashTokens."""
    if address[0] in '13':
        raw = b58decode(address)[:21]
        version, hashed, aware = 8 if raw[0] == 5 else 0, raw[1:], False
    else:
        bits = ''.join(f'{CHARSET.index(c):05b}' for c in address.partition(':')[2] or address)
        raw = bytes(int(bits[i:i + 8], 2) for i in range(0, 168, 8))
        version, hashed, aware = raw[0] & ~0x10, raw[1:], bool(raw[0] & 0x10)
    return (f'76a914{hashed.hex()}88ac' if version == 0 else f'a914{hashed.hex()}87'), aware


def compact(value):
    if value < 0xfd:
        return bytes([value])
    return b'\xfd' + value.to_bytes(2, 'little')


def carrying(amount, script):
    """`script` (hex) behind the prefix of `amount` fungible tokens."""
    return (b'\xef' + bytes.fromhex(CATEGORY)[::-1] + b'\x10' + compact(amount)).hex() + script


def outputs(raw):
    """A transaction's outputs: the locking script, the tokens it holds of
    the category, and its value."""
    tx, at = bytes.fromhex(raw), 4

    def count():
        nonlocal at
        first, at = tx[at], at + 1
        size = {0xfd: 2, 0xfe: 4}.get(first, 0)
        at += size
        return int.from_bytes(tx[at - size:at], 'little') if size else first

    for _ in range(count()):
        at += 36
        script = count()
        at += script + 4
    paid = []
    for _ in range(count()):
        value, at = int.from_bytes(tx[at:at + 8], 'little'), at + 8
        end = count()
        end += at
        amount = 0
        if tx[at] == 0xef:
            assert tx[at + 1:at + 33] == bytes.fromhex(CATEGORY)[::-1] and tx[at + 33] == 0x10, raw
            at += 34
            amount = count()
        paid.append((tx[at:end].hex(), amount, value))
        at = end
    return paid


class Node(Handler):
    def do_GET(self):
        parts = unquote(urlsplit(self.path).path).strip('/').split('/')
        coins = self.state['coins']
        match parts:
            case ['bcmr', 'api', 'registries', category, 'latest']:
                return self.reply({'identities': {category: {'2024-04-16T00:00:00.000Z': {
                    'name': 'Moria USD', 'token': {'category': category, 'symbol': 'MUSD', 'decimals': 2}}}}})
            case ['api', 'v2']:
                return self.reply({'blockbook': {'bestHeight': 900_000}, 'backend': {'blocks': 900_000}})
            # Bitcoin Cash's own block at the height eCash split from it.
            case ['api', 'v2', 'block-index', '661648']:
                return self.reply({'blockHash': SPLIT_BLOCK})
            case ['api', 'v2', 'utxo', address]:
                return self.reply([{'txid': t, 'vout': n, 'value': str(v), 'confirmations': 6, 'height': 899_995}
                                   for script, (t, n, v), _ in coins if script == script_of(address)[0]])
            case ['api', 'v2', 'address', address]:
                held = [v for script, (_, _, v), _ in coins if script == script_of(address)[0]]
                return self.reply({'address': address, 'balance': str(sum(held)), 'unconfirmedBalance': '0',
                                   'txs': len(held), 'unconfirmedTxs': 0, 'page': 1, 'totalPages': 1,
                                   'transactions': []})
            case ['api', 'v2', 'tx', asked]:
                for _, (known, _, _), raw in coins:
                    if known == asked:
                        return self.reply({'txid': known, 'hex': raw, 'confirmations': 6, 'blockHeight': 899_995})
        self.send_error(404, self.path)

    def do_POST(self):
        raw = self.raw_body().decode()
        self.state['submitted'].append(raw)
        self.reply({'result': txid(raw)})


def fund(node, address, *held):
    """Pay `address` one coin per (serial, value, tokens)."""
    script = script_of(address)[0]
    for serial, value, tokens in held:
        paid, raw = coin(serial, 0, carrying(tokens, script) if tokens else script, value)
        node.state['coins'].append((script, paid, raw))


def reading(spectra, node):
    spectra.run('endpoints', 'add', '--chain', 'bitcoin-cash', '--api', 'blockbook',
                '--capabilities', 'balance,history,utxo,broadcast,verification', node.url)
    spectra.run('endpoints', 'add', '--chain', 'bitcoin-cash', '--api', 'bcmr',
                '--capabilities', 'token-balance', f'{node.url}/bcmr')
    spectra.run('endpoints', 'custom-only', '--chain', 'bitcoin-cash', 'true')
    return spectra


def track(spectra):
    spectra.run('token', 'add', '--chain', 'bitcoin-cash', '--symbol', 'MUSD', '--name', 'Moria USD',
                '--contract', CATEGORY, '--decimals', '2')


if __name__ == '__main__':
    with serve(Node, coins=[], submitted=[]) as node, scratch('cash-tokens') as directory:
        submitted = node.state['submitted']
        payer = Spectra(directory, SPECTRA_SEED=PHRASES[1]) / 'payer'
        payer.run('wallet', 'import', '--chain', 'bitcoin-cash', '--name', 'Payee', '--no-password')
        payee = payer.run('wallet', 'receive', 'Payee')
        plain, aware = payee['address'], payee['token_address']
        assert script_of(plain) == (script_of(aware)[0], False) and script_of(aware)[1], payee

        holder = reading(Spectra(directory, SPECTRA_SEED=PHRASES[0]) / 'holder', node)
        wallet = holder.run('wallet', 'import', '--chain', 'bitcoin-cash', '--name', 'Holder', '--no-password')['wallet']
        fund(node, wallet['address'], (1, 1_000, 500), (2, 1_000, 1_000), (3, 100_000, 0))
        [held] = holder.run('wallet', 'held-tokens', 'Holder')['tokens']
        assert (held['contract'], held['balance']) == (CATEGORY, '15'), held
        track(holder)

        build = ('send', 'build', 'Holder', '--contract', CATEGORY, '--decimals', '2', '--amount', '12', '--to')
        refusal = holder.fail(*build, plain)
        assert 'is not an address for CashTokens' in refusal['error'], refusal
        built = holder.run(*build, aware)['artifact']
        signed = holder.run('send', 'sign', built['id'], '--review-digest', built['review_digest'])['artifact']
        assert not submitted
        holder.run('send', 'broadcast-signed', signed['id'], '--endpoint', node.url, '--yes')
        [raw] = submitted
        own = script_of(wallet['address'])[0]
        paid = outputs(raw)
        assert [(script, tokens) for script, tokens, _ in paid] == [
            (script_of(aware)[0], 1_200), (own, 300), (own, 0)], paid

        # The account's two cosigners, each in a directory of their own.
        keys = ','.join(f"[{c['fingerprint']}/{c['origin']}]{c['xpub']}/<0;1>/*" for c in NETWORK['cosigners'])
        address = {(a['branch'], a['index']): a['address'] for a in NETWORK['addresses']}
        fund(node, address[(0, 0)], (4, 1_000, 900), (5, 50_000, 0))
        signers = [reading(Spectra(directory) / name, node) for name in ('a', 'b')]
        for cosigner, signer in enumerate(signers):
            signer.run('wallet', 'watch', '--chain', 'bitcoin-cash', '--name', 'Vault',
                       '--multisig', f'sh(sortedmulti(2,{keys}))')
            signer.run('wallet', 'import', '--chain', 'bitcoin-cash', '--name', 'Vault', '--upgrade', 'Vault',
                       '--no-password', env={'SPECTRA_SEED': PHRASES[cosigner]})
        a, b = signers
        track(a)
        create = ('multisig', 'create', 'Vault', '--asset', CATEGORY, '--fee-rate', '1', '--to', aware, '--amount')
        a.fail(*create, '9.01')
        created = a.run(*create, '8')['session']
        assert [(o['value'], o['isChange'], o['asset']) for o in created['outputs'][:1]] == [('800', False, CATEGORY)], created
        ours = a.run('multisig', 'sign', created['id'], '--review-digest', created['reviewDigest'])['session']
        read = b.run('multisig', 'import', 'Vault', '--data', ours['data'])['session']
        assert read['transactionId'] == created['transactionId'], read
        # The second cosigner's list lacks the token, so its review states base
        # units, and has a digest of its own; what is paid is the same.
        paid = [[(o['address'], o['value'], o['isChange'], o['asset']) for o in session['outputs']]
                for session in (created, read)]
        assert paid[0] == paid[1], paid
        both = b.run('multisig', 'sign', read['id'], '--review-digest', read['reviewDigest'])['session']
        assert both['complete'], both
        assert signed_by(both) == sorted(c['fingerprint'] for c in NETWORK['cosigners'][:2]), both
        raw = b.run('multisig', 'finalize', both['id'])['raw']
        paid = outputs(raw)
        assert paid[0][:2] == (script_of(aware)[0], 800) and sum(tokens for _, tokens, _ in paid) == 900, paid
        sent = b.run('multisig', 'submit', both['id'], '--yes')['session']
        assert submitted[1:] == [raw] and sent['submittedTxid'] == txid(raw), sent
    print('PASS cash tokens: a phrase wallet states its token address, lists its holding and sends part of it, the '
          'rest paid back, to a token-aware address alone; a 2-of-3 account pays the token between two cosigners, broadcast once')
