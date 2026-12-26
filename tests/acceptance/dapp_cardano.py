#!/usr/bin/env python3
"""A Cardano wallet's dapps against a loopback Koios, each step a process of
its own: a page reads nothing until the user connects it, the connection
outlives the process that made it, a dApp's transaction is reviewed in one
process and signed with the review's digest in another, its witnesses are
cardano-serialization-lib's, a signed transaction is submitted through the
wallet's node once, and a disconnected page reads nothing again. A page
connected with CIP-95 reads the DRep key the wallet shows and has a vote
signed, and one connected without it is refused both. The reads, refusals
and reviews themselves are tested in core."""
import json

from harness import ABANDON, Handler, Spectra, fixture, scratch, serve

VECTORS = fixture('cardano-dapp.json')
ORIGIN = 'https://dapp.example'
WALLET_ROWS = [row for row in VECTORS['outputs'] if row['address'] in (VECTORS['own'], VECTORS['second'])]


class Node(Handler):
    def do_GET(self):
        assert self.path.endswith('/genesis'), self.path
        self.reply([dict(networkmagic='764824073', networkid='Mainnet')])

    def do_POST(self):
        if self.path.endswith('/submittx'):
            self.state['submitted'].append(self.raw_body().hex())
            return self.reply('ab' * 32, 202)
        request, path = self.body(), self.path.split('?')[0]
        if path.endswith('/account_addresses'):
            return self.reply([dict(stake_address=VECTORS['reward'], addresses=[VECTORS['own'], VECTORS['second']])])
        if path.endswith('/account_info'):
            return self.reply([dict(stake_address=VECTORS['reward'], status='registered', rewards_available='0',
                                    total_balance='0', deposit='2000000', delegated_pool=None, delegated_drep=None)])
        if path.endswith('/asset_info'):
            return self.reply([])
        if path.endswith('/utxo_info'):
            refs = request['_utxo_refs']
            return self.reply([row for row in VECTORS['outputs'] if f"{row['tx_hash']}#{row['tx_index']}" in refs])
        assert path.endswith('/address_utxos'), self.path
        self.koios_list([row for row in WALLET_ROWS if row['address'] in request['_addresses']])


def call(method, *params):
    return json.dumps(dict(id=1, method=method, params=list(params)))


def witnesses(witness_set):
    """The (vkey, signature) pairs of a witness set `{0: 258([[vkey, sig], …])}`
    of 32- and 64-byte strings, sorted."""
    raw = bytes.fromhex(witness_set)
    pairs, at = [], raw.index(bytes.fromhex('5820'))
    while at < len(raw):
        vkey = raw[at + 2:at + 34]
        signature = raw[at + 36:at + 100]
        pairs.append((vkey.hex(), signature.hex()))
        at += 101
    return sorted(pairs)


if __name__ == '__main__':
    with serve(Node, submitted=[]) as node, scratch('dapp-cardano') as directory:
        submitted, endpoint = node.state['submitted'], node.url
        spectra = Spectra(directory, SPECTRA_SEED=ABANDON)
        imported = spectra.run('wallet', 'import', '--chain', 'cardano', '--name', 'Cardano', '--no-password')
        assert imported['wallet']['address'] == VECTORS['own'], imported
        spectra.run('endpoints', 'add', '--chain', 'cardano', '--api', 'koios', '--capabilities',
                    'balance,utxo,fee,verification,broadcast', endpoint)
        spectra.run('endpoints', 'custom-only', '--chain', 'cardano', 'true')

        def request(*args):
            return spectra.run('dapp', 'request', 'Cardano', '--origin', ORIGIN, '--request', call(*args))

        def approve(approval, *args):
            return spectra.run('dapp', 'approve', 'Cardano', '--origin', ORIGIN, '--request', call(*args),
                               '--digest', approval['digest'])['answer']

        assert request('getBalance')['answer']['error']['code'] == -3
        connect = request('enable')['approval']
        assert connect['request'] == dict(kind='connect') and not connect['signs'], connect
        spectra.fail('dapp', 'approve', 'Cardano', '--origin', ORIGIN, '--request', call('enable'),
                     '--digest', '00' * 32, code=3)
        assert approve(connect, 'enable') == dict(id=1, result=[])
        assert [c['origin'] for c in spectra.run('dapp', 'connections', 'Cardano')['connections']] == [ORIGIN]
        assert request('isEnabled')['answer']['result'] is True
        assert request('getChangeAddress')['answer']['result'] == VECTORS['own_hex']

        transaction = VECTORS['dapp']['transaction']
        review = request('signTx', transaction)['approval']
        assert review['request']['review']['transactionId'] == VECTORS['dapp']['id'], review
        assert review['request']['review']['adaChange'] == '-1.2', review
        signed = approve(review, 'signTx', transaction)['result']
        assert witnesses(signed) == witnesses(VECTORS['dapp']['witness_set']), signed
        declined = spectra.run('dapp', 'decline', '--request', call('signTx', transaction))['answer']
        assert declined['error']['code'] == 2, declined

        assert request('submitTx', transaction)['answer']['result'] == 'ab' * 32
        assert submitted == [transaction], submitted

        # CIP-95: asked for again of a page connected without it.
        cip95 = VECTORS['cip95']
        drep = spectra.run('dapp', 'drep', 'Cardano')['drep']
        assert drep == dict(path="m/1852'/1815'/0'/3/0", publicKey=cip95['public_key'], drepId=cip95['drep_id'],
                            cip105Id=cip95['cip105_id']), drep
        vote = cip95['vote']['transaction']
        assert request('cip95.getPubDRepKey')['answer']['error']['code'] == -3
        assert request('signTx', vote)['answer']['error']['code'] == -3
        governs = dict(extensions=[dict(cip=95)])
        connect = request('enable', governs)['approval']
        assert connect['request'] == dict(kind='connectGovernance') and not connect['signs'], connect
        assert approve(connect, 'enable', governs) == dict(id=1, result=[dict(cip=95)])
        assert spectra.run('dapp', 'connections', 'Cardano')['connections'][0]['extensions'] == [95]
        assert request('getExtensions', governs)['answer']['result'] == [dict(cip=95)]
        assert request('cip95.getPubDRepKey')['answer']['result'] == cip95['public_key']
        assert request('cip95.getRegisteredPubStakeKeys')['answer']['result'] == [cip95['stake_public_key']]
        assert request('cip95.getUnregisteredPubStakeKeys')['answer']['result'] == []
        review = request('signTx', vote)['approval']
        votes = [item['vote'] for item in review['request']['review']['governance']]
        assert {(v['drep'], v['own'], v['choice']) for v in votes} == {
            (cip95['drep_id'], True, choice) for choice in ('yes', 'no', 'abstain')}, votes
        signed = approve(review, 'signTx', vote)['result']
        assert witnesses(signed) == witnesses(cip95['vote']['witness_set']), signed
        refused = request('signTx', cip95['pool_vote']['transaction'], True)['answer']
        assert refused['error']['code'] == -1, refused
        data = request('cip95.signData', cip95['key_hash'], cip95['sign_data']['payload'])['approval']
        assert data['request']['review']['key'] == 'drep', data
        assert approve(data, 'cip95.signData', cip95['key_hash'], cip95['sign_data']['payload'])['result'] == {
            name: cip95['sign_data'][name] for name in ('signature', 'key')}

        http = spectra.run('dapp', 'request', 'Cardano', '--origin', 'http://dapp.example', '--request',
                           call('getBalance'))['answer']
        assert http['error']['code'] == -3, http
        spectra.run('dapp', 'disconnect', 'Cardano', '--origin', ORIGIN)
        assert request('getBalance')['answer']['error']['code'] == -3
        assert spectra.run('dapp', 'connections', 'Cardano')['connections'] == []
        print('Cardano dapps: connected across processes, a transaction reviewed then signed and submitted, '
              'a vote signed by the DRep key for a page given CIP-95, disconnected')
