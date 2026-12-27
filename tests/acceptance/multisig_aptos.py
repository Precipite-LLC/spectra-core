#!/usr/bin/env python3
"""An Aptos MultiKey transfer its members sign across two data directories,
against a loopback Aptos node.

The MultiKey of core/tests/fixtures/aptos-multikey.json (two Ed25519 keys
and a secp256k1 key, two required) is watched from its policy in both
directories. A transfer is built in one; P0 signs it there, P1 signs the
copy the other directory imports, the copies join, and the signed
transaction is submitted once, under the session's transaction hash. A
transfer of a fungible asset, tracked in both, goes the same way. The
rules each step is held to, and Sui's, are core's tests
(service::multisig_aptos, service::multisig_sui, send::aptos_multikey,
send::sui_multisig).
"""
import hashlib
import json
from urllib.parse import urlsplit

from harness import Handler, Spectra, fixture, scratch, serve

APTOS = fixture('aptos-multikey.json')
TOKEN = next(row for row in APTOS['token_transfers'] if row['name'] == 'fungible_asset')


def transaction_hash(signed):
    prefix = hashlib.sha3_256(b'APTOS::Transaction').digest()
    return '0x' + hashlib.sha3_256(prefix + b'\0' + signed).hexdigest()


class Node(Handler):
    def do_GET(self):
        path = urlsplit(self.path).path
        if path == '/':
            return self.reply({'chain_id': 2, 'ledger_version': '9'})
        if path == '/estimate_gas_price':
            return self.reply({'gas_estimate': 100})
        if path.startswith('/accounts/'):
            return self.reply({'sequence_number': str(5 + len(self.state['submitted'])),
                               'authentication_key': APTOS['multi_key']['authentication_key']})
        self.reply({'error': path}, 404)

    def do_POST(self):
        body = self.raw_body()
        path = urlsplit(self.path).path
        if path == '/view':
            call = json.loads(body)
            if call['function'] == '0x1::fungible_asset::decimals':
                assert call['arguments'] == [TOKEN['token']], call
                return self.reply([6])
            if TOKEN['token'] in call['arguments']:
                return self.reply(['3000000'])
            assert call['function'] == '0x1::coin::balance', call
            return self.reply(['10000000000'])
        if path == '/transactions/simulate':
            assert not urlsplit(self.path).query, 'no estimate replaces its gas terms'
            return self.reply([{'success': True, 'vm_status': 'Executed successfully', 'gas_used': '1000'}])
        assert path == '/transactions', path
        assert self.headers['Content-Type'] == 'application/x.aptos.signed_transaction+bcs'
        self.state['submitted'].append(body)
        self.reply({'hash': transaction_hash(body)})


if __name__ == '__main__':
    with serve(Node, submitted=[]) as node, scratch('multikey') as directory:
        spectra = Spectra(directory)

        a, b = spectra / 'a', spectra / 'b'
        keys = [f"{k['scheme']}-pub-0x{k['public_key']}" for k in APTOS['keys']]
        policy = json.dumps({'signaturesRequired': 2, 'publicKeys': keys})
        for signer, name, phrase in [(a, 'Signer0', APTOS['keys'][0]['phrase']),
                                     (b, 'Signer1', APTOS['keys'][1]['phrase'])]:
            signer.run('endpoints', 'add', '--chain', 'aptos-testnet', '--api', 'aptos-rest', '--capabilities',
                       'balance,fee,verification,broadcast,token-balance', node.url)
            signer.run('endpoints', 'custom-only', '--chain', 'aptos-testnet', 'true')
            signer.run('wallet', 'watch', '--chain', 'aptos-testnet', '--name', 'Shared', '--multisig', policy)
            signer.run('wallet', 'import', '--chain', 'aptos-testnet', '--name', name, '--no-password',
                       env={'SPECTRA_SEED': phrase})

        created = a.run('multisig', 'create', 'Shared', '--to', APTOS['transaction']['recipient'],
                        '--amount', '0.01')['session']
        # Half again the 1,000 gas units its simulation used, at 100 octas.
        assert created['fee'] == '150000', created
        by_p0 = a.sign(created, 'Signer0')
        at_b = b.run('multisig', 'import', 'Shared', '--data', by_p0['data'])['session']
        assert at_b['reviewDigest'] == created['reviewDigest'], at_b
        by_p1 = b.sign(at_b, 'Signer1')
        assert by_p1['complete'], by_p1
        joined = a.run('multisig', 'import', 'Shared', '--data', by_p1['data'])['session']
        assert joined['id'] == created['id'] and joined['complete'], joined
        sent = a.run('multisig', 'submit', created['id'], '--yes')['session']
        [signed] = node.state['submitted']
        assert sent['submittedTxid'] == transaction_hash(signed) == joined['transactionId'], sent

        for signer in (a, b):
            signer.run('token', 'add', '--chain', 'aptos-testnet', '--standard', 'AIP-21', '--symbol', 'TEST',
                       '--name', 'Test', '--contract', TOKEN['token'], '--decimals', '6')
        pay = ['multisig', 'create', 'Shared', '--to', APTOS['transaction']['recipient'], '--asset', TOKEN['token']]
        a.fail(*pay, '--amount', '3.000001')
        paid = a.run(*pay, '--amount', '2.5')['session']
        [output] = paid['outputs']
        assert (output['asset'], output['value'], output['symbol']) == (TOKEN['token'], TOKEN['amount'], 'TEST'), paid
        by_p0 = a.sign(paid, 'Signer0')
        at_b = b.run('multisig', 'import', 'Shared', '--data', by_p0['data'])['session']
        assert at_b['reviewDigest'] == paid['reviewDigest'], at_b
        by_both = b.sign(at_b, 'Signer1')
        assert by_both['complete'], by_both
        sent = b.run('multisig', 'submit', at_b['id'], '--yes')['session']
        signed = node.state['submitted'][1]
        assert sent['submittedTxid'] == transaction_hash(signed) == by_both['transactionId'], sent
        # The transfer the SDK builds, but for its sequence and what follows
        # the call: its gas terms, its expiration and the network.
        built = bytes.fromhex(TOKEN['raw'])
        assert signed[40:len(built) - 25] == built[40:-25], signed.hex()
    print('PASS aptos multisig: a MultiKey transfer signed in two data directories, joined and submitted once '
          'under its session\'s transaction hash, and one of a fungible asset the same way')
