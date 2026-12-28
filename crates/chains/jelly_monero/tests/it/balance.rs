use std::collections::BTreeMap;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainAdapter as _, ChainError, ChainId, FeeLevel, FeeSelection,
    HeldReason, SignedTx, TxPreview, TxRequest, WalletEvent,
};
use jelly_monero::{
    MoneroConfig,
    test_util::{account_balance, key_images, refusal},
};

use crate::common::{
    ChainBuilder, Harness, PRIMARY_ID, balance_updates, base_chain, bytes32, config, free_of,
    payment, reopen, row as detail, stranger, watched,
};
use crate::send::{SUBADDRESS_ID, two_funded_addresses};

const COIN: u64 = 10_000;

/// What each address was last told, as the interface has it.
#[derive(Default)]
struct Shown(BTreeMap<i64, BalanceUpdate>);

impl Shown {
    fn take(&mut self, events: &[WalletEvent]) -> usize {
        let before = self.0.clone();
        for update in balance_updates(events) {
            let is_repeated = before.get(&update.address_id) == Some(&update);
            assert!(!is_repeated, "an unchanged balance is not an event: {update:?}");
            self.0.insert(update.address_id, update);
        }
        self.0.iter().filter(|(id, update)| before.get(id) != Some(update)).count()
    }

    fn assert_adds_up(&self, harness: &Harness, case: &str) {
        let of = |part: fn(&BalanceUpdate) -> Amount| {
            Amount::from_base_units(self.0.values().map(|row| part(row).base_units()).sum())
        };
        let account = account_balance(&harness.adapter, 0);
        assert_eq!(of(|row| row.balance), account.total(), "{case}: the addresses' balances");
        assert_eq!(of(free_of), account.spendable(), "{case}: what is free of them");
    }
}

fn row(id: i64, balance: u64) -> BalanceUpdate {
    BalanceUpdate::new(id, AssetId::Native(ChainId::Monero), Amount::from(balance))
}

fn confirming(id: i64, balance: u64, held: u64) -> BalanceUpdate {
    row(id, balance).holding(HeldReason::Confirming, Amount::from(held))
}

fn piconero(amount: Amount) -> u64 {
    u64::try_from(amount.base_units()).expect("a small amount")
}

async fn show(harness: &Harness, shown: &mut Shown) -> usize {
    shown.take(&harness.sync().await.1)
}

fn serve(harness: &Harness, chain: ChainBuilder) {
    let last = chain.blocks().last().expect("a block");
    harness.node.set_tip(last.block.number() as u64);
    harness.node.serve(chain.finish());
}

async fn send(harness: &Harness, request: &TxRequest) -> (TxPreview, SignedTx) {
    let unsigned = harness.adapter.build_tx(request).await.expect("it builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).expect("it signs");
    harness.adapter.broadcast(&signed).await.expect("it broadcasts");
    (unsigned.preview, signed)
}

/// Both coins are at the primary address, and (0, 1) has a row too.
async fn funded(config: MoneroConfig) -> (Harness, Shown) {
    let harness = Harness::unsynced(config).await;
    let rows = [
        watched(PRIMARY_ID, 0, 0, &harness.primary),
        watched(SUBADDRESS_ID, 0, 1, &harness.account.address(0, 1)),
    ];
    harness.adapter.set_watch_set(&rows).await.expect("the watch set is taken");
    let mut shown = Shown::default();
    show(&harness, &mut shown).await;
    let both = [row(PRIMARY_ID, 2 * COIN), row(SUBADDRESS_ID, 0)];
    assert!(shown.0.values().eq(&both), "all of it is free: {:?}", shown.0);
    (harness, shown)
}

#[tokio::test]
async fn bug_a_payment_takes_only_what_it_costs_off_the_balance() {
    let (mut harness, mut shown) = funded(config()).await;
    let to = stranger().address(0, 0);
    let (preview, signed) = send(&harness, &payment(&to, 1_000)).await;
    let change = COIN - 1_000 - piconero(preview.fee);
    let left = COIN + change;

    show(&harness, &mut shown).await;
    assert_eq!(shown.0[&PRIMARY_ID], confirming(PRIMARY_ID, left, change), "on its way");
    shown.assert_adds_up(&harness, "on its way");

    harness.adapter = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    let mut told = Shown::default();
    show(&harness, &mut told).await;
    assert_eq!(told.0[&PRIMARY_ID], shown.0[&PRIMARY_ID], "after a restart");

    let mined = harness.tip + 1;
    for (blocks, held) in [(0, change), (8, change), (9, 0)] {
        let chain = base_chain(harness.height).landed(mined, 1, &signed);
        serve(&harness, chain.run(mined + 1, blocks, 1));
        show(&harness, &mut told).await;
        let expected = confirming(PRIMARY_ID, left, held);
        assert_eq!(told.0[&PRIMARY_ID], expected, "{blocks} blocks after its own");
        told.assert_adds_up(&harness, "in a block");
    }

    // The block goes, and the payment is on its way again.
    serve(&harness, base_chain(harness.height).run(mined, 12, 2));
    show(&harness, &mut told).await;
    assert_eq!(told.0[&PRIMARY_ID], confirming(PRIMARY_ID, left, change), "out of its block");
}

#[tokio::test]
async fn a_payment_that_fails_gives_its_coins_back_once() {
    let whole = row(PRIMARY_ID, 2 * COIN);
    let settings = || MoneroConfig { abandon_after_blocks: 5, ..config() };
    let to = stranger().address(0, 0);

    let (harness, mut shown) = funded(settings()).await;
    harness.node.refuse_with(Some(refusal("fee_too_low")));
    let unsigned = harness.adapter.build_tx(&payment(&to, 1_000)).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    harness.adapter.broadcast(&signed).await.expect_err("the node refuses it");
    assert_eq!(show(&harness, &mut shown).await, 0, "a refused one never counted");

    let (harness, mut shown) = funded(settings()).await;
    let (preview, signed) = send(&harness, &payment(&to, 1_000)).await;
    assert_eq!(show(&harness, &mut shown).await, 1);
    harness.node.forget(&bytes32(signed.txid.value()));
    harness.node.refuse_with(Some(refusal("invalid_input")));
    serve(&harness, base_chain(harness.height).run(harness.tip + 1, 6, 1));
    show(&harness, &mut shown).await;
    assert_eq!(shown.0[&PRIMARY_ID], whole, "no node has it anymore");
    assert_eq!(show(&harness, &mut shown).await, 0, "nothing comes back a second time");

    // It is mined after all.
    let mined = harness.tip + 7;
    let chain = base_chain(harness.height).run(harness.tip + 1, 6, 1);
    serve(&harness, chain.landed(mined, 1, &signed).run(mined + 1, 9, 1));
    show(&harness, &mut shown).await;
    let fee = piconero(preview.fee);
    assert_eq!(shown.0[&PRIMARY_ID], row(PRIMARY_ID, 2 * COIN - 1_000 - fee));

    let (harness, mut shown) = funded(settings()).await;
    let (_, signed) = send(&harness, &payment(&to, 1_000)).await;
    show(&harness, &mut shown).await;
    let images = key_images(&signed);
    let conflict = base_chain(harness.height).spending(harness.tip + 1, 1, [0xee; 32], &images, 90);
    serve(&harness, conflict);
    show(&harness, &mut shown).await;
    assert_eq!(shown.0[&PRIMARY_ID], row(PRIMARY_ID, COIN), "another payment took the coin");
}

#[tokio::test]
async fn a_payment_to_the_wallets_own_address_costs_only_the_fee() {
    let (harness, mut shown) = funded(config()).await;
    let own = harness.account.address(0, 1);
    let (preview, signed) = send(&harness, &payment(&own, 1_000)).await;
    let change = COIN - 1_000 - piconero(preview.fee);
    let mined = harness.tip + 1;
    for case in ["on its way", "in a block"] {
        show(&harness, &mut shown).await;
        let primary = confirming(PRIMARY_ID, COIN + change, change);
        assert_eq!(shown.0[&PRIMARY_ID], primary, "{case}");
        assert_eq!(shown.0[&SUBADDRESS_ID], confirming(SUBADDRESS_ID, 1_000, 1_000), "{case}");
        shown.assert_adds_up(&harness, case);
        serve(&harness, base_chain(harness.height).landed(mined, 1, &signed));
    }
}

/// The change goes to the primary address of the account.
#[tokio::test]
async fn a_payment_from_a_subaddress_moves_its_change_to_the_primary_address() {
    let mut harness = two_funded_addresses().await;
    let rows = [
        watched(PRIMARY_ID, 0, 0, &harness.primary),
        watched(SUBADDRESS_ID, 0, 1, &harness.account.address(0, 1)),
    ];
    harness.adapter = reopen(&harness, harness.account.clone(), harness.height, config()).await;
    harness.adapter.set_watch_set(&rows).await.unwrap();
    let mut shown = Shown::default();
    show(&harness, &mut shown).await;
    assert_eq!(shown.0[&SUBADDRESS_ID], row(SUBADDRESS_ID, 5_000));
    let before = piconero(shown.0[&PRIMARY_ID].balance);

    let mut request = payment(&stranger().address(0, 0), 1_000);
    request.from_address_ids = vec![SUBADDRESS_ID];
    request.fee = FeeSelection::Level { level: FeeLevel::Slow };
    let (preview, _) = send(&harness, &request).await;
    let change = 5_000 - 1_000 - piconero(preview.fee);
    show(&harness, &mut shown).await;
    assert_eq!(shown.0[&SUBADDRESS_ID], row(SUBADDRESS_ID, 0));
    assert_eq!(shown.0[&PRIMARY_ID], confirming(PRIMARY_ID, before + change, change));
    shown.assert_adds_up(&harness, "on its way");
}

#[tokio::test]
async fn the_maximum_and_what_is_available_are_what_is_free() {
    let (harness, mut shown) = funded(config()).await;
    let to = stranger().address(0, 0);
    send(&harness, &payment(&to, 1_000)).await;
    show(&harness, &mut shown).await;
    let free = free_of(&shown.0[&PRIMARY_ID]);
    assert_eq!(free, Amount::from(COIN), "the change is still held");

    let mut sweep = harness.request(None);
    sweep.fee = FeeSelection::Level { level: FeeLevel::Slow };
    let quote = harness.adapter.quote_fee(&sweep).await.unwrap();
    assert_eq!(quote.max_amount, free.checked_sub(quote.fee));
    let request = payment(&to, 2 * COIN - 5_000);
    let refused = harness.adapter.build_tx(&request).await.expect_err("too much of it is held");
    let ChainError::InsufficientFunds { available, .. } = refused else {
        panic!("expected a shortfall, got {refused}");
    };
    assert_eq!(available, free);

    let second = harness.adapter.build_tx(&payment(&to, 1_000)).await.unwrap().preview;
    assert_eq!(second.warnings, [], "an ordinary payment beside one on its way");
    let held = shown.0[&PRIMARY_ID].held[&HeldReason::Confirming];
    let locked = ChainId::Monero.format_amount(held);
    assert_eq!(detail(&second.details, "Still locked"), Some(locked.as_str()));
    assert_eq!(detail(&second.details, "Set aside for pending sends"), None);
}
