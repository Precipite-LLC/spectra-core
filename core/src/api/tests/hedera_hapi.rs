use super::*;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn id(text: &str) -> HederaAccountId {
    HederaAccountId::parse(Chain::Hedera, text).unwrap()
}

#[test]
fn prechecks_accept_pass_on_or_refuse() {
    for (code, expected) in [
        (0, Precheck::Accepted),
        (11, Precheck::Accepted),
        (12, Precheck::Busy),
        (67, Precheck::Busy),
        (69, Precheck::Busy),
        (3, Precheck::Busy),
        (7, Precheck::Refused),
        (9, Precheck::Refused),
        (10, Precheck::Refused),
        (4, Precheck::Refused),
        (5, Precheck::Refused),
        (9999, Precheck::Refused),
    ] {
        assert_eq!(precheck(code).0, expected, "{code}");
    }
}

#[test]
fn a_node_certificate_hashes_to_its_address_book_entry() {
    // Node 0.0.3's certificate as its port 50212 served it on 2026-11-24,
    // and the hash mainnet's address book gave it.
    use base64::Engine as _;
    use sha2::Digest as _;
    let served = include_str!("../../../tests/fixtures/hedera-node-0.0.3.pem");
    let body: String = served
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .unwrap();
    let pem = crate::api::grpc::pem(&der);
    assert_eq!(pem, served);
    assert_eq!(
        hex::encode(sha2::Sha384::digest(pem.as_bytes())),
        "34244d50a8ed4d4cbadf25620d1ab88a32081977d2f8d70ba82ba52b3305a4560824cf6b0106d635ed5c39272fffabe8"
    );
}

/// The SHA-384 of the certificate reviewed for mainnet's node `account`.
fn reviewed(account: &str) -> String {
    let node = crate::catalog::hedera_nodes::hedera_nodes(Chain::Hedera)
        .find(|node| node.account == id(account))
        .unwrap();
    hex::encode(node.cert_hash)
}

/// An address book on a mock mirror node naming `nodes` at loopback ports,
/// each with its reviewed certificate.
async fn book(nodes: &[(&str, u16)]) -> MockServer {
    let nodes: Vec<_> = nodes
        .iter()
        .map(|(account, port)| (*account, *port, reviewed(account)))
        .collect();
    book_with(&nodes).await
}

/// An address book naming `nodes` at loopback ports, with the certificate
/// hash given for each.
async fn book_with(nodes: &[(&str, u16, String)]) -> MockServer {
    let server = MockServer::start().await;
    let listed: Vec<_> = nodes
        .iter()
        .map(|(account, port, hash)| {
            json!({
                "node_account_id": account,
                "node_cert_hash": format!("0x{hash}"),
                "service_endpoints": [
                    {"domain_name": "", "ip_address_v4": "127.0.0.1", "port": 50211},
                    {"domain_name": "", "ip_address_v4": "127.0.0.1", "port": port}
                ]
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/api/v1/network/nodes"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"nodes": listed, "links": {"next": null}})),
        )
        .mount(&server)
        .await;
    server
}

fn client(book: &MockServer) -> HederaHapiClient {
    let url = format!("{}/api/v1/network/nodes", book.uri());
    HederaHapiClient::new(Chain::Hedera, Arc::new(vec![url]))
}

/// A mirror node says where a reviewed node is, never which certificate it
/// holds: one the book gives another is sent nothing, as is an account that
/// was never reviewed. A book that lists none of them leaves them all as
/// reviewed.
#[tokio::test]
async fn an_address_book_adds_no_node_of_its_own() {
    let impostor = test_node::start(|_| 0).await;
    let taker = test_node::start(|_| 0).await;
    let foreign = "00".repeat(48);
    let server = book_with(&[
        ("0.0.3", impostor.port, foreign.clone()),
        ("0.0.5", impostor.port, foreign.clone()),
        ("0.0.4", taker.port, reviewed("0.0.4")),
    ])
    .await;
    let client = client(&server);
    let nodes = client.fetch_nodes().await;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].account, id("0.0.4"));
    assert_eq!(
        nodes[0].tls_endpoints[0],
        ("127.0.0.1".to_string(), taker.port)
    );
    let transactions = [
        (id("0.0.3"), vec![3]),
        (id("0.0.5"), vec![5]),
        (id("0.0.4"), vec![4]),
    ];
    client
        .submit(&transactions, "0.0.1234-1795522566-435000006")
        .await
        .unwrap();
    assert!(impostor.received.lock().unwrap().is_empty());
    assert_eq!(*taker.received.lock().unwrap(), [vec![4u8]]);

    let server = book_with(&[("0.0.3", impostor.port, foreign)]).await;
    let shipped: Vec<_> = crate::catalog::hedera_nodes::hedera_nodes(Chain::Hedera)
        .cloned()
        .collect();
    assert_eq!(self::client(&server).fetch_nodes().await, shipped);
}

#[tokio::test]
async fn a_busy_node_passes_the_transaction_to_the_next() {
    let busy = test_node::start(|_| 12).await;
    let taker = test_node::start(|_| 0).await;
    let server = book(&[("0.0.3", busy.port), ("0.0.4", taker.port)]).await;
    let client = client(&server);
    // 0.0.9 is not in the book; 0.0.3 is busy; 0.0.4 takes it.
    let transactions = [
        (id("0.0.9"), vec![9]),
        (id("0.0.3"), vec![3]),
        (id("0.0.4"), vec![4]),
    ];
    let accepted = client
        .submit(&transactions, "0.0.1234-1795522566-435000006")
        .await
        .unwrap();
    assert_eq!(accepted, "0.0.1234-1795522566-435000006");
    assert_eq!(*busy.received.lock().unwrap(), [vec![3u8]]);
    assert_eq!(*taker.received.lock().unwrap(), [vec![4u8]]);
}

/// A node that was sent the transaction and gave no answer may have taken
/// it, and the network charges for each node's copy that reaches consensus:
/// the next is sent its own only after it can have heard of the first, which
/// it then refuses as a duplicate, free.
#[tokio::test]
async fn a_node_that_gives_no_answer_is_given_time_to_pass_it_on() {
    let taken = Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
    let taking = taken.clone();
    let silent = test_node::start(move |_| {
        *taking.lock().unwrap() = Some(std::time::Instant::now());
        test_node::SILENT
    })
    .await;
    // It hears of what the first took a tenth of a second later.
    let answers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let answered = answers.clone();
    let next = test_node::start(move |_| {
        let heard = taken
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() >= Duration::from_millis(100));
        let code = if heard { 11 } else { 0 };
        answered.lock().unwrap().push(code);
        code
    })
    .await;
    let server = book(&[("0.0.3", silent.port), ("0.0.4", next.port)]).await;
    client(&server)
        .submit(
            &[(id("0.0.3"), vec![3]), (id("0.0.4"), vec![4])],
            "0.0.1234-1795522566-435000006",
        )
        .await
        .unwrap();
    assert_eq!(*silent.received.lock().unwrap(), [vec![3u8]]);
    assert_eq!(*answers.lock().unwrap(), [11]);

    // TRANSACTION_EXPIRED at the next is no refusal of the first's copy.
    let expired = test_node::start(|_| 4).await;
    let server = book(&[("0.0.3", silent.port), ("0.0.4", expired.port)]).await;
    let error = client(&server)
        .submit(
            &[(id("0.0.3"), vec![3]), (id("0.0.4"), vec![4])],
            "0.0.1234-1795522566-435000006",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ApiError::Transport(message)
            if message.contains("TRANSACTION_EXPIRED") && message.contains("0.0.3 did not answer")),
        "{error}"
    );
}

#[tokio::test]
async fn a_refusal_ends_the_submission() {
    let refuser = test_node::start(|_| 10).await;
    let spare = test_node::start(|_| 0).await;
    let server = book(&[("0.0.3", refuser.port), ("0.0.4", spare.port)]).await;
    let client = client(&server);
    let error = client
        .submit(
            &[(id("0.0.3"), vec![3]), (id("0.0.4"), vec![4])],
            "0.0.1234-1795522566-435000006",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ApiError::Rejected(message) if message.contains("INSUFFICIENT_PAYER_BALANCE")),
        "{error}"
    );
    assert!(spare.received.lock().unwrap().is_empty());
    // A book that names none of the nodes takes nothing.
    let error = client
        .submit(&[(id("0.0.9"), vec![9])], "0.0.1234-1795522566-435000006")
        .await
        .unwrap_err();
    assert!(matches!(error, ApiError::Transport(_)), "{error}");
}

/// A loopback host an address book names is dialled over pinned TLS as any
/// other: what listens there is sent a handshake, never the transaction.
#[tokio::test]
async fn a_loopback_node_of_an_address_book_is_not_dialled_in_the_clear() {
    use tokio::io::AsyncReadExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let first = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut first = [0u8; 3];
        stream.read_exact(&mut first).await.unwrap();
        first
    });
    let server = book(&[("0.0.3", port)]).await;
    let client = client(&server);
    let error = client
        .submit(&[(id("0.0.3"), vec![3])], "0.0.1234-1795522566-435000006")
        .await
        .unwrap_err();
    assert!(matches!(error, ApiError::Transport(_)), "{error}");
    // A TLS handshake record; HTTP/2 in the clear opens with "PRI".
    assert_eq!(first.await.unwrap()[..2], [0x16, 0x03]);
}
