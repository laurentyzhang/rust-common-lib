//! Reads a chain's genesis accounts from a genesis file in the geth and OP `genesis.json` format.

use std::io::Error;
use std::path::Path;

use alloy_evm::revm::state::{Account, AccountInfo, Bytecode, EvmState, EvmStorageSlot};
use alloy_genesis::Genesis;
use alloy_primitives::U256;

/// Reads the `alloc` of the genesis file at `path` as one batch's changes. Storage is taken as
/// native slots. Every account is touched, so an empty one stays absent.
pub fn load(path: impl AsRef<Path>) -> Result<EvmState, Error> {
    let genesis: Genesis =
        serde_json::from_str(&std::fs::read_to_string(path)?).map_err(Error::other)?;
    let accounts = genesis.alloc.into_iter().map(|(address, entry)| {
        let mut info = AccountInfo {
            balance: entry.balance,
            nonce: entry.nonce.unwrap_or_default(),
            ..Default::default()
        };
        if let Some(code) = entry.code {
            let code = Bytecode::new_raw(code);
            info.code_hash = code.hash_slow();
            info.code = Some(code);
        }
        let mut account = Account::from(info);
        account.mark_touch();
        for (slot, value) in entry.storage.unwrap_or_default() {
            account.storage.insert(
                U256::from_be_bytes(slot.0),
                EvmStorageSlot::new_changed(
                    U256::ZERO,
                    U256::from_be_bytes(value.0),
                    Default::default(),
                ),
            );
        }
        (address, account)
    });
    Ok(accounts.collect())
}
