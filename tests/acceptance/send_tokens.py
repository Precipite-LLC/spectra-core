#!/usr/bin/env python3
"""A TON jetton staged send against loopback TON Center v2 and v3 nodes,
across processes: built with an exchange's comment from the jetton wallet
the master names for the sender, signed with it, broadcast once as signed,
and resolved from its trace by the locally derived message hash — not final
while the trace is incomplete, failed when its root transaction aborted, and
resolved again by a fresh process after a lost status write. Token reads,
payloads and the build and signing refusals of every token network are
tested in core."""
import base64
import urllib.parse

from harness import Handler, Spectra, fixture, scratch, serve

# The 0x01 * 32 key's TON account, as a W5 wallet.
OWNER = '0:9d1e1843624c4d175a695a8c2de8a5a61f03b93336e8caa4e164bf6cbbab205e'
CONTRACT = '0:' + '44' * 32
DESTINATION = '0:' + '22' * 32
JETTON_WALLET = '0:' + '33' * 32


def address_slice(raw):
    """`raw` as TON Center returns a slice: a one-cell BoC holding its
    `addr_std`, 267 bits, written `["cell", {"bytes": …}]`."""
    workchain, account = raw.split(':')
    bits = '100' + format(int(workchain) & 0xff, '08b') + format(int(account, 16), '0256b') + '1'
    cell = bytes([0, 267 // 8 + 34]) + int(bits.ljust(272, '0'), 2).to_bytes(34, 'big')
    boc = bytes.fromhex('b5ee9c72') + bytes([1, 1, 1, 1, 0, len(cell), 0]) + cell
    return ['cell', {'bytes': base64.b64encode(boc).decode()}]


def argument_address(stack):
    """The address in a get-method's one slice argument, `["tvm.Slice", <BoC>]`
    of one cell."""
    [[kind, value]] = stack
    boc = base64.b64decode(value)
    assert kind == 'tvm.Slice' and boc[:4] == bytes.fromhex('b5ee9c72'), stack
    size, offset = boc[4] & 7, boc[5]
    assert int.from_bytes(boc[6:6 + size], 'big') == 1 and not boc[4] & 0x80, stack
    cell = boc[6 + 4 * size + offset:]
    assert cell[:2] == bytes([0, 267 // 8 + 34]), stack
    bits = format(int.from_bytes(cell[2:36], 'big'), '0272b')
    assert bits[:3] == '100' and bits[267:] == '1' + '0' * 4, stack
    workchain = int(bits[3:11], 2)
    return f'{workchain - 256 if workchain > 127 else workchain}:{int(bits[11:267], 2):064x}'


def get_method(body):
    """The wallet's seqno, the master's `get_wallet_address` for the sender
    and that jetton wallet's `get_wallet_data`."""
    method = body['method']
    if method == 'seqno':
        return [['num', hex(7)]]
    if method == 'get_wallet_address':
        assert body['address'] == CONTRACT and argument_address(body['stack']) == OWNER, body
        return [address_slice(JETTON_WALLET)]
    assert method == 'get_wallet_data' and body['address'] == JETTON_WALLET, body
    return [['num', hex(223456789)], address_slice(OWNER), address_slice(CONTRACT),
            ['cell', {'bytes': base64.b64encode(bytes.fromhex('b5ee9c72010101010002000000')).decode()}]]


class Node(Handler):
    def do_GET(self):
        live = self.state
        url = urllib.parse.urlsplit(self.path)
        path, query = url.path, urllib.parse.parse_qs(url.query)
        if path == '/getAddressBalance':
            self.reply({'ok': True, 'result': '10000000000'})
        elif path == '/getMasterchainInfo':
            self.reply({'ok': True, 'result': {'init': {'workchain': -1, 'seqno': 0,
                'root_hash': 'F6OpKZKqvqeFp6CQmFomXNMfMj2EnaUSOXN+Mh+wVWk=',
                'file_hash': 'XplPz01CXAps5qeSWUtxcyBfdAo5zVb1N979KLSKD24='}}})
        elif path == '/getAddressInformation':
            self.reply({'ok': True, 'result': {'state': 'active'}})
        elif path == '/v3/masterchainInfo':
            self.reply({'first': {'workchain': -1, 'shard': '8000000000000000', 'seqno': 1, 'global_id': -239,
                'root_hash': '8GYhhrigd8CwZGrRT59iulLDcgiTYuvOAzFJxugc0Ts=',
                'file_hash': 'V+XzykEwun4yePZhAEPZk77RbMfMOgS/S4GiJkSKY6s='}})
        elif path == '/v3/jetton/masters':
            self.reply({'jetton_masters': [{'jetton_content': {'decimals': '6'}}]})
        elif path == '/v3/traces':
            assert query['msg_hash'] == [base64.b64decode(live['external_hash']).hex()], query
            live['traces'] += 1
            self.reply(live['trace_response'])
        else:
            raise AssertionError(self.path)

    def do_POST(self):
        live = self.state
        body = self.body()
        path = urllib.parse.urlsplit(self.path).path
        if path == '/runGetMethod':
            return self.reply({'ok': True, 'result': {'exit_code': 0, 'stack': get_method(body)}})
        assert path == '/sendBocReturnHash', self.path
        live['submitted'].append(body['boc'])
        self.reply({'ok': True, 'result': {'hash': live['external_hash']}})


def trace_for(external_hash):
    """The fixture's jetton transfer trace, as this send's: its sender, master,
    jetton wallets, amount and external message."""
    vectors = fixture('ton-status-v3.json')
    details = vectors['traces'][0]['actions'][0]['details']
    replacements = {details['sender']: OWNER, details['receiver']: DESTINATION, details['asset']: CONTRACT,
                    details['sender_jetton_wallet']: JETTON_WALLET,
                    details['receiver_jetton_wallet']: '0:' + '55' * 32,
                    vectors['traces'][0]['external_hash']: external_hash}

    def replace(value):
        if isinstance(value, str): return replacements.get(value, value)
        if isinstance(value, list): return [replace(row) for row in value]
        if isinstance(value, dict): return {key: replace(row) for key, row in value.items()}
        return value
    vectors = replace(vectors)
    trace = vectors['traces'][0]
    trace['actions'][0]['details']['amount'] = '123456789'
    trace['actions'][0]['details']['query_id'] = '7'
    return vectors


if __name__ == '__main__':
    with serve(Node, external_hash=None, trace_response=None, submitted=[], traces=0) as node, \
            scratch('jetton-send') as directory:
        live, endpoint = node.state, node.url
        spectra = Spectra(directory, SPECTRA_PRIVATE_KEY='01' * 32, SPECTRA_PASSWORD='token-vector-password')
        run = spectra.run

        def poll():
            return run('txs', 'poll', 'ton')['changes']

        run('wallet', 'import', '--chain', 'ton', '--name', 'Token', '--private-key-env', 'SPECTRA_PRIVATE_KEY')
        run('endpoints', 'add', '--chain', 'ton', '--api', 'toncenter-v2',
            '--capabilities', 'balance,verification,broadcast', endpoint)
        run('endpoints', 'add', '--chain', 'ton', '--api', 'toncenter-v3',
            '--capabilities', 'verification,token-balance,token-discovery', endpoint + '/v3')
        prepared = run('send', 'build', 'Token', '--to', DESTINATION, '--endpoint', endpoint,
                       '--contract', CONTRACT, '--decimals', '6', '--amount', '123.456789',
                       '--comment', 'deposit 104729')['artifact']
        assert prepared['memo'] == {'kind': 'comment', 'value': 'deposit 104729'}, prepared['memo']
        signed = run('send', 'sign', prepared['id'], '--review-digest', prepared['review_digest'],
                     '--endpoint', endpoint)['artifact']
        assert run('send', 'inspect', signed['id'])['artifact'] == signed
        # The exchange's comment is in the signed message, in its own cell after op 0.
        assert b'\0\0\0\0deposit 104729' in base64.b64decode(signed['signed_payload']), signed
        # The durable hash is the locally derived external-message hash; the
        # trace names its transactions by other hashes.
        live['external_hash'] = signed['transaction_hash']
        assert live['external_hash'] and not live['submitted'], signed
        live['trace_response'] = trace_for(live['external_hash'])
        trace = live['trace_response']['traces'][0]
        trace['is_incomplete'] = True
        run('send', 'broadcast-signed', signed['id'], '--endpoint', endpoint, '--yes')
        assert live['submitted'] == [signed['signed_payload']], live['submitted']
        assert poll() == [], 'an incomplete trace is not final'
        trace['is_incomplete'] = False
        root = trace['transactions'][trace['trace']['tx_hash']]
        root['description']['aborted'] = True
        changes = poll()
        assert len(changes) == 1 and changes[0]['newStatus'] == 'failed', changes
        # Lose the final status write: a fresh process resolves the same
        # external message from its trace again.
        spectra.lose_status(signed['id'])
        root['description']['aborted'] = False
        changes = poll()
        assert len(changes) == 1 and changes[0]['newStatus'] == 'confirmed', changes
        assert live['traces'] == 3 and len(live['submitted']) == 1, live
        print('TON jetton staged send: built with its comment, broadcast once, resolved from its trace across processes')
