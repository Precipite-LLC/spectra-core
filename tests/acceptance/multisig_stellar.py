#!/usr/bin/env python3
"""A Stellar payment its signers sign across two data directories, against
a loopback Horizon.

The account of core/tests/fixtures/stellar-multisig.json (three signers,
medium threshold two, and here the high one too) is watched in both
directories. A payment with a text memo is built in one; P1 signs it there,
P2 signs the copy the other directory imports, the copies join, and the
envelope is submitted once, under the session's transaction hash. A payment
of an issued asset and a change of the account's signers go the same way.
The rules each step is held to are core's tests (service::multisig_stellar).
"""
import base64
import copy
import hashlib
from urllib.parse import urlsplit

from harness import Handler, Spectra, fixture, scratch, serve

FIXTURE = fixture('stellar-multisig.json')
KEYS = FIXTURE['keys']
ACCOUNT = KEYS['p0']['address']
RECIPIENT = FIXTURE['transactions'][0]['payment']['destination']
ASSET = FIXTURE['issued_payments'][0]['asset']
PASSPHRASE = 'Test SDF Network ; September 2015'


def transaction_hash(envelope):
    """The hash of a transaction two signers signed, as Horizon answers it:
    the envelope ends in their count and two decorated signatures."""
    end = len(envelope) - 2 * (4 + 4 + 64) - 4
    assert int.from_bytes(envelope[end:end + 4], 'big') == 2, envelope.hex()
    network = hashlib.sha256(PASSPHRASE.encode()).digest()
    return hashlib.sha256(network + (2).to_bytes(4, 'big') + envelope[4:end]).hexdigest()


def trustline(balance):
    code, issuer = ASSET.split(':')
    return {'balance': balance, 'limit': '1000.0000000', 'buying_liabilities': '0.0000000',
            'selling_liabilities': '0.0000000', 'asset_type': 'credit_alphanum4', 'asset_code': code,
            'asset_issuer': issuer, 'is_authorized': True}


def account_json(address, submitted):
    """An account after `submitted` transactions of the multisig's."""
    if address == ACCOUNT:
        account = copy.deepcopy(FIXTURE['horizon']['account_response'])
        account['sequence'] = str(int(account['sequence']) + submitted)
        account['subentry_count'] += 1
        account['thresholds']['high_threshold'] = 2
        account['balances'].append(trustline('20.0000000'))
        return account
    return {'id': address, 'account_id': address, 'sequence': '700', 'subentry_count': 0,
            'thresholds': {'low_threshold': 0, 'med_threshold': 0, 'high_threshold': 0},
            'balances': [{'balance': '50.0000000', 'asset_type': 'native', 'buying_liabilities': '0.0000000',
                          'selling_liabilities': '0.0000000'}] + [trustline('0.0000000')] * (address == RECIPIENT),
            'signers': [{'weight': 1, 'key': address, 'type': 'ed25519_public_key'}], 'data': {},
            'flags': {'auth_immutable': False}}


class Horizon(Handler):
    def do_GET(self):
        path = urlsplit(self.path).path.rstrip('/')
        if path == '':
            return self.reply({'network_passphrase': PASSPHRASE})
        if path == '/fee_stats':
            return self.reply({'fee_charged': {'mode': '100'}})
        if path == '/ledgers':
            return self.reply({'_embedded': {'records': [{'base_reserve_in_stroops': 5_000_000}]}})
        if path.startswith('/accounts/'):
            return self.reply(account_json(path.split('/')[2], len(self.state['submitted'])))
        self.reply({'status': 404}, 404)

    def do_POST(self):
        submitted = self.horizon_submission()
        if submitted is None:
            return
        envelope = base64.b64decode(submitted)
        self.state['submitted'].append(envelope)
        self.reply({'hash': transaction_hash(envelope), 'successful': True})


if __name__ == '__main__':
    with serve(Horizon, submitted=[]) as node, scratch('stellar-multisig') as directory:
        spectra = Spectra(directory)

        a, b = spectra / 'a', spectra / 'b'
        for signer, name, key in [(a, 'Signer1', 'p1'), (b, 'Signer2', 'p2')]:
            signer.run('endpoints', 'add', '--chain', 'stellar-testnet', '--api', 'horizon', '--capabilities',
                       'balance,fee,verification,broadcast,token-balance', node.url)
            signer.run('endpoints', 'custom-only', '--chain', 'stellar-testnet', 'true')
            signer.run('wallet', 'watch', '--chain', 'stellar-testnet', '--name', 'Account', '--address', ACCOUNT)
            signer.run('wallet', 'import', '--chain', 'stellar-testnet', '--name', name, '--no-password',
                       env={'SPECTRA_SEED': KEYS[key]['phrase']})
            signer.run('token', 'add', '--chain', 'stellar-testnet', '--symbol', 'USDC', '--name', 'USDC',
                       '--contract', ASSET, '--decimals', '7')

        created = a.run('multisig', 'create', 'Account', '--to', RECIPIENT, '--amount', '10',
                        '--memo-text', 'rent')['session']
        by_p1 = a.sign(created, 'Signer1')
        at_b = b.run('multisig', 'import', 'Account', '--data', by_p1['data'])['session']
        assert at_b['reviewDigest'] == created['reviewDigest'], at_b
        by_p2 = b.sign(at_b, 'Signer2')
        assert by_p2['complete'], by_p2

        joined = a.run('multisig', 'import', 'Account', '--data', by_p2['data'])['session']
        assert joined['id'] == created['id'] and joined['complete'], joined
        sent = a.run('multisig', 'submit', created['id'], '--yes')['session']
        [envelope] = node.state['submitted']
        assert sent['submittedTxid'] == transaction_hash(envelope) == created['transactionId'], sent

        def carried_out(created):
            """`created` signed in both directories and submitted from the other."""
            by_p1 = a.sign(created, 'Signer1')
            at_b = b.run('multisig', 'import', 'Account', '--data', by_p1['data'])['session']
            assert at_b['reviewDigest'] == created['reviewDigest'], at_b
            by_p2 = b.sign(at_b, 'Signer2')
            assert by_p2['complete'], by_p2
            sent = b.run('multisig', 'submit', at_b['id'], '--yes')['session']
            envelope = node.state['submitted'][-1]
            assert sent['submittedTxid'] == transaction_hash(envelope) == created['transactionId'], sent
            return at_b

        paid = carried_out(a.run('multisig', 'create', 'Account', '--to', RECIPIENT, '--amount', '12.5',
                                 '--asset', ASSET)['session'])
        [output] = paid['outputs']
        assert (output['address'], output['value'], output['asset']) == (RECIPIENT, '125000000', ASSET), paid

        changed = carried_out(a.run('multisig', 'change-signers', 'Account', '--signer', KEYS['p1']['address'] + ':2',
                                    '--signer', KEYS['p2']['address'], '--threshold', '2',
                                    '--high-threshold', '3')['session'])
        assert changed['outputs'] == [] and changed['fee'] == '100', changed
        medium = changed['change']['permissions'][1]
        assert (medium['thresholdBefore'], medium['threshold']) == (2, 2), medium
        assert {row['signer']: (row['weightBefore'], row['weight']) for row in medium['signers']} == {
            KEYS['p0']['address']: (1, 0), KEYS['p1']['address']: (1, 2), KEYS['p2']['address']: (1, 1)}, medium
        assert len(node.state['submitted']) == 3, node.state['submitted']
    print('PASS stellar multisig: a payment with a memo signed in two data directories, joined and submitted '
          'once under its session\'s transaction hash; an issued asset paid and the signers changed the same way')
