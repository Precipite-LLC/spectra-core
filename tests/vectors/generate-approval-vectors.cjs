// The approvals an EVM wallet grants, as ethers.js encodes them from the
// contracts' own signatures (ERC-20, ERC-721 and ERC-1155, and Uniswap's
// Permit2 `AllowanceTransfer`): the topic each is logged under, the call that
// reads what it allows now, and the call that takes it back.
// node tests/vectors/generate-approval-vectors.cjs
const fs = require('node:fs');
const { Interface, version } = require('ethers');

const owner = '0x1111111111111111111111111111111111111111';
const token = '0x2222222222222222222222222222222222222222';
const spender = '0x3333333333333333333333333333333333333333';

const erc20 = new Interface([
  'event Approval(address indexed owner, address indexed spender, uint256 value)',
  'function allowance(address owner, address spender) view returns (uint256)',
  'function approve(address spender, uint256 value) returns (bool)',
]);
const collection = new Interface([
  'event ApprovalForAll(address indexed owner, address indexed operator, bool approved)',
  'function isApprovedForAll(address owner, address operator) view returns (bool)',
  'function setApprovalForAll(address operator, bool approved)',
]);
const permit2 = new Interface([
  'event Approval(address indexed owner, address indexed token, address indexed spender, uint160 amount, uint48 expiration)',
  'event Permit(address indexed owner, address indexed token, address indexed spender, uint160 amount, uint48 expiration, uint48 nonce)',
  'function allowance(address owner, address token, address spender) view returns (uint160 amount, uint48 expiration, uint48 nonce)',
  'function approve(address token, address spender, uint160 amount, uint48 expiration)',
]);

fs.writeFileSync('core/tests/fixtures/approval-vectors.json', JSON.stringify({
  provenance: `ethers ${version}`,
  owner,
  token,
  spender,
  allowance: {
    topics: [erc20.getEvent('Approval').topicHash],
    read: erc20.encodeFunctionData('allowance', [owner, spender]),
    revocation: erc20.encodeFunctionData('approve', [spender, 0]),
  },
  permit2: {
    topics: [permit2.getEvent('Approval').topicHash, permit2.getEvent('Permit').topicHash],
    read: permit2.encodeFunctionData('allowance', [owner, token, spender]),
    revocation: permit2.encodeFunctionData('approve', [token, spender, 0, 0]),
  },
  operator: {
    topics: [collection.getEvent('ApprovalForAll').topicHash],
    read: collection.encodeFunctionData('isApprovedForAll', [owner, spender]),
    revocation: collection.encodeFunctionData('setApprovalForAll', [spender, false]),
  },
}, null, 2) + '\n');
