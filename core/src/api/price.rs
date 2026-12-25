//! Price and fiat-rate fetching service.
//!
//! Handles every supported provider end-to-end: build the URL, fetch with
//! retry, decode the JSON, and resolve each requested coin to a USD price keyed
//! by its `holding_key`.
//!
//! A coin the provider does not quote is simply absent from the map. Nothing
//! here substitutes a constant for a missing quote — a stablecoin's price is
//! the market's answer, and a wallet that cannot show a depeg is wrong exactly
//! when being right matters.
//!
//! Fiat rates follow the same shape: provider → `HashMap<currency, rate>`
//! where every rate is USD-relative (`USD == 1.0`).
//!
//! No provider is told what the wallet holds: CoinGecko is asked for every
//! coin of the catalog (`coingecko_requests`), and the others send one table
//! of all they quote.

use crate::api::error::ApiError;
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::api::http::{HttpClient, RetryProfile};

// ── Provider catalog

/// Market-data providers in preference order. Merge results for combined
/// coverage, querying by catalog provider ids only. Assets without a
/// provider id stay unpriced there; tickers do not establish identity.
const PRICE_PROVIDERS: &[PriceProvider] = &[PriceProvider::CoinGecko, PriceProvider::CoinPaprika];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceProvider {
    CoinGecko,
    CoinPaprika,
}

/// Fiat-rate providers, likewise in preference order.
///
/// Both quote every [`crate::store::state::FiatCurrency`], keyless, from
/// independent infrastructure — er-api's own API and a jsDelivr CDN. Merging
/// here is not the union it is for spot prices, where a second provider lists
/// coins the first does not: every provider quotes the same currencies, so a
/// further arm would buy availability alone, against a number that moves once
/// a day, refreshes every six hours, and falls back to the last good rate when
/// no one answers.
const FIAT_RATE_PROVIDERS: &[FiatRateProvider] =
    &[FiatRateProvider::OpenER, FiatRateProvider::FawazAhmed];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FiatRateProvider {
    OpenER,
    FawazAhmed,
}

// ── Inputs / outputs

/// One coin the caller wants priced. `holding_key` is the caller's own
/// identifier, returned in the quote map. Each provider has its own explicit
/// id; nothing matches on ticker symbol — see [`PRICE_PROVIDERS`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceRequestCoin {
    pub holding_key: String,
    pub coingecko_id: String,
    pub coinpaprika_id: String,
}

/// Keyed by `holding_key`. Value is USD price.
pub type PriceQuoteMap = HashMap<String, f64>;

// ── Market-data endpoints (mirror ChainBackendRegistry)

const COINGECKO_SIMPLE_PRICE_URL: &str = "https://api.coingecko.com/api/v3/simple/price";
/// The most ids CoinGecko prices in one request.
const COINGECKO_IDS_PER_REQUEST: usize = 515;
const COINPAPRIKA_TICKERS_URL: &str = "https://api.coinpaprika.com/v1/tickers";

const OPEN_ER_LATEST_USD_URL: &str = "https://open.er-api.com/v6/latest/USD";
/// The npm package fawazahmed0's tables are published in, one version a day.
const FAWAZ_AHMED_PACKAGE_URL: &str = "https://cdn.jsdelivr.net/npm/@fawazahmed0/currency-api";
/// How many days' tables are tried, the newest first: a day's is published
/// some hours into it, and now and then a day has none.
const FAWAZ_AHMED_DAYS: i64 = 3;

// ── Public entry points

/// Fetch USD prices for the supplied coins from the given provider.
///
/// Returns a map keyed by `holding_key` so the caller can diff against its
/// existing price cache. Missing coins are simply absent from the map —
/// callers should fall back to their last known price instead of erroring.
pub async fn fetch_prices(coins: &[PriceRequestCoin]) -> Result<PriceQuoteMap, ApiError> {
    let answers = futures::future::join_all(PRICE_PROVIDERS.iter().map(|provider| async move {
        let result = match provider {
            PriceProvider::CoinGecko => fetch_coingecko_quotes(coins).await,
            PriceProvider::CoinPaprika => fetch_coinpaprika_quotes(coins).await,
        };
        (*provider, result)
    }))
    .await;
    merge_in_preference_order(answers, "no price provider answered")
}

/// Fold provider answers into one map, keeping the first answer for each key in
/// provider order.
///
/// A provider that fails contributes nothing rather than failing the whole
/// fetch — that is the point of asking more than one. The error is reserved for
/// the case where every provider failed, which is a different thing from every
/// provider answering "I do not list that".
fn merge_in_preference_order<P: Copy + std::fmt::Debug, V>(
    answers: Vec<(P, Result<HashMap<String, V>, ApiError>)>,
    nobody_answered: &str,
) -> Result<HashMap<String, V>, ApiError> {
    let mut merged: HashMap<String, V> = HashMap::new();
    let mut failures: Vec<String> = Vec::new();
    for (provider, result) in answers {
        match result {
            Ok(values) => {
                for (key, value) in values {
                    merged.entry(key).or_insert(value);
                }
            }
            Err(e) => failures.push(format!("{provider:?}: {e}")),
        }
    }
    if merged.is_empty() && !failures.is_empty() {
        return Err(ApiError::Decode(format!(
            "{nobody_answered} ({})",
            failures.join("; ")
        )));
    }
    Ok(merged)
}

/// Fetch USD-relative fiat rates for the requested non-USD currencies.
/// USD itself is always returned as `1.0`.
pub async fn fetch_fiat_rates(currencies: &[String]) -> Result<HashMap<String, f64>, ApiError> {
    // Strip USD from the query list but always include it in the output.
    let targets: Vec<String> = currencies
        .iter()
        .filter(|c| c.to_uppercase() != "USD")
        .cloned()
        .collect();

    let targets = &targets;
    let answers =
        futures::future::join_all(FIAT_RATE_PROVIDERS.iter().map(|provider| async move {
            let result = match provider {
                FiatRateProvider::OpenER => fetch_open_er_rates(targets).await,
                FiatRateProvider::FawazAhmed => fetch_fawaz_ahmed_rates(targets).await,
            };
            (*provider, result)
        }))
        .await;
    let mut rates = merge_in_preference_order(answers, "no fiat-rate provider answered")?;
    rates.insert("USD".to_string(), 1.0);
    Ok(rates)
}

// ── CoinGecko

#[derive(Debug, Deserialize)]
struct CoinGeckoQuoteEntry {
    #[serde(default)]
    usd: Option<f64>,
}

/// CoinGecko response shape: `{"bitcoin": {"usd": 1234.5}, ...}`.
type CoinGeckoResponse = HashMap<String, CoinGeckoQuoteEntry>;

/// Every CoinGecko id of the catalog, in order.
static CATALOG_COINGECKO_IDS: LazyLock<Vec<String>> = LazyLock::new(|| {
    crate::catalog::tokens::catalog()
        .iter()
        .map(|token| token.coingecko_id.trim().to_lowercase())
        .filter(|id| !id.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
});

/// The ids each request of one refresh names, comma-separated. They are the
/// whole catalog's, the same from every wallet, so a request does not say
/// which coins are held. Only an id the catalog lacks, a token's the user
/// added, has to be named, and comes after them.
fn coingecko_requests<'a>(wanted: impl Iterator<Item = &'a String>) -> Vec<String> {
    let catalog = &*CATALOG_COINGECKO_IDS;
    let added: BTreeSet<&String> = wanted
        .filter(|id| catalog.binary_search(id).is_err())
        .collect();
    let ids: Vec<&str> = catalog.iter().chain(added).map(String::as_str).collect();
    ids.chunks(COINGECKO_IDS_PER_REQUEST)
        .map(|batch| batch.join(","))
        .collect()
}

async fn fetch_coingecko_quotes(coins: &[PriceRequestCoin]) -> Result<PriceQuoteMap, ApiError> {
    // Group by normalized gecko id; skip coins without one.
    let mut grouped: HashMap<String, Vec<&PriceRequestCoin>> = HashMap::new();
    for coin in coins {
        let id = coin.coingecko_id.trim().to_lowercase();
        if id.is_empty() {
            continue;
        }
        grouped.entry(id).or_default().push(coin);
    }
    if grouped.is_empty() {
        return Ok(PriceQuoteMap::new());
    }

    let mut headers: HashMap<&str, &str> = HashMap::new();
    headers.insert("Accept", "application/json");

    let mut quotes = CoinGeckoResponse::new();
    for ids in coingecko_requests(grouped.keys()) {
        // An id is letters, digits, `-` and `_`: nothing to encode.
        let url = format!("{COINGECKO_SIMPLE_PRICE_URL}?ids={ids}&vs_currencies=usd");
        quotes.extend(
            HttpClient::shared()
                .get_json_with_headers::<CoinGeckoResponse>(&url, &headers, RetryProfile::ChainRead)
                .await
                .map_err(|e| ApiError::Decode(format!("coingecko: {e}")))?,
        );
    }

    let mut resolved = PriceQuoteMap::new();
    for (id, entry) in quotes {
        let Some(usd) = entry.usd else { continue };
        if usd <= 0.0 {
            continue;
        }
        if let Some(list) = grouped.get(&id.to_lowercase()) {
            for coin in list {
                resolved.insert(coin.holding_key.clone(), usd);
            }
        }
    }
    Ok(resolved)
}

// ── CoinPaprika

#[derive(Debug, Deserialize)]
struct PaprikaQuotes {
    #[serde(rename = "USD")]
    usd: Option<PaprikaUsd>,
}

#[derive(Debug, Deserialize)]
struct PaprikaUsd {
    #[serde(default)]
    price: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct PaprikaTicker {
    id: String,
    #[serde(default)]
    quotes: Option<PaprikaQuotes>,
}

async fn fetch_coinpaprika_quotes(coins: &[PriceRequestCoin]) -> Result<PriceQuoteMap, ApiError> {
    let resolved = PriceQuoteMap::new();

    if coins
        .iter()
        .all(|coin| coin.coinpaprika_id.trim().is_empty())
    {
        return Ok(resolved);
    }
    let tickers: Vec<PaprikaTicker> = HttpClient::shared()
        .get_json(COINPAPRIKA_TICKERS_URL, RetryProfile::ChainRead)
        .await?;

    Ok(resolve_paprika_quotes(coins, &tickers))
}

fn resolve_paprika_quotes(coins: &[PriceRequestCoin], tickers: &[PaprikaTicker]) -> PriceQuoteMap {
    let mut resolved = PriceQuoteMap::new();
    let by_id: HashMap<&str, &PaprikaTicker> = tickers.iter().map(|t| (t.id.as_str(), t)).collect();

    for coin in coins {
        if resolved.contains_key(&coin.holding_key) {
            continue;
        }
        let id = coin.coinpaprika_id.trim();
        let Some(ticker) = by_id.get(id) else {
            continue;
        };
        if let Some(price) = ticker.quotes.as_ref().and_then(|q| q.usd.as_ref()?.price)
            && price > 0.0
        {
            resolved.insert(coin.holding_key.clone(), price);
        }
    }

    resolved
}

// ── Fiat rates

#[derive(Debug, Deserialize)]
struct OpenERResponse {
    rates: HashMap<String, f64>,
}

#[derive(Debug, Deserialize)]
struct FawazAhmedResponse {
    /// The day the table is of, `YYYY-MM-DD`.
    date: String,
    usd: HashMap<String, f64>,
}

async fn fetch_open_er_rates(currencies: &[String]) -> Result<HashMap<String, f64>, ApiError> {
    let resp: OpenERResponse = HttpClient::shared()
        .get_json(OPEN_ER_LATEST_USD_URL, RetryProfile::ChainRead)
        .await?;
    Ok(filter_rates(resp.rates, currencies))
}

/// The date `day`, in days after 1970-01-01, and where its table is: under
/// its own version, which npm lets no one publish twice, so the table cannot
/// change once it is out. `@latest` names whichever was published last.
fn fawaz_ahmed_table(day: i64) -> (String, String) {
    let (year, month, day) = crate::api::time::civil_from_days(day);
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!("{FAWAZ_AHMED_PACKAGE_URL}@{year}.{month}.{day}/v1/currencies/usd.json"),
    )
}

/// The newest table of the last [`FAWAZ_AHMED_DAYS`] days, by UTC. Older
/// ones are not looked for: the last good rates are as current.
async fn fetch_fawaz_ahmed_rates(currencies: &[String]) -> Result<HashMap<String, f64>, ApiError> {
    let today = (crate::store::now_unix() / 86_400.0).floor() as i64;
    for age in 0..FAWAZ_AHMED_DAYS {
        let (date, url) = fawaz_ahmed_table(today - age);
        match HttpClient::shared()
            .get_json(&url, RetryProfile::ChainRead)
            .await
        {
            Ok(table) => return rates_of(table, &date, currencies),
            // Not published yet, or never.
            Err(ApiError::Status { status: 404, .. }) => {}
            Err(error) => return Err(error),
        }
    }
    Err(ApiError::Rejected(format!(
        "currency-api has no table of the last {FAWAZ_AHMED_DAYS} days"
    )))
}

/// The rates of `table`, which must be the one of `date`.
fn rates_of(
    table: FawazAhmedResponse,
    date: &str,
    currencies: &[String],
) -> Result<HashMap<String, f64>, ApiError> {
    if table.date != date {
        return Err(ApiError::Decode(format!(
            "currency-api answered for {} with the table of {}",
            date, table.date
        )));
    }
    // Fawaz uses lower-case currency keys — normalize upward.
    let normalized: HashMap<String, f64> = table
        .usd
        .into_iter()
        .map(|(k, v)| (k.to_uppercase(), v))
        .collect();
    Ok(filter_rates(normalized, currencies))
}

fn filter_rates(rates: HashMap<String, f64>, allowed: &[String]) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    for currency in allowed {
        let upper = currency.to_uppercase();
        if let Some(rate) = rates.get(&upper)
            && *rate > 0.0
        {
            out.insert(upper, *rate);
        }
    }
    out
}

// ── Client-side merge policy
//
// Spot prices merge in `service::network_prices::apply_price_result`, where
// the fetch result and the last good quote are both in hand. Fiat rates keep
// a function of their own: the set of currencies to carry forward is an
// argument, not whatever the previous map happened to hold.

pub fn merge_fiat_rate_updates(
    fetched: HashMap<String, f64>,
    existing: HashMap<String, f64>,
    currencies: Vec<String>,
    base_currency: String,
) -> HashMap<String, f64> {
    let mut out: HashMap<String, f64> = HashMap::new();
    out.insert(base_currency.clone(), 1.0);
    for currency in currencies {
        if currency == base_currency {
            continue;
        }
        if let Some(&rate) = fetched.get(&currency)
            && rate > 0.0
        {
            out.insert(currency, rate);
            continue;
        }
        if let Some(&rate) = existing.get(&currency)
            && rate > 0.0
        {
            out.insert(currency, rate);
        }
    }
    out
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    #[test]
    fn fiat_merge_prefers_fetched_falls_back_to_existing() {
        let fetched = HashMap::from([("EUR".to_string(), 0.90)]);
        let existing = HashMap::from([("JPY".to_string(), 150.0), ("EUR".to_string(), 0.85)]);
        let currencies = vec!["USD".to_string(), "EUR".to_string(), "JPY".to_string()];
        let out = merge_fiat_rate_updates(fetched, existing, currencies, "USD".to_string());
        assert_eq!(out.get("USD"), Some(&1.0));
        assert_eq!(out.get("EUR"), Some(&0.90));
        assert_eq!(out.get("JPY"), Some(&150.0));
    }

    #[test]
    fn fiat_merge_drops_zero_rates() {
        let fetched = HashMap::from([("EUR".to_string(), 0.0)]);
        let existing: HashMap<String, f64> = HashMap::new();
        let out = merge_fiat_rate_updates(
            fetched,
            existing,
            vec!["USD".to_string(), "EUR".to_string()],
            "USD".to_string(),
        );
        assert_eq!(out.get("USD"), Some(&1.0));
        assert!(!out.contains_key("EUR"));
    }
}

#[cfg(test)]
mod merging_beats_choosing {
    use super::merge_in_preference_order;
    use crate::api::error::ApiError;
    use std::collections::HashMap;

    fn ok(pairs: &[(&str, f64)]) -> Result<HashMap<String, f64>, ApiError> {
        Ok(pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect())
    }

    /// Coverage is the union: a coin only one provider lists still gets a
    /// price.
    #[test]
    fn every_provider_contributes_what_only_it_has() {
        let merged = merge_in_preference_order(
            vec![
                ("first", ok(&[("btc", 1.0)])),
                ("second", ok(&[("obscure", 7.0)])),
                ("third", ok(&[("rarer", 9.0)])),
            ],
            "nobody",
        )
        .expect("some provider answered");
        assert_eq!(merged.len(), 3);
        assert_eq!(merged["obscure"], 7.0);
        assert_eq!(merged["rarer"], 9.0);
    }

    /// Where several answer for one coin, the earlier provider wins, so the
    /// answer does not drift between refreshes.
    #[test]
    fn the_first_provider_in_order_wins_a_contested_key() {
        let merged = merge_in_preference_order(
            vec![
                ("first", ok(&[("btc", 100.0)])),
                ("second", ok(&[("btc", 101.0)])),
            ],
            "nobody",
        )
        .expect("some provider answered");
        assert_eq!(merged["btc"], 100.0);
    }

    /// A provider that fails contributes nothing and does not fail the fetch —
    /// that is the whole point of asking more than one.
    #[test]
    fn one_failure_does_not_lose_the_others_answers() {
        let merged = merge_in_preference_order(
            vec![
                ("first", Err(ApiError::Decode("429 rate limited".into()))),
                ("second", ok(&[("btc", 100.0)])),
            ],
            "nobody",
        )
        .expect("the second provider answered");
        assert_eq!(merged["btc"], 100.0);
    }

    /// Only when every provider failed is it an error — which is a different
    /// thing from every provider answering "I do not list that".
    #[test]
    fn all_failing_is_an_error_but_all_answering_empty_is_not() {
        let err = merge_in_preference_order::<&str, f64>(
            vec![
                ("first", Err(ApiError::Decode("down".into()))),
                ("second", Err(ApiError::Decode("timeout".into()))),
            ],
            "no price provider answered",
        )
        .expect_err("nobody answered");
        assert!(err.to_string().contains("no price provider answered"));
        let err = err.to_string();
        assert!(err.contains("down") && err.contains("timeout"));

        let empty = merge_in_preference_order(vec![("first", ok(&[]))], "nobody")
            .expect("answering with nothing is an answer");
        assert!(empty.is_empty());
    }
}

#[cfg(test)]
mod explicit_provider_tests {
    use super::*;
    #[test]
    fn paprika_uses_its_own_id_even_without_gecko_or_with_a_conflicting_gecko_id() {
        let tickers: Vec<PaprikaTicker> = serde_json::from_str(
            r#"[
            {"id":"custom-coin","quotes":{"USD":{"price":2.5}}},
            {"id":"btc-bitcoin","quotes":{"USD":{"price":90000}}}
        ]"#,
        )
        .unwrap();
        let coins = ["", "bitcoin"]
            .into_iter()
            .enumerate()
            .map(|(i, gecko)| PriceRequestCoin {
                holding_key: i.to_string(),
                coingecko_id: gecko.into(),
                coinpaprika_id: "custom-coin".into(),
            })
            .chain(std::iter::once(PriceRequestCoin {
                holding_key: "no-paprika".into(),
                coingecko_id: "bitcoin".into(),
                coinpaprika_id: String::new(),
            }))
            .collect::<Vec<_>>();
        let prices = resolve_paprika_quotes(&coins, &tickers);
        assert_eq!(prices.get("0"), Some(&2.5));
        assert_eq!(prices.get("1"), Some(&2.5));
        assert!(!prices.contains_key("no-paprika"));
    }
}

#[cfg(test)]
mod what_a_request_says {
    use super::*;

    /// Two wallets that hold different coins send CoinGecko the same
    /// requests: every coin of the catalog, in batches it answers.
    #[test]
    fn a_price_request_does_not_say_which_coins_are_held() {
        let (bitcoin, monero) = ("bitcoin".to_string(), "monero".to_string());
        let asked = coingecko_requests([&bitcoin].into_iter());
        assert_eq!(asked, coingecko_requests([&monero].into_iter()));
        let ids: Vec<&str> = asked.iter().flat_map(|batch| batch.split(',')).collect();
        assert!(ids.contains(&"bitcoin") && ids.contains(&"monero"));
        assert_eq!(ids, *CATALOG_COINGECKO_IDS);
        assert!(
            asked
                .iter()
                .all(|batch| batch.split(',').count() <= COINGECKO_IDS_PER_REQUEST)
        );
        // A token the user added is priced by its own id, after the rest.
        let added = "a-token-of-ones-own".to_string();
        let with_added = coingecko_requests([&bitcoin, &added].into_iter()).join(",");
        assert_eq!(with_added, format!("{},{added}", asked.join(",")));
    }

    /// A rate table is asked for by the version of its day, never by a tag
    /// that moves, and one of another day is refused.
    #[test]
    fn a_rate_table_is_the_one_of_the_day_asked_for() {
        assert_eq!(
            fawaz_ahmed_table(20_458),
            (
                "2026-01-05".to_string(),
                "https://cdn.jsdelivr.net/npm/@fawazahmed0/currency-api@2026.1.5/v1/currencies/usd.json"
                    .to_string()
            )
        );
        let table = || -> FawazAhmedResponse {
            serde_json::from_str(r#"{"date":"2026-01-05","usd":{"eur":0.9,"jpy":0}}"#).unwrap()
        };
        let currencies = ["EUR".to_string(), "JPY".to_string()];
        assert_eq!(
            rates_of(table(), "2026-01-05", &currencies).unwrap(),
            HashMap::from([("EUR".to_string(), 0.9)])
        );
        assert!(rates_of(table(), "2026-01-06", &currencies).is_err());
    }
}
