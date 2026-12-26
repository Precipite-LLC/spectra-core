#!/usr/bin/env python3
"""A Bitcoin phrase wallet's dapps against a loopback Esplora and UniSat
Ordinals indexer, each step a process of its own: a page reads nothing until
the user connects it, the connection outlives the process that made it, a
dapp's PSBT is reviewed in one process and signed, finalized and broadcast
with the review's digest in another, once, and a disconnected page reads
nothing again. A marketplace's listing is approved with what its coin carries
and signed without a broadcast; one of a plain coin, or of a coin the indexer
does not answer for, is refused. The review, the inputs the wallet signs and
the refusals are tested in core (core/src/send/tests/bitcoin_dapp.rs against bitcoinjs-lib,
and core/src/service/tests/send_stage_utxo.rs)."""
import base64
import json
from urllib.parse import unquote, urlsplit

from harness import Handler, Spectra, scratch, segwit_script, serve, transaction, txid, unisat_available, unisat_indexed
from multisig_psbt import BLOCK_ONE, NETWORK, PHRASES

ORIGIN = 'https://dapp.example'
RECIPIENT = NETWORK['psbt']['recipient']['address']


# SIGHASH_SINGLE|ANYONECANPAY, which a marketplace's listing is signed with.
LISTING = 0x83


def psbt(unsigned, listed=None):
    """A PSBT of `unsigned` and nothing else, base64: its global map, then
    an empty map per input and per output, but for input `listed`, which asks
    for a listing's hash type."""
    tx = bytes.fromhex(unsigned)
    assert len(tx) < 0xfd
    inputs = tx[4]
    outputs = tx[5 + inputs * 41]
    asked = b'\x01\x03\x04' + LISTING.to_bytes(4, 'little')
    maps = b''.join((asked if index == listed else b'') + b'\x00' for index in range(inputs)) + b'\x00' * outputs
    return base64.b64encode(b'psbt\xff\x01\x00' + bytes([len(tx)]) + tx + b'\x00' + maps).decode()


class Node(Handler):
    def text(self, value):
        self.reply_bytes(value.encode(), content_type='text/plain')

    def do_GET(self):
        parts = unquote(urlsplit(self.path).path).strip('/').split('/')
        if parts == ['block-height', '1']:
            return self.text(BLOCK_ONE)
        if parts == ['ordinals', 'v1', 'indexer', 'height', '1', 'block']:
            return self.reply({'code': 0, 'msg': 'ok', 'data': {'id': BLOCK_ONE, 'height': 1}})
        if parts[:3] == ['ordinals', 'v1', 'indexer'] and (indexed := unisat_indexed(parts[3:])):
            return self.reply(indexed)
        if parts[:4] == ['ordinals', 'v1', 'indexer', 'address'] and parts[5:] == ['available-utxo-data']:
            return self.reply(unisat_available(parts[4], self.state['funds'].get(parts[4], [])))
        carried = self.state['carried']
        if parts[:4] == ['ordinals', 'v1', 'indexer', 'utxo'] and (parts[4], int(parts[5])) in carried:
            return self.reply({'code': 0, 'msg': 'ok', 'data': carried[parts[4], int(parts[5])]})
        if parts[:5] == ['ordinals', 'v1', 'indexer', 'runes', 'utxo'] and parts[7:] == ['balance']:
            return self.reply({'code': 0, 'msg': 'ok', 'data': []})
        known = {txid(raw): raw for raw in self.state['transactions'] + self.state['broadcasts']}
        if parts[0] == 'tx' and parts[2:] == ['hex'] and parts[1] in known:
            return self.text(known[parts[1]])
        self.send_error(404, self.path)

    def do_POST(self):
        body = self.raw_body().decode()
        if self.path.rstrip('/') == '/tx':
            self.state['broadcasts'].append(body)
            return self.text(txid(body))
        self.send_error(404, self.path)


def call(method, *params):
    return json.dumps(dict(id=1, method=method, params=list(params)))


if __name__ == '__main__':
    with serve(Node, funds={}, carried={}, transactions=[], broadcasts=[]) as node, scratch('dapp-bitcoin') as directory:
        spectra = Spectra(directory, SPECTRA_SEED=PHRASES[0])
        spectra.run('wallet', 'import', '--chain', 'bitcoin', '--name', 'Bitcoin', '--no-password')
        spectra.run('endpoints', 'add', '--chain', 'bitcoin', '--api', 'esplora',
                    '--capabilities', 'balance,history,utxo,fee,broadcast,verification', node.url)
        spectra.run('endpoints', 'add', '--chain', 'bitcoin', '--api', 'unisat-open-api',
                    '--capabilities', 'verification,ordinals', f'{node.url}/ordinals')
        spectra.run('endpoints', 'custom-only', '--chain', 'bitcoin', 'true')
        own = spectra.run('wallet', 'show', 'Bitcoin')['wallet']['address']
        funding = transaction([('11' * 32, 0)], [(segwit_script(own), 100_000)])
        node.state['transactions'].append(funding)
        node.state['funds'][own] = [(txid(funding), 0, 100_000)]

        def request(*args):
            return spectra.run('dapp', 'request', 'Bitcoin', '--origin', ORIGIN, '--request', call(*args))

        def approve(approval, *args):
            return spectra.run('dapp', 'approve', 'Bitcoin', '--origin', ORIGIN, '--request', call(*args),
                               '--digest', approval['digest'])['answer']

        assert request('getAccounts')['answer']['error']['code'] == -32002
        connect = request('connect')['approval']
        assert connect['request'] == dict(kind='connect') and not connect['signs'], connect
        [account] = approve(connect, 'connect')['result']
        assert account['address'] == own and account['addressType'] == 'p2wpkh', account
        assert [c['origin'] for c in spectra.run('dapp', 'connections', 'Bitcoin')['connections']] == [ORIGIN]
        assert request('getAccounts')['answer']['result'] == [account]

        spend = psbt(transaction([(txid(funding), 0)], [(segwit_script(RECIPIENT), 99_000)]))
        asked = ('signPsbt', spend, None, True, True)
        review = request(*asked)['approval']
        assert review['signs'] and review['request']['kind'] == 'signPsbt', review
        reviewed = review['request']['review']
        assert (reviewed['coinChange'], reviewed['fee'], reviewed['signedInputs'], reviewed['broadcasts']) == (
            '-0.001', '0.00001', 1, True), reviewed
        assert reviewed['outputs'] == [dict(address=RECIPIENT, amount='0.00099', data=None, runestone=False)]
        declined = spectra.run('dapp', 'decline', '--request', call(*asked))['answer']
        assert declined['error']['code'] == -32000, declined
        assert not node.state['broadcasts']
        sent = approve(review, *asked)['result']
        [raw] = node.state['broadcasts']
        assert sent['txid'] == txid(raw), (sent, raw)
        assert raw[8:12] == '0001' and bytes.fromhex(raw)[6 + 1:6 + 33][::-1].hex() == txid(funding), raw

        # A marketplace's listing: the coin at index 1, beside a stand-in for
        # its buyer's input, which no server knows.
        inscribed = transaction([('22' * 32, 0)], [(segwit_script(own), 546)])
        plain = transaction([('33' * 32, 0)], [(segwit_script(own), 50_000)])
        node.state['transactions'] += [inscribed, plain]

        def carries(raw, value, inscriptions):
            node.state['carried'][txid(raw), 0] = dict(
                txid=txid(raw), vout=0, satoshi=value, scriptPk=segwit_script(own), height=1, isSpent=False,
                inscriptionsCount=len(inscriptions), inscriptions=inscriptions)

        def listing(raw, pays):
            return psbt(transaction([('ee' * 32, 0), (txid(raw), 0)],
                                    [(segwit_script(RECIPIENT), 1_200), (segwit_script(own), pays)]), listed=1)

        held = dict(inscriptionId=f'{txid(inscribed)}i0', inscriptionNumber=7, offset=0, contentType='image/png')
        carries(plain, 50_000, [])
        sale = ('signPsbt', listing(inscribed, 200_546), [1], True, False)
        unanswered = request(*sale)['answer']['error']
        assert unanswered['code'] == -32603, unanswered
        carries(inscribed, 546, [held])
        review = request(*sale)['approval']
        assert review['signs'] and review['request']['kind'] == 'signListing', review
        reviewed = review['request']['review']
        [coin] = reviewed['coins']
        assert coin == dict(
            outpoint=f'{txid(inscribed)}:0', value='0.00000546', unnamedInscriptions=0, runes=[],
            inscriptions=[dict(id=held['inscriptionId'], number=7, contentType='image/png')],
            paysAddress=own, pays='0.00200546', price='0.002'), coin
        assert (reviewed['price'], reviewed['unsignedInputs'], reviewed['finalizes']) == ('0.002', 1, True), reviewed
        signed = approve(review, *sale)['result']
        # Its witness is a signature ending in the listing's hash type, and
        # the wallet's key.
        assert signed['txid'] is None and f'{LISTING:02x}21' in signed['hex'], signed
        assert len(node.state['broadcasts']) == 1, node.state['broadcasts']
        for raw, pays, broadcast, why in [
            (plain, 100_000, False, 'no inscription and no rune'),
            (inscribed, 546, False, 'no more than the coin itself holds'),
            (inscribed, 200_546, True, 'broadcast by its buyer'),
        ]:
            refused = request('signPsbt', listing(raw, pays), [1], True, broadcast)['answer']['error']
            assert why in refused['info'], refused

        spectra.run('dapp', 'disconnect', 'Bitcoin', '--origin', ORIGIN)
        assert request('getAccounts')['answer']['error']['code'] == -32002
        assert spectra.run('dapp', 'connections', 'Bitcoin')['connections'] == []
    print('PASS bitcoin dapps: connected across processes, a PSBT reviewed then signed, finalized and broadcast '
          'once; a listing approved with its inscription and signed, a plain coin\'s refused; disconnected')
