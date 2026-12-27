//! Sui's transactions: the coins and the address balance they spend, their
//! programmable blocks built here, and their signatures.

use super::bcs;
use crate::api::sui_graphql::{SUI_COIN_TYPE, SuiClient};
use crate::derivation::primitives::blake2b;
use crate::registry::Chain;
use crate::send::error::SendError;
use crate::send::keys::Ed25519Seed;
use crate::send::stages::PreparedPayload;
use crate::validation::address::{MoveType, move_address, move_package_address};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct GasCoin {
    pub id: [u8; 32],
    pub version: u64,
    pub digest: [u8; 32],
    pub balance: u64,
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PreparedSuiTransfer {
    sender: [u8; 32],
    pub(crate) bytes: Vec<u8>,
    /// The owned objects it uses, the coins that pay its gas first.
    pub(crate) objects: Vec<GasCoin>,
    /// How many of `objects` pay its gas.
    gas_coins: usize,
    /// What it takes from the sender's address balance beside them.
    pub(crate) draw: Option<AddressDraw>,
    gas_price: u64,
    pub(crate) gas_budget: u64,
    /// The last epoch that can include it; `None` where none is the last.
    pub(crate) last_epoch: Option<u64>,
}

/// What a transaction takes from its sender's address balance, which is held
/// in no object: SUI as a coin reservation, an object reference that stands
/// for part of the balance, at the head of its gas payment
/// (`coin_reservation.rs` in sui-types); another coin as a withdrawal
/// redeemed into a coin. Nothing it uses up tells two such transactions
/// apart, so each names its network, its epochs and a nonce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AddressDraw {
    /// The digest of the network's genesis checkpoint.
    chain: [u8; 32],
    /// The first of the two epochs that can include it.
    first_epoch: u32,
    nonce: u32,
    /// MIST of the gas payment, 0 for none.
    pub(crate) gas: u64,
    /// Units of the other coin it sends, 0 for none.
    coin: u64,
}

impl AddressDraw {
    /// `gas` MIST for the gas payment and `coin` units of another coin, of a
    /// transaction on `chain` whose last epoch is `last_epoch`; `None` where
    /// both are zero.
    pub(crate) fn new(
        chain: Chain,
        last_epoch: u64,
        gas: u64,
        coin: u64,
    ) -> Result<Option<Self>, SendError> {
        if gas == 0 && coin == 0 {
            return Ok(None);
        }
        let genesis = chain
            .sui_genesis_checkpoint()
            .and_then(|digest| bs58::decode(digest).into_vec().ok())
            .and_then(|digest| digest.try_into().ok())
            .ok_or_else(|| SendError::invalid("Not a Sui network"))?;
        let first_epoch = last_epoch
            .checked_sub(1)
            .and_then(|epoch| u32::try_from(epoch).ok())
            .ok_or_else(|| SendError::invalid("Sui: epoch out of range"))?;
        Ok(Some(Self {
            chain: genesis,
            first_epoch,
            nonce: rand::random(),
            gas,
            coin,
        }))
    }

    /// The object reference that reserves `gas`: the id of the field that
    /// holds `sender`'s SUI in the balance accumulator, masked with the
    /// network's genesis digest, and a digest that holds the amount, the
    /// epoch and a mark.
    fn reservation(&self, sender: &[u8; 32]) -> GasCoin {
        let mut key = Vec::new();
        // `0x2::accumulator::Key<0x2::balance::Balance<0x2::sui::SUI>>`
        struct_tag(&short_address(2), "accumulator", "Key", 1, &mut key);
        struct_tag(&short_address(2), "balance", "Balance", 1, &mut key);
        struct_tag(&short_address(2), "sui", "SUI", 0, &mut key);
        // `derive_dynamic_field_id` in sui-types, of the accumulator root.
        let mut id = blake2b::<32>(&[
            &[0xf0],
            &short_address(0xacc),
            &32u64.to_le_bytes(),
            sender,
            &key,
        ]);
        for (byte, mask) in id.iter_mut().zip(self.chain) {
            *byte ^= mask;
        }
        let mut digest = [0xac; 32];
        digest[..8].copy_from_slice(&self.gas.to_le_bytes());
        digest[8..12].copy_from_slice(&self.first_epoch.to_le_bytes());
        GasCoin {
            id,
            version: 0,
            digest,
            balance: self.gas,
        }
    }
}

/// A Sui system address, as `0x2`.
fn short_address(value: u16) -> [u8; 32] {
    let mut address = [0; 32];
    address[30..].copy_from_slice(&value.to_be_bytes());
    address
}

/// The start of a `TypeTag::Struct` that takes `parameters` type arguments,
/// which follow it.
fn struct_tag(address: &[u8; 32], module: &str, name: &str, parameters: usize, out: &mut Vec<u8>) {
    out.push(7);
    out.extend_from_slice(address);
    bcs::bytes(module.as_bytes(), out);
    bcs::bytes(name.as_bytes(), out);
    bcs::uleb(parameters, out);
}

/// The most objects that pay one transaction's gas, a reservation included.
const MAX_GAS_OBJECTS: usize = 256;

/// What `coins` and `drawn` hold together. An object that `seen` holds
/// already is refused.
fn held(coins: &[GasCoin], drawn: u64, seen: &mut HashSet<[u8; 32]>) -> Result<u64, SendError> {
    coins.iter().try_fold(drawn, |sum, coin| {
        if !seen.insert(coin.id) {
            return Err(SendError::invalid("duplicate Sui object"));
        }
        sum.checked_add(coin.balance)
            .ok_or_else(|| SendError::invalid("Sui balance overflow"))
    })
}

/// Who pays a transaction's gas, and with what: the end of its
/// `TransactionData`, after its kind.
struct Gas<'a> {
    sender: &'a [u8; 32],
    coins: &'a [GasCoin],
    price: u64,
    budget: u64,
    last_epoch: Option<u64>,
    draw: Option<&'a AddressDraw>,
}

impl Gas<'_> {
    /// The SUI that pays it, refused where it is no payment Sui takes.
    fn held(&self, seen: &mut HashSet<[u8; 32]>) -> Result<u64, SendError> {
        let reserved = self.draw.map_or(0, |draw| draw.gas);
        let objects = self.coins.len() + usize::from(reserved > 0);
        let dated = |draw: &AddressDraw| Some(u64::from(draw.first_epoch) + 1) == self.last_epoch;
        if self.price == 0
            || self.budget == 0
            || !(1..=MAX_GAS_OBJECTS).contains(&objects)
            || !self.draw.is_none_or(dated)
        {
            return Err(SendError::invalid("invalid Sui amount or gas payment"));
        }
        held(self.coins, reserved, seen)
    }

    fn encode(&self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(self.sender);
        let reserved = self.draw.filter(|draw| draw.gas > 0);
        bcs::uleb(self.coins.len() + usize::from(reserved.is_some()), bytes);
        if let Some(draw) = reserved {
            object_ref(&draw.reservation(self.sender), bytes);
        }
        for coin in self.coins {
            object_ref(coin, bytes);
        }
        bytes.extend_from_slice(self.sender); // gas owner
        bytes.extend_from_slice(&self.price.to_le_bytes());
        bytes.extend_from_slice(&self.budget.to_le_bytes());
        self.expiration(bytes);
    }

    /// `TransactionExpiration`: `Epoch(last_epoch)`, which validators take
    /// while the network's epoch is at most that one
    /// (`TransactionData::validity_check`), or `None`; of one that draws on
    /// the address balance `ValidDuring`, its two epochs on its network.
    fn expiration(&self, bytes: &mut Vec<u8>) {
        match (self.draw, self.last_epoch) {
            (Some(draw), _) => {
                bytes.push(2);
                for epoch in [u64::from(draw.first_epoch), u64::from(draw.first_epoch) + 1] {
                    bytes.push(1);
                    bytes.extend_from_slice(&epoch.to_le_bytes());
                }
                bytes.extend([0, 0]); // no timestamps
                bcs::bytes(&draw.chain, bytes);
                bytes.extend_from_slice(&draw.nonce.to_le_bytes());
            }
            (None, Some(epoch)) => {
                bytes.push(1);
                bytes.extend_from_slice(&epoch.to_le_bytes());
            }
            (None, None) => bytes.push(0),
        }
    }
}

pub(crate) fn prepare_transfer(
    from: &str,
    to: &str,
    amount: u64,
    gas_budget: u64,
    gas_price: u64,
    coins: &[GasCoin],
    last_epoch: Option<u64>,
    draw: Option<AddressDraw>,
) -> Result<PreparedSuiTransfer, SendError> {
    let sender = move_address(from)?;
    let to = move_address(to)?;
    let gas = Gas {
        sender: &sender,
        coins,
        price: gas_price,
        budget: gas_budget,
        last_epoch,
        draw: draw.as_ref(),
    };
    let total = gas.held(&mut HashSet::new())?;
    if amount == 0 || draw.is_some_and(|draw| draw.coin > 0) {
        return Err(SendError::invalid("invalid Sui amount or gas payment"));
    }
    if total
        < amount
            .checked_add(gas_budget)
            .ok_or_else(|| SendError::Invalid("Sui amount plus gas overflow".into()))?
    {
        return Err(SendError::InsufficientFunds(
            "insufficient SUI for amount plus gas budget".into(),
        ));
    }
    let mut bytes = transfer_kind(&to, amount);
    gas.encode(&mut bytes);
    Ok(PreparedSuiTransfer {
        sender,
        bytes,
        objects: coins.to_vec(),
        gas_coins: coins.len(),
        draw,
        gas_price,
        gas_budget,
        last_epoch,
    })
}

/// The `TransactionData` of a transfer of `amount` to `to`, split from
/// `tokens`, objects of one coin type, or from the gas coin with none: gas
/// paid with `coins` by `sender`, expiring after `last_epoch`.
pub(crate) fn encode_transfer(
    sender: &[u8; 32],
    to: &[u8; 32],
    amount: u64,
    tokens: &[GasCoin],
    coins: &[GasCoin],
    gas_price: u64,
    gas_budget: u64,
    last_epoch: Option<u64>,
) -> Vec<u8> {
    let mut bytes = encode_transfer_kind(to, amount, tokens);
    Gas {
        sender,
        coins,
        price: gas_price,
        budget: gas_budget,
        last_epoch,
        draw: None,
    }
    .encode(&mut bytes);
    bytes
}

/// What a transfer does, before who pays its gas: the start of
/// [`encode_transfer`]'s bytes.
pub(crate) fn encode_transfer_kind(to: &[u8; 32], amount: u64, tokens: &[GasCoin]) -> Vec<u8> {
    if tokens.is_empty() {
        transfer_kind(to, amount)
    } else {
        coin_transfer_kind(to, amount, tokens)
    }
}

fn transfer_kind(to: &[u8; 32], amount: u64) -> Vec<u8> {
    let mut bytes = vec![0, 0]; // TransactionData::V1, TransactionKind::ProgrammableTransaction
    bcs::uleb(2, &mut bytes); // inputs: Pure(amount), Pure(recipient)
    pure(&amount.to_le_bytes(), &mut bytes);
    pure(to, &mut bytes);
    bcs::uleb(2, &mut bytes); // commands
    bytes.extend_from_slice(&[2, 0, 1, 1, 0, 0]); // SplitCoins(GasCoin, [Input(0)])
    bytes.extend_from_slice(&[1, 1, 3, 0, 0, 0, 0, 1, 1, 0]); // TransferObjects([NestedResult(0,0)], Input(1))
    bytes
}

/// `amount` split from the first of `tokens`, once the others are merged
/// into it, and sent to `to`.
fn coin_transfer_kind(to: &[u8; 32], amount: u64, tokens: &[GasCoin]) -> Vec<u8> {
    let mut bytes = vec![0, 0];
    bcs::uleb(2 + tokens.len(), &mut bytes);
    pure(&amount.to_le_bytes(), &mut bytes);
    pure(to, &mut bytes);
    for coin in tokens {
        owned_object(coin, &mut bytes);
    }
    let merged = tokens.len() > 1;
    bcs::uleb(if merged { 3 } else { 2 }, &mut bytes);
    if merged {
        bytes.push(3);
        input(2, &mut bytes); // MergeCoins
        bcs::uleb(tokens.len() - 1, &mut bytes);
        for i in 1..tokens.len() {
            input((i + 2) as u16, &mut bytes);
        }
    }
    bytes.push(2);
    input(2, &mut bytes); // SplitCoins
    bcs::uleb(1, &mut bytes);
    input(0, &mut bytes);
    transfer_split(u16::from(merged), 1, &mut bytes);
    bytes
}

/// `CallArg::Pure`.
fn pure(value: &[u8], bytes: &mut Vec<u8>) {
    bytes.push(0);
    bcs::bytes(value, bytes);
}

impl PreparedSuiTransfer {
    /// The coin objects that pay its gas.
    pub(crate) fn gas(&self) -> &[GasCoin] {
        self.objects.get(..self.gas_coins).unwrap_or_default()
    }

    /// The end of its bytes, after what it does.
    fn gas_data(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        Gas {
            sender: &self.sender,
            coins: self.gas(),
            price: self.gas_price,
            budget: self.gas_budget,
            last_epoch: self.last_epoch,
            draw: self.draw.as_ref(),
        }
        .encode(&mut bytes);
        bytes
    }

    pub(crate) fn transaction_digest(&self) -> String {
        let hash = blake2b::<32>(&[b"TransactionData::", &self.bytes]);
        bs58::encode(hash).into_string()
    }

    /// The same transaction in the epochs of `other`, and with its nonce
    /// where both draw on the address balance.
    pub(crate) fn dated_as(mut self, other: &Self) -> Self {
        self.bytes
            .truncate(self.bytes.len() - self.gas_data().len());
        self.last_epoch = other.last_epoch;
        if let (Some(draw), Some(as_other)) = (&mut self.draw, &other.draw) {
            (draw.first_epoch, draw.nonce) = (as_other.first_epoch, as_other.nonce);
        }
        self.bytes.extend(self.gas_data());
        self
    }

    /// What the network charges for this transaction, in MIST, as a node
    /// simulates it now: computation and storage less the storage rebate, and
    /// nothing where the rebate is the larger. One that would not succeed is
    /// refused, and so is a charge above the budget it signs.
    pub(crate) async fn simulated_charge(&self, client: &SuiClient) -> Result<u64, SendError> {
        let (computation, storage, rebate) = client.simulate(&self.bytes).await?;
        let charge =
            (u128::from(computation) + u128::from(storage)).saturating_sub(u128::from(rebate));
        u64::try_from(charge)
            .ok()
            .filter(|charge| *charge <= self.gas_budget)
            .ok_or_else(|| SendError::invalid("Sui charges more than the transaction's gas budget"))
    }

    pub(crate) fn sign(self, key: &Ed25519Seed) -> Result<(String, String), SendError> {
        let public = key.public_key();
        if self.sender != blake2b::<32>(&[&[0], &public]) {
            return Err(SendError::Invalid(
                "Sui sender does not match signing seed".into(),
            ));
        }
        let digest = blake2b::<32>(&[&[0, 0, 0], &self.bytes]);
        let mut signature = vec![0];
        signature.extend_from_slice(&key.sign(&digest));
        signature.extend_from_slice(&public);
        Ok((STANDARD.encode(self.bytes), STANDARD.encode(signature)))
    }
}

/// A transfer of `amount` of `coin_type`, or of SUI with none, expiring
/// after `last_epoch`. `draws_on` is the network whose address balance adds
/// what the coin objects lack; with none the coin objects alone pay, as for a
/// multisig account, whose members may sign later than a reservation lasts.
pub(crate) async fn prepare_any_transfer(
    client: &SuiClient,
    draws_on: Option<Chain>,
    from: &str,
    to: &str,
    amount: u64,
    gas_budget: u64,
    coin_type: Option<&str>,
    last_epoch: u64,
) -> Result<PreparedSuiTransfer, SendError> {
    let Some(coin_type) = coin_type else {
        return prepare_native_transfer(client, from, to, amount, gas_budget, last_epoch, draws_on)
            .await;
    };
    let gas_price = client.fetch_reference_gas_price().await?;
    let gas = select_payment(client, from, SUI_COIN_TYPE, gas_budget, draws_on).await?;
    let tokens = select_payment(client, from, coin_type, amount, draws_on).await?;
    prepare_coin_transfer(
        from,
        to,
        amount,
        gas_budget,
        gas_price,
        &gas.coins,
        coin_type,
        &tokens.coins,
        Some(last_epoch),
        address_draw(draws_on, last_epoch, gas.drawn, tokens.drawn)?,
    )
}

/// A transfer of `mist` of SUI.
async fn prepare_native_transfer(
    client: &SuiClient,
    from: &str,
    to: &str,
    mist: u64,
    gas_budget: u64,
    last_epoch: u64,
    draws_on: Option<Chain>,
) -> Result<PreparedSuiTransfer, SendError> {
    move_address(from)?;
    move_address(to)?;
    if mist == 0 || gas_budget == 0 {
        return Err(SendError::Invalid(
            "Sui amount and gas budget must be positive".into(),
        ));
    }
    let required = mist
        .checked_add(gas_budget)
        .ok_or_else(|| SendError::Invalid("Sui amount plus gas overflow".into()))?;
    let gas_price = client.fetch_reference_gas_price().await?;
    let gas = select_payment(client, from, SUI_COIN_TYPE, required, draws_on).await?;
    prepare_transfer(
        from,
        to,
        mist,
        gas_budget,
        gas_price,
        &gas.coins,
        Some(last_epoch),
        address_draw(draws_on, last_epoch, gas.drawn, 0)?,
    )
}

/// What a transfer on `draws_on` takes from the address balance; nothing
/// where it takes from none.
fn address_draw(
    draws_on: Option<Chain>,
    last_epoch: u64,
    gas: u64,
    coin: u64,
) -> Result<Option<AddressDraw>, SendError> {
    draws_on.map_or(Ok(None), |chain| {
        AddressDraw::new(chain, last_epoch, gas, coin)
    })
}

/// `owner`'s funds in `coin_type` for `required`: [`select_funds`], or coin
/// objects alone where a transfer draws on no address balance.
async fn select_payment(
    client: &SuiClient,
    owner: &str,
    coin_type: &str,
    required: u64,
    draws_on: Option<Chain>,
) -> Result<Funds, SendError> {
    if draws_on.is_some() {
        return select_funds(client, owner, coin_type, required).await;
    }
    let (coins, held) = select_coins(client, owner, coin_type, required).await?;
    if held < required {
        let name = if coin_type == SUI_COIN_TYPE {
            "SUI"
        } else {
            coin_type
        };
        return Err(SendError::InsufficientFunds(
            crate::error::LocalizableMessage::new(
                "A multisig account pays only with %@ in coin objects, and this one's hold too little.",
                [name],
            ),
        ));
    }
    Ok(Funds { coins, drawn: 0 })
}

/// The first `limit` of `owner`'s objects of `coin_type` the node lists,
/// largest first.
pub(crate) async fn owned_coins(
    client: &SuiClient,
    owner: &str,
    coin_type: &str,
    limit: usize,
) -> Result<Vec<GasCoin>, SendError> {
    let mut coins = Vec::new();
    let mut cursor = None;
    let mut cursors = HashSet::new();
    loop {
        let page = client
            .fetch_coins_page(owner, coin_type, cursor.as_deref())
            .await?;
        for coin in page.coins {
            coins.push(GasCoin {
                id: move_address(&coin.object_id)?,
                version: coin.version,
                digest: coin.digest,
                balance: coin.balance,
            });
        }
        if coins.len() >= limit {
            break;
        }
        let Some(next) = page.next_cursor else {
            break;
        };
        if !cursors.insert(next.clone()) {
            return Err(SendError::invalid("repeated Sui coin cursor"));
        }
        cursor = Some(next);
    }
    coins.truncate(limit);
    coins.sort_by_key(|coin| std::cmp::Reverse(coin.balance));
    Ok(coins)
}

/// What a transaction spends of one coin type: coin objects, and what the
/// address balance adds to them.
pub(crate) struct Funds {
    pub coins: Vec<GasCoin>,
    pub drawn: u64,
}

/// `owner`'s coin objects of `coin_type` that hold `required`, and from the
/// address balance only what they lack. The objects come first: a send paid
/// with one can be cancelled.
pub(crate) async fn select_funds(
    client: &SuiClient,
    owner: &str,
    coin_type: &str,
    required: u64,
) -> Result<Funds, SendError> {
    let (mut coins, total) = select_coins(client, owner, coin_type, required).await?;
    if total >= required {
        return Ok(Funds { coins, drawn: 0 });
    }
    // The reservation takes one of the places a gas payment has.
    coins.truncate(MAX_GAS_OBJECTS - 1);
    let drawn = required.saturating_sub(held(&coins, 0, &mut HashSet::new())?);
    require_address_balance(client, owner, coin_type, drawn).await?;
    Ok(Funds { coins, drawn })
}

/// Refuse a draw of more than `owner`'s address balance of `coin_type` holds.
pub(crate) async fn require_address_balance(
    client: &SuiClient,
    owner: &str,
    coin_type: &str,
    drawn: u64,
) -> Result<(), SendError> {
    if drawn > 0 && client.address_balance(owner, coin_type).await? < u128::from(drawn) {
        return Err(SendError::InsufficientFunds(
            crate::error::LocalizableMessage::new("Insufficient %@ balance.", [coin_type]),
        ));
    }
    Ok(())
}

/// `owner`'s coin objects of `coin_type`, as many as hold `required` or a
/// transaction takes, and what they hold.
async fn select_coins(
    client: &SuiClient,
    owner: &str,
    coin_type: &str,
    required: u64,
) -> Result<(Vec<GasCoin>, u64), SendError> {
    let mut coins = Vec::new();
    let mut cursor = None;
    let mut total = 0u64;
    let mut cursors = HashSet::new();
    loop {
        let page = client
            .fetch_coins_page(owner, coin_type, cursor.as_deref())
            .await?;
        for coin in page.coins {
            total = total
                .checked_add(coin.balance)
                .ok_or_else(|| SendError::invalid("Sui coin balance overflow"))?;
            coins.push(GasCoin {
                id: move_address(&coin.object_id)?,
                version: coin.version,
                digest: coin.digest,
                balance: coin.balance,
            });
            if total >= required || coins.len() == MAX_GAS_OBJECTS {
                return Ok((coins, total));
            }
        }
        let Some(next) = page.next_cursor else {
            return Ok((coins, total));
        };
        if !cursors.insert(next.clone()) {
            return Err(SendError::invalid("repeated Sui coin cursor"));
        }
        cursor = Some(next);
    }
}

/// Merge selected token objects, split the exact amount, and transfer it;
/// native gas objects stay separate from the transferred Coin<T> inputs.
/// What the draw takes of `coin_type` is redeemed into a coin and joined to
/// them, and what the split leaves goes back to the address balance, laid
/// out as the Sui SDK's `CoinWithBalance` lays it out.
pub(crate) fn prepare_coin_transfer(
    from: &str,
    to: &str,
    amount: u64,
    gas_budget: u64,
    gas_price: u64,
    gas: &[GasCoin],
    coin_type: &str,
    tokens: &[GasCoin],
    last_epoch: Option<u64>,
    draw: Option<AddressDraw>,
) -> Result<PreparedSuiTransfer, SendError> {
    let sender = move_address(from)?;
    let recipient = move_address(to)?;
    let payment = Gas {
        sender: &sender,
        coins: gas,
        price: gas_price,
        budget: gas_budget,
        last_epoch,
        draw: draw.as_ref(),
    };
    let drawn = draw.map_or(0, |draw| draw.coin);
    if amount == 0
        || (tokens.is_empty() && drawn == 0)
        || gas.len() + tokens.len() > MAX_GAS_OBJECTS
    {
        return Err(SendError::invalid(
            "Invalid Sui token transfer or gas objects",
        ));
    }
    let mut seen = HashSet::new();
    if payment.held(&mut seen)? < gas_budget || held(tokens, drawn, &mut seen)? < amount {
        return Err(SendError::InsufficientFunds(
            "Insufficient Sui token or gas balance".into(),
        ));
    }
    let mut bytes = if drawn == 0 {
        coin_transfer_kind(&recipient, amount, tokens)
    } else {
        let mut bytes = vec![0, 0];
        redeemed_transfer(
            &sender, &recipient, amount, drawn, coin_type, tokens, &mut bytes,
        )?;
        bytes
    };
    payment.encode(&mut bytes);
    Ok(PreparedSuiTransfer {
        sender,
        bytes,
        objects: gas.iter().chain(tokens).cloned().collect(),
        gas_coins: gas.len(),
        draw,
        gas_price,
        gas_budget,
        last_epoch,
    })
}

/// The inputs and commands of a token transfer that takes `drawn` from the
/// address balance: the recipient, `tokens`, the withdrawal, the amount and
/// the sender, then `coin::redeem_funds`, a merge into the first object, the
/// split, `coin::send_funds` of the rest to the sender, and the transfer.
fn redeemed_transfer(
    sender: &[u8; 32],
    recipient: &[u8; 32],
    amount: u64,
    drawn: u64,
    coin_type: &str,
    tokens: &[GasCoin],
    bytes: &mut Vec<u8>,
) -> Result<(), SendError> {
    let coin = MoveType::parse(coin_type)
        .ok_or_else(|| SendError::invalid("Invalid Sui token transfer or gas objects"))?;
    let type_tag = |out: &mut Vec<u8>| struct_tag(&coin.address, coin.module, coin.name, 0, out);
    let first_token = 1u16;
    let withdrawal = first_token + tokens.len() as u16;
    bcs::uleb(tokens.len() + 4, bytes);
    pure(recipient, bytes);
    for coin in tokens {
        owned_object(coin, bytes);
    }
    // CallArg::FundsWithdrawal(MaxAmountU64(drawn), Balance(coin_type), Sender)
    bytes.extend([2, 0]);
    bytes.extend_from_slice(&drawn.to_le_bytes());
    bytes.push(0);
    type_tag(bytes);
    bytes.push(0);
    pure(&amount.to_le_bytes(), bytes);
    pure(sender, bytes);

    // The withdrawn coin is the first command's result, and all there is to
    // split where no object holds any.
    let redeemed = [2, 0, 0];
    let base = |out: &mut Vec<u8>| {
        if tokens.is_empty() {
            out.extend(redeemed);
        } else {
            input(first_token, out);
        }
    };
    let coin_call = |function: &str, out: &mut Vec<u8>| {
        out.push(0); // Command::MoveCall
        out.extend(short_address(2));
        bcs::bytes(b"coin", out);
        bcs::bytes(function.as_bytes(), out);
        bcs::uleb(1, out);
        type_tag(out);
    };
    let merged = !tokens.is_empty();
    bcs::uleb(if merged { 5 } else { 4 }, bytes);
    coin_call("redeem_funds", bytes);
    bcs::uleb(1, bytes);
    input(withdrawal, bytes);
    if merged {
        bytes.push(3); // MergeCoins
        base(bytes);
        bcs::uleb(tokens.len(), bytes);
        for index in 1..tokens.len() as u16 {
            input(first_token + index, bytes);
        }
        bytes.extend(redeemed);
    }
    bytes.push(2); // SplitCoins
    base(bytes);
    bcs::uleb(1, bytes);
    input(withdrawal + 1, bytes);
    coin_call("send_funds", bytes);
    bcs::uleb(2, bytes);
    base(bytes);
    input(withdrawal + 2, bytes);
    transfer_split(1 + u16::from(merged), 0, bytes);
    Ok(())
}

/// `TransferObjects([NestedResult(split, 0)], Input(recipient))`.
fn transfer_split(split: u16, recipient: u16, bytes: &mut Vec<u8>) {
    bytes.extend([1, 1, 3]);
    bytes.extend_from_slice(&split.to_le_bytes());
    bytes.extend_from_slice(&0u16.to_le_bytes());
    input(recipient, bytes);
}

/// A coin type's objects merged into one, and what the transaction was built
/// from, so it can be rebuilt and compared before signing.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PreparedSuiMerge {
    pub coin_type: String,
    pub gas: Vec<GasCoin>,
    /// Empty when the merged type is SUI, whose coins all pay gas.
    pub merged: Vec<GasCoin>,
    pub transaction: PreparedSuiTransfer,
}

impl PreparedSuiMerge {
    pub(crate) fn prepare(
        from: &str,
        coin_type: &str,
        gas_budget: u64,
        gas_price: u64,
        gas: Vec<GasCoin>,
        merged: Vec<GasCoin>,
        last_epoch: u64,
        draw: Option<AddressDraw>,
    ) -> Result<Self, SendError> {
        let transaction = prepare_coin_merge(
            from,
            gas_budget,
            gas_price,
            &gas,
            &merged,
            Some(last_epoch),
            draw,
        )?;
        Ok(Self {
            coin_type: coin_type.into(),
            gas,
            merged,
            transaction,
        })
    }

    /// How many objects the transaction merges into one.
    pub(crate) fn object_count(&self) -> usize {
        if self.merged.is_empty() {
            self.gas.len()
        } else {
            self.merged.len()
        }
    }

    /// Whether the bytes are exactly this merge, from `from`.
    pub(crate) fn is_exact(&self, from: &str) -> bool {
        prepare_coin_merge(
            from,
            self.transaction.gas_budget,
            self.transaction.gas_price,
            &self.gas,
            &self.merged,
            self.transaction.last_epoch,
            self.transaction.draw,
        )
        .is_ok_and(|rebuilt| rebuilt.bytes == self.transaction.bytes)
    }
}

impl PreparedPayload {
    /// The coin objects that pay a Sui transaction's gas, which another paid
    /// with the same ones cannot run beside. `None` for one its address
    /// balance pays alone.
    pub(crate) fn sui_gas(&self) -> Option<&[GasCoin]> {
        match self {
            Self::Sui(transfer) => Some(transfer.gas()),
            Self::SuiMerge(merge) => Some(merge.gas.as_slice()),
            _ => None,
        }
        .filter(|coins| !coins.is_empty())
    }
}

/// The most SUI coins one transaction merges: Sui pays gas with at most 256
/// objects, and a SUI merge pays with all of them.
pub(crate) const MAX_SUI_MERGE: usize = MAX_GAS_OBJECTS;
/// The most objects of another type one transaction merges, kept well under
/// a command's argument limit.
pub(crate) const MAX_TOKEN_MERGE: usize = 500;

/// Merge a coin type's objects into one. With `merged` empty, SUI itself:
/// gas is paid with every coin in `gas`, which Sui smashes into the first,
/// and the transaction keeps that gas coin (`TransferObjects([GasCoin],
/// sender)`): of the coins that paid a pending send's gas, one of them or
/// more, that is the send's cancel. Otherwise `merged` are another type's
/// objects, merged into the first (`MergeCoins`), and `gas` stays separate,
/// with what the draw adds to it.
pub(crate) fn prepare_coin_merge(
    from: &str,
    gas_budget: u64,
    gas_price: u64,
    gas: &[GasCoin],
    merged: &[GasCoin],
    last_epoch: Option<u64>,
    draw: Option<AddressDraw>,
) -> Result<PreparedSuiTransfer, SendError> {
    let sender = move_address(from)?;
    let native = merged.is_empty();
    let payment = Gas {
        sender: &sender,
        coins: gas,
        price: gas_price,
        budget: gas_budget,
        last_epoch,
        draw: draw.as_ref(),
    };
    if merged.len() == 1
        || merged.len() > MAX_TOKEN_MERGE
        || (native && draw.is_some())
        || draw.is_some_and(|draw| draw.coin > 0)
    {
        return Err(SendError::invalid("Invalid Sui coin merge or gas objects"));
    }
    let mut seen = HashSet::new();
    let paid = payment.held(&mut seen)?;
    held(merged, 0, &mut seen)?;
    if paid < gas_budget {
        return Err(SendError::InsufficientFunds(
            "Insufficient SUI for the gas budget".into(),
        ));
    }
    let mut bytes = vec![0, 0];
    if native {
        bcs::uleb(1, &mut bytes); // inputs: Pure(sender)
        pure(&sender, &mut bytes);
        bcs::uleb(1, &mut bytes);
        bytes.extend([1, 1, 0]); // TransferObjects([GasCoin], Input(0))
        input(0, &mut bytes);
    } else {
        bcs::uleb(merged.len(), &mut bytes);
        for coin in merged {
            owned_object(coin, &mut bytes);
        }
        bcs::uleb(1, &mut bytes);
        bytes.push(3);
        input(0, &mut bytes); // MergeCoins(Input(0), [Input(1)..])
        bcs::uleb(merged.len() - 1, &mut bytes);
        for index in 1..merged.len() {
            input(index as u16, &mut bytes);
        }
    }
    payment.encode(&mut bytes);
    Ok(PreparedSuiTransfer {
        sender,
        bytes,
        objects: gas.iter().chain(merged).cloned().collect(),
        gas_coins: gas.len(),
        draw,
        gas_price,
        gas_budget,
        last_epoch,
    })
}

fn input(index: u16, bytes: &mut Vec<u8>) {
    bytes.push(1);
    bytes.extend_from_slice(&index.to_le_bytes());
}

pub(crate) async fn prepare_staking(
    client: &SuiClient,
    chain: Chain,
    owner: &str,
    validator: Option<&str>,
    amount: u64,
    staked: Option<(&str, &crate::api::sui_graphql::SuiStakedObject)>,
    gas_budget: u64,
    last_epoch: u64,
) -> Result<PreparedSuiTransfer, SendError> {
    let required = amount
        .checked_add(gas_budget)
        .ok_or_else(|| SendError::invalid("Sui stake plus gas overflow"))?;
    let gas = select_funds(client, owner, SUI_COIN_TYPE, required).await?;
    prepare_staking_data(
        owner,
        validator,
        amount,
        staked,
        gas_budget,
        client.fetch_reference_gas_price().await?,
        &gas.coins,
        Some(last_epoch),
        AddressDraw::new(chain, last_epoch, gas.drawn, 0)?,
    )
}

pub(crate) fn prepare_staking_data(
    owner: &str,
    validator: Option<&str>,
    amount: u64,
    staked: Option<(&str, &crate::api::sui_graphql::SuiStakedObject)>,
    gas_budget: u64,
    gas_price: u64,
    gas: &[GasCoin],
    last_epoch: Option<u64>,
    draw: Option<AddressDraw>,
) -> Result<PreparedSuiTransfer, SendError> {
    let sender = move_address(owner)?;
    let (package, system, version) = Chain::Sui
        .sui_staking_system()
        .map_err(SendError::invalid)?;
    if validator.is_some() == staked.is_some()
        || (validator.is_some() && amount == 0)
        || draw.is_some_and(|draw| draw.coin > 0)
    {
        return Err(SendError::invalid(
            "Invalid Sui staking operation or gas objects",
        ));
    }
    let payment = Gas {
        sender: &sender,
        coins: gas,
        price: gas_price,
        budget: gas_budget,
        last_epoch,
        draw: draw.as_ref(),
    };
    let mut ids = HashSet::new();
    if payment.held(&mut ids)?
        < amount
            .checked_add(gas_budget)
            .ok_or_else(|| SendError::invalid("Sui stake plus gas overflow"))?
    {
        return Err(SendError::InsufficientFunds(
            "Insufficient SUI for stake and gas".into(),
        ));
    }
    let mut bytes = vec![0, 0];
    bcs::uleb(if validator.is_some() { 3 } else { 2 }, &mut bytes);
    bytes.extend([1, 1]); // CallArg::Object(SharedObject)
    bytes.extend(move_package_address(system)?);
    bytes.extend(version.to_le_bytes());
    bytes.push(1);
    let mut objects = gas.to_vec();
    let (function, arguments) = if let Some(validator) = validator {
        pure(&amount.to_le_bytes(), &mut bytes);
        pure(&move_address(validator)?, &mut bytes);
        bytes.push(2); // two commands
        bytes.extend([2, 0, 1]);
        input(1, &mut bytes); // SplitCoins(GasCoin,[Input(1)])
        (
            "request_add_stake",
            vec![vec![1, 0, 0], vec![3, 0, 0, 0, 0], vec![1, 2, 0]],
        )
    } else {
        let (id, object) = staked.ok_or_else(|| SendError::invalid("Missing StakedSui object"))?;
        let coin = GasCoin {
            id: move_address(id)?,
            version: object.version,
            digest: object.digest,
            balance: object.principal,
        };
        if !ids.insert(coin.id) {
            return Err(SendError::invalid("Stake object is also a gas object"));
        }
        owned_object(&coin, &mut bytes);
        objects.push(coin);
        bytes.push(1); // one command
        ("request_withdraw_stake", vec![vec![1, 0, 0], vec![1, 1, 0]])
    };
    bytes.push(0); // Command::MoveCall
    bytes.extend(move_package_address(package)?);
    bcs::bytes(b"sui_system", &mut bytes);
    bcs::bytes(function.as_bytes(), &mut bytes);
    bytes.push(0);
    bcs::uleb(arguments.len(), &mut bytes);
    for argument in arguments {
        bytes.extend(argument);
    }
    payment.encode(&mut bytes);
    Ok(PreparedSuiTransfer {
        sender,
        bytes,
        objects,
        gas_coins: gas.len(),
        draw,
        gas_price,
        gas_budget,
        last_epoch,
    })
}

/// `CallArg::Object(ObjectArg::ImmOrOwnedObject)`.
fn owned_object(coin: &GasCoin, bytes: &mut Vec<u8>) {
    bytes.extend([1, 0]);
    object_ref(coin, bytes);
}

fn object_ref(coin: &GasCoin, bytes: &mut Vec<u8>) {
    bytes.extend_from_slice(&coin.id);
    bytes.extend_from_slice(&coin.version.to_le_bytes());
    bcs::bytes(&coin.digest, bytes);
}

#[cfg(test)]
mod token_tests {
    use super::*;

    const TOKEN: &str =
        "0x6666666666666666666666666666666666666666666666666666666666666666::coins::USD";

    /// Transactions that draw on the address balance, alone and beside coin
    /// objects, exactly as the Sui SDK builds and signs them.
    #[test]
    fn address_balance_draws_match_the_official_sdk() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/sui-address-balance.json"
        ))
        .unwrap();
        let key = Ed25519Seed::from_hex(fixture["seed"].as_str().unwrap()).unwrap();
        let sender = fixture["sender"].as_str().unwrap();
        assert_eq!(fixture["token"], TOKEN);
        let recipient = format!("0x{}", "22".repeat(32));
        let coin = |id, version, balance| GasCoin {
            id: [id; 32],
            version,
            digest: [0; 32],
            balance,
        };
        let epoch = fixture["first_epoch"].as_u64().unwrap() + 1;
        let last = Some(epoch);
        let draw = |gas, coin| {
            AddressDraw::new(Chain::Sui, epoch, gas, coin)
                .unwrap()
                .map(|draw| AddressDraw {
                    nonce: fixture["nonce"].as_u64().unwrap() as u32,
                    ..draw
                })
        };
        const AMOUNT: u64 = 123_456_789;
        const BUDGET: u64 = 10_000_000;
        let sui = |coins: &[GasCoin], draw| {
            prepare_transfer(sender, &recipient, AMOUNT, BUDGET, 1000, coins, last, draw)
        };
        let token = |gas: &[GasCoin], tokens: &[GasCoin], draw| {
            prepare_coin_transfer(
                sender, &recipient, AMOUNT, BUDGET, 1000, gas, TOKEN, tokens, last, draw,
            )
        };
        let merged = [coin(0x44, 8, 1), coin(0x55, 9, 1)];
        for case in fixture["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let prepared = match name {
                "sui" => sui(&[], draw(AMOUNT + BUDGET, 0)),
                "sui_topped_up" => sui(&[coin(0x33, 7, 100_000_000)], draw(33_456_789, 0)),
                "token" => token(&[], &[], draw(BUDGET, AMOUNT)),
                "token_topped_up" => token(
                    &[coin(0x33, 7, BUDGET)],
                    &[coin(0x44, 8, 60_000_000), coin(0x55, 9, 60_000_000)],
                    draw(0, 3_456_789),
                ),
                "merge" => prepare_coin_merge(
                    sender,
                    5_000_000,
                    1000,
                    &[coin(0x33, 7, 1_000_000)],
                    &merged,
                    last,
                    draw(4_000_000, 0),
                ),
                "stake" => prepare_staking_data(
                    sender,
                    Some(&recipient),
                    2_000_000_000,
                    None,
                    BUDGET,
                    1000,
                    &[],
                    last,
                    draw(2_010_000_000, 0),
                ),
                other => panic!("no builder for {other}"),
            }
            .unwrap();
            assert_eq!(hex::encode(&prepared.bytes), case["raw"], "{name}");
            assert_eq!(
                prepared.transaction_digest(),
                case["transaction_digest"],
                "{name}"
            );
            // Built in another epoch with a nonce of its own, it is the same
            // transaction once it is dated as this one.
            let mut other = prepared.clone();
            other
                .bytes
                .truncate(other.bytes.len() - other.gas_data().len());
            other.last_epoch = Some(20);
            let later = other.draw.as_mut().unwrap();
            (later.first_epoch, later.nonce) = (19, 7);
            other.bytes.extend(other.gas_data());
            assert_ne!(other.bytes, prepared.bytes, "{name}");
            assert_eq!(other.dated_as(&prepared).bytes, prepared.bytes, "{name}");
            assert_eq!(prepared.sign(&key).unwrap().1, case["signature"], "{name}");
        }

        // A draw that falls short, one of a coin the transaction does not
        // send, and one dated apart from its transaction are refused, and a
        // draw of nothing is none.
        assert!(sui(&[], draw(AMOUNT + BUDGET - 1, 0)).is_err());
        assert!(sui(&[], draw(AMOUNT + BUDGET, 1)).is_err());
        assert!(token(&[], &[], draw(BUDGET, AMOUNT - 1)).is_err());
        assert!(token(&[], &[], draw(BUDGET - 1, AMOUNT)).is_err());
        assert!(
            prepare_transfer(
                sender,
                &recipient,
                AMOUNT,
                BUDGET,
                1000,
                &[],
                Some(12),
                draw(AMOUNT + BUDGET, 0),
            )
            .is_err()
        );
        assert_eq!(draw(0, 0), None);
    }

    /// Both merges, and a cancel, exactly as the Sui SDK builds and signs
    /// them.
    #[test]
    fn coin_merges_match_the_official_sdk() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/sui-merge.json")).unwrap();
        let key = Ed25519Seed::from_hex(fixture["seed"].as_str().unwrap()).unwrap();
        let sender = fixture["sender"].as_str().unwrap();
        let coin = |id, version| GasCoin {
            id: [id; 32],
            version,
            digest: [0; 32],
            balance: 4_000_000,
        };
        for vector in fixture["vectors"].as_array().unwrap() {
            let prepared = match vector["name"].as_str().unwrap() {
                "token" => prepare_coin_merge(
                    sender,
                    5_000_000,
                    1000,
                    &[GasCoin {
                        balance: 9_000_000,
                        ..coin(0x33, 7)
                    }],
                    &[coin(0x44, 8), coin(0x55, 9), coin(0x66, 10)],
                    Some(11),
                    None,
                ),
                "cancel" => prepare_coin_merge(
                    sender,
                    3_000_000,
                    1000,
                    &[coin(0x33, 7)],
                    &[],
                    Some(12),
                    None,
                ),
                _ => prepare_coin_merge(
                    sender,
                    5_000_000,
                    1000,
                    &[coin(0x33, 7), coin(0x44, 8), coin(0x55, 9)],
                    &[],
                    Some(11),
                    None,
                ),
            }
            .unwrap();
            assert_eq!(
                hex::encode(&prepared.bytes),
                vector["raw"].as_str().unwrap()
            );
            assert_eq!(
                prepared.transaction_digest(),
                vector["transaction_digest"].as_str().unwrap()
            );
            assert_eq!(
                prepared.sign(&key).unwrap().1,
                vector["signature"].as_str().unwrap()
            );
        }
        // One object is not a merge; gas must cover the budget; an object
        // cannot be both gas and merged.
        assert!(
            prepare_coin_merge(
                sender,
                1_000_000,
                1000,
                &[coin(0x33, 7)],
                &[coin(0x44, 8)],
                None,
                None,
            )
            .is_err()
        );
        assert!(
            prepare_coin_merge(
                sender,
                5_000_000,
                1000,
                &[coin(0x33, 7)],
                &[coin(0x44, 8), coin(0x55, 9)],
                None,
                None,
            )
            .is_err()
        );
        assert!(
            prepare_coin_merge(
                sender,
                1_000_000,
                1000,
                &[coin(0x33, 7)],
                &[coin(0x33, 7), coin(0x55, 9)],
                None,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn coin_transfers_match_official_sdk_for_single_and_merged_inputs() {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/token-send-vectors.json"))
                .unwrap();
        let key = Ed25519Seed::from_hex(&hex::encode([1u8; 32])).unwrap();
        let coin = |id, version, balance| GasCoin {
            id: [id; 32],
            version,
            digest: [0; 32],
            balance,
        };
        let gas = [coin(0x33, 7, 10000000)];
        for vector in fixtures["sui"].as_array().unwrap() {
            let tokens = if vector["count"] == 1 {
                vec![coin(0x44, 8, 123456789)]
            } else {
                vec![coin(0x44, 8, 60000000), coin(0x55, 9, 70000000)]
            };
            let prepared = prepare_coin_transfer(
                vector["sender"].as_str().unwrap(),
                &format!("0x{}", "22".repeat(32)),
                123456789,
                10000000,
                1000,
                &gas,
                TOKEN,
                &tokens,
                Some(11),
                None,
            )
            .unwrap();
            assert_eq!(
                hex::encode(&prepared.bytes),
                vector["raw"].as_str().unwrap()
            );
            assert_eq!(prepared.objects.len(), 1 + tokens.len());
            assert_eq!(
                prepared.transaction_digest(),
                vector["transaction_digest"].as_str().unwrap()
            );
            assert_eq!(
                prepared.sign(&key).unwrap().1,
                vector["signature"].as_str().unwrap()
            );
        }
        let sender = fixtures["sui"][0]["sender"].as_str().unwrap();
        assert!(
            prepare_coin_transfer(
                sender, sender, 1, 10000000, 1000, &gas, TOKEN, &gas, None, None,
            )
            .is_err()
        );
        assert!(
            prepare_coin_transfer(
                sender,
                sender,
                200000000,
                10000000,
                1000,
                &gas,
                TOKEN,
                &[coin(0x44, 8, 1)],
                None,
                None,
            )
            .is_err()
        );
    }
}
