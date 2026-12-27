#!/usr/bin/env python3
"""The device that signs a view-only Monero wallet's sends, from files the
official wallet wrote (`monero-offline.json`): key images for its outputs,
the review of an unsigned transaction and the signed file, each by a process
of its own and with no endpoint to reach. A file written is never written
over; another file than the one reviewed, another wallet's, a view-only
wallet and a wrong password are refused, and write nothing.
`monero_regtest.py` submits what these commands write to a real daemon."""
from harness import Spectra, fixture, scratch

with scratch('monero-offline') as directory:
    vectors = fixture('monero-offline.json')
    official = vectors['official']
    files = directory / 'files'
    files.mkdir()

    def given(name, content):
        (files / name).write_bytes(bytes.fromhex(content))
        return files / name

    def refused(spectra, words, *args, **options):
        answer = str(spectra.fail(*args, **options))
        assert words in answer, (args, words, answer)

    def piconeros(amount):
        whole, _, fraction = amount.partition('.')
        return int(whole) * 10 ** 12 + int(fraction.ljust(12, '0') or 0)

    cold = Spectra(directory / 'cold', SPECTRA_PASSWORD='fixture-password')
    cold.run('wallet', 'import', '--chain', 'monero', '--name', 'Cold', '--private-key-env', 'SPECTRA_KEY',
             env={'SPECTRA_KEY': vectors['private_spend_key']})
    watch = cold / 'watch'
    watch.run('wallet', 'watch', '--chain', 'monero', '--name', 'Watch', '--address', vectors['address'],
              '--view-key-env', 'SPECTRA_KEY', env={'SPECTRA_KEY': vectors['private_view_key']})

    # The key images of the outputs the view-only wallet exported.
    outputs, images = given('outputs', official['outputs']), files / 'images'
    export = ('wallet', 'export-key-images', 'Cold', '--outputs', outputs, '--out', images)
    refused(cold, 'incorrect password', *export, env={'SPECTRA_PASSWORD': 'another password'})
    assert not images.exists()
    assert cold.run(*export)['file'] == str(images)
    wrote = images.read_bytes()
    assert wrote.startswith(b'Monero key image export\x03')
    refused(cold, 'File exists', *export)
    assert images.read_bytes() == wrote, 'a file that exists is left as it is'
    refused(watch, 'holds no spend key', 'wallet', 'export-key-images', 'Watch', '--outputs', outputs,
            '--out', files / 'none')
    refused(cold, 'not a Monero output file', 'wallet', 'export-key-images', 'Cold', '--outputs', images,
            '--out', files / 'none')
    refused(cold, 'signs its own sends', 'wallet', 'export-outputs', 'Cold', '--out', files / 'none')
    refused(watch, 'Sync this Monero wallet first', 'wallet', 'export-outputs', 'Watch', '--out', files / 'none')

    for number, transaction in enumerate(official['transactions']):
        unsigned, signed = given(f'unsigned-{number}', transaction['unsigned']), files / f'signed-{number}'
        review = cold.run('wallet', 'review-unsigned', 'Cold', '--file', unsigned)['review']
        [read] = review['transactions']
        assert sorted([row['address'], piconeros(row['amount'])] for row in read['payments']) == \
            sorted(transaction['payments']), read
        assert (piconeros(read['fee']), piconeros(read['change']), read['account']) == \
            (transaction['fee'], transaction['change'], 0), read
        sign = ('wallet', 'sign-unsigned', 'Cold', '--file', unsigned, '--out', signed, '--review-digest')
        refused(cold, 'not the file that was reviewed', *sign, '0' * 64)
        refused(cold, 'incorrect password', *sign, review['reviewDigest'], env={'SPECTRA_PASSWORD': 'another password'})
        refused(watch, 'holds no spend key', 'wallet', 'sign-unsigned', 'Watch', '--file', unsigned, '--out', signed,
                   '--review-digest', review['reviewDigest'])
        assert not signed.exists()
        report = cold.run(*sign, review['reviewDigest'])
        [made] = report['transactions']
        assert report['file'] == str(signed) and len(made['txKey']) == len(transaction['tx_key']), report
        assert signed.read_bytes().startswith(b'Monero signed tx set\x05')
        refused(cold, 'File exists', *sign, review['reviewDigest'])
    # A byte changed, another kind of file, none at all, and another wallet.
    changed = bytearray(unsigned.read_bytes())
    changed[-1] ^= 1
    for words, file in (('not written for this wallet', given('changed', changed.hex())),
                        ('not an unsigned Monero transaction', outputs), ('cannot read', files / 'missing')):
        refused(cold, words, 'wallet', 'review-unsigned', 'Cold', '--file', file)
    cold.run('wallet', 'import', '--chain', 'monero', '--name', 'Other', '--private-key-env', 'SPECTRA_KEY',
             env={'SPECTRA_KEY': fixture('monero-proofs.json')['b']['private_spend_key']})
    refused(cold, 'not written for this wallet', 'wallet', 'review-unsigned', 'Other', '--file', unsigned)
    assert not (files / 'none').exists()
print('PASS: official outputs answered with key images; official unsigned transactions reviewed as the official '
      'wallet describes them and signed to that review; files kept, and other files, wallets and passwords refused')
