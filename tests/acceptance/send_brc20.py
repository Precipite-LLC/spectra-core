#!/usr/bin/env python3
"""A Taproot phrase wallet sends a BRC-20 token against a loopback Esplora
and UniSat Ordinals indexer, across processes. One process inscribes the
transfer and signs its two transactions; the next broadcasts them, and the
node takes the first and refuses the second; another finds the second
missing and submits the stored pair again. The same phrase in an empty data
directory, which has no second transaction to submit, takes back what the
first paid. Once the indexer lists the inscription, a later process sends it,
and its output goes whole to the recipient.

Core's tests own the rules: the inscription's bytes against an independent
inscriber (core/src/send/tests/inscription.rs), and amounts, balances and
refusals (core/src/service/tests/wallet_brc20.rs)."""
from urllib.parse import unquote, urlsplit

from harness import (Handler, Spectra, coin, fixture, scratch, segwit_script, serve, txid, unisat_available,
                     unisat_indexed)
from multisig_psbt import BLOCK_ONE, NETWORK
from send_bitcoin import first_outpoint, output

VECTORS = fixture('brc20-inscriptions.json')
HOLDER = VECTORS['holder']
RECIPIENT = NETWORK['psbt']['recipient']['address']
POSTAGE = 546
REJECTED = 3


class Node(Handler):
    def text(self, value, code=200):
        self.reply_bytes(value.encode(), code=code, content_type='text/plain')

    def data(self, data):
        self.reply({'code': 0, 'msg': 'ok', 'data': data})

    def transactions(self):
        """Every transaction the node has, by id, and the ids of those in no
        block: what it accepted, until `mined` is set."""
        sent = {txid(raw): raw for raw in self.state['accepted']}
        known = {txid(raw): raw for raw in self.state['funding']} | sent
        return known, set() if self.state['mined'] else set(sent)

    def coins(self, address):
        """The coins an address holds: the wallet's own, and what the first
        transaction paid at the one it paid."""
        paid = self.state['committed']
        if address == HOLDER:
            return self.state['plain']
        return [paid[1]] if paid and segwit_script(address) == paid[0] else []

    def ordinals(self, parts):
        inscription = self.state['inscription']
        held = {'data': {'op': 'transfer', 'tick': 'ordi', 'amt': '2.5'}, 'inscriptionId': inscription,
                'inscriptionNumber': 7, 'confirmations': 1}
        at = {'txid': (inscription or '').partition('i')[0], 'vout': 0, 'satoshi': POSTAGE, 'height': 1,
              'scriptPk': segwit_script(HOLDER), 'confirmations': 1, 'isSpent': False, 'inscriptionsCount': 1,
              'inscriptions': [{'inscriptionId': inscription, 'inscriptionNumber': 7, 'offset': 0,
                                'contentType': 'text/plain;charset=utf-8'}]}
        if indexed := unisat_indexed(parts):
            return self.reply(indexed)
        match parts:
            case ['height', '1', 'block']:
                return self.data({'id': BLOCK_ONE, 'height': 1})
            case ['address', address, 'available-utxo-data']:
                return self.reply(unisat_available(address, self.coins(address)))
            case ['address', _, 'inscription-utxo-data']:
                return self.data({'cursor': 0, 'total': int(bool(inscription)), 'utxo': [at] if inscription else []})
            case ['brc20', 'ordi', 'info']:
                return self.data({'ticker': 'ordi', 'decimal': 18})
            case ['address', _, 'brc20', 'summary']:
                return self.data({'start': 0, 'total': 1, 'detail': [{
                    'ticker': 'ordi', 'decimal': 18, 'overallBalance': '10',
                    'transferableBalance': '2.5' if inscription else '0'}]})
            case ['address', _, 'brc20', 'ordi', 'info']:
                left = '7.5' if inscription else '10'
                return self.data({'ticker': 'ordi', 'availableBalance': left, 'availableBalanceSafe': left})
            case ['address', _, 'brc20', 'ordi', 'transferable-inscriptions']:
                return self.data({'start': 0, 'total': int(bool(inscription)), 'detail': [held] if inscription else []})
            case ['inscription', 'info', asked]:
                return self.data({'inscriptionId': asked, 'inscriptionNumber': 7, 'utxo': at,
                                  'brc20': held['data']} if asked == inscription else None)
            case ['runes', 'utxo', _, _, 'balance']:
                return self.data([])
        self.send_error(404, self.path)

    def do_GET(self):
        parts = unquote(urlsplit(self.path).path).strip('/').split('/')
        known, pending = self.transactions()
        if parts[:3] == ['ordinals', 'v1', 'indexer']:
            return self.ordinals(parts[3:])
        match parts:
            case ['block-height', '1']:
                return self.text(BLOCK_ONE)
            case ['fee-estimates']:
                return self.reply({'1': 3.0, '6': 2.0, '144': 1.0})
            case ['address', address, 'utxo']:
                held = list(self.coins(address))
                if self.state['inscription']:
                    held.append((self.state['inscription'].partition('i')[0], 0, POSTAGE))
                return self.reply([{'txid': t, 'vout': n, 'value': v, 'status': {'confirmed': True, 'block_height': 1}}
                                   for t, n, v in held])
            case ['address', _, 'txs']:
                return self.reply([])
            case ['address', address]:
                none = {'funded_txo_sum': 0, 'spent_txo_sum': 0, 'tx_count': 0}
                return self.reply({'address': address, 'chain_stats': none, 'mempool_stats': none})
            case ['tx', asked, 'status'] if asked in known:
                return self.reply({'confirmed': False} if asked in pending else {'confirmed': True, 'block_height': 1})
            case ['tx', asked, 'hex'] if asked in known:
                return self.text(known[asked])
        self.text('Transaction not found', code=404)

    def do_POST(self):
        raw = self.raw_body().decode()
        self.state['submitted'].append(raw)
        if len(self.state['submitted']) == self.state['refused']:
            return self.text('sendrawtransaction RPC error: {"code":-26,"message":"min relay fee not met"}', code=400)
        self.state['accepted'].append(raw)
        self.text(txid(raw))


def holder(directory, node):
    spectra = Spectra(directory, SPECTRA_SEED=VECTORS['mnemonic'])
    spectra.run('wallet', 'import', '--chain', 'bitcoin', '--name', 'Holder', '--profile', 'taproot', '--no-password')
    spectra.run('endpoints', 'add', '--chain', 'bitcoin', '--api', 'esplora',
                '--capabilities', 'balance,history,utxo,fee,broadcast,verification', node.url)
    spectra.run('endpoints', 'add', '--chain', 'bitcoin', '--api', 'unisat-open-api',
                '--capabilities', 'verification,ordinals', f'{node.url}/ordinals')
    spectra.run('endpoints', 'custom-only', '--chain', 'bitcoin', 'true')
    assert spectra.run('wallet', 'show', 'Holder')['wallet']['address'] == HOLDER
    return spectra


if __name__ == '__main__':
    funded, funding = zip(*[coin(serial, 0, segwit_script(HOLDER), 60_000) for serial in (1, 2)])
    with serve(Node, plain=list(funded), funding=list(funding), inscription=None, submitted=[], accepted=[],
               refused=2, mined=False, committed=None) as node, scratch('brc20') as directory, \
            scratch('brc20-restored') as emptied:
        spectra = holder(directory, node)

        # More than the address holds is refused, and nothing is stored.
        inscribe = ('send', 'brc20', 'inscribe', 'Holder', '--ticker', 'ordi', '--fee-rate', '3', '--amount')
        refusal = spectra.fail(*inscribe, '11', code=REJECTED)
        assert 'The most one can is 10' in refusal['error'], refusal
        built = spectra.run(*inscribe, '2.50')['artifact']
        operation = built['operation']
        assert operation['content'] == '{"p":"brc-20","op":"transfer","tick":"ordi","amt":"2.5"}', operation
        signed = spectra.run('send', 'sign', built['id'], '--review-digest', built['review_digest'])['artifact']
        assert not node.state['submitted'], node.state

        # The node takes the first transaction and refuses the second.
        spectra.run('send', 'broadcast-signed', signed['id'], '--endpoint', node.url, '--yes')
        commit, reveal = node.state['submitted']
        inscription = f'{txid(reveal)}i0'
        assert (txid(commit), inscription) == (operation['commit_txid'], operation['inscription']), operation
        assert first_outpoint(reveal) == (txid(commit), 0), reveal
        assert output(segwit_script(HOLDER), POSTAGE) in reveal, reveal
        [listed] = spectra.run('send', 'brc20', 'list', 'Holder')['transfers']
        assert (listed['inscription'], listed['state']) == (inscription, 'revealMissing'), listed

        # In a block, what the first paid is taken back by the same phrase
        # without this store, and not from under the store that holds the
        # second.
        paid = POSTAGE + round(float(operation['reveal_fee']) * 10**8)
        _, _, at = commit.partition(paid.to_bytes(8, 'little').hex() + '22')
        node.state.update(mined=True, committed=(at[:68], (txid(commit), 0, paid)))
        take_back = ('send', 'brc20', 'take-back', 'Holder', '--ticker', 'ordi', '--fee-rate', '1', '--amount')
        refusal = spectra.fail(*take_back, '2.5', code=REJECTED)
        assert 'already spends that payment' in refusal['error'] and signed['id'] in refusal['error'], refusal
        restored = holder(emptied, node)
        assert restored.run('send', 'brc20', 'list', 'Holder')['transfers'] == []
        refusal = restored.fail(*take_back, '2.4', code=REJECTED)
        assert 'inscription of 2.4 ordi is waiting' in refusal['error'], refusal
        built = restored.run(*take_back, '2.50')['artifact']
        assert (built['symbol'], built['recipient']) == ('BTC', HOLDER), built
        assert segwit_script(built['operation']['address']) == at[:68], built
        raw = restored.run('send', 'sign', built['id'], '--review-digest',
                           built['review_digest'])['artifact']['signed_payload']
        returned = round(float(built['amount']) * 10**8)
        assert first_outpoint(raw) == (txid(commit), 0) and output(segwit_script(HOLDER), returned) in raw, raw
        assert POSTAGE < returned < paid, built
        node.state.update(mined=False, committed=None)

        # A later process submits the same pair from the store.
        spectra.run('send', 'rebroadcast', listed['transactionId'], '--yes')
        assert node.state['submitted'] == [commit, reveal] * 2, node.state['submitted']
        [listed] = spectra.run('send', 'brc20', 'list', 'Holder')['transfers']
        assert listed['state'] == 'waitingForConfirmation', listed

        # Mined and counted, it is sent whole to the recipient.
        spent = first_outpoint(commit)
        node.state.update(mined=True, inscription=inscription,
                          plain=[held for held in funded if held[:2] != spent])
        [listed] = spectra.run('send', 'brc20', 'list', 'Holder')['transfers']
        assert (listed['state'], listed['amount'], listed['ticker']) == ('ready', '2.5', 'ordi'), listed
        refusal = spectra.fail('send', 'brc20', 'send', 'Holder', inscription, '--to', HOLDER, code=REJECTED)
        assert 'own address' in refusal['error'], refusal
        built = spectra.run('send', 'brc20', 'send', 'Holder', inscription, '--to', RECIPIENT)['artifact']
        assert (built['amount'], built['symbol'], built['recipient']) == ('2.5', 'ordi', RECIPIENT), built
        signed = spectra.sign_and_broadcast(built, node.url)
        raw = signed['signed_payload']
        assert node.state['submitted'][-1] == raw and first_outpoint(raw) == (txid(reveal), 0), raw
        assert output(segwit_script(RECIPIENT), POSTAGE) in raw, raw
        assert spectra.run('send', 'brc20', 'list', 'Holder')['transfers'] == []
    print('PASS brc20: a transfer inscribed and signed in one process, its second transaction refused and submitted '
          'again as stored by another; the first taken back where the second is lost; the inscription sent whole to '
          'the recipient')
