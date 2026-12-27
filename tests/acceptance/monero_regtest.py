#!/usr/bin/env python3
"""Real-node integration, entirely offline: --monerod /path/to/verified/monerod.

Separate from make test-cli because the official daemon is an optional test tool.
Production has no fakechain bypass; only this loopback proxy normalizes nettype.

After a send the official daemon accepts, the wallet pays its fresh receive
subaddress and four more in one block — 0/199 and 0/300, 49/199 and 50/0,
each second one inside wallet2's lookahead only once the first is found. The
phrase restored in another directory finds every one and rotates past them;
the view key alone, in a third, finds what was received without seeing what
was spent and refuses to send; the key images monero-wallet-cli exports from
the same seed show it what was spent, and the phrase upgrades it in place.
The official wallet's spend key, imported in a fourth, restores the same
wallet and signs.

A second wallet, funded in two accounts by one transaction it sees pending in
the pool and then mined, pays two recipients from its richest account at the
fastest priority, then sends that account whole. The official wallet RPC from
the same archive, restored from that wallet's seed, checks each from the
chain: which account paid, where the change went, what is left, and every
payment proof with `check_tx_key`. Each proof Spectra makes the official
wallet checks, and each the official wallet makes Spectra checks: payment
proofs (`OutProof` from the payer, `InProof` from a recipient), the spend
proof of the payer's send, and reserve proofs of all it holds and of one
account's amount.

Two more wallets hold one seed made by the official wallet offline, one of
them view-only and the other never online. The view-only one builds, the
other signs, and what passes between them are monero-wallet-cli's files:
Spectra watches while the official cold wallet signs, then the official
view-only wallet watches while Spectra signs, a sweep with no change among
them. A file of another transaction, a wrong digest and a second import are
refused.

Last, the daemon answers that it took a send and holds nothing of it. The
wallet cancels it: the cancel spends the same output back to the wallet, the
daemon takes it, and then refuses the send as a double spend. The send is
failed once the cancel is ten blocks deep, and not before.
"""
import argparse
import contextlib
import json
import pathlib
import socket
import subprocess
import time
import urllib.request

from harness import ARGS, Handler, Spectra, fixture, scratch, serve

# The Monero seed of the wallet the recorded fixtures were made with: Monero
# reads its own 25-word seed, not BIP-39.
MONERO_SEED = ('syndrome portents apex vivid flippant dizzy bumper duplex enjoy deodorant bunch pigment wolf muppet tuition wept ailments kiwi roles against today morsel eternal excess wolf')
# A scan or a decoy selection against the daemon outlasts the harness's default.
SCAN = 180
PICONEROS = 10 ** 12


def piconeros(amount):
    """An exact decimal of XMR in piconeros."""
    whole, _, fraction = amount.partition('.')
    return int(whole) * PICONEROS + int(fraction.ljust(12, '0') or 0)


def rpc(daemon, method, params=None):
    request = {'jsonrpc': '2.0', 'id': '0', 'method': method, 'params': params or {}}
    return json.load(urllib.request.urlopen(daemon + '/json_rpc', json.dumps(request).encode(), timeout=120))['result']


@contextlib.contextmanager
def regtest(monerod, directory):
    """The official daemon on an offline regtest chain, for the block's
    length: its RPC URL."""
    with socket.socket() as port:
        port.bind(('127.0.0.1', 0))
        rpc_port = port.getsockname()[1]
    daemon = f'http://127.0.0.1:{rpc_port}'
    with open(directory / 'daemon.log', 'w') as log:
        process = subprocess.Popen([monerod, '--regtest', '--offline', '--fixed-difficulty', '1',
            '--no-igd', '--no-zmq', '--p2p-bind-port', '0', '--hide-my-port', '--non-interactive', '--disable-dns-checkpoints',
            '--check-updates', 'disabled', '--rpc-bind-ip', '127.0.0.1',
            '--rpc-bind-port', str(rpc_port), '--data-dir', str(directory / 'node')], stdout=log, stderr=log)
        try:
            for _ in range(100):
                try:
                    info = rpc(daemon, 'get_info')
                    assert info['nettype'] == 'fakechain' and info['offline']
                    break
                except (OSError, KeyError):
                    assert process.poll() is None, (directory / 'daemon.log').read_text()
                    time.sleep(.1)
            else:
                raise AssertionError('monerod did not start')
            yield daemon
        finally:
            process.terminate()
            try: process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill(); process.wait()


def daemon_flags(daemon):
    """What the official wallet is started with to use `daemon`, or none."""
    if daemon is None:
        return ['--offline']
    return ['--daemon-address', daemon.removeprefix('http://'), '--trusted-daemon',
            '--allow-mismatched-daemon-version']


def official_cli(monerod, directory, name, *command, daemon=None):
    """One command of monero-wallet-cli on the closed wallet `name`: what it
    prints."""
    return subprocess.run([str(pathlib.Path(monerod).with_name('monero-wallet-cli')), *daemon_flags(daemon),
                           '--wallet-file', str(directory / 'official' / name), '--password', '',
                           '--shared-ringdb-dir', str(directory / 'cli-ringdb'),
                           '--log-file', str(directory / 'cli.log'), *map(str, command)],
                          stdin=subprocess.DEVNULL, capture_output=True, check=True, text=True, timeout=120).stdout


@contextlib.contextmanager
def official_wallet(monerod, directory, daemon):
    """The official wallet RPC shipped beside `monerod`, against the daemon,
    for the block's length: a function that calls one of its methods. It
    reads the chain with mainnet rules, which a regtest chain on hard fork
    16 from block 1 breaks, hence the mismatch allowed; its ring database is
    kept in the scratch directory, never the user's. Without a daemon it is
    a cold wallet, which reaches none."""
    network = daemon_flags(daemon)
    name = 'official' if daemon else 'official-cold'
    with socket.socket() as port:
        port.bind(('127.0.0.1', 0))
        rpc_port = port.getsockname()[1]
    url = f'http://127.0.0.1:{rpc_port}'
    with open(directory / f'{name}.log', 'w') as log:
        process = subprocess.Popen([str(pathlib.Path(monerod).with_name('monero-wallet-rpc')), *network,
            '--shared-ringdb-dir', str(directory / f'{name}-ringdb'),
            '--wallet-dir', str(directory / 'official'), '--rpc-bind-ip', '127.0.0.1',
            '--rpc-bind-port', str(rpc_port), '--disable-rpc-login', '--non-interactive',
            '--log-file', str(directory / f'{name}-wallet.log')], stdout=log, stderr=log)
        def call(method, **params):
            request = {'jsonrpc': '2.0', 'id': '0', 'method': method, 'params': params}
            answer = json.load(urllib.request.urlopen(url + '/json_rpc', json.dumps(request).encode(), timeout=120))
            assert 'error' not in answer, (method, answer)
            return answer['result']
        try:
            for _ in range(100):
                try:
                    call('get_version')
                    break
                except OSError:
                    assert process.poll() is None, (directory / f'{name}.log').read_text()
                    time.sleep(.1)
            else:
                raise AssertionError('monero-wallet-rpc did not start')
            yield call
        finally:
            process.terminate()
            try: process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill(); process.wait()


def official_keys(monerod, directory, daemon, seed, name):
    """The wallet `seed` restores in the official wallet: the path of its key
    images, as monero-wallet-cli's `export_key_images all` writes them, and
    its private spend key. The wallet looks ahead past the subaddresses the
    test pays, which wallet2's default lookahead of 50 accounts and 200
    addresses does not reach."""
    with official_wallet(monerod, directory, daemon) as official:
        official('restore_deterministic_wallet', filename=name, password='', seed=seed, restore_height=0)
        official('set_subaddress_lookahead', major_idx=60, minor_idx=400)
        official('rescan_blockchain')
        spend_key = official('query_key', key_type='spend_key')['key']
        official('store')
        official('close_wallet')
    path = directory / f'{name}.key-images'
    official_cli(monerod, directory, name, 'export_key_images', 'all', path)
    return path, spend_key


def build_owned(spectra, name, *args):
    """A send built as the app builds it. Decoy selection is random and a
    regtest chain is small: a round limit is retried, nothing else."""
    for _ in range(5):
        built = json.loads(spectra.process('send', 'build-owned', name, '--holding', 'monero:native', *args).stdout)
        if 'artifact' in built:
            return built['artifact']
        assert 'decoy selection round limit' in built['error'], built
    raise AssertionError('decoy selection kept failing')


def history_row(spectra, name, txid):
    [row] = [row for row in spectra.run('history', name)['transactions'] if row['hash'] == txid]
    return row


def payer_accounts(monerod, directory, daemon, endpoint, wallet, address, receiver):
    """A second wallet funded in two accounts pays from its richest, and the
    official wallet RPC restored from its seed checks each send from the
    chain. `wallet` holds unlocked funds at `address`; `receiver` is one of
    its subaddresses."""
    seed = next(v['phrase'] for v in fixture('monero-phrases.json')['electrum'] if v['language'] == 'en')
    payer = Spectra(directory / 'payer', SCAN, SPECTRA_SEED=seed, SPECTRA_PASSWORD='fixture-password')
    payer.run('wallet', 'import', '--chain', 'monero', '--name', 'Payer')
    payer.run('endpoints','add','--chain','monero','--api','monero-daemon-rpc','--capabilities','fee,broadcast,verification',endpoint)
    spare = payer.run('send', 'identity', 'Payer')['address']
    with official_wallet(monerod, directory, daemon) as official:
        official('restore_deterministic_wallet', filename='payer', password='', seed=seed, restore_height=0)
        official('create_account'); official('create_account')
        savings = official('create_address', account_index=2, count=3)['addresses'][-1]

        # One transaction funds account 2 and account 0; the payer sees
        # it in the pool, then in its block.
        wallet.run('send', 'sync-monero', 'LocalXmr')
        wallet.run('refresh', '--wallet', 'LocalXmr')
        # The regtest daemon's fastest rate is fifty times its normal
        # one: half an XMR for the send below.
        funding = build_owned(wallet, 'LocalXmr', '--to', savings, '--amount', '5', '--pay', f'{spare}=0.2')
        assert funding['additional_payments'] == [{'address': spare, 'amount': '0.2'}], funding
        funding = wallet.sign_and_broadcast(funding, endpoint)
        payer.run('send', 'sync-monero', 'Payer')
        seen = history_row(payer, 'Payer', funding['transaction_hash'])
        assert (seen['status'], seen['block_height'], seen['kind'], seen['amount']) == \
            ('pending', None, 'receive', '5.2'), seen
        rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 11})
        payer.run('send', 'sync-monero', 'Payer')
        mined = history_row(payer, 'Payer', funding['transaction_hash'])
        assert mined['status'] == 'confirmed' and mined['block_height'] > 0, mined
        payer.run('refresh', '--wallet', 'Payer')

        # A send spends from one account, so the most it can send is
        # account 2's, less a fee bound.
        quote = payer.run('send', 'preview', 'Payer', '--holding', 'monero:native', '--amount', '0.3')['preview']
        assert quote['preview']['spendable_balance'] == '5.2', quote
        assert 5 * PICONEROS - PICONEROS // 100 < piconeros(quote['preview']['max_sendable']) < 5 * PICONEROS, quote

        # Two recipients, one a subaddress, at the fastest priority.
        pay = ('--to', receiver, '--amount', '0.3', '--pay', f'{address}=0.05')
        normal = build_owned(payer, 'Payer', *pay)
        fastest = build_owned(payer, 'Payer', *pay, '--priority', 'fastest')
        fee = piconeros(fastest['review']['network_fee']['amount'])
        assert fastest['review']['network_fee']['bound'] == 'exact', fastest
        assert fee > piconeros(normal['review']['network_fee']['amount']), (fastest, normal)
        assert piconeros(fastest['review']['total']) == piconeros('0.35') + fee, fastest
        sent = payer.sign_and_broadcast(fastest, endpoint)
        # In the pool: account 2's output is spent, account 0's is not.
        pending = payer.run('send', 'sync-monero', 'Payer')['sync']
        assert pending['unlocked_piconeros'] == piconeros('0.2'), pending
        out = history_row(payer, 'Payer', sent['transaction_hash'])
        assert (out['status'], out['kind'], out['amount']) == ('pending', 'send', '0.35'), out
        rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 11})
        official('refresh')
        assert official('get_balance', account_index=0)['balance'] == piconeros('0.2')
        [change] = [row for row in official('get_balance', account_index=2)['per_subaddress'] if row['balance']]
        assert (change['address_index'], change['balance']) == (0, 5 * PICONEROS - piconeros('0.35') - fee), change

        # Each payment proven to the official wallet's check.
        proof = payer.run('wallet', 'prove-payment', 'Payer', '--txid', sent['transaction_hash'])['proof']
        assert len(proof['txKey']) == 64 * 4, proof
        assert proof['payments'] == [{'address': receiver, 'amount': '0.3'},
                                     {'address': address, 'amount': '0.05'}], proof
        for payment in proof['payments']:
            checked = official('check_tx_key', txid=sent['transaction_hash'], tx_key=proof['txKey'],
                               address=payment['address'])
            assert checked['received'] == piconeros(payment['amount']) and not checked['in_pool'], checked

        # Spectra's payment proofs, checked by the official wallet: the
        # payer's OutProofs, and the recipient's InProof with its view key.
        for prover, name, target, amount, kind in ((payer, 'Payer', receiver, '0.3', 'OutProofV2'),
                                                   (payer, 'Payer', address, '0.05', 'OutProofV2'),
                                                   (wallet, 'LocalXmr', receiver, '0.3', 'InProofV2')):
            signature = prover.run('wallet', 'prove-transaction', name, '--txid', sent['transaction_hash'],
                                   '--address', target, '--message', 'spectra')['signature']
            assert signature.startswith(kind), signature
            checked = official('check_tx_proof', txid=sent['transaction_hash'], address=target,
                               message='spectra', signature=signature)
            assert checked['good'] and checked['received'] == piconeros(amount) and not checked['in_pool'], checked
        # The official wallet's InProof, checked by Spectra.
        theirs = official('get_tx_proof', txid=funding['transaction_hash'], address=savings,
                          message='official')['signature']
        checked = payer.run('wallet', 'check-transaction-proof', '--chain', 'monero', '--txid',
                            funding['transaction_hash'], '--address', savings, '--message', 'official',
                            '--signature', theirs)['check']
        assert checked['good'] and piconeros(checked['received']) == 5 * PICONEROS, checked
        assert checked['confirmations'] > 10 and not checked['inPool'], checked
        payer.fail('wallet', 'check-transaction-proof', '--chain', 'monero', '--txid', funding['transaction_hash'],
                   '--address', savings, '--message', 'other', '--signature', theirs)

        # Spend proofs both ways.
        spend = payer.run('wallet', 'prove-spend', 'Payer', '--txid', sent['transaction_hash'],
                          '--message', 'spectra')['signature']
        assert official('check_spend_proof', txid=sent['transaction_hash'], message='spectra',
                        signature=spend)['good'], spend
        theirs = official('get_spend_proof', txid=sent['transaction_hash'], message='official')['signature']
        assert payer.run('wallet', 'check-spend-proof', '--chain', 'monero', '--txid', sent['transaction_hash'],
                         '--message', 'official', '--signature', theirs)['good']
        payer.fail('wallet', 'check-spend-proof', '--chain', 'monero', '--txid', sent['transaction_hash'],
                   '--message', 'other', '--signature', theirs)

        # The account sent whole: its maximum, and what the fee bound
        # left over, empty it.
        payer.run('send', 'sync-monero', 'Payer')
        whole = official('get_balance', account_index=2)['unlocked_balance']
        most = payer.run('send', 'preview', 'Payer', '--holding', 'monero:native',
                         '--amount', '0.1')['preview']['preview']['max_sendable']
        sweep = build_owned(payer, 'Payer', '--to', address, '--amount', most)
        paid = piconeros(sweep['amount'])
        assert paid >= piconeros(most), (sweep, most)
        assert paid + piconeros(sweep['review']['network_fee']['amount']) == whole, (sweep, whole)
        swept = payer.sign_and_broadcast(sweep, endpoint)
        rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 11})
        official('refresh')
        assert official('get_balance', account_index=2)['balance'] == 0
        assert official('get_balance', account_index=0)['balance'] == piconeros('0.2')
        proof = payer.run('wallet', 'prove-payment', 'Payer', '--txid', swept['transaction_hash'])['proof']
        [payment] = proof['payments']
        checked = official('check_tx_key', txid=swept['transaction_hash'], tx_key=proof['txKey'],
                           address=address)
        assert checked['received'] == paid == piconeros(payment['amount']), (checked, proof)
        assert payer.run('send', 'sync-monero', 'Payer')['sync']['unlocked_piconeros'] == piconeros('0.2')

        # Reserve proofs both ways: of all the payer holds, and of 0.1 XMR
        # in account 0.
        for reserve in ((), ('--account', '0', '--amount', '0.1')):
            signature = payer.run('wallet', 'prove-reserve', 'Payer', '--message', 'spectra',
                                  *reserve)['signature']
            checked = official('check_reserve_proof', address=spare, message='spectra', signature=signature)
            assert checked['good'] and (checked['total'], checked['spent']) == (piconeros('0.2'), 0), checked
        theirs = official('get_reserve_proof', all=True, message='official')['signature']
        checked = payer.run('wallet', 'check-reserve-proof', '--chain', 'monero', '--address', spare,
                            '--message', 'official', '--signature', theirs)['check']
        assert checked['good'] and (checked['total'], checked['spent']) == ('0.2', '0'), checked
        payer.fail('wallet', 'check-reserve-proof', '--chain', 'monero', '--address', spare,
                   '--message', 'other', '--signature', theirs)
    print('PASS: a pool receipt shown pending then mined; two recipients paid from the richest account at the '
          'fastest priority, its change back in that account; the account sent whole; every payment, spend '
          'and reserve proof checked by the official wallet, and each of its own by Spectra')


def most_in_one(wallet, daemon, endpoint, address):
    """`wallet` holds more outputs than one transaction can spend: the most
    it offers is what its largest ones hold, and the daemon accepts that
    send."""
    wallet.run('send', 'sync-monero', 'LocalXmr')
    wallet.run('refresh', '--wallet', 'LocalXmr')
    quote = wallet.run('send', 'preview', 'LocalXmr', '--holding', 'monero:native', '--amount', '1')['preview']
    spendable, most = (piconeros(quote['preview'][key]) for key in ('spendable_balance', 'max_sendable'))
    whole = build_owned(wallet, 'LocalXmr', '--to', address, '--amount', quote['preview']['max_sendable'])
    # What leaves is what its largest outputs hold, short of everything.
    paid = piconeros(whole['amount']) + piconeros(whole['review']['network_fee']['amount'])
    assert most <= piconeros(whole['amount']) and paid < spendable, (whole['amount'], most, spendable)
    sent = wallet.sign_and_broadcast(whole, endpoint)
    pool = json.load(urllib.request.urlopen(daemon + '/get_transaction_pool', b'{}', timeout=30))
    assert sent['transaction_hash'] in [tx['id_hash'] for tx in pool['transactions']], pool
    print(f'PASS: a wallet with more outputs than one transaction spends offers its largest '
          f'({paid * 100 // spendable}% of its balance), and the daemon accepts that send')


def cold_wallets(monerod, directory):
    """A wallet the official wallet makes offline, as `cold` in its wallet
    directory: its seed, its address, its view key, and three addresses of
    others to pay — a subaddress, an integrated and a primary one."""
    with official_wallet(monerod, directory, None) as cold:
        cold('create_wallet', filename='payee', password='', language='English')
        payees = [cold('create_address', account_index=0)['address'],
                  cold('make_integrated_address')['integrated_address'], cold('get_address')['address']]
        cold('close_wallet')
        cold('create_wallet', filename='cold', password='', language='English')
        keys = {kind: cold('query_key', key_type=kind)['key'] for kind in ('mnemonic', 'view_key')}
        address = cold('get_address')['address']
        cold('close_wallet')
    return keys['mnemonic'], address, keys['view_key'], payees


def paid_by_key(official, txid, tx_key, payments):
    """The official wallet finds each payment with the transaction key."""
    for target, amount in payments:
        checked = official('check_tx_key', txid=txid, tx_key=tx_key, address=target)
        assert checked['received'] == piconeros(amount), (checked, target, amount)


def cold_signing(monerod, directory, daemon, endpoint, wallet, miner):
    """Sends whose spend key stays offline, through monero-wallet-cli's
    files: Spectra's view-only wallet with the official cold wallet, then the
    official view-only wallet with Spectra's. `wallet` funds both and holds
    unlocked funds at `miner`."""
    seed, address, view, payees = cold_wallets(monerod, directory)
    subaddress, integrated, primary = payees
    files = directory / 'offline'
    files.mkdir()

    def mine(blocks):
        rpc(daemon, 'generateblocks', {'wallet_address': miner, 'amount_of_blocks': blocks})

    def in_pool(txid):
        pool = json.load(urllib.request.urlopen(daemon + '/get_transaction_pool', b'{}', timeout=30))
        assert txid in [tx['id_hash'] for tx in pool['transactions']], (txid, pool)

    hot = Spectra(directory / 'hot', SCAN)
    hot.run('wallet', 'watch', '--chain', 'monero', '--name', 'Hot', '--address', address,
            '--view-key-env', 'SPECTRA_KEY', env={'SPECTRA_KEY': view})
    hot.run('endpoints','add','--chain','monero','--api','monero-daemon-rpc','--capabilities','fee,broadcast,verification',endpoint)
    # The signer has no endpoint of its own to reach.
    cold = Spectra(directory / 'cold', SCAN, SPECTRA_SEED=seed, SPECTRA_PASSWORD='fixture-password')
    cold.run('wallet', 'import', '--chain', 'monero', '--name', 'Cold')
    receive = hot.run('send', 'sync-monero', 'Hot') and hot.run('wallet', 'receive', 'Hot')['address']

    wallet.run('send', 'sync-monero', 'LocalXmr')
    wallet.run('refresh', '--wallet', 'LocalXmr')
    for paid in (('--to', address, '--amount', '3', '--pay', f'{receive}=2'), ('--to', receive, '--amount', '1')):
        wallet.sign_and_broadcast(build_owned(wallet, 'LocalXmr', *paid), endpoint)
    mine(11)

    # Spectra watches, the official wallet signs.
    held = hot.run('send', 'sync-monero', 'Hot')['sync']
    assert held['unlocked_piconeros'] == 6 * PICONEROS and not held['spends_known'], held
    hot.run('refresh', '--wallet', 'Hot')
    outputs = files / 'spectra-outputs'
    hot.run('wallet', 'export-outputs', 'Hot', '--out', outputs)
    hot.fail('wallet', 'export-outputs', 'Hot', '--out', outputs)
    cold.fail('wallet', 'export-outputs', 'Cold', '--out', files / 'none')
    with official_wallet(monerod, directory, None) as official:
        official('open_wallet', filename='cold', password='')
        assert official('import_outputs', outputs_data_hex=outputs.read_bytes().hex())['num_imported'] == 3
        official('close_wallet')
    images = files / 'official-images'
    official_cli(monerod, directory, 'cold', 'export_key_images', 'all', images)
    imported = hot.run('wallet', 'import-key-images', 'Hot', '--file', images)['import']
    assert imported['matched'] == imported['inFile'] == 3, imported
    synced = hot.run('send', 'sync-monero', 'Hot')['sync']
    assert synced['spends_known'] and synced['unlocked_piconeros'] == 6 * PICONEROS, synced
    hot.run('refresh', '--wallet', 'Hot')

    def built_and_exported(name, *paid):
        """Spectra's view-only wallet builds a send of `paid`, twice, and
        writes the first as `name`: the two artifacts, the file and the
        fee."""
        hot.run('refresh', '--wallet', 'Hot')
        pay = ['--to', paid[0][0], '--amount', paid[0][1], *(word for target, amount in paid[1:]
                                                             for word in ('--pay', f'{target}={amount}'))]
        artifacts = [build_owned(hot, 'Hot', *pay) for _ in range(2)]
        hot.run('send', 'export-unsigned', artifacts[0]['id'], '--out', files / name)
        return artifacts, files / name, piconeros(artifacts[0]['review']['network_fee']['amount'])

    def taken_back(artifacts, unsigned, signed, txid):
        """Spectra's view-only wallet takes the signed file back for the send
        it was made from and no other, once, and submits it."""
        built, other = artifacts
        hot.fail('send', 'import-signed', other['id'], '--file', signed)
        hot.fail('send', 'import-signed', built['id'], '--file', unsigned)
        taken = hot.run('send', 'import-signed', built['id'], '--file', signed)['artifact']
        assert (taken['stage'], taken['transaction_hash']) == ('Signed', txid), taken
        hot.fail('send', 'import-signed', built['id'], '--file', signed)
        hot.fail('send', 'export-unsigned', built['id'], '--out', files / 'again')
        hot.run('send', 'broadcast-signed', built['id'], '--endpoint', endpoint, '--yes')
        in_pool(txid)
        mine(11)
        # The change came back with its key image: nothing more to import.
        after = hot.run('send', 'sync-monero', 'Hot')['sync']
        assert after['spends_known'], after
        return after['unlocked_piconeros']

    left, proofs = 6 * PICONEROS, []
    for name, paid in (('two', [(subaddress, '3.5'), (primary, '0.25')]), ('integrated', [(integrated, '0.2')])):
        artifacts, unsigned, fee = built_and_exported(f'spectra-{name}', *paid)
        hot.fail('send', 'sign', artifacts[0]['id'], '--review-digest', artifacts[0]['review_digest'],
                 '--endpoint', endpoint)
        with official_wallet(monerod, directory, None) as official:
            official('open_wallet', filename='cold', password='')
            [described] = official('describe_transfer', unsigned_txset=unsigned.read_bytes().hex())['desc']
            assert {row['address']: row['amount'] for row in described['recipients']} == \
                {target: piconeros(amount) for target, amount in paid}, described
            assert (described['fee'], described['amount_in'] - described['amount_out']) == (fee, fee), described
            assert described['change_address'] == address, described
            answer = official('sign_transfer', unsigned_txset=unsigned.read_bytes().hex(), get_tx_keys=True)
            official('close_wallet')
        signed = files / f'official-{name}'
        signed.write_bytes(bytes.fromhex(answer['signed_txset']))
        [txid], [tx_key] = answer['tx_hash_list'], answer['tx_key_list']
        left -= sum(piconeros(amount) for _, amount in paid) + fee
        assert taken_back(artifacts, unsigned, signed, txid) == left, (name, left)
        proofs.append((txid, tx_key, paid))
    # An integrated address beside another recipient, which the official
    # wallet does not sign: Spectra on both sides.
    paid = [(integrated, '0.2'), (subaddress, '0.1')]
    artifacts, unsigned, fee = built_and_exported('spectra-both', *paid)
    review = cold.run('wallet', 'review-unsigned', 'Cold', '--file', unsigned)['review']
    signed = files / 'spectra-both-signed'
    [made] = cold.run('wallet', 'sign-unsigned', 'Cold', '--file', unsigned, '--review-digest', review['reviewDigest'],
                      '--out', signed)['transactions']
    left -= piconeros('0.3') + fee
    assert taken_back(artifacts, unsigned, signed, made['txid']) == left, left
    proofs.append((made['txid'], made['txKey'], paid))

    # The official wallet watches, Spectra signs.
    with official_wallet(monerod, directory, daemon) as official:
        official('generate_from_keys', filename='watch', password='', address=address, viewkey=view, restore_height=0)
        official('refresh')
        for proof in proofs:
            paid_by_key(official, *proof)
        outputs = files / 'official-outputs'
        outputs.write_bytes(bytes.fromhex(official('export_outputs', all=True)['outputs_data_hex']))
        official('store')
        official('close_wallet')
        images = files / 'spectra-images'
        cold.run('wallet', 'export-key-images', 'Cold', '--outputs', outputs, '--out', images)
        printed = official_cli(monerod, directory, 'watch', 'import_key_images', images, daemon=daemon)
        assert 'Signed key images imported' in printed, printed
        official('open_wallet', filename='watch', password='')
        official('refresh')
        assert official('get_balance')['unlocked_balance'] == left

        def signed_by_spectra(answer, paid):
            """The unsigned set of `answer`, reviewed and signed by Spectra,
            submitted by the official wallet: its transaction key."""
            sets = [files / f'watch-{len(paid)}-{paid[0][1]}-{kind}' for kind in ('unsigned', 'signed')]
            sets[0].write_bytes(bytes.fromhex(answer['unsigned_txset']))
            review = cold.run('wallet', 'review-unsigned', 'Cold', '--file', sets[0])['review']
            [transaction] = review['transactions']
            assert piconeros(transaction['fee']) == answer['fee'], (transaction, answer)
            assert {row['address']: piconeros(row['amount']) for row in transaction['payments']} == \
                {target: piconeros(amount) for target, amount in paid}, transaction
            cold.fail('wallet', 'sign-unsigned', 'Cold', '--file', sets[0], '--review-digest', '0' * 64,
                      '--out', sets[1])
            signing = cold.run('wallet', 'sign-unsigned', 'Cold', '--file', sets[0],
                               '--review-digest', review['reviewDigest'], '--out', sets[1])
            [made] = signing['transactions']
            submitted = official('submit_transfer', tx_data_hex=sets[1].read_bytes().hex())['tx_hash_list']
            assert submitted == [made['txid']], (submitted, made)
            in_pool(made['txid'])
            mine(11)
            official('refresh')
            paid_by_key(official, made['txid'], made['txKey'], paid)
            return transaction

        for paid in [(subaddress, '0.7'), (primary, '0.05')], [(integrated, '0.1')]:
            answer = official('transfer', destinations=[
                {'address': target, 'amount': piconeros(amount)} for target, amount in paid])
            transaction = signed_by_spectra(answer, paid)
            assert piconeros(transaction['change']) > 0, transaction
            left -= sum(piconeros(amount) for _, amount in paid) + answer['fee']
            assert official('get_balance')['unlocked_balance'] == left
        # Everything the account holds, with no change.
        swept = official('sweep_all', address=subaddress)
        [amount], [fee] = swept['amount_list'], swept['fee_list']
        whole = f'{amount // PICONEROS}.{amount % PICONEROS:012}'
        transaction = signed_by_spectra({'fee': fee, 'unsigned_txset': swept['unsigned_txset']},
                                        [(subaddress, whole)])
        assert piconeros(transaction['change']) == 0 and amount + fee == left, (transaction, left)
        assert official('get_balance')['balance'] == 0
    print('PASS: a Spectra view-only wallet paying through the official cold wallet, and an official view-only '
          'wallet paying and sweeping through Spectra, each with the other\'s output, key image, unsigned and '
          'signed files, and nothing but the reviewed transaction taken back')


def withheld_then_cancelled(wallet, state, daemon, endpoint, address, receiver):
    """A send the daemon says it took and holds nothing of is cancelled, and
    fails once its cancel is ten blocks deep."""
    rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 11})
    before = wallet.run('send', 'sync-monero', 'LocalXmr')['sync']['unlocked_piconeros']
    state['withhold'] = True
    sent = wallet.sign_and_broadcast(build_owned(wallet, 'LocalXmr', '--to', receiver, '--amount', '0.002'), endpoint)
    state['withhold'] = False
    withheld = state['submissions'][-1]
    for _ in range(5):
        built = json.loads(wallet.process('send', 'cancel', sent['id']).stdout)
        if 'artifact' in built:
            break
        assert 'decoy selection round limit' in built['error'], built
    cancel = built['artifact']
    assert cancel['recipient'] == address and cancel['operation']['replaced'] == sent['transaction_hash'], cancel
    assert {'kind': 'cancelled_may_land', 'blocks': 10} in cancel['review']['warnings'], cancel
    # The same payment made again meanwhile could be paid twice.
    cancel = wallet.sign_and_broadcast(cancel, endpoint)
    again = build_owned(wallet, 'LocalXmr', '--to', receiver, '--amount', '0.002')
    wallet.fail('send', 'sign', again['id'], '--review-digest', again['review_digest'], '--endpoint', endpoint)
    # The daemon holds the cancel now, so it refuses the send and a second
    # cancel is refused here.
    answer = json.load(urllib.request.urlopen(daemon + '/send_raw_transaction', withheld, timeout=30))
    assert answer['double_spend'], answer
    wallet.fail('send', 'cancel', sent['id'])

    def statuses():
        wallet.run('txs', 'poll', 'monero')
        return [wallet.run('txs', 'show', send['id'])['record']['status'] for send in (sent, cancel)]
    assert statuses() == ['pending', 'pending']
    rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 9})
    assert statuses() == ['pending', 'confirmed']
    rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 1})
    assert statuses() == ['failed', 'confirmed']
    assert wallet.run('send', 'sync-monero', 'LocalXmr')['sync']['unlocked_piconeros'] > before
    print('PASS: a send the daemon withheld is cancelled with the output it spent, fails once the cancel is '
          'ten blocks deep, and is not paid again meanwhile')


class Proxy(Handler):
    """The daemon, reporting itself a mainnet node; while `withhold` is set,
    one that says it takes a transaction and drops it."""

    def do_POST(self):
        body = self.raw_body()
        if self.path == '/send_raw_transaction':
            self.state['submissions'].append(body)
            if self.state['withhold']:
                self.reply_bytes(b'{"status": "OK", "reason": ""}', content_type='application/json')
                return
        raw = urllib.request.urlopen(self.state['daemon'] + self.path, body, timeout=120).read()
        if self.path == '/get_info':
            info = json.loads(raw)
            assert info['nettype'] == 'fakechain' and info['offline']
            info['nettype'] = 'mainnet'
            raw = json.dumps(info).encode()
        self.reply_bytes(raw, content_type='application/json')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(usage='%(prog)s [path/to/spectra] --monerod PATH', description=__doc__)
    parser.add_argument('--monerod', required=True, help='the official daemon, verified')
    monerod = str(pathlib.Path(parser.parse_args(ARGS).monerod).resolve())
    with scratch('monero-regtest') as directory, regtest(monerod, directory) as daemon, \
            serve(Proxy, daemon=daemon, submissions=[], withhold=False) as proxy:
        submissions, endpoint = proxy.state['submissions'], proxy.url
        spectra = Spectra(directory, SCAN, SPECTRA_SEED=MONERO_SEED, SPECTRA_PASSWORD='fixture-password')
        wallet, restore, watch = spectra / 'wallet', spectra / 'restored', spectra / 'viewonly'
        wallet.run('wallet', 'import', '--chain', 'monero', '--name', 'LocalXmr')
        wallet.run('endpoints','add','--chain','monero','--api','monero-daemon-rpc','--capabilities','fee,broadcast,verification',endpoint)
        address = wallet.run('send', 'identity', 'LocalXmr')['address']
        # The last 60 blocks' coinbases are locked and decoys are drawn mostly
        # from the newest: at 180 blocks one ring in five ran out of draws.
        rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 380})
        synced = wallet.run('send', 'sync-monero', 'LocalXmr')['sync']
        assert synced['complete'] and synced['unlocked_piconeros'] > 0
        assert wallet.run('send', 'monero-status', 'LocalXmr')['sync'] == synced
        def build():
            return wallet.run('send', 'build', 'LocalXmr', '--to', address,
                              '--amount', '0.001', '--endpoint', endpoint)['artifact']
        prepared, competing = build(), build()
        signed = wallet.run('send', 'sign', prepared['id'], '--review-digest', prepared['review_digest'], '--endpoint', endpoint)['artifact']
        assert not submissions, 'build/sign must not broadcast'
        wallet.fail('send', 'sign', competing['id'], '--review-digest', competing['review_digest'], '--endpoint', endpoint)
        assert wallet.run('send', 'inspect', prepared['id'])['artifact'] == signed
        accepted = wallet.run('send', 'broadcast-signed', prepared['id'], '--endpoint', endpoint, '--yes')['artifact']
        assert accepted['attempts'][-1]['outcome'] == 'Accepted', accepted
        assert len(submissions) == 1
        pool = json.load(urllib.request.urlopen(daemon+'/get_transaction_pool', b'{}', timeout=30))
        assert pool['transactions'][0]['id_hash'] == signed['transaction_hash']
        print('PASS: official monerod accepted local CLSAG/Bulletproof+ signing; no early broadcast, durable restart and input reservation verified')

        vectors = fixture('monero-subaddresses.json')['networks'][0]
        subaddress = {(v['account'], v['address']): v['encoded'] for v in vectors['subaddresses']}
        assert vectors['primary'] == address
        # More outputs on chain for decoy selection to draw rings from.
        rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 200})
        wallet.run('send', 'sync-monero', 'LocalXmr')
        # The primary address has received, so the next payer gets 0/1.
        fresh = wallet.run('wallet', 'receive', 'LocalXmr')['address']
        assert fresh == subaddress[(0, 1)], fresh
        targets = [(0, 1), (0, 199), (0, 300), (49, 199), (50, 0)]
        def build_to(destination, amount):
            # Decoy selection is random and a regtest chain is small:
            # a round limit is retried, nothing else.
            for _ in range(5):
                built = json.loads(wallet.process('send', 'build', 'LocalXmr', '--to', destination,
                                                  '--amount', amount, '--endpoint', endpoint).stdout)
                if 'artifact' in built:
                    return built['artifact']
                assert 'decoy selection round limit' in built['error'], built
            raise AssertionError('decoy selection kept failing')
        for number, target in enumerate(targets):
            artifact = build_to(subaddress[target], f'0.00{11 + number}')
            wallet.run('send', 'sign', artifact['id'], '--review-digest', artifact['review_digest'], '--endpoint', endpoint)
            wallet.run('send', 'broadcast-signed', artifact['id'], '--endpoint', endpoint, '--yes')
        pool = json.load(urllib.request.urlopen(daemon+'/get_transaction_pool', b'{}', timeout=30))
        assert len(pool['transactions']) == len(targets), pool
        # One block holds all five; ten more unlock them.
        rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 11})
        used = [{'account': 0, 'address': 300}, {'account': 49, 'address': 199}, {'account': 50, 'address': 0}]
        original = wallet.run('send', 'sync-monero', 'LocalXmr')['sync']
        assert original['complete'] and original['spends_known'] and original['used_subaddresses'] == used, original
        rotated = wallet.run('wallet', 'receive', 'LocalXmr')['address']
        assert rotated not in subaddress.values(), rotated

        # The phrase, restored elsewhere, finds every subaddress again.
        restore.run('wallet', 'import', '--chain', 'monero', '--name', 'RestoredXmr')
        restore.run('endpoints','add','--chain','monero','--api','monero-daemon-rpc','--capabilities','fee,broadcast,verification',endpoint)
        restored = restore.run('send', 'sync-monero', 'RestoredXmr')['sync']
        assert restored['used_subaddresses'] == used, restored
        assert restored['unlocked_piconeros'] == original['unlocked_piconeros'], (restored, original)
        assert restore.run('wallet', 'receive', 'RestoredXmr')['address'] == rotated
        # A restart scans on from where it stopped.
        assert restore.run('send', 'monero-status', 'RestoredXmr')['sync'] == restored

        # The view key alone: what arrived, never what left.
        view = vectors['private_view_key']
        other = view[:-2] + ('00' if view[-2:] != '00' else '01')
        watch.fail('wallet', 'watch', '--chain', 'monero', '--name', 'ViewXmr', '--address', address,
                      '--view-key-env', 'SPECTRA_KEY', env={'SPECTRA_KEY': other})
        watch.fail('wallet', 'watch', '--chain', 'monero', '--name', 'ViewXmr', '--address', subaddress[(0, 1)],
                      '--view-key-env', 'SPECTRA_KEY', env={'SPECTRA_KEY': view})
        watch.run('wallet', 'watch', '--chain', 'monero', '--name', 'ViewXmr', '--address', address,
                     '--view-key-env', 'SPECTRA_KEY', env={'SPECTRA_KEY': view})
        watch.run('endpoints','add','--chain','monero','--api','monero-daemon-rpc','--capabilities','fee,broadcast,verification',endpoint)
        watched = watch.run('send', 'sync-monero', 'ViewXmr')['sync']
        assert watched['complete'] and not watched['spends_known'], watched
        assert watched['used_subaddresses'] == used, watched
        assert watched['unlocked_piconeros'] > restored['unlocked_piconeros'], (watched, restored)
        assert watch.run('wallet', 'receive', 'ViewXmr')['address'] == rotated
        watch.fail('send', 'build', 'ViewXmr', '--to', address, '--amount', '0.001', '--endpoint', endpoint)
        assert watch.run('send', 'monero-status', 'ViewXmr')['sync'] == watched
        rpc(daemon, 'generateblocks', {'wallet_address': address, 'amount_of_blocks': 1})
        later = watch.run('send', 'sync-monero', 'ViewXmr')['sync']
        assert later['scanned_height'] == watched['scanned_height'] + 1, (later, watched)
        # The key images monero-wallet-cli exports from the seed show the
        # view key what it spent: it scans again and balances as the phrase
        # does.
        images, spend_key = official_keys(monerod, directory, daemon, MONERO_SEED, 'localxmr')
        imported = watch.run('wallet', 'import-key-images', 'ViewXmr', '--file', str(images))['import']
        assert imported['matched'] == imported['inFile'] > 0, imported
        imaged = watch.run('send', 'sync-monero', 'ViewXmr')['sync']
        assert imaged['spends_known'] and imaged['complete'], imaged
        assert imaged['unlocked_piconeros'] == restore.run('send', 'sync-monero', 'RestoredXmr')['sync'][
            'unlocked_piconeros'], imaged
        # The phrase gives the watched wallet its spend key: it scans
        # again and sees what it spent.
        upgraded = watch.run('wallet', 'import', '--chain', 'monero', '--name', 'Upgraded')
        assert upgraded['wallet']['name'] == 'ViewXmr', upgraded
        synced = watch.run('send', 'sync-monero', 'ViewXmr')['sync']
        again = restore.run('send', 'sync-monero', 'RestoredXmr')['sync']
        assert synced['spends_known'] and synced['unlocked_piconeros'] == again['unlocked_piconeros'], \
            (synced, again)
        # The official wallet's spend key restores the same wallet elsewhere:
        # every subaddress, every spend, and a send it signs.
        keyed = spectra / 'keyed'
        keyed.run('wallet', 'import', '--chain', 'monero', '--name', 'KeyXmr', '--private-key-env', 'SPECTRA_KEY',
                  '--restore-height', '0', env={'SPECTRA_KEY': spend_key})
        keyed.run('endpoints','add','--chain','monero','--api','monero-daemon-rpc','--capabilities','fee,broadcast,verification',endpoint)
        assert keyed.run('send', 'identity', 'KeyXmr')['address'] == address
        from_key = keyed.run('send', 'sync-monero', 'KeyXmr')['sync']
        assert from_key['spends_known'] and from_key['used_subaddresses'] == used, from_key
        assert from_key['unlocked_piconeros'] == again['unlocked_piconeros'], (from_key, again)
        built = keyed.run('send', 'build', 'KeyXmr', '--to', address, '--amount', '0.001',
                          '--endpoint', endpoint)['artifact']
        keyed.run('send', 'sign', built['id'], '--review-digest', built['review_digest'], '--endpoint', endpoint)
        print('PASS: subaddresses recovered past wallet2 lookahead edges across accounts, receive rotation, '
              'restart, a view-only wallet that cannot sign, sees its spends from official key images and '
              'upgrades in place, and the official spend key restoring the wallet and signing')

        payer_accounts(monerod, directory, daemon, endpoint, wallet, address, subaddress[(0, 1)])
        cold_signing(monerod, directory, daemon, endpoint, wallet, address)
        most_in_one(wallet, daemon, endpoint, address)
        withheld_then_cancelled(wallet, proxy.state, daemon, endpoint, address, subaddress[(0, 1)])
