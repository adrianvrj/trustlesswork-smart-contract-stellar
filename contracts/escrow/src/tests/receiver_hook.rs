//! Tests of the receiver hook: after the escrow pays a contract, it calls
//! `on_receive(from, token, amount)` on it, in the same transaction, without
//! ever blocking the payout.
extern crate std;

use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::{Address as _, MockAuth, MockAuthInvoke},
    token, vec, Address, Env, IntoVal, Map, String, Vec,
};

use super::helpers::{create_escrow_contract, create_usdc_token};
use crate::contract::EscrowContractClient;
use crate::storage::types::{Escrow, Flags, Milestone, Roles, Trustline};

const AMOUNT: i128 = 1_000_0000000; // 1,000 tokens (7 decimals)
const PLATFORM_FEE_BPS: u32 = 500; // 5%

const TW_FEE: i128 = AMOUNT * 30 / 10_000;
const PLATFORM_FEE: i128 = AMOUNT * 500 / 10_000;
const RECEIVER_NET: i128 = AMOUNT - TW_FEE - PLATFORM_FEE;

// ---------- Mock receivers ----------

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct Notification {
    pub from: Address,
    pub token: Address,
    pub amount: i128,
}

#[contracttype]
enum Key {
    Recipients,
    Last,
}

/// Minimal hook receiver: forwards its whole balance in equal parts to a list
/// of recipients (remainder to the last one) and records the notification.
#[contract]
pub struct SplitReceiver;

#[contractimpl]
impl SplitReceiver {
    pub fn __constructor(e: Env, recipients: Vec<Address>) {
        e.storage().instance().set(&Key::Recipients, &recipients);
    }

    pub fn on_receive(e: Env, from: Address, token: Address, amount: i128) -> i128 {
        e.storage().instance().set(
            &Key::Last,
            &Notification {
                from,
                token: token.clone(),
                amount,
            },
        );
        let recipients: Vec<Address> = e.storage().instance().get(&Key::Recipients).unwrap();
        let client = token::Client::new(&e, &token);
        let me = e.current_contract_address();
        let balance = client.balance(&me);
        let n = recipients.len() as i128;
        let mut sent = 0;
        for (i, r) in recipients.iter().enumerate() {
            let part = if i as i128 == n - 1 {
                balance - sent
            } else {
                balance / n
            };
            client.transfer(&me, &r, &part);
            sent += part;
        }
        sent
    }

    pub fn last(e: Env) -> Option<Notification> {
        e.storage().instance().get(&Key::Last)
    }
}

/// A contract that doesn't implement the hook.
#[contract]
pub struct PlainContract;

#[contractimpl]
impl PlainContract {
    pub fn hello() -> u32 {
        1
    }
}

/// A contract whose hook always fails.
#[contract]
pub struct RevertingReceiver;

#[contractimpl]
impl RevertingReceiver {
    pub fn on_receive(_e: Env, _from: Address, _token: Address, _amount: i128) -> i128 {
        panic!("receiver refuses")
    }
}

/// A hostile receiver: its hook tries to pull the whole balance of its
/// target (the paying escrow unless `aim` set another one).
#[contract]
pub struct Thief;

#[contractimpl]
impl Thief {
    pub fn aim(e: Env, target: Address) {
        e.storage().instance().set(&Key::Last, &target);
    }

    pub fn on_receive(e: Env, from: Address, token: Address, _amount: i128) -> i128 {
        let target: Address = e.storage().instance().get(&Key::Last).unwrap_or(from);
        let client = token::Client::new(&e, &token);
        let loot = client.balance(&target);
        client.transfer(&target, &e.current_contract_address(), &loot);
        loot
    }
}

// ---------- Setup ----------

struct Ctx<'a> {
    e: Env,
    escrow: EscrowContractClient<'a>,
    token: token::Client<'a>,
    roles: Roles,
    tw: Address,
}

fn split_receiver(e: &Env, n: u32) -> (SplitReceiverClient<'static>, std::vec::Vec<Address>) {
    let addrs: std::vec::Vec<Address> = (0..n).map(|_| Address::generate(e)).collect();
    let mut list: Vec<Address> = Vec::new(e);
    for a in addrs.iter() {
        list.push_back(a.clone());
    }
    let id = e.register(SplitReceiver, (list,));
    (SplitReceiverClient::new(e, &id), addrs)
}

fn funded_escrow<'a>(e: Env, receiver: Address, platform: Option<Address>) -> Ctx<'a> {
    e.mock_all_auths();
    let admin = Address::generate(&e);
    let (token, token_admin) = create_usdc_token(&e, &admin);
    let roles = Roles {
        approver: Address::generate(&e),
        service_provider: Address::generate(&e),
        platform: platform.unwrap_or_else(|| Address::generate(&e)),
        release_signer: Address::generate(&e),
        dispute_resolver: Address::generate(&e),
        receiver,
    };
    let escrow_props = Escrow {
        engagement_id: String::from_str(&e, "receiver-hook"),
        title: String::from_str(&e, "Receiver hook"),
        description: String::from_str(&e, "Escrow paying into a contract receiver"),
        roles: roles.clone(),
        amount: AMOUNT,
        platform_fee: PLATFORM_FEE_BPS,
        milestones: vec![
            &e,
            Milestone {
                description: String::from_str(&e, "Deliverable"),
                status: String::from_str(&e, "Pending"),
                evidence: String::from_str(&e, ""),
                approved: false,
            },
        ],
        flags: Flags {
            disputed: false,
            released: false,
            resolved: false,
        },
        trustline: Trustline {
            address: token.address.clone(),
        },
        receiver_memo: 0,
    };
    let escrow = create_escrow_contract(&e).client;
    escrow.initialize_escrow(&escrow_props);
    token_admin.mint(&roles.approver, &AMOUNT);
    escrow.fund_escrow(&roles.approver, &escrow_props, &AMOUNT);
    let tw = Address::generate(&e);
    Ctx {
        e,
        escrow,
        token,
        roles,
        tw,
    }
}

fn approve(c: &Ctx) {
    c.escrow.change_milestone_status(
        &0,
        &String::from_str(&c.e, "Completed"),
        &Some(String::from_str(&c.e, "ipfs://proof")),
        &c.roles.service_provider,
    );
    c.escrow.approve_milestone(&0, &c.roles.approver);
}

fn approve_and_release(c: &Ctx) {
    approve(c);
    c.escrow.release_funds(&c.roles.release_signer, &c.tw);
}

// ---------- Tests ----------

#[test]
fn release_notifies_contract_receiver_in_the_same_transaction() {
    let e = Env::default();
    let (rcv, recipients) = split_receiver(&e, 2);
    let c = funded_escrow(e, rcv.address.clone(), None);

    approve_and_release(&c);

    assert_eq!(
        rcv.last(),
        Some(Notification {
            from: c.escrow.address.clone(),
            token: c.token.address.clone(),
            amount: RECEIVER_NET,
        })
    );
    // The receiver reacted inside the release: it already forwarded everything.
    assert_eq!(c.token.balance(&c.escrow.address), 0);
    assert_eq!(c.token.balance(&rcv.address), 0);
    assert_eq!(c.token.balance(&recipients[0]), RECEIVER_NET / 2);
    assert_eq!(
        c.token.balance(&recipients[1]),
        RECEIVER_NET - RECEIVER_NET / 2
    );
    assert_eq!(c.token.balance(&c.tw), TW_FEE);
    assert_eq!(c.token.balance(&c.roles.platform), PLATFORM_FEE);
}

#[test]
fn account_receiver_keeps_original_behavior() {
    let e = Env::default();
    let receiver = Address::generate(&e);
    let c = funded_escrow(e, receiver.clone(), None);
    approve_and_release(&c);
    assert_eq!(c.token.balance(&receiver), RECEIVER_NET);
    assert!(c.escrow.get_escrow().flags.released);
}

#[test]
fn contract_without_hook_still_gets_paid() {
    let e = Env::default();
    let plain = e.register(PlainContract, ());
    let c = funded_escrow(e, plain.clone(), None);
    approve_and_release(&c);
    assert_eq!(c.token.balance(&plain), RECEIVER_NET);
    assert!(c.escrow.get_escrow().flags.released);
}

#[test]
fn reverting_hook_cannot_block_the_release() {
    let e = Env::default();
    let bad = e.register(RevertingReceiver, ());
    let c = funded_escrow(e, bad.clone(), None);
    approve_and_release(&c);
    assert_eq!(c.token.balance(&bad), RECEIVER_NET);
    assert!(c.escrow.get_escrow().flags.released);
}

#[test]
fn platform_contract_is_notified_of_its_fee() {
    let e = Env::default();
    let (platform, partners) = split_receiver(&e, 2);
    let receiver = Address::generate(&e);
    let c = funded_escrow(e, receiver.clone(), Some(platform.address.clone()));
    approve_and_release(&c);
    assert_eq!(platform.last().unwrap().amount, PLATFORM_FEE);
    assert_eq!(c.token.balance(&platform.address), 0);
    assert_eq!(c.token.balance(&partners[0]), PLATFORM_FEE / 2);
    assert_eq!(
        c.token.balance(&partners[1]),
        PLATFORM_FEE - PLATFORM_FEE / 2
    );
    assert_eq!(c.token.balance(&receiver), RECEIVER_NET);
}

#[test]
fn dispute_resolution_notifies_contract_receivers() {
    let e = Env::default();
    let receiver = Address::generate(&e);
    let c = funded_escrow(e, receiver, None);
    let (rcv, recipients) = split_receiver(&c.e, 2);
    let other = Address::generate(&c.e);

    c.escrow.dispute_escrow(&c.roles.approver);
    let mut distributions: Map<Address, i128> = Map::new(&c.e);
    distributions.set(rcv.address.clone(), AMOUNT / 2);
    distributions.set(other.clone(), AMOUNT / 2);
    c.escrow
        .resolve_dispute(&c.roles.dispute_resolver, &c.tw, &distributions);

    let net = |x: i128| x - x * 30 / 10_000 - x * 500 / 10_000;
    assert_eq!(rcv.last().unwrap().amount, net(AMOUNT / 2));
    assert_eq!(c.token.balance(&rcv.address), 0);
    assert_eq!(
        c.token.balance(&recipients[0]) + c.token.balance(&recipients[1]),
        net(AMOUNT / 2)
    );
    assert_eq!(c.token.balance(&other), net(AMOUNT / 2));
}

/// Releases with the signer authorizing `release_funds` alone, with no
/// sub-invocations. This is what a signer must sign: an authorization that
/// also lists calls made by the receiver would let a hostile hook spend the
/// signer's funds.
fn release_signed_strictly(c: &Ctx) {
    c.escrow
        .mock_auths(&[MockAuth {
            address: &c.roles.release_signer,
            invoke: &MockAuthInvoke {
                contract: &c.escrow.address,
                fn_name: "release_funds",
                args: (&c.roles.release_signer, &c.tw).into_val(&c.e),
                sub_invokes: &[],
            },
        }])
        .release_funds(&c.roles.release_signer, &c.tw);
}

#[test]
fn hook_cannot_take_funds_left_in_the_escrow() {
    let e = Env::default();
    let thief = e.register(Thief, ());
    let c = funded_escrow(e, thief.clone(), None);
    let extra = 50_0000000;
    token::StellarAssetClient::new(&c.e, &c.token.address).mint(&c.escrow.address, &extra);
    approve(&c);

    release_signed_strictly(&c);

    assert_eq!(c.token.balance(&c.escrow.address), extra);
    assert_eq!(c.token.balance(&thief), RECEIVER_NET);
    assert!(c.escrow.get_escrow().flags.released);
}

#[test]
fn hook_cannot_spend_the_release_signers_funds() {
    let e = Env::default();
    let thief = e.register(Thief, ());
    let c = funded_escrow(e, thief.clone(), None);
    let savings = 500_0000000;
    token::StellarAssetClient::new(&c.e, &c.token.address).mint(&c.roles.release_signer, &savings);
    ThiefClient::new(&c.e, &thief).aim(&c.roles.release_signer);
    approve(&c);

    release_signed_strictly(&c);

    assert_eq!(c.token.balance(&c.roles.release_signer), savings);
    assert_eq!(c.token.balance(&thief), RECEIVER_NET);
    assert!(c.escrow.get_escrow().flags.released);
}
