use soroban_sdk::{Address, Env, Executable, IntoVal, InvokeError, Symbol, Val, Vec};

use crate::events::handler::ReceiverNotified;

/// Tells a contract receiver that this escrow just paid it, by calling
/// `on_receive(from, token, amount)` on it. Accounts and asset contracts are
/// skipped. A missing or failing hook is ignored, so it can't block a payout.
/// Must be called after all state writes and transfers.
///
/// The receiver's code runs inside the signer's transaction. It can't use the
/// escrow's funds, and it can only use the signer's authorization for calls
/// the signer explicitly signed as sub-invocations, so signers and transaction
/// builders must reject authorization entries that list unexpected calls.
pub fn notify_receiver(e: &Env, receiver: &Address, token: &Address, amount: i128) {
    if amount <= 0 || !matches!(receiver.executable(), Some(Executable::Wasm(_))) {
        return;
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
        e.try_invoke_contract::<Val, InvokeError>(receiver, &Symbol::new(e, "on_receive"), args),
        Ok(Ok(_))
    );

    ReceiverNotified {
        receiver: receiver.clone(),
        token: token.clone(),
        amount,
        success,
    }
    .publish(e);
}
