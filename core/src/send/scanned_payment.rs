//! Payment codes both ways: what a scanned one asks for — whom to pay, and
//! the amount and memo it names — and the one a receiving wallet shows to
//! ask for an amount, written so this reader reads it back unchanged.
//!
//! A QR code is rarely a bare address. Wallets encode BIP-21 and its
//! descendants (`bitcoin:bc1q…?amount=0.1`), EIP-681's `ethereum:0x…@1`,
//! Solana Pay, SEP-7's `web+stellar:pay?destination=…`,
//! `ton://transfer/EQ…`, and a scanner that keeps only the address makes the
//! payer retype the amount and, worse, an exchange's deposit tag.
//!
//! A code is a bare address of the network, or a URI in a scheme that names
//! the network, read by that scheme's own standard: where the address is,
//! what unit the amount counts, which parameters the payment cannot do
//! without. Everything else is refused, a web link that happens to contain an
//! address included. What the code names is held to the network and the asset
//! being sent: a token's code is not a payment in the network's coin, and a
//! code pinned to another network is not a payment on this one.

use crate::error::SpectraBridgeError;
use crate::registry::{Chain, PaymentMemoKind, PaymentUriFormat};
use crate::send::error::SendError;
use crate::send::flow::{is_valid_send_address, normalize_address};
use crate::send::payment_memo::PaymentMemo;
use crate::validation::address::validate_address;

/// A scanned code read for the composer.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ScannedPayment {
    /// The recipient, in the form the store and the signer keep.
    pub address: String,
    /// The amount the code asks for, a decimal in whole units of the asset
    /// being sent. Absent when the code names none, names it in a coin other
    /// than the one selected, or in the smallest units of a token whose
    /// decimals are unknown.
    pub amount: Option<String>,
    /// The destination tag or memo the code asks for, where the network
    /// takes one; a ZIP-321 code's text memo to a shielded recipient.
    pub memo: Option<PaymentMemo>,
    /// Whether the payer may not change `memo`: ARC-26's `xnote`, a Solana
    /// Pay code's `memo`.
    pub memo_locked: bool,
    /// When the code stops being valid, in Unix seconds, for the send that
    /// pays it to carry ([`crate::send::SendExecutionRequest::expires_at`]):
    /// a TON code's `exp`, a Bitcoin Cash code's `e`.
    pub expires_at: Option<u64>,
    /// The payments a ZIP-321 code asks for after the first, in the same
    /// transaction and in its order, each with its amount and text memo.
    /// Empty for every other code.
    pub further_payments: Vec<crate::send::SendPayment>,
    /// The keys a Solana Pay code asks the payment to name, for the payee to
    /// find it by, in the code's order: for the send that pays it to carry
    /// ([`crate::send::SendExecutionRequest::references`]). Empty for every
    /// other code.
    pub references: Vec<String>,
}

/// What a payment code past its expiry says, wherever the send that pays it
/// has got to.
const EXPIRED: &str = "The scanned code has expired. Ask for a new one.";

/// Refused from the second a payment code stops being valid.
pub(crate) fn refuse_expired(expires_at: Option<u64>, now: u64) -> Result<(), SendError> {
    if expires_at.is_some_and(|expires_at| expires_at <= now) {
        return Err(SendError::invalid(EXPIRED));
    }
    Ok(())
}

/// Read `payload` as a payment on `chain` of the asset `token_contract`
/// names (the network's coin when `None`), whose smallest unit is
/// `token_decimals` places down: a code that counts in those leaves the
/// amount to the payer where they are unknown.
///
/// The chain is required and there is no fallback: there is no address
/// without a chain to judge it against, and the camera's string never reaches
/// the send field unchecked.
pub(crate) fn read_scanned_payment(
    chain: Chain,
    token_contract: Option<String>,
    token_decimals: Option<u32>,
    payload: &str,
) -> Result<ScannedPayment, SpectraBridgeError> {
    let code = PaymentCode::parse(payload);
    if let Some(scanned) = zip321(chain, &code)? {
        return Ok(scanned);
    }
    let dialect = code.dialect(chain)?;
    // A parameter that does not decode may be the tag or memo the payee
    // credits the payment by; paying without it is not what the code asks.
    // So may what follows a `#` left unescaped in one, except the list of
    // ARCs an `algorand:` code follows (ARC-90).
    let fragment = match dialect {
        Dialect::Algorand => !lists_arcs(&code.fragment),
        _ => !code.fragment.is_empty(),
    };
    if code.unreadable || fragment {
        return Err(unreadable_parameter());
    }
    let selected = crate::catalog::tokens::normalize_token_identifier(token_contract, chain);
    let address = code.recipient(chain, dialect, selected.is_none())?;
    let request = code.asked(chain, dialect, token_decimals, unix_now())?;
    let amount = match (&request.token, &selected) {
        (Some(asked), Some(selected))
            if crate::catalog::tokens::normalize_token_identifier(Some(asked.clone()), chain)
                .as_ref()
                == Some(selected) =>
        {
            request.amount
        }
        (Some(_), _) => return Err(another_asset()),
        // The amount is in the network's coin; it says nothing of a token.
        (None, Some(_)) => None,
        (None, None) => request.amount,
    };
    Ok(ScannedPayment {
        address,
        amount,
        memo: memo(chain, &code)?,
        memo_locked: match chain.mainnet_counterpart() {
            Chain::Algorand => code.has(&["xnote"]),
            Chain::Solana => code.has(&["memo"]),
            _ => false,
        },
        expires_at: request.expires_at,
        further_payments: Vec::new(),
        references: references(chain, &code)?,
    })
}

/// The address alone in a scanned code, for a field that takes an address
/// rather than a payment — a contact, an NFT's or a pool's recipient. The
/// code's amount, memo, asset and expiry are not this field's to apply, so
/// they are neither read nor refused; its scheme and network still must be
/// `chain`'s.
#[uniffi::export]
pub fn read_scanned_address(chain: Chain, payload: String) -> Result<String, SpectraBridgeError> {
    let code = PaymentCode::parse(&payload);
    if let Some(scanned) = zip321(chain, &code)? {
        return Ok(scanned.address);
    }
    // What the field is for may not pay a silent payment address: a rune, an
    // NFT and a multisig wallet's send do not.
    code.recipient(chain, code.dialect(chain)?, false)
}

/// A ZIP-321 code read as librustzcash reads it, every payment on `chain`'s
/// network: `None` where `chain` does not speak ZIP-321 or the code is not in
/// its scheme. A memo that is not text, and a further payment without an
/// amount, are refused rather than dropped.
fn zip321(chain: Chain, code: &PaymentCode) -> Result<Option<ScannedPayment>, SpectraBridgeError> {
    if chain.payment_uri_format() != Some(PaymentUriFormat::Zip321) {
        return Ok(None);
    }
    match code.scheme.as_deref() {
        Some("zcash") => {}
        // ZIP-321's parameters belong to its scheme: an address followed by
        // a `memo` or an `address.1` asks for more than the address.
        None if !code.params.is_empty() || code.unreadable => {
            return Err(unreadable_code(chain));
        }
        _ => return Ok(None),
    }
    // The scheme is case-insensitive; the parser reads it in lower case.
    let uri = format!("zcash:{}", &code.whole["zcash:".len()..]);
    let request = zip321::TransactionRequest::from_uri(&uri).map_err(|_| {
        SpectraBridgeError::invalid(
            "The scanned code is not a ZIP-321 payment request Spectra can read.",
        )
    })?;
    let mut payments = request.payments().values().map(|payment| {
        let address = normalize_address(chain, &payment.recipient_address().encode());
        if !is_valid(chain, &address) {
            return Err(SpectraBridgeError::refused(
                "The scanned code asks for a payment on another network than %@.",
                [chain.chain_display_name()],
            ));
        }
        let amount = payment
            .amount()
            .map(u64::from)
            .filter(|zatoshis| *zatoshis > 0)
            .map(|zatoshis| {
                crate::amount::decimal::from_units(
                    u128::from(zatoshis),
                    chain.native_decimals().into(),
                )
            });
        let memo = match payment
            .memo()
            .map(|bytes| zcash_protocol::memo::Memo::try_from(bytes.clone()))
        {
            None | Some(Ok(zcash_protocol::memo::Memo::Empty)) => None,
            Some(Ok(zcash_protocol::memo::Memo::Text(text))) => {
                Some(text.to_string()).filter(|text| !text.is_empty())
            }
            Some(_) => {
                return Err(SpectraBridgeError::invalid(
                    "The scanned code asks for a memo that is not text, which Spectra cannot send.",
                ));
            }
        };
        Ok((address, amount, memo))
    });
    let (address, amount, memo) = payments
        .next()
        .transpose()?
        .ok_or_else(|| no_address(chain))?;
    let further_payments = payments
        .map(|payment| {
            let (address, amount, memo) = payment?;
            let amount = amount.ok_or_else(|| {
                SpectraBridgeError::invalid(
                    "The scanned code asks for several payments, one of them without an amount.",
                )
            })?;
            Ok(crate::send::SendPayment {
                address,
                amount,
                memo,
            })
        })
        .collect::<Result<Vec<_>, SpectraBridgeError>>()?;
    Ok(Some(ScannedPayment {
        address,
        amount,
        memo: memo.map(|value| PaymentMemo {
            kind: PaymentMemoKind::MemoText,
            value,
        }),
        memo_locked: false,
        expires_at: None,
        further_payments,
        references: Vec::new(),
    }))
}

/// Whether a receiving wallet on `chain` can ask for an amount in a code
/// other wallets read: the networks with a payment URI format.
#[uniffi::export]
pub fn payment_requests_supported(chain: Chain) -> bool {
    chain.payment_uri_format().is_some()
}

/// The payment code asking for `amount` of `chain`'s coin, and `memo`, at
/// `address`: what the receive page encodes in its QR code and shares.
///
/// The address must be `chain`'s and the amount a positive decimal within
/// the coin's precision; a memo must be one the network's payments carry. A
/// network with no format wallets read is refused rather than given one
/// only Spectra reads.
///
/// The address is the caller's word, so a front end does not call this: it
/// asks for a wallet's code, `WalletService::wallet_payment_request`.
pub(crate) fn payment_request_uri(
    chain: Chain,
    address: String,
    amount: Option<String>,
    memo: Option<PaymentMemo>,
) -> Result<String, SpectraBridgeError> {
    let format = chain.payment_uri_format().ok_or_else(|| {
        SpectraBridgeError::refused(
            "%@ has no payment request format other wallets read. Share the address and the amount instead.",
            [chain.chain_display_name()],
        )
    })?;
    let address = normalize_address(chain, &address);
    if !is_valid(chain, &address) {
        return Err(SpectraBridgeError::refused(
            "That is not a %@ address.",
            [chain.chain_display_name()],
        ));
    }
    let decimals = u32::from(chain.native_decimals());
    let units = match amount
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        None => None,
        Some(text) => Some(
            crate::amount::input::parse_raw_amount(text, decimals)
                .ok()
                .filter(|units| *units > 0)
                .ok_or_else(|| {
                    SpectraBridgeError::refused(
                        "Enter an amount of %@ above zero, to its precision.",
                        [chain.coin_symbol()],
                    )
                })?,
        ),
    };
    let whole = units.map(|units| crate::amount::decimal::from_units(units, decimals));
    if format == PaymentUriFormat::Zip321 {
        return zip321_request(chain, &address, units, memo);
    }
    let memo = memo.map(|memo| memo.validated(chain)).transpose()?;
    let mut params: Vec<(&str, String)> = Vec::new();
    let head = match format {
        PaymentUriFormat::Bip21(scheme) => {
            params.extend(whole.map(|whole| ("amount", whole)));
            // A CashAddr address carries its network's prefix already,
            // `bchtest:` on the test network, and is not prefixed twice.
            if address.contains(':') {
                address.clone()
            } else {
                format!("{scheme}:{address}")
            }
        }
        PaymentUriFormat::Eip681 => {
            params.extend(units.map(|units| ("value", units.to_string())));
            let id = chain.evm_chain_id().map_err(SpectraBridgeError::failure)?;
            format!("ethereum:{address}@{id}")
        }
        PaymentUriFormat::SolanaPay => {
            params.extend(whole.map(|whole| ("amount", whole)));
            format!("solana:{address}")
        }
        PaymentUriFormat::Xrpl => {
            params.extend(whole.map(|whole| ("amount", whole)));
            format!("ripple:{address}")
        }
        PaymentUriFormat::Sep7 => {
            params.push(("destination", address.clone()));
            // SEP-7: a code that names no network is for the public one.
            if chain.is_testnet() {
                let passphrase = chain
                    .stellar_network_passphrase()
                    .map_err(SpectraBridgeError::failure)?;
                params.push(("network_passphrase", passphrase.to_string()));
            }
            params.extend(whole.map(|whole| ("amount", whole)));
            "web+stellar:pay".to_string()
        }
        PaymentUriFormat::MoneroUri => {
            params.extend(whole.map(|whole| ("tx_amount", whole)));
            format!("monero:{address}")
        }
        PaymentUriFormat::TonTransfer => {
            params.extend(units.map(|units| ("amount", units.to_string())));
            format!("ton://transfer/{address}")
        }
        PaymentUriFormat::Zip321 => unreachable!("written by zip321_request"),
    };
    match (&memo, format) {
        (None, _) => {}
        (Some(memo), PaymentUriFormat::Xrpl) => params.push(("dt", memo.value.clone())),
        (Some(memo), PaymentUriFormat::TonTransfer) => params.push(("text", memo.value.clone())),
        (Some(memo), PaymentUriFormat::SolanaPay) => params.push(("memo", memo.value.clone())),
        (Some(memo), PaymentUriFormat::Sep7) => {
            params.push(("memo", memo.value.clone()));
            params.push((
                "memo_type",
                match memo.kind {
                    PaymentMemoKind::MemoId => "MEMO_ID",
                    _ => "MEMO_TEXT",
                }
                .to_string(),
            ));
        }
        (Some(_), _) => {
            return Err(SpectraBridgeError::refused(
                "A %@ payment request carries no memo.",
                [chain.chain_display_name()],
            ));
        }
    }
    if params.is_empty() {
        return Ok(head);
    }
    let query = params
        .iter()
        .map(|(key, value)| format!("{key}={}", percent_encoded(value)))
        .collect::<Vec<_>>()
        .join("&");
    Ok(format!("{head}?{query}"))
}

/// A ZIP-321 request for one payment, written by librustzcash: a text memo
/// only to a shielded recipient, in base64url.
fn zip321_request(
    chain: Chain,
    address: &str,
    units: Option<u128>,
    memo: Option<PaymentMemo>,
) -> Result<String, SpectraBridgeError> {
    let recipient = zcash_address::ZcashAddress::try_from_encoded(address).map_err(|_| {
        SpectraBridgeError::refused("That is not a %@ address.", [chain.chain_display_name()])
    })?;
    let amount = units
        .map(|units| {
            u64::try_from(units)
                .ok()
                .and_then(|units| zcash_protocol::value::Zatoshis::from_u64(units).ok())
                .ok_or_else(|| {
                    SpectraBridgeError::refused(
                        "Enter an amount of %@ above zero, to its precision.",
                        [chain.coin_symbol()],
                    )
                })
        })
        .transpose()?;
    let memo = match memo {
        None => None,
        Some(PaymentMemo {
            kind: PaymentMemoKind::MemoText,
            value,
        }) if !value.is_empty() => Some(
            zcash_protocol::memo::MemoBytes::from_bytes(value.as_bytes())
                .map_err(|_| SpectraBridgeError::invalid("A memo is at most 512 bytes."))?,
        ),
        Some(_) => {
            return Err(SpectraBridgeError::refused(
                "A %@ payment request carries no memo.",
                [chain.chain_display_name()],
            ));
        }
    };
    let payment = zip321::Payment::new(recipient, amount, memo, None, None, Vec::new())
        .map_err(|_| SpectraBridgeError::invalid("A memo reaches only a shielded recipient."))?;
    zip321::TransactionRequest::new(vec![payment])
        .map(|request| request.to_uri())
        .map_err(|error| SpectraBridgeError::failure(error.to_string()))
}

/// A query value with everything but the unreserved characters escaped.
fn percent_encoded(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn is_valid(chain: Chain, address: &str) -> bool {
    validate_address(chain, address).is_valid
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn unreadable_parameter() -> SpectraBridgeError {
    SpectraBridgeError::invalid("The scanned code has a parameter Spectra cannot read.")
}

fn unreadable_code(chain: Chain) -> SpectraBridgeError {
    SpectraBridgeError::refused(
        "The scanned code is not a %@ payment Spectra can read.",
        [chain.chain_display_name()],
    )
}

fn unreadable_amount() -> SpectraBridgeError {
    SpectraBridgeError::invalid("The scanned code's amount is not a number Spectra can read.")
}

fn another_network(chain: Chain) -> SpectraBridgeError {
    SpectraBridgeError::refused(
        "The scanned code asks for a payment on another network than %@.",
        [chain.chain_display_name()],
    )
}

fn no_address(chain: Chain) -> SpectraBridgeError {
    SpectraBridgeError::refused(
        "The scanned code holds no %@ address.",
        [chain.chain_display_name()],
    )
}

fn another_asset() -> SpectraBridgeError {
    SpectraBridgeError::invalid(
        "The scanned code asks to be paid in another asset than the one selected.",
    )
}

/// A payload split into its parts, without yet judging any of them.
struct PaymentCode {
    /// The payload, trimmed.
    whole: String,
    /// Everything before the query: a bare address, or a URI's scheme and
    /// path.
    head: String,
    /// Lowercased, when the payload has one.
    scheme: Option<String>,
    /// What follows the scheme, up to the query: an address, or EIP-681's
    /// `address@chain/function`, or SEP-7's operation.
    target: String,
    /// The query's parameters, percent-decoded, in order, their keys in
    /// lower case. BIP-321's keys are read in any case, an all-uppercase QR
    /// code being the denser one, and no other standard here defines two keys
    /// that differ by case alone: a `DT` or an `XNOTE` is not passed over.
    params: Vec<(String, String)>,
    /// A parameter's name or value is not valid percent-encoding, so what
    /// it asked for is unknown.
    unreadable: bool,
    /// What follows the first `#`, empty where nothing does.
    fragment: String,
}

/// The rules a code is read by: the standard of its scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// An address with no scheme. No standard gives the unit of an amount
    /// after one, except on the XRP Ledger (XLS-2: `r…?amount=…&dt=…`, in
    /// XRP).
    Bare,
    /// BIP-321, BIP-21 before it, and the networks that follow them.
    Bip21,
    Eip681,
    SolanaPay,
    Xrpl,
    Sep7,
    Monero,
    Ton,
    /// ARC-26, and ARC-90 which replaced it.
    Algorand,
    /// CIP-13: BIP-21's grammar, the amount in ada.
    Cardano,
    /// A network without a payment URI standard, its own name for a scheme:
    /// the address alone, with the memo where its payments carry one.
    Named,
}

impl Dialect {
    /// The standard `chain`'s own scheme is read by.
    fn of(chain: Chain) -> Self {
        match chain.payment_uri_format() {
            Some(PaymentUriFormat::Bip21(_)) => Self::Bip21,
            Some(PaymentUriFormat::Eip681) => Self::Eip681,
            Some(PaymentUriFormat::SolanaPay) => Self::SolanaPay,
            Some(PaymentUriFormat::Xrpl) => Self::Xrpl,
            Some(PaymentUriFormat::Sep7) => Self::Sep7,
            Some(PaymentUriFormat::MoneroUri) => Self::Monero,
            Some(PaymentUriFormat::TonTransfer) => Self::Ton,
            // `zip321` has read a Zcash code before this is asked.
            Some(PaymentUriFormat::Zip321) => Self::Named,
            None => match chain.mainnet_counterpart() {
                Chain::Algorand => Self::Algorand,
                Chain::Cardano => Self::Cardano,
                _ => Self::Named,
            },
        }
    }
}

/// Whether a code in `scheme` is a payment on `chain`: the scheme its
/// standard defines or, on a network without one, the network's own id or
/// address prefix.
fn speaks(chain: Chain, scheme: &str) -> bool {
    match chain.payment_uri_format() {
        Some(PaymentUriFormat::Bip21(own)) => scheme == own,
        Some(PaymentUriFormat::Zip321) => scheme == "zcash",
        Some(PaymentUriFormat::Eip681) => scheme == "ethereum",
        Some(PaymentUriFormat::SolanaPay) => scheme == "solana",
        Some(PaymentUriFormat::Xrpl) => scheme == "ripple",
        Some(PaymentUriFormat::Sep7) => scheme == "web+stellar",
        Some(PaymentUriFormat::MoneroUri) => scheme == "monero",
        Some(PaymentUriFormat::TonTransfer) => scheme == "ton",
        None => {
            let mainnet = chain.mainnet_counterpart();
            scheme == mainnet.str_id()
                || (mainnet == Chain::Cardano && scheme == "web+cardano")
                || chain.cosmos().is_some_and(|network| scheme == network.hrp)
        }
    }
}

/// What a code asks to be paid.
#[derive(Default)]
struct Asked {
    /// The token the code asks to be paid in, as the code spells it.
    token: Option<String>,
    /// The amount, already a whole-unit decimal.
    amount: Option<String>,
    /// When the code stops being valid, in Unix seconds.
    expires_at: Option<u64>,
}

/// The addresses a `bitcoin:` code's query offers to be paid at, the first
/// of each kind this network pays.
#[derive(Default)]
struct OfferedAddresses {
    /// A silent payment address, under `sp` or, on a test network, `tsp`.
    silent: Option<String>,
    /// A segwit address, under `bc` or `tb`.
    segwit: Option<String>,
}

/// An EIP-681 target: `[pay-]<address>[@<chain id>][/<function>]`.
struct Eip681Target<'a> {
    address: &'a str,
    chain_id: Option<u64>,
    /// Whether the code calls the token at `address` to `transfer`.
    transfer: bool,
}

impl PaymentCode {
    fn parse(payload: &str) -> Self {
        let whole = payload.trim().to_string();
        let (uri, fragment) = whole.split_once('#').unwrap_or((&whole, ""));
        let (head, query) = uri.split_once('?').unwrap_or((uri, ""));
        let (scheme, target) = match head.split_once(':') {
            // `scheme:` is letters, digits, `+`, `-` and `.`; anything else
            // before a colon is not a scheme (a TON raw address `0:abc…`).
            Some((scheme, rest))
                if scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                    && scheme
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) =>
            {
                (
                    Some(scheme.to_ascii_lowercase()),
                    rest.trim_start_matches('/'),
                )
            }
            _ => (None, head),
        };
        // A parameter may be its name alone: BIP-21's `req-` ones too.
        let decoded: Vec<Option<(String, String)>> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
            .map(|(key, value)| {
                Some((
                    percent_decoded(key)?.to_ascii_lowercase(),
                    percent_decoded(value)?,
                ))
            })
            .collect();
        let unreadable = decoded.iter().any(Option::is_none);
        let params = decoded.into_iter().flatten().collect();
        let (head, target) = (head.to_string(), target.to_string());
        let fragment = fragment.to_string();
        Self {
            whole,
            head,
            scheme,
            target,
            params,
            unreadable,
            fragment,
        }
    }

    /// The value of the one parameter any of `names` spells, as written;
    /// absent when it is empty. Two of them are refused: a code that names two
    /// amounts, recipients or tags does not say which it asks for.
    fn param_verbatim(&self, names: &[&str]) -> Result<Option<&str>, SpectraBridgeError> {
        let mut found = self
            .params
            .iter()
            .filter(|(key, _)| names.contains(&key.as_str()));
        let first = found.next();
        if let Some((key, _)) = found.next() {
            return Err(SpectraBridgeError::refused(
                "The scanned code names %@ more than once.",
                [key],
            ));
        }
        Ok(first
            .map(|(_, value)| value.as_str())
            .filter(|value| !value.trim().is_empty()))
    }

    /// [`Self::param_verbatim`] without the spaces around it.
    fn param(&self, names: &[&str]) -> Result<Option<&str>, SpectraBridgeError> {
        Ok(self.param_verbatim(names)?.map(str::trim))
    }

    /// The text of a memo parameter, exactly as the code writes it. A `+` is
    /// itself in percent-encoding (RFC 3986) and a space in a form's: a memo
    /// with one left unescaped is refused rather than sent as the wrong text.
    fn memo_text(&self, name: &str) -> Result<Option<&str>, SpectraBridgeError> {
        let text = self.param_verbatim(&[name])?;
        let raw_plus = self
            .query_values(name)
            .any(|raw| raw.contains('+') && text.is_some());
        if raw_plus {
            return Err(unreadable_parameter());
        }
        Ok(text)
    }

    /// The values of `name` before they are percent-decoded.
    fn query_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        let uri = self.whole.split('#').next().unwrap_or_default();
        let query = uri.split_once('?').map_or("", |(_, query)| query);
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .filter(move |(key, _)| {
                percent_decoded(key).is_some_and(|key| key.eq_ignore_ascii_case(name))
            })
            .map(|(_, value)| value)
    }

    /// The standard the code is read by on `chain`. A code in another
    /// network's scheme asks for that network's coin, even where its address
    /// is spelled as this network's: `bitcoin:` scanned for Fractal Bitcoin,
    /// `ethereum:` for VeChainThor. Any other scheme is no payment.
    fn dialect(&self, chain: Chain) -> Result<Dialect, SpectraBridgeError> {
        // BIP-21: a code with a `req-` parameter the wallet does not
        // implement is invalid as a whole. Spectra implements none of them,
        // and no standard here gives such a name another meaning.
        if self.params.iter().any(|(key, _)| key.starts_with("req-")) {
            return Err(unreadable_parameter());
        }
        let Some(scheme) = self.scheme.as_deref() else {
            return Ok(Dialect::Bare);
        };
        if speaks(chain, scheme) || self.head_address(chain).is_some() {
            return Ok(Dialect::of(chain));
        }
        if Chain::all().any(|network| speaks(network, scheme)) {
            return Err(another_network(chain));
        }
        Err(unreadable_code(chain))
    }

    /// Everything before the query, where that is an address on `chain`: a
    /// bare one, or a CashAddr or Kaspa address behind its own prefix.
    fn head_address(&self, chain: Chain) -> Option<String> {
        let address = normalize_address(chain, &self.head);
        is_valid(chain, &address).then_some(address)
    }

    /// Whom the code pays, in the form the store keeps, once the network the
    /// code names, if it names one, is `chain`. A code that offers a silent
    /// payment address beside others is paid there when `silent`, and there
    /// last when not.
    fn recipient(
        &self,
        chain: Chain,
        dialect: Dialect,
        silent: bool,
    ) -> Result<String, SpectraBridgeError> {
        let written = match dialect {
            Dialect::Bip21 if chain.silent_payment_hrp().is_some() => {
                return self.bitcoin_recipient(chain, silent);
            }
            Dialect::Bare => Some(self.head.as_str()),
            Dialect::Eip681 => {
                let target = self.eip681_target()?;
                if target
                    .chain_id
                    .is_some_and(|id| chain.evm_chain_id().ok() != Some(id))
                {
                    return Err(another_network(chain));
                }
                // A token `transfer` is addressed to the token's contract
                // and pays its `address` parameter: the contract as the
                // recipient would send the funds to the token itself.
                if target.transfer {
                    self.addressing_param("address")?
                } else {
                    Some(target.address)
                }
            }
            Dialect::Sep7 => {
                // `pay` alone asks for a payment. `tx` is a transaction to
                // sign, and further operations are SEP-7's to define.
                if self.target != "pay" {
                    return Err(unreadable_code(chain));
                }
                // Absent, the public network. A passphrase holds no `+`, so
                // one there is a form's space.
                let named = self.addressing_param("network_passphrase")?;
                let named = named.map(|passphrase| passphrase.replace('+', " "));
                let named = match &named {
                    Some(passphrase) => passphrase,
                    None => Chain::Stellar
                        .stellar_network_passphrase()
                        .map_err(SpectraBridgeError::failure)?,
                };
                if chain.stellar_network_passphrase().ok() != Some(named) {
                    return Err(another_network(chain));
                }
                self.addressing_param("destination")?
            }
            Dialect::Ton => match self.target.strip_prefix("transfer/") {
                Some(address) => Some(address),
                None => return Err(unreadable_code(chain)),
            },
            Dialect::Algorand => Some(self.algorand_address(chain)?),
            _ => match self.head_address(chain) {
                Some(address) => return Ok(address),
                // CashAddr: an address is not prefixed twice.
                None if self.target.contains(':') => return Err(unreadable_code(chain)),
                None => Some(self.target.as_str()),
            },
        };
        written
            .map(|written| normalize_address(chain, written))
            .filter(|address| is_valid_send_address(chain, address.clone()))
            .ok_or_else(|| no_address(chain))
    }

    /// Whom a `bitcoin:` code pays on Bitcoin or its test networks. BIP-321
    /// puts an address in the body, or nothing where the query offers one:
    /// the body is the fallback for a wallet that reads no other, so what
    /// the query offers comes first. A body that is no address of `chain`
    /// refuses the code whatever the query offers.
    fn bitcoin_recipient(&self, chain: Chain, silent: bool) -> Result<String, SpectraBridgeError> {
        let body = match self.target.as_str() {
            "" => None,
            written => Some(
                Some(normalize_address(chain, written))
                    .filter(|address| is_valid(chain, address))
                    .ok_or_else(|| no_address(chain))?,
            ),
        };
        // An address field reads a code whose query does not decode; what
        // that query offered is unknown.
        if self.unreadable {
            return body.ok_or_else(unreadable_parameter);
        }
        let offered = self.offered_addresses(chain)?;
        let order = if silent {
            [offered.silent, offered.segwit, body]
        } else {
            [offered.segwit, body, offered.silent]
        };
        order
            .into_iter()
            .flatten()
            .next()
            .ok_or_else(|| no_address(chain))
    }

    /// The addresses BIP-321's `bc`, `tb` and `sp` parameters offer, each
    /// under its own human-readable part. Several of one are allowed, for the
    /// versions a payer may know: one this network does not pay is passed
    /// over. Another network's parameter makes the code another network's.
    fn offered_addresses(&self, chain: Chain) -> Result<OfferedAddresses, SpectraBridgeError> {
        let prefixes = |network: Chain| {
            network
                .silent_payment_hrp()
                .zip(network.fixed_utxo_segwit_hrp())
        };
        let mut offered = OfferedAddresses::default();
        let Some((silent, segwit)) = prefixes(chain) else {
            return Ok(offered);
        };
        for (key, value) in &self.params {
            if key != silent && key != segwit {
                let elsewhere = Chain::all()
                    .filter_map(prefixes)
                    .any(|(silent, segwit)| key == silent || key == segwit);
                if elsewhere {
                    return Err(another_network(chain));
                }
                continue;
            }
            let address = normalize_address(chain, value);
            let named = address
                .split_once('1')
                .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case(key));
            if !named {
                return Err(unreadable_parameter());
            }
            let slot = if key == silent {
                &mut offered.silent
            } else {
                &mut offered.segwit
            };
            if slot.is_none() && is_valid_send_address(chain, address.clone()) {
                *slot = Some(address);
            }
        }
        Ok(offered)
    }

    /// A parameter that says whom the code pays or on which network. One that
    /// does not decode may be it, so nothing is read from the code then.
    fn addressing_param(&self, name: &str) -> Result<Option<&str>, SpectraBridgeError> {
        if self.unreadable {
            return Err(unreadable_parameter());
        }
        self.param(&[name])
    }

    fn eip681_target(&self) -> Result<Eip681Target<'_>, SpectraBridgeError> {
        let target = self.target.strip_prefix("pay-").unwrap_or(&self.target);
        let (contract_and_chain, function) = match target.split_once('/') {
            Some((head, function)) => (head, function.trim_end_matches('/')),
            None => (target, ""),
        };
        let (address, chain_id) = match contract_and_chain.split_once('@') {
            Some((address, id)) => {
                let id = Some(id)
                    .filter(|id| id.bytes().all(|byte| byte.is_ascii_digit()))
                    .and_then(|id| id.parse::<u64>().ok())
                    .ok_or_else(|| {
                        SpectraBridgeError::invalid(
                            "The scanned code names a network Spectra cannot read.",
                        )
                    })?;
                (address, Some(id))
            }
            None => (contract_and_chain, None),
        };
        let transfer = match function {
            "" => false,
            "transfer" => true,
            _ => {
                return Err(SpectraBridgeError::invalid(
                    "The scanned code asks for a contract call, not a payment.",
                ));
            }
        };
        Ok(Eip681Target {
            address,
            chain_id,
            transfer,
        })
    }

    /// The address of an `algorand:` code whose network is `chain`. ARC-90
    /// names the network before the address, `gh:` with its genesis hash or
    /// `net:` with an alias, and MainNet by naming none; ARC-26's extensions
    /// named it in the query. A key registration or an application call is no
    /// payment.
    fn algorand_address(&self, chain: Chain) -> Result<&str, SpectraBridgeError> {
        if self.addressing_param("type")?.is_some() {
            return Err(unreadable_code(chain));
        }
        let network = chain
            .algorand_network()
            .map_err(SpectraBridgeError::failure)?;
        let hash = |text: &str| {
            use base64::Engine;
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(text.trim_end_matches('='))
                .is_ok_and(|hash| hash == network.genesis_hash)
        };
        let alias = |text: &str| text == "testnet" && chain == Chain::AlgorandTestnet;
        let (authority, address) = match self.target.split_once('/') {
            Some((authority, address)) => (Some(authority), address),
            None => (None, self.target.as_str()),
        };
        let mut named = Vec::new();
        if let Some(authority) = authority {
            named.push(match authority.split_once(':') {
                Some(("gh", text)) => hash(text),
                Some(("net", text)) => alias(text),
                // `app/<id>` and `asset/<id>` are queries.
                _ => return Err(unreadable_code(chain)),
            });
        }
        named.extend(self.addressing_param("gh")?.map(hash));
        named.extend(self.addressing_param("net")?.map(alias));
        if named.is_empty() {
            named.push(chain == Chain::Algorand);
        }
        if named.contains(&false) {
            return Err(another_network(chain));
        }
        Ok(address)
    }

    /// The asset and amount the code asks for, each scheme's amount in the
    /// unit its standard gives. An amount no standard gives a unit for is not
    /// read, and the payer enters it; so is one in the smallest units of a
    /// token, `token_decimals` places down, where those are unknown. A code
    /// asking for what a payment here cannot carry is refused.
    fn asked(
        &self,
        chain: Chain,
        dialect: Dialect,
        token_decimals: Option<u32>,
        now: u64,
    ) -> Result<Asked, SpectraBridgeError> {
        let coin = |amount| Asked {
            amount,
            ..Asked::default()
        };
        let coin_decimals = Some(u32::from(chain.native_decimals()));
        Ok(match dialect {
            Dialect::Bare => {
                let asked = self.asked(chain, Dialect::of(chain), token_decimals, now)?;
                Asked {
                    amount: asked.amount.filter(|_| Dialect::of(chain) == Dialect::Xrpl),
                    ..asked
                }
            }
            Dialect::Named => Asked::default(),
            Dialect::Bip21 => {
                // BIP-321: none of these may appear twice.
                for name in ["label", "message", "pop"] {
                    self.param(&[name])?;
                }
                // eCash's additions to BIP-21: a token, an `OP_RETURN`
                // output the payee finds the payment by, further outputs.
                if self.param(&["token_id"])?.is_some() {
                    return Err(another_asset());
                }
                if self.has(&["op_return_raw", "empp_raw"]) {
                    return Err(message_body());
                }
                if self.has(&["addr"]) {
                    return Err(unreadable_code(chain));
                }
                let mut expires_at = None;
                if chain.mainnet_counterpart() == Chain::BitcoinCash {
                    // The CashTokens request parameters: a category, an
                    // amount of its tokens, an NFT by its commitment, which
                    // may be empty.
                    if self
                        .params
                        .iter()
                        .any(|(key, _)| ["c", "f", "n"].contains(&key.as_str()))
                    {
                        return Err(another_asset());
                    }
                    expires_at = self.expiry("e", now)?;
                }
                Asked {
                    expires_at,
                    ..coin(self.whole_units("amount", Some(chain))?)
                }
            }
            Dialect::Cardano => coin(self.whole_units("amount", Some(chain))?),
            Dialect::Monero => coin(self.whole_units("tx_amount", Some(chain))?),
            Dialect::Xrpl => {
                let currency = self.param(&["currency"])?;
                if currency.is_some_and(|code| code != "XRP") || self.has(&["issuer"]) {
                    return Err(another_asset());
                }
                coin(self.whole_units("amount", Some(chain))?)
            }
            Dialect::SolanaPay => {
                let token = self.param(&["spl-token"])?.map(str::to_string);
                // A token's places are its mint's to state, and are checked
                // where the amount is typed.
                let places = token.is_none().then_some(chain);
                Asked {
                    amount: self.whole_units("amount", places)?,
                    token,
                    expires_at: None,
                }
            }
            Dialect::Eip681 => {
                let target = self.eip681_target()?;
                if target.transfer {
                    Asked {
                        token: Some(target.address.to_string()),
                        amount: self.base_units(
                            "uint256",
                            token_decimals,
                            integer_with_exponent,
                        )?,
                        expires_at: None,
                    }
                } else {
                    // In wei, written `2.014e18` for a large value.
                    coin(self.base_units("value", coin_decimals, integer_with_exponent)?)
                }
            }
            Dialect::Sep7 => {
                // The signed transaction goes to the payee's service, not to
                // the network, and the payee waits for it there.
                if self.has(&["callback"]) {
                    return Err(SpectraBridgeError::invalid(
                        "The scanned code asks for the signed payment to be handed to a web service, which Spectra does not do.",
                    ));
                }
                // SEP-7: a payment whose origin does not verify is not to be
                // signed, one with no signature or no key to check it with
                // among them. The key is in a file on the origin's website,
                // which Spectra does not contact on a code's word. Without
                // an origin a `signature` says nothing.
                if self.has(&["origin_domain"]) {
                    return Err(SpectraBridgeError::invalid(
                        "The scanned code names the website it comes from, which Spectra cannot verify. Ask for a code that names none.",
                    ));
                }
                let token = match (self.param(&["asset_code"])?, self.param(&["asset_issuer"])?) {
                    (None | Some("XLM"), None) => None,
                    (Some(code), Some(issuer)) => Some(format!("{code}:{issuer}")),
                    _ => {
                        return Err(SpectraBridgeError::invalid(
                            "The scanned code does not name its asset by both a code and an issuer.",
                        ));
                    }
                };
                Asked {
                    amount: self.whole_units("amount", Some(chain))?,
                    token,
                    expires_at: None,
                }
            }
            Dialect::Ton => {
                let expires_at = self.expiry("exp", now)?;
                if self.has(&["nft"]) {
                    return Err(another_asset());
                }
                // In nanotons. With a `jetton` it is in that jetton's own
                // smallest units: scaled as nanotons, a 6-place jetton's
                // amount would be a thousandth of what was asked.
                let token = self.param(&["jetton"])?.map(str::to_string);
                let decimals = match token {
                    Some(_) => token_decimals,
                    None => coin_decimals,
                };
                Asked {
                    amount: self.base_units("amount", decimals, digits)?,
                    token,
                    expires_at,
                }
            }
            Dialect::Algorand => {
                // An `asset` asks for an Algorand Standard Asset, which
                // Spectra does not send.
                if self.has(&["asset"]) {
                    return Err(another_asset());
                }
                coin(self.base_units("amount", coin_decimals, digits)?)
            }
        })
    }

    /// When the code stops being valid, which `name` gives in Unix seconds;
    /// refused once it has.
    fn expiry(&self, name: &str, now: u64) -> Result<Option<u64>, SpectraBridgeError> {
        let Some(text) = self.param(&[name])? else {
            return Ok(None);
        };
        let expires_at = digits(text)
            .and_then(|seconds| u64::try_from(seconds).ok())
            .ok_or_else(unreadable_parameter)?;
        refuse_expired(Some(expires_at), now)?;
        Ok(Some(expires_at))
    }

    /// Whether the code names any of `names` with a value.
    fn has(&self, names: &[&str]) -> bool {
        self.params
            .iter()
            .any(|(key, value)| names.contains(&key.as_str()) && !value.trim().is_empty())
    }

    /// A whole-unit decimal amount, BIP-21's `amount=0.1`, within the places
    /// of `coin`'s own coin, or at its own when it is a token's.
    fn whole_units(
        &self,
        name: &str,
        coin: Option<Chain>,
    ) -> Result<Option<String>, SpectraBridgeError> {
        let Some(text) = self.param(&[name])? else {
            return Ok(None);
        };
        let places = text
            .split_once('.')
            .map_or(0, |(_, fraction)| fraction.trim_end_matches('0').len());
        if coin.is_some_and(|chain| places > usize::from(chain.native_decimals())) {
            return Err(unreadable_amount());
        }
        let written = text
            .split_once('.')
            .map_or(0, |(_, fraction)| fraction.len());
        let units = u32::try_from(written)
            .ok()
            .and_then(|written| crate::amount::input::parse_raw_amount(text, written).ok())
            .ok_or_else(unreadable_amount)?;
        Ok((units > 0).then(|| text.to_string()))
    }

    /// An amount in an asset's base units (wei, nanotons, microAlgos), each
    /// `decimals` places down, written as `integer` reads it, as a whole-unit
    /// decimal; none where the decimals are unknown.
    fn base_units(
        &self,
        name: &str,
        decimals: Option<u32>,
        integer: fn(&str) -> Option<u128>,
    ) -> Result<Option<String>, SpectraBridgeError> {
        let Some(text) = self.param(&[name])? else {
            return Ok(None);
        };
        let units = integer(text).ok_or_else(unreadable_amount)?;
        Ok(decimals
            .filter(|_| units > 0)
            .map(|decimals| crate::amount::decimal::from_units(units, decimals)))
    }
}

fn message_body() -> SpectraBridgeError {
    SpectraBridgeError::invalid("The scanned code asks for a message body Spectra cannot send.")
}

/// A whole number in decimal digits alone.
fn digits(text: &str) -> Option<u128> {
    Some(text)
        .filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse().ok())
}

/// Whether a fragment is empty or ARC-90's `arc26+90`.
fn lists_arcs(fragment: &str) -> bool {
    fragment.is_empty()
        || fragment
            .strip_prefix("arc")
            .is_some_and(|arcs| arcs.split('+').all(|arc| digits(arc).is_some()))
}

/// EIP-681's `number` where it is an integer: `1500`, `+1500`, `1.5e3` or
/// `15e2`; `None` for a fraction, a negative or anything else.
fn integer_with_exponent(text: &str) -> Option<u128> {
    let text = text.strip_prefix('+').unwrap_or(text);
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, u32::try_from(digits(exponent)?).ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let fraction = fraction.trim_end_matches('0');
    let shift = exponent.checked_sub(u32::try_from(fraction.len()).ok()?)?;
    let digits = crate::amount::input::parse_raw_amount(&format!("{whole}{fraction}"), 0).ok()?;
    digits.checked_mul(10u128.checked_pow(shift)?)
}

/// `%XX` escapes as RFC 3986 writes them, a `+` being itself; `None` when the
/// escapes are not two hex digits or do not decode to UTF-8.
fn percent_decoded(text: &str) -> Option<String> {
    let mut bytes = text.bytes();
    let mut decoded = Vec::with_capacity(text.len());
    while let Some(byte) = bytes.next() {
        decoded.push(match byte {
            b'%' => {
                let mut nibble = || char::from(bytes.next()?).to_digit(16);
                u8::try_from(nibble()? * 16 + nibble()?).ok()?
            }
            byte => byte,
        });
    }
    String::from_utf8(decoded).ok()
}

/// The tag or memo the code asks for, on a network whose payments carry one:
/// XRP's `dt`, SEP-7's `memo` with its `memo_type`, a TON transfer's `text`,
/// a Cosmos SDK, Hedera, Cardano or Solana code's `memo`, an Algorand one's
/// `note` or `xnote`.
/// A memo of a kind Spectra cannot send is refused rather than dropped, since
/// a deposit without it is lost to the account that shares the address; so
/// is a TON transfer's `bin` message body or `init` state.
fn memo(chain: Chain, code: &PaymentCode) -> Result<Option<PaymentMemo>, SpectraBridgeError> {
    let memo = match chain.mainnet_counterpart() {
        Chain::Ton => {
            if code.has(&["bin", "init"]) {
                return Err(message_body());
            }
            code.memo_text("text")?.map(|value| PaymentMemo {
                kind: PaymentMemoKind::Comment,
                value: value.to_string(),
            })
        }
        Chain::Xrp => code.param(&["dt", "tag"])?.map(|value| PaymentMemo {
            kind: PaymentMemoKind::DestinationTag,
            value: value.to_string(),
        }),
        Chain::Stellar => match code.memo_text("memo")? {
            None => None,
            Some(value) => {
                let kind = match code.param(&["memo_type"])? {
                    // SEP-7 names no default. A number is an ID to one payee
                    // and text to another, and the account is credited by the
                    // right one alone.
                    None if value.trim().bytes().all(|byte| byte.is_ascii_digit()) => {
                        return Err(SpectraBridgeError::invalid(
                            "The scanned code does not say whether its memo is text or an ID.",
                        ));
                    }
                    None | Some("MEMO_TEXT") => PaymentMemoKind::MemoText,
                    Some("MEMO_ID") => PaymentMemoKind::MemoId,
                    Some(other) => {
                        return Err(SpectraBridgeError::refused(
                            "The scanned code asks for a %@ memo, which Spectra cannot send.",
                            [other],
                        ));
                    }
                };
                Some(PaymentMemo {
                    kind,
                    value: value.to_string(),
                })
            }
        },
        // `@solana/pay` writes a code's query as a form, where a space is a
        // `+` and a plus sign is escaped.
        Chain::Solana => match code.param_verbatim(&["memo"])? {
            None => None,
            Some(_) => {
                let written = code.query_values("memo").next().unwrap_or_default();
                let value = percent_decoded(&written.replace('+', " "));
                Some(PaymentMemo {
                    kind: PaymentMemoKind::MemoText,
                    value: value.ok_or_else(unreadable_parameter)?,
                })
            }
        },
        // ARC-26's `xnote` is a note the payer sends as written; its
        // `note` is the payer's to change or drop. A code has one of them.
        Chain::Algorand => {
            code.param(&["note", "xnote"])?;
            match text_memo(code, "xnote")? {
                None => text_memo(code, "note")?,
                required => required,
            }
        }
        // Monero's URI scheme names a payment ID to send beside the address.
        // A transfer here carries none; an integrated address holds its
        // own.
        Chain::Monero => {
            if code.has(&["tx_payment_id"]) {
                return Err(SpectraBridgeError::invalid(
                    "The scanned code asks for a payment ID, which Spectra cannot attach.",
                ));
            }
            None
        }
        // A Cosmos SDK or Hedera transaction's memo and a Cardano
        // transaction's message, which an exchange reads to credit a
        // deposit.
        Chain::Hedera | Chain::Cardano => text_memo(code, "memo")?,
        cosmos if cosmos.is_cosmos() => text_memo(code, "memo")?,
        _ => None,
    };
    memo.map(|memo| memo.validated(chain))
        .transpose()
        .map_err(Into::into)
}

/// The `reference` parameters of a Solana Pay code, each a key; none on
/// another network, where the name says nothing.
fn references(chain: Chain, code: &PaymentCode) -> Result<Vec<String>, SpectraBridgeError> {
    if chain.mainnet_counterpart() != Chain::Solana {
        return Ok(Vec::new());
    }
    let named: Vec<String> = code
        .params
        .iter()
        .filter(|(key, _)| key == "reference")
        .map(|(_, value)| value.trim().to_string())
        .collect();
    crate::send::solana::parse_references(chain, &named).map_err(|_| unreadable_parameter())?;
    Ok(named)
}

/// A code's `name` parameter as a text memo.
fn text_memo(code: &PaymentCode, name: &str) -> Result<Option<PaymentMemo>, SpectraBridgeError> {
    Ok(code.memo_text(name)?.map(|value| PaymentMemo {
        kind: PaymentMemoKind::MemoText,
        value: value.to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BTC: &str = "bc1qar0srrr7xfkvy5l643lydnw9re59gtzzwf5mdq";
    const EVM: &str = "0x9858EfFD232B4033E47d90003D41EC34EcaEda94";
    const TOKEN: &str = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48";
    const XRP: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn read(chain: Chain, payload: &str) -> Result<ScannedPayment, SpectraBridgeError> {
        read_scanned_payment(chain, None, None, payload)
    }

    /// The shapes a wallet actually puts in a QR code.
    #[test]
    fn payment_uris_reduce_to_the_address_they_carry() {
        let cases = [
            (Chain::Bitcoin, BTC.to_string(), BTC),
            (Chain::Bitcoin, format!("bitcoin:{BTC}"), BTC),
            (
                Chain::Bitcoin,
                format!("bitcoin:{BTC}?amount=0.1&label=Shop"),
                BTC,
            ),
            (Chain::Bitcoin, format!("  {BTC}  "), BTC),
            (Chain::Ethereum, format!("ethereum:{EVM}"), EVM),
            (Chain::Ethereum, format!("ethereum:pay-{EVM}@1"), EVM),
        ];
        for (chain, payload, expected) in cases {
            assert_eq!(
                read(chain, &payload).map(|p| p.address).ok(),
                Some(normalize_address(chain, expected)),
                "{chain} did not read {payload}"
            );
        }
    }

    /// An ARC-26 code's `amount` is in microAlgos, not ALGO: read as whole
    /// units, a code asking for one ALGO filled in a million. One naming an
    /// `asset` asks for an Algorand Standard Asset and is refused.
    #[test]
    fn an_algorand_code_asks_in_microalgos() {
        let address = "HNVCPPGOW2SC2YVDVDICU3YNONSTEFLXDXREHJR2YBEKDC2Z3IUZSC6YGI";
        let asked = read(
            Chain::Algorand,
            &format!("algorand://{address}?amount=1500000"),
        )
        .unwrap();
        assert_eq!(asked.address, address);
        assert_eq!(asked.amount.as_deref(), Some("1.5"));
        let bare = read(Chain::Algorand, &format!("algorand://{address}")).unwrap();
        assert_eq!(bare.amount, None);
        for refused in [
            format!("algorand://{address}?amount=1.5"),
            format!("algorand://{address}?amount=150&asset=31566704"),
        ] {
            assert!(read(Chain::Algorand, &refused).is_err(), "{refused}");
        }
    }

    /// Fractal Bitcoin's addresses are Bitcoin's and DigiByte's `D…` are
    /// Dogecoin's: a code in the other network's scheme is refused, the
    /// bare address read. eCash's address carries its scheme.
    #[test]
    fn a_code_in_another_networks_scheme_is_refused() {
        assert!(read(Chain::FractalBitcoin, &format!("bitcoin:{BTC}?amount=1")).is_err());
        assert_eq!(read(Chain::FractalBitcoin, BTC).unwrap().address, BTC);
        assert!(
            read(
                Chain::Litecoin,
                "bitcoin:3J98t1WpEZ73CNmQviecrnyiWrnqRhWNLy"
            )
            .is_err()
        );
        let doge = "DG1KhhBKpsyWXTakHNezaDQ34focsXjN1i";
        assert!(read(Chain::Digibyte, &format!("dogecoin:{doge}")).is_err());
        assert_eq!(
            read(Chain::Digibyte, &format!("digibyte:{doge}?amount=2"))
                .unwrap()
                .amount
                .as_deref(),
            Some("2")
        );
        let ecash = "ecash:qrwzys2q6xq98vwz0kjn6ulu5m6yljr5fyc909kalg";
        assert!(read(Chain::Ecash, &format!("{ecash}?amount=12.34")).is_ok());
        assert!(read(Chain::BitcoinCash, ecash).is_err());
        assert_eq!(
            payment_request_uri(Chain::Ecash, ecash.into(), Some("12.34".into()), None).unwrap(),
            format!("{ecash}?amount=12.34")
        );
        assert!(
            payment_request_uri(Chain::FractalBitcoin, BTC.into(), Some("1".into()), None).is_err()
        );
    }

    #[test]
    fn peercoin_payment_uris_validate_the_selected_network() {
        for (chain, other, address) in [
            (
                Chain::Peercoin,
                Chain::PeercoinTestnet,
                "PDFtxCFhnxaZk8JBYxazZvRdLr2GdVrLzm",
            ),
            (
                Chain::PeercoinTestnet,
                Chain::Peercoin,
                "mkBg6GwqZ4XdYQ72vTEqiwfgb6T6WRSDm5",
            ),
        ] {
            let payload = format!("peercoin:{address}?amount=1.123456&label=Peercoin");
            assert_eq!(read(chain, &payload).unwrap().address, address);
            assert!(read(other, &payload).is_err());
        }
    }

    /// The returned address is the stored form, not the scanned one.
    #[test]
    fn the_address_comes_back_in_the_form_the_store_keeps() {
        assert_eq!(
            read(Chain::Ethereum, &format!("ethereum:{EVM}"))
                .unwrap()
                .address,
            EVM.to_lowercase()
        );
        let bare_sui = "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
        assert_eq!(
            read(Chain::Sui, &format!("sui:{bare_sui}"))
                .unwrap()
                .address,
            format!("0x{bare_sui}")
        );
    }

    /// Nothing that is not an address on the named chain survives.
    #[test]
    fn a_payload_with_no_address_for_this_chain_is_refused() {
        for payload in [
            "",
            "   ",
            "not-an-address",
            "https://example.com/pay?to=someone",
            BTC,
        ] {
            assert!(
                read(Chain::Ethereum, payload).is_err(),
                "Ethereum accepted {payload}"
            );
        }
    }

    #[test]
    fn the_amount_comes_back_in_whole_units() {
        let bitcoin = read(
            Chain::Bitcoin,
            &format!("bitcoin:{BTC}?amount=0.1&label=Shop"),
        )
        .unwrap();
        assert_eq!(bitcoin.amount.as_deref(), Some("0.1"));
        // EIP-681 counts wei, and writes large values with an exponent.
        for value in ["1500000000000000000", "1.5e18", "15e17"] {
            let ether = read(Chain::Ethereum, &format!("ethereum:{EVM}@1?value={value}")).unwrap();
            assert_eq!(ether.amount.as_deref(), Some("1.5"), "value={value}");
        }
        assert!(read(Chain::Ethereum, &format!("ethereum:{EVM}?value=1.5")).is_err());
        assert!(read(Chain::Bitcoin, &format!("bitcoin:{BTC}?amount=-1")).is_err());
        // Zero asks for nothing.
        assert_eq!(
            read(Chain::Bitcoin, &format!("bitcoin:{BTC}?amount=0"))
                .unwrap()
                .amount,
            None
        );
    }

    /// A token transfer is addressed to the token's contract and pays its
    /// `address` parameter. Reading the contract as the recipient sent the
    /// funds to the token itself.
    #[test]
    fn an_eip681_token_transfer_pays_its_address_parameter() {
        let payload = format!("ethereum:{TOKEN}@1/transfer?address={EVM}&uint256=1500000");
        let paid = |decimals| {
            let token = Some(TOKEN.to_lowercase());
            read_scanned_payment(Chain::Ethereum, token, decimals, &payload).unwrap()
        };
        assert_eq!(paid(Some(6)).address, EVM.to_lowercase());
        // Counted in the token's smallest units, and left to the payer where
        // its decimals are unknown.
        assert_eq!(paid(Some(6)).amount.as_deref(), Some("1.5"));
        assert_eq!(paid(None).amount, None);
        // The network's coin is not the token the code asks for.
        assert!(read(Chain::Ethereum, &payload).is_err());
        // A contract call that is not a transfer is not a payment.
        assert!(
            read(
                Chain::Ethereum,
                &format!("ethereum:{TOKEN}/approve?address={EVM}")
            )
            .is_err()
        );
    }

    #[test]
    fn a_code_pinned_to_another_evm_chain_is_refused() {
        assert!(read(Chain::Ethereum, &format!("ethereum:{EVM}@137")).is_err());
        assert!(read(Chain::Ethereum, &format!("ethereum:{EVM}@1")).is_ok());
    }

    /// A coin amount says nothing of a token: the address is kept and the
    /// amount left for the payer.
    #[test]
    fn a_coin_amount_is_not_a_token_amount() {
        let paid = read_scanned_payment(
            Chain::Ethereum,
            Some(TOKEN.into()),
            Some(6),
            &format!("ethereum:{EVM}?value=1e18"),
        )
        .unwrap();
        assert_eq!(paid.address, EVM.to_lowercase());
        assert_eq!(paid.amount, None);
    }

    /// A Cosmos SDK or Hedera code's memo comes with the address, as an
    /// exchange's deposit code gives it, and so does an ARC-26 note, which
    /// the payer may not change where it is an `xnote`. What a payee finds a
    /// payment by and Spectra cannot attach is refused, not dropped: Solana
    /// Pay's reference and memo.
    #[test]
    fn a_memo_is_read_or_refused_never_dropped() {
        let cosmos = "cosmos19rl4cm2hmr8afy4kldpxz3fka4jguq0auqdal4";
        let paid = read(Chain::CosmosHub, &format!("cosmos:{cosmos}?memo=104857600")).unwrap();
        assert_eq!(paid.address, cosmos);
        assert_eq!(
            paid.memo,
            Some(PaymentMemo {
                kind: PaymentMemoKind::MemoText,
                value: "104857600".into()
            })
        );
        assert_eq!(read(Chain::CosmosHub, cosmos).unwrap().memo, None);
        let hedera = read(Chain::Hedera, "0.0.1234?memo=deposit%207").unwrap();
        assert_eq!(hedera.memo.map(|memo| memo.value), Some("deposit 7".into()));

        let solana = "7EcDhSYGxXyscszYEp35KHN8vvw3svAuLKTzXwCFLtV";
        let reference = "5t6gQ7Mnr3mmsFYquFGwgEKokq9wrrUgCpwWab93LmLL";
        assert_eq!(
            read(
                Chain::Solana,
                &format!("solana:{solana}?amount=1&label=Shop")
            )
            .unwrap()
            .amount
            .as_deref(),
            Some("1")
        );
        // What `@solana/pay`'s `encodeURL` writes: the references in order,
        // and a memo with its spaces as `+`.
        let paid = read(
            Chain::Solana,
            &format!(
                "solana:{solana}?amount=1&reference={reference}&reference={solana}&memo=order+%2B42"
            ),
        )
        .unwrap();
        assert_eq!(paid.references, [reference, solana]);
        assert_eq!(paid.memo.map(|memo| memo.value), Some("order +42".into()));
        assert!(paid.memo_locked);
        let error = read(Chain::Solana, &format!("solana:{solana}?reference=order42"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("parameter Spectra cannot read"), "{error}");

        let algorand = "GD64YIY3TWGDMCNPP553DZPPR6LDUSFQOIJVFDPPXWEG3FVOJCCDBBHU5A";
        for (name, locked) in [("note", false), ("xnote", true)] {
            let code = format!("algorand://{algorand}?{name}=order%20%2342#arc26");
            let paid = read(Chain::Algorand, &code).unwrap();
            assert_eq!(paid.memo.map(|memo| memo.value), Some("order #42".into()));
            assert_eq!(paid.memo_locked, locked);
        }
        for refused in [
            "note=a&xnote=b".to_string(),
            "note=order #42".into(),
            format!("xnote={}", "x".repeat(1025)),
        ] {
            let code = format!("algorand://{algorand}?{refused}");
            read(Chain::Algorand, &code).expect_err(&code);
        }

        let cardano = "addr1qy8ac7qqy0vtulyl7wntmsxc6wex80gvcyjy33qffrhm7sh927ysx5sftuw0dlft05dz3c7revpf7jx0xnlcjz3g69mq4afdhv";
        let paid = read(Chain::Cardano, &format!("web+cardano:{cardano}?memo=7731")).unwrap();
        assert_eq!(paid.memo.map(|memo| memo.value), Some("7731".into()));

        let monero = "44AFFq5kSiGBoZ4NMDwYtN18obc8AemS33DBLWs3H7otXft3XjrpDtQGv7SqSsaBYBb98uNbr2VBBEt7f2wfn3RVGQBEP3A";
        assert!(read(Chain::Monero, &format!("monero:{monero}?tx_amount=1")).is_ok());
        let error = read(
            Chain::Monero,
            &format!("monero:{monero}?tx_payment_id={}", "ab".repeat(32)),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("payment ID"), "{error}");
    }

    /// A parameter that is not valid percent-encoding may be the tag the
    /// payee credits the payment by. The code is refused, not paid without
    /// it; a field that takes the address alone still reads it.
    #[test]
    fn a_parameter_that_does_not_decode_refuses_the_code() {
        for payload in [
            format!("ripple:{XRP}?dt=12%"),
            format!("ripple:{XRP}?amount=1&d%zzt=12"),
            format!("ripple:{XRP}?label=%ff"),
        ] {
            let error = read(Chain::Xrp, &payload).unwrap_err().to_string();
            assert!(error.contains("cannot read"), "{payload}: {error}");
            assert_eq!(read_scanned_address(Chain::Xrp, payload).unwrap(), XRP);
        }
        assert!(read(Chain::Xrp, &format!("ripple:{XRP}?dt=12&label=a%20b")).is_ok());
    }

    #[test]
    fn a_destination_tag_or_memo_comes_with_the_address() {
        let xrp = read(Chain::Xrp, &format!("ripple:{XRP}?amount=25&dt=123456")).unwrap();
        assert_eq!(xrp.amount.as_deref(), Some("25"));
        assert_eq!(
            xrp.memo,
            Some(PaymentMemo {
                kind: PaymentMemoKind::DestinationTag,
                value: "123456".into()
            })
        );
        assert!(read(Chain::Xrp, &format!("ripple:{XRP}?dt=tag")).is_err());

        let stellar = "GDRXE2BQUC3AZNPVFSCEZ76NJ3WWL25FYFK6RGZGIEKWE4SOOHSUJUJ6";
        let text = read(
            Chain::Stellar,
            &format!("web+stellar:pay?destination={stellar}&amount=12.5&memo=order%20%2342"),
        )
        .unwrap();
        assert_eq!(text.address, stellar);
        assert_eq!(text.amount.as_deref(), Some("12.5"));
        assert_eq!(
            text.memo,
            Some(PaymentMemo {
                kind: PaymentMemoKind::MemoText,
                value: "order #42".into()
            })
        );
        let id = read(
            Chain::Stellar,
            &format!("web+stellar:pay?destination={stellar}&memo=9001&memo_type=MEMO_ID"),
        )
        .unwrap();
        assert_eq!(id.memo.map(|m| m.kind), Some(PaymentMemoKind::MemoId));
        assert!(
            read(
                Chain::Stellar,
                &format!("web+stellar:pay?destination={stellar}&memo=AAAA&memo_type=MEMO_HASH"),
            )
            .is_err()
        );
        let ton = "UQBVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVR7q";
        let comment = read(
            Chain::Ton,
            &format!("ton://transfer/{ton}?amount=1500000000&text=deposit%20104729"),
        )
        .unwrap();
        assert_eq!(comment.amount.as_deref(), Some("1.5"));
        assert_eq!(
            comment.memo,
            Some(PaymentMemo {
                kind: PaymentMemoKind::Comment,
                value: "deposit 104729".into()
            })
        );
        // A jetton code's amount is in the jetton's units, not nanotons,
        // and is not read where the jetton's decimals are unknown.
        let jetton = "0:b113a994b5024a16719f69139328eb759596c38a25f59028b146fecdc3621dfe";
        for (decimals, amount) in [(Some(6), Some("1")), (None, None)] {
            let asked = read_scanned_payment(
                Chain::Ton,
                Some(jetton.into()),
                decimals,
                &format!("ton://transfer/{ton}?jetton={jetton}&amount=1000000"),
            )
            .unwrap();
            assert_eq!(asked.amount.as_deref(), amount);
        }
        for refused in [
            format!("ton://transfer/{ton}?bin=te6cckEBAQEAAgAAAEysuc0%3D"),
            format!("ton://transfer/{ton}?init=te6cckEBAQEAAgAAAEysuc0%3D&text=x"),
            format!("ton://transfer/{ton}?text={}", "x".repeat(124)),
        ] {
            assert!(read(Chain::Ton, &refused).is_err(), "{refused}");
        }
        // A network without memos ignores the parameter.
        assert_eq!(
            read(Chain::Bitcoin, &format!("bitcoin:{BTC}?memo=x"))
                .unwrap()
                .memo,
            None
        );
    }

    /// A field that takes an address takes a token transfer's recipient, not
    /// its contract, and leaves the amount alone; another network is still
    /// refused.
    #[test]
    fn an_address_field_reads_the_recipient_alone() {
        let transfer = format!("ethereum:{TOKEN}@1/transfer?address={EVM}&uint256=1000000");
        assert_eq!(
            read_scanned_address(Chain::Ethereum, transfer).unwrap(),
            EVM.to_lowercase()
        );
        assert_eq!(
            read_scanned_address(Chain::Bitcoin, format!("bitcoin:{BTC}?amount=1")).unwrap(),
            BTC
        );
        assert!(read_scanned_address(Chain::Ethereum, format!("ethereum:{EVM}@137")).is_err());
        assert!(read_scanned_address(Chain::Ethereum, BTC.into()).is_err());
    }

    /// Every request the receive page can show reads back through the
    /// scanner as the address, amount and memo it was made from.
    #[test]
    fn a_payment_request_reads_back_as_itself() {
        let stellar = "GDRXE2BQUC3AZNPVFSCEZ76NJ3WWL25FYFK6RGZGIEKWE4SOOHSUJUJ6";
        let cases: Vec<(Chain, &str, &str, Option<PaymentMemo>)> = vec![
            (Chain::Bitcoin, BTC, "0.015", None),
            (Chain::Ethereum, EVM, "1.5", None),
            (Chain::Base, EVM, "0.25", None),
            (
                Chain::Xrp,
                XRP,
                "25",
                Some(PaymentMemo {
                    kind: PaymentMemoKind::DestinationTag,
                    value: "123".into(),
                }),
            ),
            (
                Chain::Stellar,
                stellar,
                "12.5",
                Some(PaymentMemo {
                    kind: PaymentMemoKind::MemoText,
                    value: "order #42".into(),
                }),
            ),
            (
                Chain::Stellar,
                stellar,
                "1",
                Some(PaymentMemo {
                    kind: PaymentMemoKind::MemoId,
                    value: "9001".into(),
                }),
            ),
            (
                Chain::Ton,
                "UQBVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVR7q",
                "2.5",
                Some(PaymentMemo {
                    kind: PaymentMemoKind::Comment,
                    value: "deposit 104729 / é".into(),
                }),
            ),
        ];
        for (chain, address, amount, memo) in cases {
            let uri = payment_request_uri(chain, address.into(), Some(amount.into()), memo.clone())
                .unwrap();
            let read = read(chain, &uri).unwrap();
            assert_eq!(read.address, normalize_address(chain, address), "{uri}");
            assert_eq!(read.amount.as_deref(), Some(amount), "{uri}");
            assert_eq!(read.memo, memo, "{uri}");
        }
        // Without an amount the code is the address in the network's scheme.
        assert_eq!(
            payment_request_uri(Chain::Bitcoin, BTC.into(), None, None).unwrap(),
            format!("bitcoin:{BTC}")
        );
    }

    #[test]
    fn a_payment_request_refuses_what_it_cannot_say() {
        // No format other wallets read.
        assert!(!payment_requests_supported(Chain::Tron));
        assert!(payment_request_uri(Chain::Tron, "TQ".into(), Some("1".into()), None).is_err());
        // Not this network's address, no amount above zero, past precision.
        assert!(payment_request_uri(Chain::Ethereum, BTC.into(), Some("1".into()), None).is_err());
        assert!(payment_request_uri(Chain::Bitcoin, BTC.into(), Some("0".into()), None).is_err());
        assert!(
            payment_request_uri(Chain::Bitcoin, BTC.into(), Some("0.000000001".into()), None)
                .is_err()
        );
        // A memo where payments carry none.
        let tag = PaymentMemo {
            kind: PaymentMemoKind::DestinationTag,
            value: "1".into(),
        };
        assert!(
            payment_request_uri(Chain::Bitcoin, BTC.into(), Some("1".into()), Some(tag)).is_err()
        );
    }

    /// ZIP-321's own examples read as the payments they ask for, and its
    /// invalid ones are refused.
    #[test]
    fn zip321_codes_read_as_the_zip_gives_them() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/zcash-zip321.json")).unwrap();
        let payment = |value: &serde_json::Value| crate::send::SendPayment {
            address: value["address"].as_str().unwrap().into(),
            amount: value["amount"].as_str().unwrap().into(),
            memo: value["memo"].as_str().map(str::to_string),
        };
        for case in vectors["valid"].as_array().unwrap() {
            let uri = case["uri"].as_str().unwrap();
            let scanned = read(Chain::ZcashTestnet, uri).unwrap();
            let expected: Vec<_> = case["payments"]
                .as_array()
                .unwrap()
                .iter()
                .map(payment)
                .collect();
            let first = &expected[0];
            assert_eq!(scanned.address, first.address, "{uri}");
            assert_eq!(scanned.amount.as_ref(), Some(&first.amount), "{uri}");
            assert_eq!(
                scanned.memo.map(|memo| (memo.kind, memo.value)),
                first
                    .memo
                    .clone()
                    .map(|memo| (PaymentMemoKind::MemoText, memo)),
                "{uri}"
            );
            assert_eq!(scanned.further_payments, expected[1..], "{uri}");
            // The address field reads the first recipient alone.
            assert_eq!(
                read_scanned_address(Chain::ZcashTestnet, uri.into()).unwrap(),
                first.address
            );
            // A testnet code is not a mainnet payment.
            assert!(read(Chain::Zcash, uri).is_err());
        }
        for case in vectors["invalid"].as_array().unwrap() {
            let uri = case["uri"].as_str().unwrap();
            assert!(read(Chain::ZcashTestnet, uri).is_err(), "{}", case["why"]);
        }
    }

    /// A Zcash request reads back as itself, its memo in base64url, and
    /// refuses a memo to a transparent recipient; a further payment needs an
    /// amount, and a memo that is not text is refused rather than dropped.
    #[test]
    fn a_zcash_request_is_written_as_zip321() {
        const SAPLING: &str = "ztestsapling10yy2ex5dcqkclhc7z7yrnjq2z6feyjad56ptwlfgmy77dmaqqrl9gyhprdx59qgmsnyfska2kez";
        const TRANSPARENT: &str = "tmEZhbWHTpdKMw5it8YDspUXSMGQyFwovpU";
        let memo = PaymentMemo {
            kind: PaymentMemoKind::MemoText,
            value: "order #42 / é".into(),
        };
        let uri = payment_request_uri(
            Chain::ZcashTestnet,
            SAPLING.into(),
            Some("0.789".into()),
            Some(memo.clone()),
        )
        .unwrap();
        assert_eq!(
            uri,
            format!("zcash:{SAPLING}?amount=0.789&memo=b3JkZXIgIzQyIC8gw6k")
        );
        let scanned = read(Chain::ZcashTestnet, &uri).unwrap();
        assert_eq!(
            (
                scanned.address.as_str(),
                scanned.amount.as_deref(),
                scanned.memo
            ),
            (SAPLING, Some("0.789"), Some(memo.clone()))
        );
        assert_eq!(
            payment_request_uri(Chain::ZcashTestnet, TRANSPARENT.into(), None, None).unwrap(),
            format!("zcash:{TRANSPARENT}")
        );
        assert!(
            payment_request_uri(
                Chain::ZcashTestnet,
                TRANSPARENT.into(),
                Some("1".into()),
                Some(memo)
            )
            .is_err()
        );
        // The scheme is read in any case; Bitcoin does not read a Zcash code.
        assert!(
            read(
                Chain::ZcashTestnet,
                &format!("ZCASH:{TRANSPARENT}?amount=1")
            )
            .is_ok()
        );
        assert!(read(Chain::Bitcoin, &format!("zcash:{BTC}")).is_err());
        assert!(
            read(
                Chain::ZcashTestnet,
                &format!("zcash:?address={TRANSPARENT}&amount=1&address.1={SAPLING}")
            )
            .is_err()
        );
        // A memo whose first byte is 0xFF is not text.
        let binary = zip321::memo_to_base64(
            &zcash_protocol::memo::MemoBytes::from_bytes(&[0xff, 1, 2]).unwrap(),
        );
        assert!(
            read(
                Chain::ZcashTestnet,
                &format!("zcash:{SAPLING}?memo={binary}")
            )
            .is_err()
        );
    }

    fn refusal(chain: Chain, payload: &str) -> String {
        match read(chain, payload) {
            Ok(read) => panic!("{chain} read {payload} as {read:?}"),
            Err(error) => error.to_string(),
        }
    }

    const STELLAR: &str = "GDRXE2BQUC3AZNPVFSCEZ76NJ3WWL25FYFK6RGZGIEKWE4SOOHSUJUJ6";
    const TON: &str = "UQBVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVR7q";
    const ALGORAND: &str = "HNVCPPGOW2SC2YVDVDICU3YNONSTEFLXDXREHJR2YBEKDC2Z3IUZSC6YGI";

    /// BIP-21's own example of a code that is invalid as a whole, `req-pop`
    /// among them (BIP-321), in either case and with no value; its example of
    /// unknown parameters that may be passed over.
    #[test]
    fn a_required_parameter_refuses_the_whole_code() {
        for query in [
            "req-somethingyoudontunderstand=50&req-somethingelseyoudontget=999",
            "amount=1&req-pop=callback%3a",
            "REQ-NEW=1",
            "req-new",
        ] {
            let code = format!("bitcoin:{BTC}?{query}");
            assert!(refusal(Chain::Bitcoin, &code).contains("cannot read"));
            assert!(read_scanned_address(Chain::Bitcoin, code).is_err());
        }
        let ignored =
            format!("bitcoin:{BTC}?somethingyoudontunderstand=50&somethingelseyoudontget=999");
        assert_eq!(read(Chain::Bitcoin, &ignored).unwrap().address, BTC);
    }

    /// An address is read from its own network's scheme alone: a link that
    /// has one in its path is no payment.
    #[test]
    fn a_link_with_an_address_in_it_is_refused() {
        for (chain, code) in [
            (Chain::Near, "https://example.com/pay?amount=5".to_string()),
            (Chain::Near, "https://example.com".to_string()),
            (
                Chain::Ethereum,
                format!("https://etherscan.io/token/{TOKEN}"),
            ),
            (Chain::Ethereum, format!("wc://x/{EVM}")),
            (
                Chain::Ton,
                format!("https://app.tonkeeper.com/transfer/{TON}?amount=1500000000"),
            ),
            (Chain::Ton, format!("ton://{TON}")),
            (Chain::Ton, format!("ton://transfer/{TON}/{TON}")),
            (Chain::Bitcoin, format!("bitcoin:x/{BTC}")),
        ] {
            read(chain, &code).expect_err(&code);
            read_scanned_address(chain, code.clone()).expect_err(&code);
        }
        assert_eq!(
            read(Chain::Near, "example.com").unwrap().address,
            "example.com"
        );
    }

    /// `ethereum:` is a code for the EVM networks, not for VeChainThor, whose
    /// addresses are spelled the same.
    #[test]
    fn an_ethereum_code_is_not_a_vechain_payment() {
        let code = format!("ethereum:{EVM}?value=1e18");
        assert!(refusal(Chain::Vechain, &code).contains("another network"));
        assert_eq!(
            read(Chain::Vechain, EVM).unwrap().address,
            EVM.to_lowercase()
        );
    }

    /// The amount is read in the unit a standard gives it, and left to the
    /// payer on a network with none.
    #[test]
    fn an_amount_without_a_standard_unit_is_not_read() {
        let tron = "TJRabPrwbZy45sbavfcjinPJC18kjpRTv8";
        for (chain, code, address) in [
            (Chain::Tron, format!("tron:{tron}?amount=5"), tron),
            (Chain::Bitcoin, format!("{BTC}?amount=5"), BTC),
            (Chain::Ton, format!("{TON}?amount=5000000000"), TON),
        ] {
            let scanned = read(chain, &code).unwrap();
            assert_eq!(scanned.address, normalize_address(chain, address));
            assert_eq!(scanned.amount, None, "{code}");
        }
        // XLS-2 writes an XRP Ledger address so, its amount in XRP.
        let xrp = read(Chain::Xrp, &format!("{XRP}?dt=123&amount=10")).unwrap();
        assert_eq!(xrp.amount.as_deref(), Some("10"));
        assert_eq!(xrp.memo.map(|memo| memo.value), Some("123".into()));
        // CIP-13 follows BIP-21, in ada.
        let cardano = "addr1qy8ac7qqy0vtulyl7wntmsxc6wex80gvcyjy33qffrhm7sh927ysx5sftuw0dlft05dz3c7revpf7jx0xnlcjz3g69mq4afdhv";
        let ada = read(Chain::Cardano, &format!("web+cardano:{cardano}?amount=2.5")).unwrap();
        assert_eq!(ada.amount.as_deref(), Some("2.5"));
    }

    /// A code that names two amounts, tags or recipients does not say which
    /// it asks for; BIP-321's examples among them. A key is read in any case.
    #[test]
    fn a_repeated_parameter_refuses_the_code() {
        for (chain, code) in [
            (Chain::Bitcoin, format!("bitcoin:{BTC}?amount=42&amount=10")),
            (Chain::Bitcoin, format!("bitcoin:{BTC}?amount=42&AMOUNT=42")),
            (
                Chain::Bitcoin,
                format!("bitcoin:{BTC}?label=Luke-Jr&label=Matt"),
            ),
            (Chain::Xrp, format!("ripple:{XRP}?dt=1&tag=2")),
            (
                Chain::Stellar,
                format!("web+stellar:pay?destination={STELLAR}&destination={STELLAR}"),
            ),
            (Chain::Ethereum, format!("ethereum:{EVM}?value=1&value=2")),
        ] {
            assert!(refusal(chain, &code).contains("more than once"), "{code}");
        }
        let upper = format!("BITCOIN:{}?AMOUNT=0.5", BTC.to_uppercase());
        let scanned = read(Chain::Bitcoin, &upper).unwrap();
        assert_eq!(
            (scanned.address.as_str(), scanned.amount.as_deref()),
            (BTC, Some("0.5"))
        );
        let tag = read(Chain::Xrp, &format!("ripple:{XRP}?DT=7")).unwrap();
        assert_eq!(tag.memo.map(|memo| memo.value), Some("7".into()));
    }

    /// SEP-7: `pay` alone is a payment, on the public network unless the
    /// code names another, of XLM or of an asset with its issuer.
    #[test]
    fn a_stellar_code_is_read_as_sep7_states() {
        // SEP-7's first example of `pay`.
        let example = "web+stellar:pay?destination=GCALNQQBXAPZ2WIRSDDBMSTAKCUH5SG6U76YBFLQLIXJTF7FE5AX7AOO&amount=120.1234567&memo=skdjfasf&memo_type=MEMO_TEXT&msg=pay%20me%20with%20lumens";
        let paid = read(Chain::Stellar, example).unwrap();
        assert_eq!(paid.amount.as_deref(), Some("120.1234567"));
        assert_eq!(paid.memo.map(|memo| memo.value), Some("skdjfasf".into()));

        for operation in ["tx", "swap", ""] {
            let code = format!("web+stellar:{operation}?destination={STELLAR}&amount=1");
            assert!(refusal(Chain::Stellar, &code).contains("not a Stellar payment"));
        }

        let pay = format!("web+stellar:pay?destination={STELLAR}");
        let test = "&network_passphrase=Test%20SDF%20Network%20%3B%20September%202015";
        let public = "&network_passphrase=Public+Global+Stellar+Network+%3B+September+2015";
        assert!(read(Chain::Stellar, &format!("{pay}{public}")).is_ok());
        assert!(read(Chain::StellarTestnet, &format!("{pay}{test}")).is_ok());
        for (chain, code) in [
            (Chain::Stellar, format!("{pay}{test}")),
            (Chain::StellarTestnet, pay.clone()),
        ] {
            assert!(refusal(chain, &code).contains("another network"));
            assert!(read_scanned_address(chain, code).is_err());
        }

        assert!(read(Chain::Stellar, &format!("{pay}&asset_code=XLM")).is_ok());
        for asset in ["asset_code=USD".into(), format!("asset_issuer={STELLAR}")] {
            let code = format!("{pay}&amount=5&{asset}");
            assert!(refusal(Chain::Stellar, &code).contains("both a code and an issuer"));
        }

        // A number is an ID or a text, and the code has to say which.
        assert!(refusal(Chain::Stellar, &format!("{pay}&memo=9001")).contains("text or an ID"));
        // What the payee would wait for elsewhere, and an origin no one has
        // verified, signed or not. A signature without one says nothing.
        let callback = format!("{pay}&callback=url%3Ahttps%3A%2F%2Fexample.com");
        assert!(refusal(Chain::Stellar, &callback).contains("web service"));
        for signature in [
            "",
            "&signature=JTlGMGzxUv90P2SWxUY9xo%2BLlbXaDloend6gkpyylY8X4bUNf6%2F9mFTMJs7JKqSDPRtejlK1kQvrsJfRZSJeAQ%3D%3D",
        ] {
            let origin = format!("{pay}&origin_domain=example.com{signature}");
            assert!(refusal(Chain::Stellar, &origin).contains("cannot verify"));
        }
        assert!(read(Chain::Stellar, &format!("{pay}&signature=AA%3D%3D")).is_ok());
    }

    /// A TON code past its `exp` is refused, and one whose `exp` is no time;
    /// one still valid says until when, and an address field takes its
    /// address all the same. A Bitcoin Cash code's expiry is its `e`.
    #[test]
    fn an_expired_code_is_refused() {
        let bch = "bitcoincash:qr7fzmep8g7h7ymfxy74lgc0v950j3r2959lhtxxsl";
        for (chain, dialect, head) in [
            (
                Chain::Ton,
                Dialect::Ton,
                format!("ton://transfer/{TON}?amount=1&exp"),
            ),
            (Chain::BitcoinCash, Dialect::Bip21, format!("{bch}?e")),
        ] {
            let code = |at: &str| format!("{head}={at}");
            let asked = |at: &str, now| {
                PaymentCode::parse(&code(at))
                    .asked(chain, dialect, None, now)
                    .ok()
                    .map(|asked| asked.expires_at)
            };
            let now = 1_700_000_000;
            assert_eq!(asked("1700000001", now), Some(Some(now + 1)), "{chain}");
            assert_eq!(asked("1700000000", now), None, "{chain}");
            assert_eq!(asked("soon", now), None, "{chain}");
            assert!(refusal(chain, &code("1700000000")).contains("expired"));
            let scanned = read(chain, &code("99999999999")).unwrap();
            assert_eq!(scanned.expires_at, Some(99_999_999_999), "{chain}");
            assert!(read_scanned_address(chain, code("1700000000")).is_ok());
        }
    }

    /// A Bitcoin Cash code that asks for a CashToken is not paid in BCH: the
    /// PayPro CHIP's fungible request, and its NFT with an empty commitment.
    /// `t` says only that the address may receive tokens.
    #[test]
    fn a_cash_token_request_is_refused() {
        let address = "bitcoincash:qr7fzmep8g7h7ymfxy74lgc0v950j3r2959lhtxxsl";
        let category = "0afd5f9ad130d043f627fad3b422ab17cfb5ff0fc69e4782eea7bd0853948428";
        for asked in [format!("c={category}&f=10000"), format!("c={category}&n")] {
            let code = format!("{address}?{asked}");
            assert!(refusal(Chain::BitcoinCash, &code).contains("another asset"));
        }
        let plain = read(Chain::BitcoinCash, &format!("{address}?t")).unwrap();
        assert_eq!(plain.address, address);
    }

    /// BIP-321's payment instructions: a silent payment address before a
    /// segwit one, and that before the body, which is the fallback and may
    /// be empty. A rune and an address field are given one on the chain where
    /// there is one. Another network's parameter refuses the code.
    #[test]
    fn a_bitcoin_code_is_paid_where_its_query_says() {
        // BIP-352's example address, and BIP-350's taproot ones.
        const SILENT: &str = "sp1qqgste7k9hx0qftg6qmwlkqtwuy6cycyavzmzj85c6qdfhjdpdjtdgqjuexzk6murw56suy3e0rd2cgqvycxttddwsvgxe2usfpxumr70xc9pkqwv";
        const TAPROOT: &str = "bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0";
        const TEST_TAPROOT: &str = "tb1pqqqqp399et2xygdj5xreqhjjvcmzhxw4aywxecjdzew6hylgvsesf3hn0c";
        let body = format!("bitcoin:{BTC}");
        for (code, coin, other) in [
            (SILENT.to_string(), SILENT, SILENT),
            (format!("bitcoin:?sp={SILENT}"), SILENT, SILENT),
            (format!("{body}?sp={SILENT}"), SILENT, BTC),
            (format!("{body}?bc={TAPROOT}"), TAPROOT, TAPROOT),
            (format!("bitcoin:?bc={BTC}&bc={TAPROOT}"), BTC, BTC),
            (
                format!("bitcoin:?bc={TAPROOT}&sp={SILENT}&amount=0.1"),
                SILENT,
                TAPROOT,
            ),
            (
                format!("BITCOIN:?BC={}", TAPROOT.to_uppercase()),
                TAPROOT,
                TAPROOT,
            ),
            // One this wallet cannot pay is passed over for one it can.
            (format!("{body}?sp=sp1future"), BTC, BTC),
        ] {
            assert_eq!(read(Chain::Bitcoin, &code).unwrap().address, coin, "{code}");
            let rune = read_scanned_payment(Chain::Bitcoin, Some("840000:1".into()), None, &code);
            assert_eq!(rune.unwrap().address, other, "{code}");
            assert_eq!(
                read_scanned_address(Chain::Bitcoin, code.clone()).unwrap(),
                other,
                "{code}"
            );
        }
        let test = format!("bitcoin:?tb={TEST_TAPROOT}");
        assert_eq!(
            read(Chain::BitcoinTestnet, &test).unwrap().address,
            TEST_TAPROOT
        );
        for (chain, code) in [
            (Chain::Bitcoin, format!("{body}?tb={TEST_TAPROOT}")),
            (Chain::BitcoinTestnet, format!("bitcoin:?bc={TAPROOT}")),
            (Chain::BitcoinTestnet, format!("bitcoin:?sp={SILENT}")),
        ] {
            assert!(refusal(chain, &code).contains("another network"), "{code}");
        }
        for code in [
            // The body holds an address of the chain or nothing.
            format!("bitcoin:{SILENT}"),
            format!("bitcoin:{TEST_TAPROOT}?bc={TAPROOT}"),
            format!("bitcoin:?bc={SILENT}"),
            "bitcoin:?lightning=lnbc420bogusinvoice".to_string(),
            "bitcoin:".to_string(),
        ] {
            read(Chain::Bitcoin, &code).expect_err(&code);
        }
    }

    /// ARC-90: a code without a network is MainNet's, and one names another
    /// by its genesis hash or alias. A key registration is no payment.
    #[test]
    fn an_algorand_code_is_held_to_its_network() {
        let main_hash = "wGHE2Pwdvd7S12BL5FaOP20EGYesN73ktiC1qzkkit8";
        let bare = format!("algorand://{ALGORAND}?amount=1000000#arc26");
        let named = format!("algorand://gh:{main_hash}/{ALGORAND}?amount=1000000");
        let test = format!("algorand://net:testnet/{ALGORAND}?amount=1000000");
        for (chain, code, reads) in [
            (Chain::Algorand, &bare, true),
            (Chain::AlgorandTestnet, &bare, false),
            (Chain::Algorand, &named, true),
            (Chain::AlgorandTestnet, &named, false),
            (Chain::Algorand, &test, false),
            (Chain::AlgorandTestnet, &test, true),
        ] {
            let scanned = read(chain, code);
            assert_eq!(scanned.is_ok(), reads, "{chain} {code}");
            assert!(scanned.is_err() || scanned.unwrap().amount.as_deref() == Some("1"));
        }
        for refused in [
            format!("algorand://{ALGORAND}?type=keyreg"),
            format!("algorand://{ALGORAND}?amount=1e6"),
            format!("algorand://app/{ALGORAND}"),
        ] {
            read(Chain::Algorand, &refused).expect_err(&refused);
        }
    }

    /// eCash's additions to BIP-21 that a payment here cannot carry: its
    /// examples of a token, an `OP_RETURN` output and a second recipient.
    #[test]
    fn an_ecash_code_for_more_than_a_payment_is_refused() {
        let address = "ecash:qrwzys2q6xq98vwz0kjn6ulu5m6yljr5fyc909kalg";
        for query in [
            "token_id=aed861a31b96934b88c0252ede135cb9700d7649f69191235087a3030e553cb1&token_decimalized_qty=100.12",
            "amount=100&op_return_raw=0401020304",
            "amount=100&addr=qrwzys2q6xq98vwz0kjn6ulu5m6yljr5fyc909kalg",
        ] {
            let code = format!("{address}?{query}");
            read(Chain::Ecash, &code).expect_err(&code);
        }
    }

    /// An escape is two hex digits and a `+` is not a space: `%+1` is not
    /// one, `amount=+1` no amount, and a memo with a raw `+` could be either
    /// text. What follows a raw `#` may be the rest of a tag.
    #[test]
    fn an_ambiguous_escape_is_refused() {
        for (chain, code) in [
            (Chain::Bitcoin, format!("bitcoin:{BTC}?label=%+1")),
            (Chain::Bitcoin, format!("bitcoin:{BTC}?amount=+1")),
            (
                Chain::Bitcoin,
                format!("bitcoin:{BTC}?label=Order #5&amount=1"),
            ),
            (Chain::Ton, format!("ton://transfer/{TON}?text=a+b")),
            (Chain::Ton, format!("ton://transfer/{TON}?text=order#42")),
        ] {
            read(chain, &code).expect_err(&code);
        }
        let plus = read(Chain::Ton, &format!("ton://transfer/{TON}?text=%20a%2Bb")).unwrap();
        assert_eq!(plus.memo.map(|memo| memo.value), Some(" a+b".into()));
    }

    /// An amount finer than the coin is not one the network can pay.
    #[test]
    fn an_amount_past_the_coins_precision_is_refused() {
        assert!(read(Chain::Bitcoin, &format!("bitcoin:{BTC}?amount=0.000000001")).is_err());
        assert!(
            read(
                Chain::Bitcoin,
                &format!("bitcoin:{BTC}?amount=0.1000000000")
            )
            .is_ok()
        );
    }

    /// A test network's request names its network where the scheme can, and
    /// a CashAddr address is not prefixed twice.
    #[test]
    fn a_test_networks_request_reads_back_on_it_alone() {
        let bch = "bchtest:qpm2qsznhks23z7629mms6s4cwef74vcwvqcw003ap";
        for (chain, mainnet, address) in [
            (Chain::StellarTestnet, Chain::Stellar, STELLAR),
            (Chain::BitcoinCashTestnet, Chain::BitcoinCash, bch),
        ] {
            let uri = payment_request_uri(chain, address.into(), Some("1.5".into()), None).unwrap();
            let scanned = read(chain, &uri).unwrap();
            assert_eq!(scanned.address, address, "{uri}");
            assert_eq!(scanned.amount.as_deref(), Some("1.5"), "{uri}");
            assert!(read(mainnet, &uri).is_err(), "{uri}");
        }
        assert!(read(Chain::BitcoinCashTestnet, &format!("bitcoincash:{bch}")).is_err());
    }

    /// ZIP-321's parameters are its scheme's: after a bare address a memo
    /// would be passed over.
    #[test]
    fn a_bare_zcash_address_takes_no_parameters() {
        let address = "tmEZhbWHTpdKMw5it8YDspUXSMGQyFwovpU";
        assert_eq!(read(Chain::ZcashTestnet, address).unwrap().address, address);
        assert!(read(Chain::ZcashTestnet, &format!("{address}?memo=x")).is_err());
        assert!(read(Chain::ZcashTestnet, &format!("zcash:{address}?req-new=1")).is_err());
    }

    #[test]
    fn integers_with_exponents() {
        assert_eq!(integer_with_exponent("+15e2"), Some(1500));
        assert_eq!(integer_with_exponent("15e+2"), None);
        assert_eq!(integer_with_exponent("1500"), Some(1500));
        assert_eq!(integer_with_exponent("1.5e3"), Some(1500));
        assert_eq!(integer_with_exponent("1.50e1"), Some(15));
        assert_eq!(integer_with_exponent("1.55e1"), None);
        assert_eq!(integer_with_exponent("-1"), None);
        assert_eq!(integer_with_exponent("1e40"), None);
    }
}
