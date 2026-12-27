#!/usr/bin/env python3
"""Offline-signing files for core/tests/fixtures/monero-offline.json, and the
wallet of core/tests/fixtures/monero-local.json.

On an offline regtest chain of the official daemon (v0.18.5.5, the mac-armv8
archive whose SHA-256 is
4a485d50ffe30bcf1db92e841c554b00ef2a1eec5b134eacec5281aff00bf16c):

- `official`: a view-only monero-wallet-rpc exports its outputs and builds
  three transactions — two recipients, an integrated address alone, a sweep —
  and the same wallet with its spend key, never online, lists the outputs' key
  images, describes each transaction, signs it and gives its key. Spectra
  takes no part.
- `spectra`: a view-only wallet of Spectra's, its scan cache and its plan as
  its database holds them, the unsigned file it writes, and that file signed
  by the official offline wallet. The daemon took the transaction.
- monero-local.json: a wallet of Spectra's with its spend key, its scan cache,
  a plan and the transaction it signed, which the daemon took.

All of it is public test material with no value: the keys are in the fixture.

Usage: generate-monero-offline-vectors.py [path/to/spectra] --monerod /path/to/verified/monerod
"""
import json, pathlib, sqlite3, sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'tests/acceptance'))
from harness import ARGS, Spectra, scratch, serve  # noqa: E402
from monero_regtest import (  # noqa: E402
    MONERO_SEED, PICONEROS, SCAN, Proxy, build_owned, official_cli, official_wallet, regtest, rpc)

FIXTURES = ROOT / 'core/tests/fixtures'
DAEMON = ('--api', 'monero-daemon-rpc', '--capabilities', 'fee,broadcast,verification')


def stored(spectra, artifact):
    """The wallet's scan cache and the plan of `artifact`, as its database
    holds them."""
    with sqlite3.connect(spectra.directory / 'spectra.sqlite') as store:
        payload = json.loads(store.execute('SELECT payload FROM send_artifacts WHERE id=?',
                                           (artifact['id'],)).fetchone()[0])
        [(cache,)] = store.execute('SELECT payload FROM scan_caches WHERE wallet_id=?', (artifact['wallet_id'],))
    return {'wallet_id': artifact['wallet_id'], 'cache': cache, 'prepared': payload['prepared']['Monero']}


def write(name, fixture):
    path = FIXTURES / name
    path.write_text(json.dumps(fixture, indent=1) + '\n')
    print(f'wrote {path.relative_to(ROOT)}')


def main():
    if len(ARGS) != 2 or ARGS[0] != '--monerod':
        raise SystemExit(__doc__)
    monerod = str(pathlib.Path(ARGS[1]).resolve())
    with scratch('monero-offline') as directory, regtest(monerod, directory) as daemon, \
            serve(Proxy, daemon=daemon, submissions=[], withhold=False) as proxy:
        with official_wallet(monerod, directory, None) as cold:
            cold('create_wallet', filename='payee', password='', language='English')
            subaddress = cold('create_address', account_index=0)['address']
            integrated = cold('make_integrated_address', payment_id='0123456789abcdef')['integrated_address']
            primary = cold('get_address')['address']
            cold('close_wallet')
            cold('create_wallet', filename='cold', password='', language='English')
            address = cold('get_address')['address']
            receive = cold('create_address', account_index=0)['address']
            keys = {kind: cold('query_key', key_type=kind)['key'] for kind in ('view_key', 'spend_key')}
            cold('close_wallet')

        def mine(blocks, to=primary):
            rpc(daemon, 'generateblocks', {'wallet_address': to, 'amount_of_blocks': blocks})

        # Spectra's own wallet, which mines 20 blocks and pays the others.
        # The rest of the chain is there to draw decoys from.
        local = Spectra(directory / 'local', SCAN, SPECTRA_SEED=MONERO_SEED, SPECTRA_PASSWORD='fixture-password')
        local.run('wallet', 'import', '--chain', 'monero', '--name', 'LocalXmr')
        local.run('endpoints', 'add', '--chain', 'monero', *DAEMON, proxy.url)
        miner = local.run('send', 'identity', 'LocalXmr')['address']

        def refresh(spectra, name):
            spectra.run('send', 'sync-monero', name)
            spectra.run('refresh', '--wallet', name)

        mine(20, miner)
        mine(200)
        refresh(local, 'LocalXmr')
        built = build_owned(local, 'LocalXmr', '--to', miner, '--amount', '0.001')
        signed = local.run('send', 'sign', built['id'], '--review-digest', built['review_digest'],
                           '--endpoint', proxy.url)['artifact']
        own = stored(local, built)
        own.update(accepted_raw=signed['signed_payload'], txid=signed['transaction_hash'])
        sent = local.run('send', 'broadcast-signed', built['id'], '--endpoint', proxy.url, '--yes')['artifact']
        assert sent['attempts'][-1]['outcome'] == 'Accepted', sent

        mine(11)
        refresh(local, 'LocalXmr')
        local.sign_and_broadcast(build_owned(local, 'LocalXmr', '--to', address, '--amount', '3',
                                             '--pay', f'{receive}=2'), proxy.url)
        mine(11)

        # The official wallet on both sides.
        with official_wallet(monerod, directory, daemon) as watch:
            watch('generate_from_keys', filename='watch', password='', address=address,
                  viewkey=keys['view_key'], restore_height=0)
            watch('refresh')
            outputs = watch('export_outputs', all=True)['outputs_data_hex']
            unsigned = [watch('transfer', do_not_relay=True, destinations=[
                {'address': target, 'amount': amount} for target, amount in paid])['unsigned_txset']
                for paid in ([(subaddress, PICONEROS * 7 // 10), (primary, PICONEROS // 20)],
                             [(integrated, PICONEROS // 10)])]
            unsigned.append(watch('sweep_all', address=subaddress, do_not_relay=True)['unsigned_txset'])
            watch('store')
            watch('close_wallet')
        with official_wallet(monerod, directory, None) as cold:
            cold('open_wallet', filename='cold', password='')
            assert cold('import_outputs', outputs_data_hex=outputs)['num_imported'] == 2
            images = cold('export_key_images', all=True)['signed_key_images']
            transactions = []
            for file in unsigned:
                [described] = cold('describe_transfer', unsigned_txset=file)['desc']
                signed = cold('sign_transfer', unsigned_txset=file, get_tx_keys=True, export_raw=True)
                transactions.append({
                    'unsigned': file, 'signed': signed['signed_txset'], 'raw': signed['tx_raw_list'][0],
                    'txid': signed['tx_hash_list'][0], 'tx_key': signed['tx_key_list'][0],
                    'fee': described['fee'], 'change': described['change_amount'],
                    'payments': [[row['address'], row['amount']] for row in described['recipients']]})
            cold('close_wallet')

        # Spectra's view-only wallet of the same keys, and the official signer.
        hot = Spectra(directory / 'hot', SCAN)
        hot.run('wallet', 'watch', '--chain', 'monero', '--name', 'Hot', '--address', address,
                '--view-key-env', 'SPECTRA_KEY', env={'SPECTRA_KEY': keys['view_key']})
        hot.run('endpoints', 'add', '--chain', 'monero', *DAEMON, proxy.url)
        hot.run('send', 'sync-monero', 'Hot')
        path = directory / 'images'
        official_cli(monerod, directory, 'cold', 'export_key_images', 'all', path)
        hot.run('wallet', 'import-key-images', 'Hot', '--file', path)
        refresh(hot, 'Hot')
        built = build_owned(hot, 'Hot', '--to', subaddress, '--amount', '3.5', '--pay', f'{primary}=0.25')
        path = directory / 'unsigned'
        hot.run('send', 'export-unsigned', built['id'], '--out', path)
        watched = stored(hot, built)
        watched['unsigned'] = path.read_bytes().hex()
        with official_wallet(monerod, directory, None) as cold:
            cold('open_wallet', filename='cold', password='')
            signed = cold('sign_transfer', unsigned_txset=watched['unsigned'], export_raw=True)
        watched.update(signed=signed['signed_txset'], raw=signed['tx_raw_list'][0], txid=signed['tx_hash_list'][0])
        path = directory / 'signed'
        path.write_bytes(bytes.fromhex(watched['signed']))
        hot.run('send', 'import-signed', built['id'], '--file', path)
        sent = hot.run('send', 'broadcast-signed', built['id'], '--endpoint', proxy.url, '--yes')['artifact']
        assert sent['attempts'][-1]['outcome'] == 'Accepted', sent

    write('monero-local.json', own)
    write('monero-offline.json', {
        'address': address, 'private_view_key': keys['view_key'], 'private_spend_key': keys['spend_key'],
        'official': {'outputs': outputs, 'key_images': [row['key_image'] for row in images],
                     'transactions': transactions},
        'spectra': watched})


if __name__ == '__main__':
    main()
