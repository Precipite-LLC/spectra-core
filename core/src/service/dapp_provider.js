// CIP-30's `window.cardano.spectra`, with CIP-95's `api.cip95` for a page
// that was given it, injected by a front end's browser at
// document start; it defines nothing in a frame inside the page. Every call
// is posted as JSON, `{id, method, params}`, to the front end, which hands
// it to core and posts core's answer back: `{id, result}` or `{id, error}`. On Apple
// platforms the `spectraDapp` message handler answers each post's
// promise; on Android the `spectraDapp` web message listener answers by
// posting back the answer, matched here by its id.
(() => {
  // Only the page reaches the wallet, never a frame inside it, which can be
  // any site's.
  if (window.top !== window) return;
  const ios = window.webkit && window.webkit.messageHandlers
    && window.webkit.messageHandlers.spectraDapp;
  const android = window.spectraDapp;
  if ((!ios && !android) || (window.cardano && window.cardano.spectra)) return;
  const pending = new Map();
  let next = 0;
  const settle = (answer, resolve, reject) => {
    if ('error' in answer) reject(answer.error);
    else resolve(answer.result);
  };
  if (!ios) {
    android.onmessage = (event) => {
      const answer = JSON.parse(event.data);
      const waiting = pending.get(answer.id);
      if (!waiting) return;
      pending.delete(answer.id);
      settle(answer, waiting.resolve, waiting.reject);
    };
  }
  const call = (method, params) => new Promise((resolve, reject) => {
    next += 1;
    const message = JSON.stringify({ id: next, method, params });
    if (ios) {
      ios.postMessage(message).then(
        (answer) => settle(JSON.parse(answer), resolve, reject),
        () => reject({ code: -2, info: 'The wallet did not answer' }),
      );
    } else {
      pending.set(next, { resolve, reject });
      android.postMessage(message);
    }
  });
  const optional = (value) => (value === undefined ? null : value);
  const getCollateral = (params) => call('getCollateral', [optional(params)]);
  const base = {
    getNetworkId: () => call('getNetworkId', []),
    getUtxos: (amount, paginate) => call('getUtxos', [optional(amount), optional(paginate)]),
    getCollateral,
    getBalance: () => call('getBalance', []),
    getUsedAddresses: (paginate) => call('getUsedAddresses', [optional(paginate)]),
    getUnusedAddresses: () => call('getUnusedAddresses', []),
    getChangeAddress: () => call('getChangeAddress', []),
    getRewardAddresses: () => call('getRewardAddresses', []),
    signTx: (tx, partialSign) => call('signTx', [tx, partialSign === true]),
    signData: (address, payload) => call('signData', [address, payload]),
    submitTx: (tx) => call('submitTx', [tx]),
    experimental: Object.freeze({ getCollateral }),
  };
  // Each read passes on what the page gave it, for core to refuse.
  const cip95 = Object.freeze({
    getPubDRepKey: (...params) => call('cip95.getPubDRepKey', params),
    getRegisteredPubStakeKeys: (...params) => call('cip95.getRegisteredPubStakeKeys', params),
    getUnregisteredPubStakeKeys: (...params) => call('cip95.getUnregisteredPubStakeKeys', params),
    signData: (addressOrDRepId, payload) => call('cip95.signData', [addressOrDRepId, payload]),
  });
  // The API for a page given `extensions`, core's answer to `enable`: a
  // namespace for each one and no other.
  const enabled = (extensions) => Object.freeze({
    ...base,
    getExtensions: () => call('getExtensions', [{ extensions }]),
    ...(extensions.some(({ cip }) => cip === 95) ? { cip95 } : {}),
  });
  const wallet = Object.freeze({
    name: 'Spectra',
    icon: '__SPECTRA_ICON__',
    apiVersion: '1',
    supportedExtensions: Object.freeze([Object.freeze({ cip: 95 })]),
    enable: (options) => call('enable', [optional(options)]).then(enabled),
    isEnabled: () => call('isEnabled', []),
  });
  if (!window.cardano) window.cardano = {};
  Object.defineProperty(window.cardano, 'spectra', { value: wallet, enumerable: true });
})();
