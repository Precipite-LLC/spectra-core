// NNS governance calls and replies in the governance canister's own Candid
// (icp/governance.idl.mjs, DFINITY's generated binding), with the ingress
// request IDs and secp256k1 signatures of the DFINITY SDKs. Every argument
// and reply is encoded as the canister's whole type, the fields and
// operations Spectra never uses included, as its nodes exchange them.
// node tests/vectors/generate-icp-staking-vectors.cjs
const fs = require('node:fs');
const { IDL } = require('@dfinity/candid');
const { Cbor, requestIdOf } = require('@dfinity/agent');
const { Secp256k1KeyIdentity } = require('@dfinity/identity-secp256k1');
const { GOVERNANCE, accountIdentifier, neuronSubaccount } = require('./icp/accounts.cjs');
const hex = value => Buffer.from(value).toString('hex');

// `value` with every field of `type` it leaves out: absent, empty or zero. A
// field the type does not have is refused.
function complete(type, value) {
  if (type instanceof IDL.RecClass) return complete(type.getType(), value);
  if (type instanceof IDL.OptClass) return (value ?? []).map(item => complete(type._type, item));
  if (type instanceof IDL.VecClass) {
    return value instanceof Uint8Array ? value : (value ?? []).map(item => complete(type._type, item));
  }
  if (type instanceof IDL.RecordClass) {
    const unknown = Object.keys(value ?? {}).find(key => !type._fields.some(([name]) => name === key));
    if (unknown) throw new Error(`governance has no field ${unknown}`);
    return Object.fromEntries(type._fields.map(([name, field]) => [name, complete(field, value?.[name])]));
  }
  if (type instanceof IDL.VariantClass) {
    const [[name, inner]] = Object.entries(value);
    const field = type._fields.find(([label]) => label === name);
    if (!field) throw new Error(`governance has no case ${name}`);
    return { [name]: complete(field[1], inner) };
  }
  if (value !== undefined) return value;
  if (type instanceof IDL.BoolClass) return false;
  if (type instanceof IDL.TextClass) return '';
  if (type instanceof IDL.FixedNatClass || type instanceof IDL.FixedIntClass) return type._bits > 32 ? 0n : 0;
  throw new Error(`no zero for ${type.name}`);
}
async function main() {
  const { idlFactory } = await import('./icp/governance.idl.mjs');
  const methods = Object.fromEntries(idlFactory({ IDL })._fields);
  const encode = (types, value) => Buffer.from(IDL.encode(types, [complete(types[0], value)]));
  const argument = (method, value) => encode(methods[method].argTypes, value);
  const reply = (method, value) => hex(encode(methods[method].retTypes, value));
  const queryReply = (method, value) => hex(Cbor.encode({status:'replied',reply:{arg:encode(methods[method].retTypes, value)}}));
  const identity=Secp256k1KeyIdentity.fromSecretKey(new Uint8Array(32).fill(1)), owner=identity.getPrincipal();
  const subaccount=neuronSubaccount(owner,42n);
  const id={id:42n}, base={id:[id],controller:[owner],account:subaccount,cached_neuron_stake_e8s:200000000n,neuron_fees_e8s:10000n,maturity_e8s_equivalent:200000000n};
  const owned = state => ({...base,dissolve_state:[state]});
  const foreign = {...owned({DissolveDelaySeconds:600n}),id:[{id:43n}],controller:[Secp256k1KeyIdentity.fromSecretKey(new Uint8Array(32).fill(2)).getPrincipal()]};
  const fixtures={provenance:'@dfinity/candid, principal, agent, identity-secp256k1 3.4.3; the NNS governance binding of dfinity/icp-js-canisters 844e6a6c',
    public_key:hex(identity.getPublicKey().toRaw()),controller:owner.toText(),owner:hex(accountIdentifier(owner)),neuron_nonce:'42',subaccount:hex(subaccount),neuron_account:hex(accountIdentifier(GOVERNANCE,subaccount)),
    query_replies:{
      economics:queryReply('get_network_economics_parameters',{neuron_minimum_stake_e8s:100000000n,transaction_fee_e8s:10000n}),
      known:queryReply('list_known_neurons',{known_neurons:[{id:[{id:1n}],known_neuron_data:[{name:'Fixture known neuron'}]}]}),
      active:queryReply('list_neurons',{full_neurons:[owned({DissolveDelaySeconds:600n}),foreign],total_pages_available:[1n]}),
      unlocking:queryReply('list_neurons',{full_neurons:[owned({WhenDissolvedTimestampSeconds:1900000000n}),foreign],total_pages_available:[1n]}),
      ready:queryReply('list_neurons',{full_neurons:[owned({DissolveDelaySeconds:0n}),foreign],total_pages_available:[1n]}),
      queued:queryReply('list_neurons',{full_neurons:[{...owned({DissolveDelaySeconds:600n}),maturity_e8s_equivalent:0n,maturity_disbursements_in_progress:[[{amount_e8s:[1000000n],timestamp_of_disbursement_seconds:[1800000000n],finalize_disbursement_timestamp_seconds:[1800604800n],account_identifier_to_disburse_to:[{hash:accountIdentifier(owner)}]}]]}],total_pages_available:[1n]}),
    },
    replies:{claim:reply('claim_or_refresh_neuron_from_account',{result:[{NeuronId:id}]}),configure:reply('manage_neuron',{command:[{Configure:{}}]}),follow:reply('manage_neuron',{command:[{Follow:{}}]}),disburse:reply('manage_neuron',{command:[{Disburse:{transfer_block_height:100n}}]}),maturity:reply('manage_neuron',{command:[{DisburseMaturity:{amount_disbursed_e8s:[1000000n]}}]}),error:reply('manage_neuron',{command:[{Error:{error_type:5,error_message:'not ready'}}]})},
    calls:[], ingress_expiry:'1800000240000000000'};
  const target={Subaccount:subaccount}, selected=command=>({neuron_id_or_subaccount:[target],command:[command]});
  const calls=[
    {kind:'Claim',method:'claim_or_refresh_neuron_from_account',argument:argument('claim_or_refresh_neuron_from_account',{memo:42n})},
    {kind:'Configure',method:'manage_neuron',argument:argument('manage_neuron',selected({Configure:{operation:[{IncreaseDissolveDelay:{additional_dissolve_delay_seconds:1}}]}}))},
    {kind:'Configure',method:'manage_neuron',argument:argument('manage_neuron',selected({Configure:{operation:[{StartDissolving:{}}]}}))},
    {kind:'Follow',method:'manage_neuron',argument:argument('manage_neuron',selected({Follow:{topic:0,followees:[{id:1n}]}}))},
    {kind:'Disburse',method:'manage_neuron',argument:argument('manage_neuron',selected({Disburse:{to_account:[{hash:accountIdentifier(owner)}],amount:[{e8s:100010000n}]}}))},
    {kind:'DisburseMaturity',method:'manage_neuron',argument:argument('manage_neuron',selected({DisburseMaturity:{percentage_to_disburse:100,to_account_identifier:[{hash:accountIdentifier(owner)}]}}))},
  ];
  fixtures.full_disburse_argument_hex=hex(argument('manage_neuron',selected({Disburse:{to_account:[{hash:accountIdentifier(owner)}]}})));
  for(const call of calls){
    const nonce=IDL.encode([IDL.Nat64],[42n]);
    const content={request_type:'call',canister_id:GOVERNANCE.toUint8Array(),method_name:call.method,arg:call.argument,sender:owner.toUint8Array(),ingress_expiry:BigInt(fixtures.ingress_expiry),nonce};
    const requestId=requestIdOf(content);
    const read={request_type:'read_state',sender:owner.toUint8Array(),ingress_expiry:BigInt(fixtures.ingress_expiry),paths:[[new TextEncoder().encode('request_status'),requestId]]};
    const domain=new TextEncoder().encode('\x0aic-request');
    const challenge=id=>new Uint8Array([...domain,...id]);
    fixtures.calls.push({kind:call.kind,method:call.method,argument_hex:hex(call.argument),nonce_hex:hex(nonce),request_id:hex(requestId),signature:hex(await identity.sign(challenge(requestId))),read_state_signature:hex(await identity.sign(challenge(requestIdOf(read))))});
  }
  fs.writeFileSync('core/tests/fixtures/icp-staking-vectors.json',JSON.stringify(fixtures,null,2)+'\n');
}
main().catch(error=>{process.stderr.write(String(error)+'\n');process.exitCode=1;});
