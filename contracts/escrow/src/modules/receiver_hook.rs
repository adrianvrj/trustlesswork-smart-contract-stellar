//! Receiver hook (proposed upstream change).
//!
//! SEP-41 transfers don't notify the receiver, so a contract receiver (a
//! payment router, a treasury, a payroll contract, ...) can't react to an
//! escrow payout by itself. After the escrow has moved the funds, it calls
//! `on_receive(from, token, amount)` on every contract that received them.
//!
//! Safety properties:
//! - **Backward compatible**: G-accounts and Stellar Asset Contracts are
//!   skipped; Wasm contracts that don't implement the hook just fail the
//!   `try_invoke`, which is swallowed. No storage or type change.
//! - **Non-blocking**: the hook runs with `try_invoke_contract`, so a
//!   reverting receiver can't block a release or a dispute resolution. The
//!   funds are already delivered when the hook runs.
//! - **Checks-effects-interactions**: called last, after flags are persisted
//!   and every transfer is done. Soroban also forbids re-entering the escrow.

use soroban_sdk::{Executable, Address, Env, IntoVal, InvokeError, Symbol, Val, Vec};

use crate::events::handler::ReceiverNotified;

pub const ON_RECEIVE_FN: &str = "on_receive";

/// Notifies `receiver` that it got `amount` of `token` from this escrow.
/// Returns true if the receiver implemented the hook and it succeeded.
pub fn notify_receiver(e: &Env, receiver: &Address, token: &Address, amount: i128) -> bool {
    if amount <= 0 {
        return false;
    }
    match receiver.executable() {
        Some(Executable::Wasm(_)) => {}
        _ => return false,
    }

    let args: Vec<Val> = Vec::from_array(
        e,
        [
            e.current_contract_address().into_val(e),
            token.into_val(e),
            amount.into_val(e),
        ],
    );
    let success = matches!(
        e.try_invoke_contract::<Val, InvokeError>(receiver, &Symbol::new(e, ON_RECEIVE_FN), args),
        Ok(Ok(_))
    );

    ReceiverNotified {
        receiver: receiver.clone(),
        token: token.clone(),
        amount,
        success,
    }
    .publish(e);
    success
}
