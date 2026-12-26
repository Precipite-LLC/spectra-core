//! Both BRC-20 steps against a loopback network, Esplora with the Ordinals
//! indexer beside it: what each builds and refuses, the commit and reveal
//! sent in order over a submission that stops between them, a commit taken
//! back whose reveal is lost, and where a wallet's transfer inscriptions
//! stand.

use super::*;
use crate::secrets::backends::InMemorySecretStore;
use crate::secrets::wallet::store_seed_phrase;
use crate::send::payload::{SignedPayload, bitcoin_transaction_id};
use crate::send::stages::{SendStage, SubmissionOutcome};
use crate::service::send_stage_support::{funding, refusal};
use crate::store::state::WalletState;
use crate::store::wallet_domain::TransactionKind;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Mutex;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const CHAIN: Chain = Chain::Bitcoin;
const SEED: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
const TAPROOT: &str = "m/86'/0'/0'/0/0";
const SEGWIT: &str = "m/84'/0'/0'/0/0";
/// BIP-173's example address.
const RECIPIENT: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
/// BIP-352's first silent payment address.
const SILENT: &str = "sp1qqgste7k9hx0qftg6qmwlkqtwuy6cycyavzmzj85c6qdfhjdpdjtdgqjuexzk6murw56suy3e0rd2cgqvycxttddwsvgxe2usfpxumr70xc9pkqwv";
/// The last block the Ordinals indexer has counted.
const INDEXED: u64 = 100;

/// An output holding a transfer inscription, as the Ordinals indexer has it.
#[derive(Clone)]
struct Inscribed {
    txid: String,
    vout: u32,
    script: String,
    value: u64,
    /// The block holding it, none while unconfirmed.
    height: Option<u64>,
    spent: bool,
    /// The inscriptions the output holds: the first is the transfer.
    ids: Vec<String>,
    op: &'static str,
    amount: &'static str,
    /// Whether it is listed as a valid transfer.
    transferable: bool,
}

struct Net {
    /// Each transaction's bytes, and whether a block holds it.
    transactions: BTreeMap<String, (String, bool)>,
    /// The wallet's one address.
    own: String,
    /// Its outputs of coin alone.
    coins: Vec<(String, u32, u64)>,
    /// What any other address holds.
    elsewhere: BTreeMap<String, Vec<(String, u32, u64)>>,
    inscribed: Vec<Inscribed>,
    /// Outputs holding a rune.
    runes: Vec<String>,
    token: Option<(&'static str, u8)>,
    available: &'static str,
    /// Refuse the reveal, as a node short of its parent does.
    refuses_reveal: bool,
    /// Refuse a transaction the node already holds, as one mined is.
    refuses_known: bool,
    /// Every transaction submitted, in order.
    submitted: Vec<String>,
}

impl Net {
    /// The outputs of coin alone at `address`.
    fn coins_at(&self, address: &str) -> &[(String, u32, u64)] {
        if address == self.own {
            &self.coins
        } else {
            self.elsewhere.get(address).map_or(&[], Vec::as_slice)
        }
    }
}

fn answer(net: &mut Net, request: &Request) -> ResponseTemplate {
    let path = request.url.path().to_string();
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let (_, identity) = CHAIN.identity_block().unwrap();
    let text = |text: String| ResponseTemplate::new(200).set_body_string(text);
    let body = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    let data = |data: Value| body(json!({"code": 0, "msg": "ok", "data": data}));
    if let ["ordinals", "v1", "indexer", rest @ ..] = parts.as_slice() {
        if let Some(height) = crate::api::unisat_open_api::indexed_height_answer(rest, INDEXED) {
            return body(height);
        }
        let output = |held: &Inscribed| {
            json!({
                "txid": held.txid, "vout": held.vout, "satoshi": held.value,
                "scriptPk": held.script, "height": held.height.unwrap_or(4_194_303),
                "confirmations": u64::from(held.height.is_some()), "isSpent": held.spent,
                "inscriptionsCount": held.ids.len(),
                "inscriptions": held.ids.iter().map(|id| json!({
                    "inscriptionId": id, "inscriptionNumber": 77, "offset": 0,
                    "contentType": "text/plain;charset=utf-8",
                })).collect::<Vec<_>>(),
            })
        };
        return match rest {
            ["height", _, "block"] => data(json!({"id": identity})),
            ["address", address, "available-utxo-data"] => {
                body(crate::api::unisat_open_api::available_answer(
                    CHAIN,
                    address,
                    net.coins_at(address),
                ))
            }
            ["address", _, "inscription-utxo-data"] => {
                let held: Vec<Value> = net
                    .inscribed
                    .iter()
                    .filter(|held| !held.spent)
                    .map(output)
                    .collect();
                data(json!({"cursor": 0, "total": held.len(), "utxo": held}))
            }
            ["brc20", _, "info"] => match net.token {
                Some((ticker, decimal)) => data(json!({"ticker": ticker, "decimal": decimal})),
                None => body(json!({"code": 10003, "msg": "ticker invalid", "data": null})),
            },
            ["address", _, "brc20", "summary"] => {
                let transferable = net.inscribed.iter().any(|held| held.transferable);
                let (ticker, decimal) = net.token.unwrap();
                data(json!({"start": 0, "total": 1, "detail": [{
                    "ticker": ticker, "decimal": decimal, "overallBalance": "1000",
                    "transferableBalance": if transferable { "1" } else { "0" },
                }]}))
            }
            ["address", _, "brc20", _, "info"] => data(json!({
                "ticker": net.token.unwrap().0, "availableBalance": net.available,
                "availableBalanceSafe": net.available,
            })),
            ["address", _, "brc20", _, "transferable-inscriptions"] => {
                let listed: Vec<Value> = net
                    .inscribed
                    .iter()
                    .filter(|held| held.transferable)
                    .map(|held| {
                        json!({
                            "data": {"op": "transfer", "tick": net.token.unwrap().0, "amt": held.amount},
                            "inscriptionId": held.ids[0], "inscriptionNumber": 77,
                            "confirmations": u64::from(held.height.is_some()),
                        })
                    })
                    .collect();
                data(json!({"start": 0, "total": listed.len(), "detail": listed}))
            }
            ["utxo", txid, _] => data(
                net.inscribed
                    .iter()
                    .find(|held| held.txid == *txid)
                    .map_or(Value::Null, output),
            ),
            ["inscription", "info", id] => data(
                net.inscribed
                    .iter()
                    .find(|held| held.ids.iter().any(|held| held == id))
                    .map_or(Value::Null, |held| {
                        json!({
                            "inscriptionId": id, "inscriptionNumber": 77, "utxo": output(held),
                            "brc20": {"op": held.op, "tick": "ordi", "amt": held.amount},
                        })
                    }),
            ),
            ["runes", "utxo", txid, _, "balance"] => data(json!(
                net.runes
                    .iter()
                    .filter(|held| held == txid)
                    .map(
                        |_| json!({"rune": "A", "runeid": "840000:3", "spacedRune": "A",
                        "amount": "5", "symbol": "A", "divisibility": 0})
                    )
                    .collect::<Vec<_>>()
            )),
            other => panic!("unexpected Ordinals read {other:?}"),
        };
    }
    match parts.as_slice() {
        ["block-height", _] => text(identity),
        ["fee-estimates"] => body(json!({"1": 2.0, "6": 2.0, "144": 2.0})),
        ["address", address, "utxo"] => {
            let coins = net.coins_at(address).iter().cloned();
            let inscribed = net
                .inscribed
                .iter()
                .filter(|held| !held.spent && *address == net.own)
                .map(|held| (held.txid.clone(), held.vout, held.value));
            body(json!(
                coins
                    .chain(inscribed)
                    .map(|(txid, vout, value)| {
                        let confirmed = net.transactions.get(&txid).is_none_or(|(_, mined)| *mined);
                        json!({"txid": txid, "vout": vout, "value": value,
                            "status": {"confirmed": confirmed, "block_height": confirmed.then_some(1)}})
                    })
                    .collect::<Vec<_>>()
            ))
        }
        ["address", _, "txs"] => body(json!([])),
        ["address", _] => {
            let none = json!({"funded_txo_sum": 0, "spent_txo_sum": 0, "tx_count": 0});
            body(json!({"chain_stats": none, "mempool_stats": none}))
        }
        ["tx"] => {
            let raw = String::from_utf8(request.body.clone()).unwrap();
            net.submitted.push(raw.clone());
            let refused = |reason: &str| {
                ResponseTemplate::new(400)
                    .set_body_string(format!("sendrawtransaction RPC error: {reason}"))
            };
            let txid = bitcoin_transaction_id(&raw).unwrap();
            if net.refuses_known && net.transactions.contains_key(&txid) {
                return refused(r#"{"code":-27,"message":"Transaction already in block chain"}"#);
            }
            let sent: bitcoin::Transaction =
                bitcoin::consensus::encode::deserialize_hex(&raw).unwrap();
            // The reveal alone spends by a script.
            let is_reveal = sent.input[0].witness.len() == 3;
            let parent = sent.input[0].previous_output.txid.to_string();
            if is_reveal && (net.refuses_reveal || !net.transactions.contains_key(&parent)) {
                return refused(r#"{"code":-25,"message":"bad-txns-inputs-missingorspent"}"#);
            }
            net.transactions.insert(txid.clone(), (raw, false));
            text(txid)
        }
        ["tx", txid, rest @ ..] => match (net.transactions.get(*txid), rest) {
            (Some((raw, _)), ["hex"]) => text(raw.clone()),
            (Some((_, mined)), ["status"]) => body(if *mined {
                json!({"confirmed": true, "block_height": 1})
            } else {
                json!({"confirmed": false})
            }),
            _ => ResponseTemplate::new(404).set_body_string("Transaction not found"),
        },
        other => panic!("unexpected Esplora read {other:?}"),
    }
}

struct Holder {
    service: Arc<WalletService>,
    server: Arc<MockServer>,
    net: Arc<Mutex<Net>>,
    address: String,
    script: Vec<u8>,
    _database: crate::test_support::TempPath,
}

impl Holder {
    /// A phrase wallet at `path` holding two coins, 10 of `ordi` to inscribe
    /// at its one address.
    async fn at(path: &str) -> Self {
        let net = Arc::new(Mutex::new(Net {
            transactions: BTreeMap::new(),
            own: String::new(),
            coins: Vec::new(),
            elsewhere: BTreeMap::new(),
            inscribed: Vec::new(),
            runes: Vec::new(),
            token: Some(("ordi", 18)),
            available: "10",
            refuses_reveal: false,
            refuses_known: false,
            submitted: Vec::new(),
        }));
        let server = MockServer::start().await;
        let reads = net.clone();
        Mock::given(any())
            .respond_with(move |request: &Request| answer(&mut reads.lock().unwrap(), request))
            .mount(&server)
            .await;
        let holder = Self::open(path, net, Arc::new(server)).await;
        holder.fund(1, 60_000);
        holder.fund(2, 50_000);
        holder
    }

    /// The same wallet restored from its phrase into an empty data
    /// directory, on the same network.
    async fn restored(&self) -> Self {
        Self::open(TAPROOT, self.net.clone(), self.server.clone()).await
    }

    async fn open(path: &str, net: Arc<Mutex<Net>>, server: Arc<MockServer>) -> Self {
        let service = WalletService::serving(vec![ChainEndpoints {
            capabilities: EndpointCapability::ALL.to_vec(),
            chain_id: CHAIN,
            endpoints: vec![server.uri()],
        }])
        .unwrap();
        let database = crate::test_support::temp_path("brc20.sqlite");
        service.opened(database.string()).await.unwrap();
        let secrets = Arc::new(InMemorySecretStore::new());
        store_seed_phrase(&*secrets, "w", SEED, &Default::default(), None).unwrap();
        service.set_secret_store(secrets);
        let (address, _) =
            crate::service::address_discovery::UtxoDerivation::new(CHAIN, SEED, path.to_string())
                .unwrap()
                .derive(0)
                .unwrap();
        net.lock().unwrap().own = address.clone();
        let mut wallet = WalletState::single_address(
            "w",
            "Holder",
            CHAIN,
            address.clone(),
            Some(path.into()),
            false,
        );
        wallet.xpub = Some(
            crate::service::address_discovery::UtxoDerivation::account_xpub(
                CHAIN,
                SEED,
                path,
                &Default::default(),
            )
            .unwrap(),
        );
        service.upsert_wallet(wallet).await.unwrap();
        let script = source_script(CHAIN, &address).unwrap();
        Self {
            service,
            server,
            net,
            address,
            script,
            _database: database,
        }
    }

    fn fund(&self, serial: u8, value: u64) {
        let (txid, raw) = funding(serial, 0, self.script.clone(), value);
        let mut net = self.net.lock().unwrap();
        net.transactions.insert(txid.clone(), (raw, true));
        net.coins.push((txid, 0, value));
    }

    /// A valid transfer inscription of 2.5 `ordi` at the wallet's address, in
    /// a confirmed output of its own; its id.
    fn hold_transfer(&self) -> String {
        let (txid, raw) = funding(0xaa, 0, self.script.clone(), POSTAGE);
        let id = format!("{txid}i0");
        let mut net = self.net.lock().unwrap();
        net.transactions.insert(txid.clone(), (raw, true));
        net.inscribed.push(Inscribed {
            txid,
            vout: 0,
            script: hex::encode(&self.script),
            value: POSTAGE,
            height: Some(90),
            spent: false,
            ids: vec![id.clone()],
            op: "transfer",
            amount: "2.5",
            transferable: true,
        });
        id
    }

    async fn inscribe(&self, amount: &str) -> Result<SendArtifact, SpectraBridgeError> {
        self.service
            .build_brc20_inscription("w".into(), "ordi".into(), amount.into(), None)
            .await
    }

    async fn send(&self, id: &str, to: &str) -> Result<SendArtifact, SpectraBridgeError> {
        self.service
            .build_brc20_transfer("w".into(), id.into(), to.into())
            .await
    }

    async fn take_back(
        &self,
        amount: &str,
        rate: Option<&str>,
    ) -> Result<SendArtifact, SpectraBridgeError> {
        self.service
            .build_brc20_commit_return(
                "w".into(),
                "ordi".into(),
                amount.into(),
                rate.map(str::to_string),
            )
            .await
    }

    /// An inscription of 6 `ordi` signed here, its commit on the network
    /// and its reveal refused: the signed send, and the commit's output as
    /// the network lists it at its address.
    async fn stopped_between(&self) -> (SendArtifact, (String, u32, u64)) {
        let built = self.inscribe("6").await.unwrap();
        let signed = self.sign(built).await.unwrap();
        self.net.lock().unwrap().refuses_reveal = true;
        self.broadcast(&signed.id).await.unwrap();
        let (commit, _) = self.signed_pair(&signed.id).await;
        let sent: bitcoin::Transaction =
            bitcoin::consensus::encode::deserialize_hex(&commit).unwrap();
        let paid = &sent.output[0];
        let coin = (sent.compute_txid().to_string(), 0, paid.value.to_sat());
        let address = committed_address(CHAIN, paid.script_pubkey.as_bytes()).unwrap();
        self.net
            .lock()
            .unwrap()
            .elsewhere
            .insert(address, vec![coin.clone()]);
        (signed, coin)
    }

    fn mine(&self, txid: &str) {
        self.net
            .lock()
            .unwrap()
            .transactions
            .get_mut(txid)
            .unwrap()
            .1 = true;
    }

    async fn sign(&self, built: SendArtifact) -> Result<SendArtifact, SpectraBridgeError> {
        self.service
            .sign_send(built.id, built.review_digest, None, None)
            .await
    }

    async fn broadcast(&self, id: &str) -> Result<SendArtifact, SpectraBridgeError> {
        self.service
            .broadcast_send(id.into(), vec![self.server.uri()])
            .await
    }

    async fn states(&self) -> Vec<(String, Brc20TransferState)> {
        self.service
            .brc20_transfers("w".into())
            .await
            .unwrap()
            .transfers
            .into_iter()
            .map(|listed| (listed.inscription, listed.state))
            .collect()
    }

    /// The commit and the reveal the signed send `id` stores.
    async fn signed_pair(&self, id: &str) -> (String, String) {
        let stored = self
            .service
            .load_send_artifact(id.to_string())
            .await
            .unwrap();
        match stored.submission.unwrap().payload {
            SignedPayload::Inscription { commit, reveal } => (commit, reveal),
            other => panic!("not an inscription: {other}"),
        }
    }

    fn submitted(&self) -> Vec<String> {
        std::mem::take(&mut self.net.lock().unwrap().submitted)
    }
}

/// The operation `built` was reviewed as inscribing.
fn inscribing(built: &SendArtifact) -> (String, String, String) {
    match built.operation.clone().unwrap() {
        WalletOperation::InscribeBrc20Transfer {
            content,
            inscription,
            commit_txid,
            ..
        } => (content, inscription, commit_txid),
        other => panic!("{other:?}"),
    }
}

/// The review states the exact text, both fees and the postage, and signing
/// gives the two transactions it named: a commit whose first output only the
/// reveal opens, and the reveal leaving the postage at the wallet's address.
#[tokio::test]
async fn an_inscription_is_reviewed_and_signed_as_its_two_transactions() {
    let holder = Holder::at(TAPROOT).await;
    let built = holder.inscribe("1.50").await.unwrap();
    assert_eq!(built.kind(), TransactionKind::InscribeTransfer);
    assert_eq!(
        (built.amount.as_str(), built.symbol.as_str()),
        ("1.5", "ordi")
    );
    assert_eq!(built.recipient, holder.address);
    let Some(WalletOperation::InscribeBrc20Transfer {
        content,
        postage,
        commit_fee,
        reveal_fee,
        ..
    }) = &built.operation
    else {
        panic!("not an inscription");
    };
    assert_eq!(
        content,
        r#"{"p":"brc-20","op":"transfer","tick":"ordi","amt":"1.5"}"#
    );
    assert_eq!(postage, "0.00000546");
    assert_eq!(
        crate::amount::decimal::add(commit_fee, reveal_fee),
        built
            .review
            .network_fee
            .as_ref()
            .map(|fee| fee.amount.clone())
    );
    let (_, inscription, commit_txid) = inscribing(&built);
    let signed = holder.sign(built).await.unwrap();
    assert_eq!(signed.stage, SendStage::Signed);
    let (commit, reveal) = holder.signed_pair(&signed.id).await;
    assert_eq!(bitcoin_transaction_id(&commit), Some(commit_txid));
    assert_eq!(
        signed
            .transaction_hash
            .as_ref()
            .map(|hash| format!("{hash}i0")),
        Some(inscription)
    );
    assert_eq!(signed.transaction_hash, bitcoin_transaction_id(&reveal));
    let commit: bitcoin::Transaction =
        bitcoin::consensus::encode::deserialize_hex(&commit).unwrap();
    let reveal: bitcoin::Transaction =
        bitcoin::consensus::encode::deserialize_hex(&reveal).unwrap();
    assert_eq!(reveal.input[0].previous_output.txid, commit.compute_txid());
    assert_eq!(reveal.input[0].previous_output.vout, 0);
    assert_eq!(reveal.output.len(), 1);
    assert_eq!(reveal.output[0].value.to_sat(), POSTAGE);
    assert_eq!(reveal.output[0].script_pubkey.as_bytes(), holder.script);
    // Both pay the network's 2 sat/vB.
    let fee = commit.output[0].value.to_sat() - POSTAGE;
    assert_eq!(fee, 2 * reveal.vsize() as u64);
    assert!(holder.submitted().is_empty());
}

/// What would be ignored by the indexers, or could not be revealed, is never
/// built: nothing, more places or more tokens than there are, a ticker no
/// indexer lists, an address the indexer has yet to count, and a wallet of
/// no Taproot key.
#[tokio::test]
async fn an_inscription_the_indexers_would_ignore_is_refused() {
    let holder = Holder::at(TAPROOT).await;
    for (amount, reason) in [
        ("0", "greater than zero"),
        ("1e3", "unsigned decimal"),
        ("-1", "unsigned decimal"),
        ("1.0000000000000000001", "unsigned decimal"),
        ("18446744073709551616", "at most 18446744073709551615"),
        ("10.000000000000000001", "The most one can is 10"),
    ] {
        let refused = refusal(holder.inscribe(amount).await);
        assert!(refused.contains(reason), "{amount}: {refused}");
    }
    let named = |ticker: &str| {
        holder
            .service
            .build_brc20_inscription("w".into(), ticker.into(), "1".into(), None)
    };
    assert!(named("toolong").await.is_err());
    holder.net.lock().unwrap().token = None;
    let refused = refusal(named("nope").await);
    assert!(refused.contains("lists no BRC-20 token nope"), "{refused}");
    // Another token than the one asked for.
    holder.net.lock().unwrap().token = Some(("sats", 18));
    assert!(named("ordi").await.is_err());
    holder.net.lock().unwrap().token = Some(("ordi", 18));

    holder.hold_transfer();
    holder.net.lock().unwrap().inscribed[0].height = Some(INDEXED + 1);
    let refused = refusal(holder.inscribe("1").await);
    assert!(
        refused.contains("up to block 100") && refused.contains("from block 101"),
        "{refused}"
    );
    assert!(holder.service.list_sends().await.unwrap().is_empty());

    let segwit = Holder::at(SEGWIT).await;
    let refused = refusal(segwit.inscribe("1").await);
    assert!(refused.contains("Taproot address"), "{refused}");
}

/// What a signed inscription takes counts against the address before any
/// indexer has seen it, and is free again once the send is discarded. The
/// signed send's coins and the commit's output are held from another.
#[tokio::test]
async fn a_signed_inscription_counts_before_the_indexer_has_it() {
    let holder = Holder::at(TAPROOT).await;
    let built = holder.inscribe("6").await.unwrap();
    let signed = holder.sign(built).await.unwrap();
    let refused = refusal(holder.inscribe("5").await);
    assert!(refused.contains("The most one can is 4"), "{refused}");
    let second = holder.inscribe("4").await.unwrap();

    let stored = |id: String| holder.service.load_send_artifact(id);
    let first = stored(signed.id.clone()).await.unwrap();
    let next = stored(second.id).await.unwrap();
    let (_, _, commit_txid) = inscribing(&signed);
    let held: Vec<String> = first
        .reservations()
        .unwrap()
        .iter()
        .map(|held| held.key(CHAIN))
        .collect();
    assert!(held.contains(&format!("bitcoin:outpoint:{commit_txid}:0")));
    assert!(
        next.reservations()
            .unwrap()
            .iter()
            .all(|taken| !held.contains(&taken.key(CHAIN)))
    );

    holder.service.discard_send(signed.id).await.unwrap();
    holder.inscribe("10").await.unwrap();
}

/// Between the review and the signature the balance may have gone, or the
/// token's places turned out other: neither is signed for.
#[tokio::test]
async fn an_inscription_is_checked_again_before_it_is_signed() {
    let holder = Holder::at(TAPROOT).await;
    let built = holder.inscribe("6").await.unwrap();
    holder.net.lock().unwrap().available = "5";
    let refused = refusal(holder.sign(built.clone()).await);
    assert!(refused.contains("The most one can is 5"), "{refused}");
    holder.net.lock().unwrap().available = "10";
    holder.net.lock().unwrap().token = Some(("ordi", 8));
    assert!(refusal(holder.sign(built.clone()).await).contains("build and review again"));
    holder.net.lock().unwrap().token = Some(("ordi", 18));
    // A coin it spends is gone.
    holder.net.lock().unwrap().coins.clear();
    assert!(refusal(holder.sign(built).await).contains("was spent"));
    assert!(holder.submitted().is_empty());
}

/// The commit goes out first and the reveal after it, both already stored
/// as signed, and the send stands accepted under the reveal's id.
#[tokio::test]
async fn the_commit_goes_out_before_the_reveal_and_after_both_are_stored() {
    let holder = Holder::at(TAPROOT).await;
    let built = holder.inscribe("6").await.unwrap();
    let signed = holder.sign(built).await.unwrap();
    let (commit, reveal) = holder.signed_pair(&signed.id).await;
    assert!(holder.submitted().is_empty(), "stored, with nothing sent");
    let sent = holder.broadcast(&signed.id).await.unwrap();
    assert_eq!(holder.submitted(), [commit, reveal]);
    assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Accepted);
    assert_eq!(sent.attempts[0].transaction_hash, signed.transaction_hash);
    let record = holder
        .service
        .history_record(&signed.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.kind, TransactionKind::InscribeTransfer);
    assert_eq!(record.transaction_hash, signed.transaction_hash);
}

/// Stopped between the two, the commit on the network and the reveal
/// refused, the send is not lost: it is listed as missing its reveal, and
/// sent again it submits the stored reveal, though the node now refuses the
/// commit as one it has.
#[tokio::test]
async fn a_reveal_refused_after_its_commit_is_sent_again() {
    let holder = Holder::at(TAPROOT).await;
    let built = holder.inscribe("6").await.unwrap();
    let (_, inscription, _) = inscribing(&built);
    let signed = holder.sign(built).await.unwrap();
    assert!(holder.states().await.is_empty(), "nothing is out yet");
    let (commit, reveal) = holder.signed_pair(&signed.id).await;

    holder.net.lock().unwrap().refuses_reveal = true;
    let stopped = holder.broadcast(&signed.id).await.unwrap();
    assert_eq!(stopped.attempts[0].outcome, SubmissionOutcome::Uncertain);
    assert!(
        stopped.attempts[0]
            .detail
            .contains("The first transaction was accepted"),
        "{}",
        stopped.attempts[0].detail
    );
    assert_eq!(holder.submitted(), [commit.clone(), reveal.clone()]);
    assert_eq!(
        holder.states().await,
        [(inscription.clone(), Brc20TransferState::RevealMissing)]
    );
    // Its tokens are still spoken for, and it cannot be discarded.
    assert!(refusal(holder.inscribe("5").await).contains("The most one can is 4"));
    assert!(
        holder
            .service
            .discard_send(signed.id.clone())
            .await
            .is_err()
    );

    {
        let mut net = holder.net.lock().unwrap();
        net.refuses_reveal = false;
        net.refuses_known = true;
        let commit = bitcoin_transaction_id(&commit).unwrap();
        net.transactions.get_mut(&commit).unwrap().1 = true;
    }
    let finished = holder.broadcast(&signed.id).await.unwrap();
    assert_eq!(holder.submitted(), [commit, reveal]);
    assert_eq!(
        finished.attempts.last().unwrap().outcome,
        SubmissionOutcome::Accepted
    );
    assert_eq!(
        holder.states().await,
        [(inscription, Brc20TransferState::WaitingForConfirmation)]
    );
}

/// A commit the node refuses and does not have keeps the reveal from being
/// sent.
#[tokio::test]
async fn a_refused_commit_keeps_the_reveal_back() {
    let holder = Holder::at(TAPROOT).await;
    let built = holder.inscribe("6").await.unwrap();
    let signed = holder.sign(built).await.unwrap();
    let (commit, _) = holder.signed_pair(&signed.id).await;
    let refusing = MockServer::start().await;
    let identity = CHAIN.identity_block().unwrap().1;
    let taken = Arc::new(Mutex::new(Vec::new()));
    let submitted = taken.clone();
    Mock::given(any())
        .respond_with(move |request: &Request| match request.url.path() {
            "/tx" => {
                let raw = String::from_utf8(request.body.clone()).unwrap();
                submitted.lock().unwrap().push(raw);
                ResponseTemplate::new(400).set_body_string("min relay fee not met")
            }
            path if path.starts_with("/block-height/") => {
                ResponseTemplate::new(200).set_body_string(identity.clone())
            }
            _ => ResponseTemplate::new(404).set_body_string("Transaction not found"),
        })
        .mount(&refusing)
        .await;
    let answer = holder
        .service
        .broadcast_at(
            CHAIN,
            crate::api::endpoint::EndpointApi::Esplora,
            Arc::new(vec![refusing.uri()]),
            &holder
                .service
                .load_send_artifact(signed.id)
                .await
                .unwrap()
                .submission
                .unwrap()
                .payload,
        )
        .await;
    assert!(refusal(answer).contains("min relay fee not met"));
    assert_eq!(*taken.lock().unwrap(), [commit]);
}

/// A transfer's review pays the amount of the token, and its transaction
/// spends the inscription's coin first and pays it whole to the recipient,
/// the fee from plain coins and the rest back to the wallet.
#[tokio::test]
async fn a_transfer_hands_the_inscriptions_coin_whole_to_the_recipient() {
    let holder = Holder::at(TAPROOT).await;
    let id = holder.hold_transfer();
    assert_eq!(
        holder.states().await,
        [(id.clone(), Brc20TransferState::Ready)]
    );
    let built = holder.send(&id, RECIPIENT).await.unwrap();
    assert_eq!(built.kind(), TransactionKind::Send);
    assert_eq!(
        (
            built.amount.as_str(),
            built.symbol.as_str(),
            built.asset.as_str()
        ),
        ("2.5", "ordi", "ordi")
    );
    let terms = built.review.transfer_terms.clone().unwrap();
    assert_eq!(terms.received, "2.5");
    assert_eq!(terms.carried_native.as_deref(), Some("0.00000546"));
    let signed = holder.sign(built).await.unwrap();
    let raw = signed.signed_payload.clone().unwrap();
    let sent: bitcoin::Transaction = bitcoin::consensus::encode::deserialize_hex(&raw).unwrap();
    assert!(id.starts_with(&sent.input[0].previous_output.txid.to_string()));
    assert_eq!(
        (
            sent.output[0].value.to_sat(),
            sent.output[0].script_pubkey.as_bytes()
        ),
        (POSTAGE, source_script(CHAIN, RECIPIENT).unwrap().as_slice())
    );
    assert_eq!(sent.output.len(), 2);
    assert_eq!(sent.output[1].script_pubkey.as_bytes(), holder.script);
    // Signed for, it is no longer offered.
    assert!(holder.states().await.is_empty());
    let sent = holder.broadcast(&signed.id).await.unwrap();
    assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Accepted);
    assert_eq!(holder.submitted(), [raw]);
}

/// An inscription that moves tokens is not sent as an NFT, whose review
/// would not say that they go with it; one the indexer does not list as a
/// transfer moves none, and is.
#[tokio::test]
async fn a_live_transfer_is_not_sent_as_an_nft() {
    let holder = Holder::at(TAPROOT).await;
    let id = holder.hold_transfer();
    let as_nft = || {
        holder.service.build_nft_transfer(
            "w".into(),
            id.clone(),
            "77".into(),
            "1".into(),
            RECIPIENT.into(),
        )
    };
    let refused = refusal(as_nft().await);
    assert!(refused.contains("transfers 2.5 ordi"), "{refused}");
    holder.net.lock().unwrap().inscribed[0].transferable = false;
    let built = as_nft().await.unwrap();
    assert!(matches!(
        built.operation,
        Some(WalletOperation::TransferNft { .. })
    ));
}

/// Paying the inscription to the wallet itself gives its tokens back to the
/// balance, so it is a cancel and nothing else: refused as a send, and as a
/// cancel paid to the address it is at.
#[tokio::test]
async fn an_inscription_goes_back_to_its_wallet_only_as_a_cancel() {
    let holder = Holder::at(TAPROOT).await;
    let id = holder.hold_transfer();
    let refused = refusal(holder.send(&id, &holder.address).await);
    assert!(refused.contains("own address"), "{refused}");
    let built = holder
        .service
        .build_brc20_transfer_cancel("w".into(), id)
        .await
        .unwrap();
    assert_eq!(built.kind(), TransactionKind::CancelSend);
    assert_eq!(built.recipient, holder.address);
    let signed = holder.sign(built).await.unwrap();
    let sent: bitcoin::Transaction =
        bitcoin::consensus::encode::deserialize_hex(&signed.signed_payload.unwrap()).unwrap();
    assert_eq!(sent.output[0].value.to_sat(), POSTAGE);
    assert_eq!(sent.output[0].script_pubkey.as_bytes(), holder.script);
}

/// An inscription that would move no tokens, or move something else with
/// them, is not sent; nor one to an address that is none, or that takes no
/// BRC-20 token.
#[tokio::test]
async fn an_inscription_that_is_no_valid_transfer_is_refused() {
    let cases: [(&str, fn(&mut Net), &str); 8] = [
        (
            "not listed",
            |net| net.inscribed[0].transferable = false,
            "does not list inscription",
        ),
        (
            "a mint",
            |net| net.inscribed[0].op = "mint",
            "does not list inscription",
        ),
        (
            "unknown",
            |net| net.inscribed.clear(),
            "does not know inscription",
        ),
        (
            "spent",
            |net| net.inscribed[0].spent = true,
            "does not hold inscription",
        ),
        (
            "another's",
            |net| net.inscribed[0].script = format!("5120{}", "07".repeat(32)),
            "does not hold inscription",
        ),
        (
            "unconfirmed",
            |net| net.inscribed[0].height = None,
            "has not confirmed",
        ),
        (
            "beside another",
            |net| {
                net.inscribed[0].ids.push(format!("{}i0", "bb".repeat(32)));
            },
            "holds 2 inscriptions",
        ),
        (
            "beside a rune",
            |net| net.runes = vec![net.inscribed[0].txid.clone()],
            "also holds runes",
        ),
    ];
    for (what, edit, reason) in cases {
        let holder = Holder::at(TAPROOT).await;
        let id = holder.hold_transfer();
        edit(&mut holder.net.lock().unwrap());
        let refused = refusal(holder.send(&id, RECIPIENT).await);
        assert!(refused.contains(reason), "{what}: {refused}");
        assert!(holder.service.list_sends().await.unwrap().is_empty());
    }
    let holder = Holder::at(TAPROOT).await;
    let id = holder.hold_transfer();
    for (recipient, reason) in [
        ("bc1qnotanaddress", "Not an address"),
        (SILENT, "silent payment"),
    ] {
        let refused = refusal(holder.send(&id, recipient).await);
        assert!(refused.contains(reason), "{recipient}: {refused}");
    }
    assert!(holder.send("not an inscription", RECIPIENT).await.is_err());
}

/// Before the signature the indexer is asked again: an inscription that has
/// moved, is no valid transfer any more or is of another amount is not
/// signed for.
#[tokio::test]
async fn a_transfer_is_checked_again_before_it_is_signed() {
    let edits: [fn(&mut Net); 3] = [
        |net| net.inscribed[0].spent = true,
        |net| net.inscribed[0].transferable = false,
        |net| net.inscribed[0].amount = "2.4",
    ];
    for edit in edits {
        let holder = Holder::at(TAPROOT).await;
        let id = holder.hold_transfer();
        let built = holder.send(&id, RECIPIENT).await.unwrap();
        edit(&mut holder.net.lock().unwrap());
        assert!(holder.sign(built).await.is_err());
        assert!(holder.submitted().is_empty());
    }
}

/// No plain send spends an inscription's output, whether the indexer lists
/// it, or has yet to: a send of nearly everything takes the plain coins and
/// one of more is refused.
#[tokio::test]
async fn a_plain_send_leaves_the_inscriptions_coin() {
    let holder = Holder::at(TAPROOT).await;
    let id = holder.hold_transfer();
    holder.net.lock().unwrap().inscribed[0].height = Some(INDEXED + 1);
    let request = |amount: &str| crate::send::SendExecutionRequest {
        contract_address: None,
        token_standard: None,
        token_decimals: None,
        ..token_request(CHAIN, "w", RECIPIENT, amount, ("ordi", 18))
    };
    let built = holder.service.build_send(request("0.00109")).await.unwrap();
    let stored = holder.service.load_send_artifact(built.id).await.unwrap();
    assert!(
        stored
            .account_coins()
            .iter()
            .all(|coin| !id.starts_with(&coin.txid.to_string()))
    );
    assert!(holder.service.build_send(request("0.0011")).await.is_err());
}

/// A wallet restored without the data that held an inscription's reveal
/// finds what its commit paid from the ticker and the amount, however the
/// amount is written, and takes it back whole less the fee to its own
/// address, once.
#[tokio::test]
async fn a_commit_whose_reveal_is_lost_is_taken_back() {
    let holder = Holder::at(TAPROOT).await;
    let (_, (commit, vout, value)) = holder.stopped_between().await;
    let restored = holder.restored().await;
    assert!(restored.states().await.is_empty(), "nothing is known of it");
    let waiting = "No confirmed first transaction of an inscription of";
    let refused = refusal(restored.take_back("6", None).await);
    assert!(refused.contains(waiting), "unconfirmed: {refused}");
    holder.mine(&commit);
    let refused = refusal(restored.take_back("6.1", None).await);
    assert!(
        refused.contains(&format!("{waiting} 6.1 ordi")),
        "{refused}"
    );

    let built = restored.take_back("6.0", None).await.unwrap();
    assert_eq!(built.kind(), TransactionKind::CancelSend);
    assert_eq!(built.recipient, restored.address);
    assert_eq!(
        (built.asset.as_str(), built.symbol.as_str()),
        ("BTC", "BTC")
    );
    let Some(WalletOperation::ReturnBrc20Commit {
        ticker,
        amount,
        address,
    }) = built.operation.clone()
    else {
        panic!("{:?}", built.operation);
    };
    assert_eq!((ticker.as_str(), amount.as_str()), ("ordi", "6"));
    assert!(holder.net.lock().unwrap().elsewhere.contains_key(&address));
    let fee = built.review.network_fee.clone().unwrap();
    assert_eq!(fee.bound, crate::send::stages::FeeBound::Exact);
    let units = |amount: &str| crate::amount::decimal::to_units(amount, 8).unwrap();
    assert_eq!(
        units(&built.amount) + units(&fee.amount),
        u128::from(value),
        "all it paid, less the fee"
    );

    let returned = units(&built.amount);
    let signed = restored.sign(built).await.unwrap();
    let raw = signed.signed_payload.clone().unwrap();
    let sent: bitcoin::Transaction = bitcoin::consensus::encode::deserialize_hex(&raw).unwrap();
    let [input] = sent.input.as_slice() else {
        panic!("one coin is spent");
    };
    assert_eq!(
        (
            input.previous_output.txid.to_string(),
            input.previous_output.vout
        ),
        (commit, vout)
    );
    assert_eq!(input.witness.len(), 1, "by its key, inscribing nothing");
    assert_eq!(sent.output.len(), 1);
    assert_eq!(u128::from(sent.output[0].value.to_sat()), returned);
    assert_eq!(sent.output[0].script_pubkey.as_bytes(), restored.script);
    // Signed for, it is not taken back twice.
    let refused = refusal(restored.take_back("6", None).await);
    assert!(refused.contains(&signed.id), "{refused}");
    holder.submitted();
    let sent = restored.broadcast(&signed.id).await.unwrap();
    assert_eq!(sent.attempts[0].outcome, SubmissionOutcome::Accepted);
    assert_eq!(holder.submitted(), [raw]);
}

/// A payment whose second transaction is still stored is finished by
/// submitting that again, not taken back from under it.
#[tokio::test]
async fn a_commit_whose_reveal_is_stored_is_not_taken_back() {
    let holder = Holder::at(TAPROOT).await;
    let (signed, (commit, ..)) = holder.stopped_between().await;
    holder.mine(&commit);
    let refused = refusal(holder.take_back("6", None).await);
    assert!(
        refused.contains(&signed.id) && refused.contains("Submit it again"),
        "{refused}"
    );
}

/// One whose fee would leave less than the network relays, one spent before
/// it is signed for, and a wallet with no Taproot key are refused.
#[tokio::test]
async fn a_commit_that_cannot_be_taken_back_is_refused() {
    let holder = Holder::at(TAPROOT).await;
    let (_, (commit, ..)) = holder.stopped_between().await;
    holder.mine(&commit);
    let restored = holder.restored().await;
    let refused = refusal(restored.take_back("6", Some("20")).await);
    assert!(refused.contains("too little to pay"), "{refused}");
    let built = restored.take_back("6", None).await.unwrap();
    holder
        .net
        .lock()
        .unwrap()
        .elsewhere
        .values_mut()
        .for_each(Vec::clear);
    assert!(refusal(restored.sign(built).await).contains("was spent"));
    let segwit = Holder::at(SEGWIT).await;
    let refused = refusal(segwit.take_back("6", None).await);
    assert!(refused.contains("Taproot address"), "{refused}");
}

/// Neither step is sped up or replaced: a replacement of the commit would
/// leave the reveal spending nothing.
#[tokio::test]
async fn neither_step_is_replaced() {
    let holder = Holder::at(TAPROOT).await;
    let built = holder.inscribe("6").await.unwrap();
    let inscription = holder.sign(built).await.unwrap();
    holder.broadcast(&inscription.id).await.unwrap();
    let id = holder.hold_transfer();
    let built = holder.send(&id, RECIPIENT).await.unwrap();
    let transfer = holder.sign(built).await.unwrap();
    holder.broadcast(&transfer.id).await.unwrap();
    for sent in [inscription.id, transfer.id] {
        assert!(
            holder
                .service
                .build_send_cancel(sent.clone())
                .await
                .is_err()
        );
        assert!(
            holder
                .service
                .build_bitcoin_replacement(sent, "20".into(), false)
                .await
                .is_err()
        );
    }
}
