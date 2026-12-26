#!/usr/bin/env python3
"""A Solana Pay code paid as scanned, and a Sui send from the address balance,
each against a loopback node across processes: built, signed with exactly the
reviewed bytes and broadcast once.

The code's amount, memo and references go from `send scan` into `send build`;
the message signed names the memo before the transfer and the references among
its read-only accounts, laid out as @solana/pay does
(core/tests/fixtures/solana-pay.json). The Sui wallet holds no coin object: its
gas payment is the reservation the official SDK writes
(core/tests/fixtures/sui-address-balance.json). Core's tests own the layouts
and refusals."""
import base64
import json

from harness import ABANDON, b58encode, fixture, scratch, serve, suite

operations = suite('wallet_operations')
PAY = fixture('solana-pay.json')


def solana_pay_code_is_paid_as_scanned(wallet):
    spectra, state = wallet.spectra, wallet.state
    state.update(lamports=5_000_000_000, simulated=[])
    owner = spectra.run('wallet', 'import', '--chain', 'solana', '--name', 'SOL', '--no-password',
                        env={'SPECTRA_SEED': ABANDON})['wallet']['address']
    wallet.endpoint('solana', 'solana-json-rpc', '/solana')
    first, second = PAY['references']
    code = (f"solana:{PAY['recipient']}?amount=0.0015&reference={first}&reference={second}"
            '&label=Shop&memo=Order%20%2342')
    scanned = spectra.run('send', 'scan', '--chain', 'solana', code)
    assert (scanned['address'], scanned['amount'], scanned['references'], scanned['memo_locked']) == \
        (PAY['recipient'], '0.0015', [first, second], True), scanned
    assert scanned['memo']['value'] == 'Order #42', scanned
    pay = ('send', 'build', 'SOL', '--to', scanned['address'], '--amount', scanned['amount'],
           '--memo-text', scanned['memo']['value'])
    # A reference that is no key is refused before anything is stored.
    spectra.fail(*pay, '--reference', 'nothing')
    assert spectra.run('send', 'list')['sends'] == [], 'a refusal builds nothing'
    built = spectra.run(*pay, '--reference', first, '--reference', second)['artifact']
    signed = base64.b64decode(wallet.sign_and_broadcast(built, '/solana'))
    assert [base64.b64decode(sent) for sent in wallet.submitted] == [signed], wallet.submitted
    message = signed[65:]
    assert message.hex() == built['signing_payload_hex'], built
    # One signer; the two programs and the two references are read-only.
    assert list(message[:3]) == [1, 0, 4], message[:4]
    accounts = [b58encode(message[4 + 32 * n:36 + 32 * n]) for n in range(message[3])]
    assert accounts[:2] == [owner, PAY['recipient']], accounts
    assert {first, second} <= set(accounts[2:]) and len(accounts) == 6, accounts
    # The memo comes before the transfer.
    assert message.index(b'Order #42') < message.index((1_500_000).to_bytes(8, 'little')), message.hex()
    assert state['simulated'], 'a memo or reference is tried before it is reviewed'


def sui_address_balance_pays_a_send(wallet):
    spectra, state = wallet.spectra, wallet.state
    state.update(sui_coin=False, address_balance=50_000_000)
    spectra.run('wallet', 'import', '--chain', 'sui', '--name', 'SUI', '--no-password', env={'SPECTRA_SEED': ABANDON})
    wallet.endpoint('sui', 'sui-graphql', '/sui')
    pay = ('send', 'build', 'SUI', '--to', '0x' + '22' * 32, '--amount')
    refused = spectra.fail(*pay, '0.040000001')
    assert 'Insufficient' in refused['error'], refused
    assert spectra.run('send', 'list')['sends'] == [], 'a refusal builds nothing'
    built = spectra.run(*pay, '0.04')['artifact']
    signed = json.loads(wallet.sign_and_broadcast(built, '/sui'))['tx_bytes']
    assert wallet.submitted == [signed], wallet.submitted
    # The one gas object is the reservation: version 0, and a digest of the
    # amount and budget, the epoch and the marker that ends every one.
    digest = (50_000_000).to_bytes(8, 'little') + (10).to_bytes(4, 'little') + b'\xac' * 20
    assert bytes(8) + b'\x20' + digest in base64.b64decode(signed), signed


if __name__ == '__main__':
    for scenario in (solana_pay_code_is_paid_as_scanned, sui_address_balance_pays_a_send):
        with serve(operations.Node, submitted=[]) as node, scratch('sending') as directory:
            scenario(operations.WalletOperations(node, directory))
        print(scenario.__name__.replace('_', ' '), 'passed', flush=True)
