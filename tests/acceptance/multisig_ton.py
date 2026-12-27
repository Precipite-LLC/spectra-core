#!/usr/bin/env python3
"""A 2-of-3 TON multisig v2 order proposed and approved across two data
directories, against a loopback toncenter that keeps the multisig's and its
orders' state.

The multisig of core/tests/fixtures/ton-multisig.json (its code the
contract's build) is watched in both directories. An order is built in
one; the first signer's W5 wallet proposes it to the multisig, which
deploys it at the address its number derives; the order travels to the
other directory, which reads its approvals from the network, and the
second signer's wallet approves it there, which executes it. An order
paying a jetton and one changing the multisig's signers go the same way. The
rules each step is held to are core's tests (service::multisig_ton,
send::ton_multisig).
"""
import base64
import hashlib
import time
import urllib.parse

from harness import FIXTURES, Handler, Spectra, fixture, scratch, serve, signed_by

FIXTURE = fixture('ton-multisig.json')
MNEMONICS = fixture('ton-mnemonics.json')['mnemonics']
CODE = (FIXTURES / 'ton-multisig-code.boc').read_bytes()
ORDER_CODE_HASH = bytes.fromhex(FIXTURE['order_code_hash'])
ZERO_STATE = {'workchain': -1, 'seqno': 0, 'root_hash': 'F6OpKZKqvqeFp6CQmFomXNMfMj2EnaUSOXN+Mh+wVWk=',
              'file_hash': 'XplPz01CXAps5qeSWUtxcyBfdAo5zVb1N979KLSKD24='}
FIRST_BLOCK = {'workchain': -1, 'shard': '8000000000000000', 'seqno': 1, 'global_id': -239,
               'root_hash': '8GYhhrigd8CwZGrRT59iulLDcgiTYuvOAzFJxugc0Ts=',
               'file_hash': 'V+XzykEwun4yePZhAEPZk77RbMfMOgS/S4GiJkSKY6s='}
TON = 10 ** 9
DESTINATION = '0:' + '55' * 32
MASTER = '0:' + '77' * 32
JETTON_WALLET = FIXTURE['jetton_orders'][0]['jetton_wallet']


class Cell:
    def __init__(self, bits='', refs=(), library=False):
        self.bits, self.refs, self.library = bits, list(refs), library

    def depth(self):
        return max((ref.depth() + 1 for ref in self.refs), default=0)

    def padded(self):
        bits = self.bits
        if len(bits) % 8:
            bits += '1' + '0' * (7 - len(bits) % 8)
        return bytes(int(bits[i:i + 8], 2) for i in range(0, len(bits), 8))

    def descriptors(self):
        return bytes([len(self.refs) + (8 if self.library else 0), len(self.bits) // 8 + (len(self.bits) + 7) // 8])

    def hash(self):
        return hashlib.sha256(self.descriptors() + self.padded()
                              + b''.join(ref.depth().to_bytes(2, 'big') for ref in self.refs)
                              + b''.join(ref.hash() for ref in self.refs)).digest()


def bits_of(value, width): return format(value, f'0{width}b') if width else ''
def address_bits(raw):
    workchain, account = raw.split(':')
    return '100' + bits_of(int(workchain) & 0xff, 8) + bits_of(int(account, 16), 256)


def parse_boc(data):
    assert data[:4] == bytes.fromhex('b5ee9c72')
    flags, size, offset = data[4], data[4] & 7, data[5]
    read = lambda at, n: int.from_bytes(data[at:at + n], 'big')
    count, at = read(6, size), 6 + size
    roots, at = read(at, size), at + size
    at += size + offset
    root, at = read(at, size), at + size * roots
    if flags & 0x80: at += count * offset
    rows = []
    for _ in range(count):
        d1, d2 = data[at], data[at + 1]
        body = data[at + 2:at + 2 + (d2 + 1) // 2]
        at += 2 + (d2 + 1) // 2
        refs = [read(at + i * size, size) for i in range(d1 & 7)]
        at += size * (d1 & 7)
        bits = ''.join(format(byte, '08b') for byte in body)
        if d2 % 2: bits = bits[:bits.rindex('1')]
        rows.append((bits, refs, bool(d1 & 8)))
    def build(i):
        bits, refs, library = rows[i]
        return Cell(bits, [build(r) for r in refs], library)
    return build(root)


def to_boc(root):
    rows = []
    def flatten(cell):
        index = len(rows); rows.append(None)
        refs = [flatten(ref) for ref in cell.refs]
        rows[index] = cell.descriptors() + cell.padded() + bytes(refs)
        return index
    flatten(root)
    body = b''.join(rows)
    return (bytes.fromhex('b5ee9c72') + bytes([1, 2, len(rows), 1, 0]) + len(body).to_bytes(2, 'big')
            + b'\0' + body)


class Reader:
    def __init__(self, cell): self.cell, self.at, self.ref = cell, 0, 0
    def uint(self, width):
        value = int(self.cell.bits[self.at:self.at + width] or '0', 2)
        assert self.at + width <= len(self.cell.bits); self.at += width
        return value
    def reference(self):
        self.ref += 1; return self.cell.refs[self.ref - 1]
    def address(self):
        assert self.uint(3) == 4
        workchain = self.uint(8)
        return f'{workchain - 256 if workchain > 127 else workchain}:{self.uint(256):064x}'
    def coins(self): return self.uint(8 * self.uint(4))
    def rest(self): return len(self.cell.bits) - self.at


def order_address(multisig, seqno):
    data = Cell(address_bits(multisig) + bits_of(seqno, 256))
    library = Cell('00000010' + bits_of(int.from_bytes(ORDER_CODE_HASH, 'big'), 256), library=True)
    return '0:' + Cell('00110', [library, data]).hash().hex()


def friendly(raw, bounceable=True):
    workchain, account = raw.split(':')
    body = bytes([0x11 if bounceable else 0x51, int(workchain) & 0xff]) + bytes.fromhex(account)
    crc = 0
    for byte in body:
        crc ^= byte << 8
        for _ in range(8):
            crc = (crc << 1) ^ 0x1021 if crc & 0x8000 else crc << 1
    return base64.urlsafe_b64encode(body + (crc & 0xffff).to_bytes(2, 'big')).decode()


def raw_of(address):
    if ':' in address: return address
    data = base64.urlsafe_b64decode(address)
    return f'{data[1] - 256 if data[1] > 127 else data[1]}:{data[2:34].hex()}'


MULTISIG = FIXTURE['multisig']['raw']
SIGNERS = [signer['raw'] for signer in FIXTURE['signers']]
SIGNERS_CELL = parse_boc(bytes.fromhex(FIXTURE['multisig']['signers_cell']['boc_hex']))
PROPOSERS_CELL = parse_boc(bytes.fromhex(FIXTURE['multisig']['proposers_cell']['boc_hex']))


def leaves(cell):
    """How many entries a dictionary holds."""
    return sum(leaves(ref) for ref in cell.refs) if cell.refs else 1


def multisig_cell(live):
    return Cell(bits_of(live['next'], 256) + bits_of(live['threshold'], 8) + bits_of(leaves(live['signers']), 8)
                + '1' + '0', [live['signers'], live['proposers']])


def order_cell(live, seqno):
    order = live['orders'][seqno]
    mask = sum(1 << index for index in order['approvals'])
    return Cell(address_bits(MULTISIG) + bits_of(seqno, 256) + bits_of(2, 8) + str(int(order['sent']))
                + bits_of(mask, 256) + bits_of(len(order['approvals']), 8) + bits_of(order['expiration'], 48),
                [SIGNERS_CELL, order['order']])


def execute(live, seqno):
    order = live['orders'][seqno]
    order['sent'] = True
    # The order dictionary's one entry: label `same` (7 bits), then ^Action.
    assert order['order'].bits == '1101000', order['order'].bits
    action = Reader(order['order'].refs[0])
    op = action.uint(32)
    if op == 0x1d0cfbd3:
        live['threshold'], live['signers'] = action.uint(8), action.reference()
        assert action.uint(1) == 1 and action.rest() == 0
        live['proposers'] = action.reference()
        return
    assert op == 0xf1381e5b and action.uint(8) == 3
    message = Reader(action.reference())
    assert message.uint(1) == 0 and message.uint(1) == 1
    bounce = message.uint(1)
    assert message.uint(1) == 0 and message.uint(2) == 0
    destination, value = message.address(), message.coins()
    assert value <= live['balance']
    live['balance'] -= value
    if destination != JETTON_WALLET:
        live['executed'].append((destination, value, bounce))
        return
    message.uint(1); message.coins(); message.coins(); message.uint(64); message.uint(32)
    assert message.uint(1) == 0
    body = Reader(message.reference()) if message.uint(1) else message
    assert bounce == 1 and value == TON // 10 and body.uint(32) == 0x0f8a7ea5 and body.uint(64) == 0
    amount, recipient, response = body.coins(), body.address(), body.address()
    assert response == MULTISIG and amount <= live['jettons']
    assert body.uint(1) == 0 and body.coins() == 1 and body.uint(1) == 0 and body.rest() == 0
    live['jettons'] -= amount
    live['executed'].append((recipient, amount, MASTER))


def deliver(live, sender, internal):
    message = Reader(internal)
    assert message.uint(1) == 0 and message.uint(1) == 1 and message.uint(1) == 1  # bounceable
    assert message.uint(1) == 0 and message.uint(2) == 0
    destination = message.address()
    message.coins(); message.uint(1); message.coins(); message.coins(); message.uint(64); message.uint(32)
    assert message.uint(1) == 0
    body = Reader(message.reference()) if message.uint(1) else message
    op = body.uint(32)
    index = SIGNERS.index(sender)
    if op == 0xf718510f:
        assert destination == MULTISIG, destination
        body.uint(64)
        seqno, signer, claimed, expiration = body.uint(256), body.uint(1), body.uint(8), body.uint(48)
        order = body.reference()
        assert signer == 1 and claimed == index and expiration >= time.time()
        if seqno != live['next']:
            live['errors'].append('invalid_new_order'); return
        live['next'] += 1
        live['orders'][seqno] = dict(approvals={index}, expiration=expiration, order=order, sent=False)
        return
    assert op == 0xa762230f, op
    body.uint(64)
    assert body.uint(8) == index
    seqno = next(s for s in live['orders'] if order_address(MULTISIG, s) == destination)
    order = live['orders'][seqno]
    if order['sent'] or index in order['approvals']:
        live['errors'].append('approve_rejected'); return
    order['approvals'].add(index)
    if len(order['approvals']) >= 2:
        execute(live, seqno)


def receive(live, boc):
    external = parse_boc(boc)
    message = Reader(external)
    assert message.uint(2) == 2 and message.uint(2) == 0
    sender = message.address()
    assert message.coins() == 0 and message.uint(1) == 0 and message.uint(1) == 1  # no init, body by ref
    body = message.reference()
    signed = Reader(Cell(body.bits[:-512], body.refs))
    assert signed.uint(32) == 0x7369676e
    signed.uint(32)
    assert signed.uint(32) >= time.time() and signed.uint(32) == live['wallets'][sender]['seqno']
    assert signed.uint(1) == 1
    actions = signed.reference()
    assert signed.uint(1) == 0 and signed.rest() == 0
    action = Reader(actions)
    assert action.reference().bits == '' and action.uint(32) == 0x0ec3c86d and action.uint(8) == 3
    live['wallets'][sender]['seqno'] += 1
    live['messages'].append(sender)
    deliver(live, sender, action.reference())
    return base64.b64encode(external.hash()).decode()


def state_of(live, address):
    raw = raw_of(address)
    if raw == MULTISIG:
        return dict(state='active', balance=str(live['balance']), code=base64.b64encode(CODE).decode(),
                    data=base64.b64encode(to_boc(multisig_cell(live))).decode())
    for seqno in live['orders']:
        if order_address(MULTISIG, seqno) == raw:
            return dict(state='active', balance='0', code='',
                        data=base64.b64encode(to_boc(order_cell(live, seqno))).decode())
    if raw in live['wallets']:
        return dict(state='active', balance=str(live['wallets'][raw]['balance']), code='', data='')
    return dict(state='uninitialized', balance='0', code='', data='')


class Toncenter(Handler):
    def answer(self, result):
        self.reply(dict(ok=True, result=result))

    def do_GET(self):
        url = urllib.parse.urlparse(self.path)
        query = dict(urllib.parse.parse_qsl(url.query))
        if url.path == '/v3/masterchainInfo': return self.reply(dict(first=FIRST_BLOCK))
        if url.path == '/v3/jetton/masters':
            assert raw_of(query['address']) == MASTER, query
            return self.reply(dict(jetton_masters=[dict(jetton_content=dict(decimals='6'))]))
        if url.path.endswith('/getMasterchainInfo'): return self.answer(dict(init=ZERO_STATE))
        if url.path.endswith('/getAddressInformation'): return self.answer(state_of(self.state, query['address']))
        assert url.path.endswith('/getAddressBalance'), self.path
        self.answer(state_of(self.state, query['address'])['balance'])

    def do_POST(self):
        request = self.body()
        if self.path.endswith('/runGetMethod'):
            slice_of = lambda raw: ['cell', dict(bytes=base64.b64encode(to_boc(Cell(address_bits(raw)))).decode())]
            if request['method'] == 'get_wallet_address':
                assert raw_of(request['address']) == MASTER, request
                return self.answer(dict(exit_code=0, stack=[slice_of(JETTON_WALLET)]))
            if request['method'] == 'get_wallet_data':
                assert raw_of(request['address']) == JETTON_WALLET, request
                return self.answer(dict(exit_code=0, stack=[
                    ['num', hex(self.state['jettons'])], slice_of(MULTISIG), slice_of(MASTER),
                    ['cell', dict(bytes=base64.b64encode(to_boc(Cell())).decode())]]))
            assert request['method'] == 'seqno'
            seqno = self.state['wallets'][raw_of(request['address'])]['seqno']
            return self.answer(dict(exit_code=0, stack=[['num', hex(seqno)]]))
        assert self.path.endswith('/sendBocReturnHash'), self.path
        self.answer(dict(hash=receive(self.state, base64.b64decode(request['boc']))))


wallets = {raw: dict(seqno=4, balance=2 * TON) for raw in SIGNERS}
if __name__ == '__main__':
    with serve(Toncenter, next=5, balance=3 * TON, threshold=2, signers=SIGNERS_CELL, proposers=PROPOSERS_CELL,
               jettons=2_000_000, orders={}, wallets=wallets, executed=[], messages=[], errors=[]) as node, scratch('ton-multisig') as directory:
        live = node.state
        spectra = Spectra(directory)
        a, b = spectra / 'a', spectra / 'b'

        for signer, name, index in [(a, 'T0', 0), (b, 'T1', 1)]:
            signer.run('endpoints', 'add', '--chain', 'ton', '--api', 'toncenter-v2', '--capabilities',
                       'balance,verification,broadcast', node.url)
            signer.run('endpoints', 'add', '--chain', 'ton', '--api', 'toncenter-v3', '--capabilities',
                       'verification,token-balance', node.url + '/v3')
            signer.run('endpoints', 'custom-only', '--chain', 'ton', 'true')
            signer.run('wallet', 'watch', '--chain', 'ton', '--name', 'Vault', '--address', FIXTURE['multisig']['address'])
            signer.run('wallet', 'import', '--chain', 'ton', '--name', name, '--no-password',
                       env={'SPECTRA_SEED': MNEMONICS[index]['mnemonic']})
            signer.run('token', 'add', '--chain', 'ton', '--symbol', 'TEST', '--name', 'Test', '--contract', MASTER,
                       '--decimals', '6')
        addresses = [friendly(raw) for raw in SIGNERS]

        created = a.run('multisig', 'create', 'Vault', '--to', friendly(DESTINATION, False),
                        '--amount', '1')['session']
        proposed = a.sign(created, 'T0')
        assert proposed['sequence'] == '5' and signed_by(proposed) == [addresses[0]], proposed
        assert proposed['transactionId'] == friendly(order_address(MULTISIG, 5)) and not proposed['complete'], proposed

        at_b = b.run('multisig', 'import', 'Vault', '--data', proposed['data'])['session']
        assert at_b['sequence'] == '5' and signed_by(at_b) == [addresses[0]], at_b
        assert at_b['reviewDigest'] == created['reviewDigest'], at_b
        executed = b.sign(at_b, 'T1')
        assert executed['complete'] and executed['submittedTxid'], executed
        assert signed_by(executed) == sorted([addresses[0], addresses[1]]), executed
        assert live['executed'] == [(DESTINATION, TON, 0)] and live['balance'] == 2 * TON, live['executed']
        assert live['messages'] == [SIGNERS[0], SIGNERS[1]] and not live['errors'], live

        def carried_out(created):
            """`created` proposed in one directory and approved in the other."""
            proposed = a.sign(created, 'T0')
            at_b = b.run('multisig', 'import', 'Vault', '--data', proposed['data'])['session']
            assert at_b['reviewDigest'] == created['reviewDigest'], at_b
            executed = b.sign(at_b, 'T1')
            assert executed['complete'] and executed['submittedTxid'] and not live['errors'], executed
            return at_b

        paid = carried_out(a.run('multisig', 'create', 'Vault', '--to', friendly(DESTINATION, False),
                                 '--amount', '1.5', '--asset', MASTER)['session'])
        [output] = paid['outputs']
        assert output['value'] == '1500000' and raw_of(output['asset']) == MASTER, paid
        assert live['executed'][1:] == [(DESTINATION, 1_500_000, MASTER)] and live['jettons'] == 500_000, live

        changed = carried_out(a.run('multisig', 'change-signers', 'Vault', '--signer', addresses[0],
                                    '--signer', friendly(DESTINATION), '--threshold', '1')['session'])
        [permission] = changed['change']['permissions']
        assert (permission['thresholdBefore'], permission['threshold']) == (2, 1), permission
        assert {raw_of(row['signer']): (row['weightBefore'], row['weight']) for row in permission['signers']} == {
            SIGNERS[0]: (1, 1), SIGNERS[1]: (1, 0), SIGNERS[2]: (1, 0), DESTINATION: (0, 1)}, permission
        assert live['threshold'] == 1 and leaves(live['signers']) == 2, live['signers'].bits
        assert live['proposers'].hash() == PROPOSERS_CELL.hash() and len(live['executed']) == 2, live
    print('PASS ton multisig: an order proposed by one signer\'s W5 wallet and approved by another\'s in a second '
          'data directory executes once; a jetton order and a change of signers the same way')
