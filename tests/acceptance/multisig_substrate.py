#!/usr/bin/env python3
"""A 2-of-3 pallet-multisig transfer on Asset Hub approved across two data
directories, against a loopback node that keeps the pallet's state.

The account is watched from its policy in both directories. A transfer is
built in one; its first signatory approves it by hash from its own account;
the call goes to the other directory, which reads that approval's timepoint
from the node, and its signatory's approval carries the call, within the
weight the node reports, and the node executes it. Each review states the
next approval's fee, and the first's deposit. The session there is sent
only once the node's finalized block holds that approval, with polkadot.js's
events for it (`substrate-multisig.json`) showing the transfer succeeded,
which listing the sessions reads with no signer named; then a further
approval is refused, and so is a discard until its history record is polled to
confirmed. A session stored in a form no longer read is listed with why,
refused a signature and discarded by its id. A second transfer's approval is
cancelled by the signatory who gave it, in a send of its own that only the
directory holding that signatory's wallet builds. An asset, USDT, is paid by
the same two approvals of an `Assets.transfer`. The rules each step is held to are
core's tests (service::multisig_substrate, send::substrate_multisig, the
Substrate API's).
"""
import hashlib
import json
import sqlite3

from harness import (ABANDON, LEGAL, POLKADOT_ASSET_HUB_VERSION, JsonRpc, Spectra, asks_for_metadata, b58decode,
                     b58encode, block_hash, fixture, metadata_v15, scale_compact, scratch, serve, signed_by)

REJECTED = 3
SCALE = 10 ** 10
GENESIS = '0x68d56f15f85d3136970ec16946040bc1752654e906147f7e43e9d539d7c3de2f'
METADATA = metadata_v15('asset-hub-polkadot-metadata.scale')
VECTORS = fixture('substrate-multisig.json')['runtimes']['polkadot-asset-hub']
ASSET, ASSETS = VECTORS['asset_transfer'], fixture('asset-hub-assets.json')['polkadot']['state']
BALANCES, MULTISIG = VECTORS['balances']['pallet_index'], VECTORS['multisig']['pallet_index']
DEPOSIT = int(VECTORS['multisig']['deposit_base']) + 2 * int(VECTORS['multisig']['deposit_factor'])
# The transfer the vectors' events execute, approved last by the second
# signatory as extrinsic 1 of its block.
AMOUNT = int(VECTORS['inner']['value'])
EVENTS = VECTORS['events']
ACCOUNT_PREFIX = bytes.fromhex('26aa394eea5630e07c48ae0c9558cef7b99d880ec681799c0cf30e8886371da9')
SYSTEM_EVENTS = '0x26aa394eea5630e07c48ae0c9558cef780d41e5e16056765bc8461851072c9d7'
MULTISIGS_PREFIX = bytes.fromhex(VECTORS['storage']['prefix'][2:])
WEIGHT = (1_234_567, 8_910)
PHRASES = [ABANDON, LEGAL, 'letter advice cage absurd amount doctor acoustic avoid letter advice cage above']
RECIPIENT = bytes([0xdd]) * 32


def account_of(address):
    return b58decode(address)[1:33]


def ss58(account):
    payload = bytes([0]) + account
    return b58encode(payload + hashlib.blake2b(b'SS58PRE' + payload).digest()[:2])


def read_compact(raw):
    mode = raw[0] & 3
    count = [1, 2, 4, (raw[0] >> 2) + 5][mode]
    if mode == 3: return int.from_bytes(raw[1:count], 'little'), raw[count:]
    return int.from_bytes(raw[:count], 'little') >> 2, raw[count:]


def read_transfer(call):
    """The asset (`None` for DOT), recipient and amount of a transfer, and
    what follows it."""
    asset, rest = None, call[2:]
    if call[:2] == bytes([ASSET['pallet_index'], ASSET['call_index']]):
        asset, rest = read_compact(rest)
    else:
        assert call[:2] == bytes([BALANCES, 3]), call[:2]
    assert rest[0] == 0, rest[0]
    amount, tail = read_compact(rest[33:])
    return (asset, rest[1:33], amount), tail


def apply(live, sender, call):
    """pallet-multisig's dispatch of an approval or a cancellation, as the
    mock keeps it."""
    assert call[0] == MULTISIG, call
    index = call[1]
    count, rest = read_compact(call[4:])
    rest = rest[count * 32:]
    if index == VECTORS['multisig']['calls']['cancel_as_multi']:
        timepoint, call_hash = (int.from_bytes(rest[:4], 'little'), int.from_bytes(rest[4:8], 'little')), rest[8:]
        pending = live['pending'].pop(call_hash)
        assert (pending['when'], pending['depositor']) == (timepoint, sender), pending
        return
    timepoint = None
    if rest[0] == 1:
        timepoint, rest = (int.from_bytes(rest[1:5], 'little'), int.from_bytes(rest[5:9], 'little')), rest[9:]
    else:
        rest = rest[1:]
    if index == VECTORS['multisig']['calls']['approve_as_multi']:
        call_hash, rest, inner = rest[:32], rest[32:], None
    else:
        assert index == VECTORS['multisig']['calls']['as_multi'], index
        transfer, tail = read_transfer(rest)
        inner, rest = rest[:len(rest) - len(tail)], tail
        call_hash = hashlib.blake2b(inner, digest_size=32).digest()
    ref_time, rest = read_compact(rest)
    proof_size, rest = read_compact(rest)
    assert not rest
    pending = live['pending'].get(call_hash)
    if pending is None:
        assert timepoint is None and inner is None, 'a first approval names no timepoint and carries no call'
        live['pending'][call_hash] = dict(when=(live['height'], 1), depositor=sender, approvals=[sender])
        return
    assert timepoint == pending['when'] and sender not in pending['approvals'], (timepoint, pending)
    assert inner is not None and (ref_time, proof_size) >= WEIGHT, 'MaxWeightTooLow'
    del live['pending'][call_hash]
    live['executed'].append(transfer)


class Node(JsonRpc):
    def call(self, name, params):
        live = self.state
        if name == 'chain_getBlockHash':
            return GENESIS if params == [0] else block_hash(params[0] if params else live['height'])
        if name == 'chain_getFinalizedHead': return block_hash(live['height'])
        if name == 'chain_getHeader': return {'number': hex(int(params[0], 16))}
        if name == 'chain_getBlock':
            number = int(params[0], 16)
            return {'block': {'header': {'number': hex(number), 'parentHash': block_hash(number - 1)},
                              'extrinsics': live['blocks'].get(number, [])}}
        if name == 'state_getRuntimeVersion': return POLKADOT_ASSET_HUB_VERSION
        if asks_for_metadata(name, params): return METADATA
        if name == 'system_accountNextIndex': return 0
        if name == 'payment_queryInfo':
            return dict(partialFee=str(SCALE // 1000), weight=dict(refTime=WEIGHT[0], proofSize=WEIGHT[1]))
        if name == 'state_getStorage':
            if params[0] == SYSTEM_EVENTS: return live['events'][params[1]]
            key = bytes.fromhex(params[0][2:])
            if key.startswith(ACCOUNT_PREFIX):
                return '0x' + (bytes(16) + (10 * SCALE).to_bytes(16, 'little') + bytes(48)).hex()
            if params[0] in live['assets']: return live['assets'][params[0]]
            if params[0].startswith(ASSETS['asset']['key'][:34]): return None
            assert key.startswith(MULTISIGS_PREFIX), key.hex()
            pending = live['pending'].get(key[88:120])
            return None if pending is None else '0x' + (
                pending['when'][0].to_bytes(4, 'little') + pending['when'][1].to_bytes(4, 'little')
                + DEPOSIT.to_bytes(16, 'little') + pending['depositor']
                + scale_compact(len(pending['approvals'])) + b''.join(pending['approvals'])).hex()
        assert name == 'author_submitExtrinsic', 'unexpected method: ' + name
        raw = bytes.fromhex(params[0][2:])
        size, body = read_compact(raw)
        assert size == len(body) and body[:2] == b'\x84\x00' and body[34] == 1
        # Mortal for 512 blocks, born at the finalized head it was built at.
        era = int.from_bytes(body[99:101], 'little')
        period = 2 << (era % 16)
        assert (period, (era >> 4) * max(period >> 12, 1)) == (512, live['height'] % 512), era
        sender = body[2:34]
        _, after_nonce = read_compact(body[101:])
        # No tip, the fee in DOT, the metadata hash enabled.
        assert after_nonce[:3] == b'\x00\x00\x01'
        live['submitted'].append(sender)
        executed = len(live['executed'])
        apply(live, sender, after_nonce[3:])
        live['height'] += 1
        # The next block holds it, second; one that executed has the
        # vectors' events of a transfer that succeeded.
        live['blocks'][live['height']] = ['0x00', params[0]]
        if len(live['executed']) > executed:
            assert sender.hex() == EVENTS['approving'][2:], sender.hex()
            live['events'][block_hash(live['height'])] = EVENTS['blocks']['executed']['hex']
        return '0x' + hashlib.blake2b(raw, digest_size=32).hexdigest()


if __name__ == '__main__':
    with serve(Node, pending={}, height=200, submitted=[], executed=[], blocks={}, events={}, assets={}) as node, \
            scratch('substrate-multisig') as directory:
        live = node.state
        spectra = Spectra(directory)
        a, b = spectra / 'a', spectra / 'b'

        addresses = {}
        for signer, name, phrase in [(a, 'S0', PHRASES[0]), (a, 'S2', PHRASES[2]), (b, 'S1', PHRASES[1])]:
            addresses[name] = signer.run('wallet', 'import', '--chain', 'polkadot', '--name', name, '--no-password',
                                         env={'SPECTRA_SEED': phrase})['wallet']['address']
        policy = json.dumps(dict(threshold=2, signatories=[addresses['S2'], addresses['S0'], addresses['S1']]))
        for signer in [a, b]:
            signer.run('endpoints', 'add', '--chain', 'polkadot', '--api', 'substrate-json-rpc', '--capabilities',
                       'balance,fee,verification,broadcast,token-balance', node.url)
            signer.run('endpoints', 'custom-only', '--chain', 'polkadot', 'true')
            signer.run('wallet', 'watch', '--chain', 'polkadot', '--name', 'Vault', '--multisig', policy)

        amount = f'{AMOUNT // SCALE}.{AMOUNT % SCALE:010d}'.rstrip('0')
        created = a.run('multisig', 'create', 'Vault', '--to', ss58(RECIPIENT), '--amount', amount)['session']
        assert created['fee'] == str(SCALE // 1000) and created['deposit'] == str(DEPOSIT), created
        by_s0 = a.sign(created, 'S0')
        assert signed_by(by_s0) == [addresses['S0']] and not by_s0['submittedTxid'], by_s0

        at_b = b.run('multisig', 'import', 'Vault', '--data', by_s0['data'])['session']
        assert signed_by(at_b) == [addresses['S0']] and at_b['sequence'] == '200-1', at_b
        assert at_b['transactionId'] == created['transactionId'], at_b
        assert at_b['fee'] == str(SCALE // 1000) and at_b['deposit'] is None, at_b
        executed = b.sign(at_b, 'S1')
        assert executed['complete'] and not executed['submittedTxid'] and executed['fee'] == '0', executed
        assert live['executed'] == [(None, RECIPIENT, AMOUNT)] and not live['pending'], live
        executing = live['blocks'][live['height']][1]
        [sent] = b.run('multisig', 'list', 'Vault')['sessions']
        assert sent['submittedTxid'] == '0x' + hashlib.blake2b(bytes.fromhex(executing[2:]), digest_size=32).hexdigest(), sent
        refusal = b.fail('multisig', 'sign', at_b['id'], '--review-digest', at_b['reviewDigest'], '--signer', 'S1')
        assert 'already submitted' in refusal['error'], refusal
        assert live['submitted'] == [account_of(addresses['S0']), account_of(addresses['S1'])], live['submitted']

        # Its session stays until its record, which the poll closes on the
        # block that ran it, says what became of it.
        refusal = b.fail('multisig', 'discard', at_b['id'], '--yes', code=REJECTED)
        assert 'cannot be discarded' in refusal['error'], refusal
        b.run('txs', 'poll', 'polkadot')
        record = b.run('txs', 'show', at_b['id'])['record']
        assert record['status'] == 'confirmed' and record['transactionHash'] == sent['submittedTxid'], record

        with sqlite3.connect(b.directory / 'spectra.sqlite') as store:
            store.execute("UPDATE multisig_sessions SET payload = json_remove(payload, '$.body')")
        [unread] = b.run('multisig', 'list', 'Vault')['sessions']
        assert unread['id'] == at_b['id'] and 'cannot read' in unread['problem'], unread
        assert not unread['complete'] and not unread['takesSignatures'] and not unread['reviewDigest'], unread
        refusal = b.fail('multisig', 'sign', unread['id'], '--review-digest', at_b['reviewDigest'], '--signer', 'S1')
        assert 'cannot read' in refusal['error'], refusal
        b.run('multisig', 'discard', unread['id'], '--yes')
        assert b.run('multisig', 'list', 'Vault')['sessions'] == []
        assert len(live['submitted']) == 2, live['submitted']

        # Another transfer, whose first signatory takes it back: only the
        # directory holding that signatory's wallet builds the cancellation.
        created = a.run('multisig', 'create', 'Vault', '--to', ss58(RECIPIENT), '--amount', '1')['session']
        by_s0 = a.sign(created, 'S0')
        at_b = b.run('multisig', 'import', 'Vault', '--data', by_s0['data'])['session']
        refusal = b.fail('multisig', 'cancel', at_b['id'], code=REJECTED)
        assert addresses['S0'] in refusal['error'] and at_b['cancellerWalletId'] is None, refusal
        cancellation = a.run('multisig', 'cancel', created['id'])['artifact']
        operation = cancellation['operation']
        assert (operation['kind'], operation['transaction']) == ('cancel_multisig', created['transactionId']), operation
        assert operation['deposit'] == f'{DEPOSIT / SCALE:.10f}'.rstrip('0'), operation
        signed = a.run('send', 'sign', cancellation['id'], '--review-digest', cancellation['review_digest'])['artifact']
        assert len(live['pending']) == 1 and len(live['submitted']) == 3, live
        a.run('send', 'broadcast-signed', signed['id'], '--endpoint', node.url, '--yes')
        assert not live['pending'] and live['submitted'][3:] == [account_of(addresses['S0'])], live
        refusal = b.fail('multisig', 'sign', at_b['id'], '--review-digest', at_b['reviewDigest'], '--signer', 'S1')
        assert 'executed or cancelled' in refusal['error'] and len(live['submitted']) == 4, refusal
        # Nothing of the other directory's is in flight: it reads the network by reading the transfer again.
        b.run('multisig', 'import', 'Vault', '--data', at_b['data'])
        for signer, session in [(a, created), (b, at_b)]:
            ended = signer.run('multisig', 'show', session['id'])['session']
            assert not ended['takesSignatures'] and ended['cancellerWalletId'] is None, ended
            signer.run('multisig', 'discard', session['id'], '--yes')
        assert len(live['executed']) == 1, live['executed']

        # Five USDT, which the account holds under its own key in the storage.
        vault = account_of(a.run('wallet', 'show', 'Vault')['wallet']['address'])
        hashed = hashlib.blake2b(vault, digest_size=16).digest() + vault
        live['assets'] = {ASSETS[name]['key']: ASSETS[name]['hex'] for name in ['asset', 'metadata']}
        live['assets'][ASSETS['account']['key'][:-96] + hashed.hex()] = (
            '0x' + (5_000_000).to_bytes(16, 'little').hex() + ASSETS['account']['hex'][34:])
        pay = ['multisig', 'create', 'Vault', '--to', ss58(RECIPIENT), '--asset', str(ASSET['id'])]
        a.fail(*pay, '--amount', '5.000001')
        paid = a.run(*pay, '--amount', '2.5')['session']
        [output] = paid['outputs']
        assert (output['asset'], output['value'], output['symbol']) == (str(ASSET['id']), ASSET['value'], 'USDT'), paid
        assert ASSET['hex'] in paid['data'], paid
        by_s0 = a.sign(paid, 'S0')
        at_b = b.run('multisig', 'import', 'Vault', '--data', by_s0['data'])['session']
        assert at_b['transactionId'] == paid['transactionId'], at_b
        assert b.sign(at_b, 'S1')['complete']
        assert live['executed'][1:] == [(ASSET['id'], RECIPIENT, int(ASSET['value']))] and not live['pending'], live
    print('PASS asset hub multisig: a transfer approved by hash in one data directory and with its call in '
          'another, executed once, its session there sent once its block showed it succeeded; one no longer read listed '
          'with why and only discarded; another transfer cancelled by the signatory who approved it first; '
          'an asset paid by the same two approvals')
