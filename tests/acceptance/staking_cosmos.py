#!/usr/bin/env python3
"""Staking through the Cosmos SDK's module on Osmosis's test network, each
step a process of its own against a loopback node: a delegation signed in
another process without being submitted, broadcast once as signed and found as
a position, its rewards paid out and half of it undelegated; then a jailed
validator refused with nothing stored. The messages, every refusal and
revalidation are tested in core."""
import base64
import hashlib

from harness import ABANDON, Handler, Spectra, checked, protobuf, scratch, serve

VALIDATOR = 'osmovaloper1tehv5km5e9y706rc2gzk9yyun9dljjjn7gsza6'
STAKING, DISTRIBUTION = '/cosmos/staking/v1beta1', '/cosmos/distribution/v1beta1'
WHOLE = {'next_key': None, 'total': '0'}


def coin(amount):
    return {'denom': 'uosmo', 'amount': str(amount)}


class Node(Handler):
    """A Cosmos SDK node's REST gateway, for one account and one validator."""

    def do_GET(self):
        s, path = self.state, self.path.partition('?')[0]
        owner = s['owner']
        validator = {'operator_address': VALIDATOR, 'jailed': s['jailed'], 'status': 'BOND_STATUS_BONDED',
                     'tokens': '900000000', 'description': {'moniker': 'One', 'website': '', 'details': ''},
                     'commission': {'commission_rates': {'rate': '0.050000000000000000'}}}
        held = {'delegation': {'delegator_address': owner, 'validator_address': VALIDATOR},
                'balance': coin(s['staked'])}
        waiting = {'delegator_address': owner, 'validator_address': VALIDATOR,
                   'entries': [{'balance': str(s['unbonding']), 'completion_time': '2027-01-20T00:00:00Z'}]}
        answers = {
            '/cosmos/base/tendermint/v1beta1/blocks/latest':
                {'block': {'header': {'chain_id': 'osmo-test-5', 'height': '1000'}}},
            '/osmosis/txfees/v1beta1/cur_eip_base_fee': {'base_fee': '0.010000000000000000'},
            f'/cosmos/auth/v1beta1/accounts/{owner}':
                {'account': {'@type': '/cosmos.auth.v1beta1.BaseAccount', 'address': owner,
                             'account_number': '12', 'sequence': str(len(s['submitted']))}},
            f'/cosmos/bank/v1beta1/spendable_balances/{owner}/by_denom': {'balance': coin(5_000_000)},
            f'/cosmos/bank/v1beta1/balances/{owner}/by_denom': {'balance': coin(5_000_000)},
            f'{STAKING}/params': {'params': {'bond_denom': 'uosmo', 'max_entries': 7}},
            f'{STAKING}/validators': {'validators': [validator], 'pagination': WHOLE},
            f'{STAKING}/validators/{VALIDATOR}': {'validator': validator},
            f'{STAKING}/delegators/{owner}/validators':
                {'validators': [validator] if s['staked'] else [], 'pagination': WHOLE},
            f'{STAKING}/delegations/{owner}':
                {'delegation_responses': [held] if s['staked'] else [], 'pagination': WHOLE},
            f'{STAKING}/delegators/{owner}/unbonding_delegations':
                {'unbonding_responses': [waiting] if s['unbonding'] else [], 'pagination': WHOLE},
            f'{DISTRIBUTION}/delegators/{owner}/rewards':
                {'rewards': [{'validator_address': VALIDATOR, 'reward': [coin(f"{s['earned']}.75")]}]
                 if s['staked'] else [], 'total': []},
            f'{DISTRIBUTION}/delegators/{owner}/withdraw_address': {'withdraw_address': owner},
        }
        assert path in answers, self.path
        self.reply(answers[path])

    def do_POST(self):
        s, body = self.state, self.body()
        if self.path == '/cosmos/tx/v1beta1/simulate':
            return self.reply({'gas_info': {'gas_used': '226199'}})
        assert self.path == '/cosmos/tx/v1beta1/txs', self.path
        raw = base64.b64decode(body['tx_bytes'])
        s['submitted'].append(raw)
        # The transaction lands: the account's stake is what it makes of it.
        s.update(s.pop('lands'))
        self.reply({'tx_response': {'code': 0, 'txhash': hashlib.sha256(raw).hexdigest().upper()}})


def message(raw):
    """A submitted `TxRaw`'s one message: its type and its fields."""
    [packed] = [value for number, value in protobuf(dict(protobuf(raw)[:2])[1]) if number == 1]
    fields = dict(protobuf(packed))
    return fields[1].decode(), dict(protobuf(fields[2]))


def staged(run, node, *build, lands):
    """Build, sign in another process, and broadcast once as signed: the
    artifact, its history record and the message the node took."""
    submitted = node.state['submitted']
    prepared = run('staking', 'build', 'Osmosis', *build)['artifact']
    before = len(submitted)
    signed = run('send', 'sign', prepared['id'], '--review-digest', prepared['review_digest'],
                 '--endpoint', node.url)['artifact']
    assert len(submitted) == before, 'signing submits nothing'
    node.state['lands'] = lands
    run('send', 'broadcast-signed', signed['id'], '--endpoint', node.url, '--yes')
    [raw] = submitted[before:]
    assert hashlib.sha256(raw).hexdigest().upper() == signed['transaction_hash'].upper(), signed
    return prepared, run('txs', 'show', signed['id'])['record'], message(raw)


if __name__ == '__main__':
    with serve(Node, owner='', staked=0, unbonding=0, earned=0, jailed=False, submitted=[],
               errors=[]) as node, scratch('cosmos-staking') as directory:
        s, endpoint = node.state, node.url
        run = checked(Spectra(directory, SPECTRA_SEED=ABANDON), s['errors'])
        s['owner'] = run('wallet', 'import', '--chain', 'osmosis-testnet', '--name', 'Osmosis',
                         '--no-password')['wallet']['address']
        run('endpoints', 'add', '--chain', 'osmosis-testnet', '--api', 'cosmos-rest',
            '--capabilities', 'balance,fee,verification,broadcast,staking', endpoint)
        run('endpoints', 'custom-only', '--chain', 'osmosis-testnet', 'true')
        assert run('staking', 'positions', 'Osmosis')['positions'] == []

        stake, record, (kind, fields) = staged(run, node, '--action', 'stake', '--validator', VALIDATOR,
                                               '--amount', '2', lands=dict(staked=2_000_000, earned=1234))
        assert (stake['amount'], record['kind']) == ('2', 'stake'), record
        assert kind == '/cosmos.staking.v1beta1.MsgDelegate', kind
        assert (fields[1].decode(), fields[2].decode()) == (s['owner'], VALIDATOR)
        [position] = run('staking', 'positions', 'Osmosis')['positions']
        assert (position['id'], position['status']) == (VALIDATOR, 'active'), position
        assert (position['staked_amount_smallest_unit'], position['claimable_rewards_smallest_unit']) == \
            ('2000000', '1234'), position
        assert position['available_actions'] == ['unstake', 'claimRewards'], position

        claim, record, (kind, _) = staged(run, node, '--action', 'claim-rewards', '--position', VALIDATOR,
                                          lands=dict(earned=0))
        assert (claim['amount'], record['kind']) == ('0.001234', 'claimRewards'), record
        assert kind == '/cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward', kind

        _, record, (kind, _) = staged(run, node, '--action', 'unstake', '--position', VALIDATOR, '--amount', '1',
                                      lands=dict(staked=1_000_000, unbonding=1_000_000))
        assert (record['kind'], kind) == ('unstake', '/cosmos.staking.v1beta1.MsgUndelegate'), record
        [position] = run('staking', 'positions', 'Osmosis')['positions']
        assert (position['staked_amount_smallest_unit'], position['unbonding_amount_smallest_unit']) == \
            ('1000000', '1000000'), position

        s['jailed'] = True
        refused = run('staking', 'build', 'Osmosis', '--action', 'stake', '--validator', VALIDATOR, '--amount', '1',
                      success=False)
        assert 'active validator' in refused['error'], refused
        assert len(s['submitted']) == 3
        print('Cosmos staking: delegated, rewards claimed, half undelegated, each broadcast once as signed; '
              'a jailed validator refused')
