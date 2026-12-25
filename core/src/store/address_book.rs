//! Saved recipients and the commands that change them.

use serde::{Deserialize, Serialize};

use super::state::{ResidentState, StateCommand, StateEvent};

/// A saved recipient.
///
/// `address` is stored already normalized for its chain: the spelling a send
/// to it uses. Two entries are the same recipient when they name one account
/// (`send::flow::account_spelling`). A case-insensitive match would merge
/// distinct base58 addresses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, uniffi::Record)]
#[serde(rename_all = "camelCase")]
pub struct AddressBookEntry {
    pub id: String,
    pub name: String,
    pub chain_id: crate::registry::Chain,
    pub address: String,
    pub note: String,
}

/// Why an address-book entry was refused. Front ends map these to their own
/// wording; the decision itself is core's.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, uniffi::Enum)]
#[serde(rename_all = "camelCase")]
pub enum AddressBookRejection {
    EmptyName,
    InvalidAddress,
    /// No one can spend what the address receives
    /// (`Chain::unspendable_addresses`), so no send pays it.
    UnspendableAddress,
    /// An entry names the same account on the same network, in this spelling
    /// or another.
    DuplicateAddress,
}

/// Whether the account `address` names on `chain_id` is already saved.
fn address_book_contains(
    state: &ResidentState,
    chain_id: crate::registry::Chain,
    address: &str,
) -> bool {
    let account = |address: &str| crate::send::flow::account_spelling(chain_id, address);
    let named = account(address);
    state
        .address_book
        .iter()
        .any(|entry| entry.chain_id == chain_id && account(&entry.address) == named)
}

/// Apply a address book command; `reduce_state_in_place` routes only these here.
pub(super) fn reduce(
    state: &mut ResidentState,
    command: StateCommand,
    events: &mut Vec<StateEvent>,
) {
    match command {
        StateCommand::AddAddressBookEntry {
            name,
            chain_id,
            address,
            note,
        } => {
            let name = name.trim().to_string();
            let address = crate::send::flow::normalize_address(chain_id, &address);

            // Refusals are reported, not silently dropped: a front end that
            // ignored the result would otherwise show a saved contact that was
            // never saved.
            let rejection = if name.is_empty() {
                Some(AddressBookRejection::EmptyName)
            } else if !crate::send::flow::is_valid_send_address(chain_id, address.clone()) {
                Some(AddressBookRejection::InvalidAddress)
            } else if crate::send::flow::refuse_unspendable(chain_id, &address).is_err() {
                Some(AddressBookRejection::UnspendableAddress)
            } else if address_book_contains(state, chain_id, &address) {
                Some(AddressBookRejection::DuplicateAddress)
            } else {
                None
            };

            match rejection {
                Some(reason) => events.push(StateEvent::AddressBookRejected { reason }),
                None => {
                    // Newest first: the list is a recency-ordered shortlist,
                    // not an archive.
                    let id = super::new_id();
                    state.address_book.insert(
                        0,
                        AddressBookEntry {
                            id: id.clone(),
                            name,
                            chain_id,
                            address,
                            note: note.trim().to_string(),
                        },
                    );
                    events.push(StateEvent::AddressBookEntryAdded { id });
                }
            }
        }
        StateCommand::RenameAddressBookEntry { id, name } => {
            let name = name.trim().to_string();
            if name.is_empty() {
                events.push(StateEvent::AddressBookRejected {
                    reason: AddressBookRejection::EmptyName,
                });
            } else if let Some(entry) = state.address_book.iter_mut().find(|e| e.id == id)
                && entry.name != name
            {
                entry.name = name;
                events.push(StateEvent::AddressBookEntryRenamed { id });
            }
        }
        StateCommand::RemoveAddressBookEntry { id } => {
            let before = state.address_book.len();
            state.address_book.retain(|entry| entry.id != id);
            if state.address_book.len() != before {
                events.push(StateEvent::AddressBookEntryRemoved { id });
            }
        }
        _ => unreachable!("routed by reduce_state_in_place"),
    }
}
