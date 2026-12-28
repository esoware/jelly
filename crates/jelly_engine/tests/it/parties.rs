use jelly_core::{
    Amount, AssetId, ChainId, Token, TokenId, TxDirection, TxId, TxRecord, TxRequest, TxWarning,
    TxWarningKind, WalletEvent, test_util::TxRequestBuilder,
};
use jelly_engine::{KnownParty, PreparedTx, TxEntry, TxQuery, test_util};

use crate::common::{Harness, add_synced_address, harness};

const ETHEREUM: ChainId = ChainId::Ethereum;
/// The pair of `metamask-core/packages/phishing-controller/src/address-poisoning.test.ts`.
const KNOWN: &str = "0x1234bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb5678";
const IMITATION: &str = "0x1234aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa5678";
const FIRST_UNIX_SECS: i64 = 1_700_000_000;

struct Wallet {
    harness: Harness,
    from: i64,
    chain: ChainId,
}

async fn wallet(chain: ChainId) -> Wallet {
    let harness = harness().await;
    harness.builder.install(&[chain]);
    harness.seed_wallet("parties").await;
    test_util::wait_for_pass(&harness.engine, chain, 0).await;
    let from = add_synced_address(&harness, chain).await.id;
    Wallet { harness, from, chain }
}

/// As history has it.
fn listed(chain: ChainId, address: &str) -> String {
    jelly_chains::chains().entry(chain).listed_spelling(address)
}

impl Wallet {
    fn request(&self, asset: AssetId, to: &str) -> TxRequest {
        TxRequestBuilder::new(self.from, to, asset, Amount::from_base_units(10_000)).build()
    }

    async fn prepare(&self, to: &str) -> PreparedTx {
        let request = self.request(AssetId::Native(self.chain), to);
        self.harness.engine.prepare_tx(request).await.expect("it builds")
    }

    async fn lookalike_warnings(&self, to: &str) -> Vec<TxWarning> {
        let mut warnings = self.prepare(to).await.preview.warnings;
        warnings.retain(|warning| warning.kind == TxWarningKind::AmbiguousAddress);
        warnings
    }

    /// `day` is `None` for a payment no block has.
    async fn see(
        &self,
        txid: &str,
        asset: AssetId,
        direction: TxDirection,
        party: &str,
        units: u128,
        day: Option<i64>,
    ) {
        let (id, amount) = (TxId::new(self.chain, txid), Amount::from_base_units(units));
        let record = TxRecord::builder(asset, self.from, id, direction, amount)
            .counterparty(listed(self.chain, party));
        let record = match day {
            Some(day) => record.confirmed_at(100, Some(FIRST_UNIX_SECS + day * 86_400), 100),
            None => record.seen_at(FIRST_UNIX_SECS),
        };
        let events = test_util::event_sink(&self.harness.engine);
        events.emit(WalletEvent::TxDetected(record.build())).await;
        test_util::settled(&self.harness.engine).await;
    }

    async fn row(&self, txid: &str) -> TxEntry {
        let query = TxQuery { txid: Some(txid.to_owned()), ..TxQuery::default() };
        self.harness.engine.list_txs(query).await.expect("a page").rows.remove(0)
    }
}

fn contact(name: &str) -> KnownParty {
    KnownParty { name: Some(name.to_owned()), is_own: false }
}

#[tokio::test]
async fn a_review_and_the_history_name_contacts_and_own_addresses() {
    const RAW: &str = "0:8a8627861a5dd96c9db3ce0807b122da5ed473934ce7568a5b4b1c361cbb28ae";
    let wallet = wallet(ChainId::Ton).await;
    let engine = &wallet.harness.engine;
    engine.add_contact(ChainId::Ton, RAW, None, "Alice", None).await.unwrap();
    let friendly = listed(ChainId::Ton, RAW);
    assert_ne!(friendly, RAW);
    assert_eq!(wallet.prepare(&friendly).await.payee, Some(contact("Alice")));
    let native = AssetId::Native(ChainId::Ton);
    wallet.see("rent", native, TxDirection::Outgoing, RAW, 5, Some(0)).await;
    assert_eq!(wallet.row("rent").await.party, Some(contact("Alice")));

    let own = engine.list_addresses(Some(ChainId::Ton)).await.unwrap().remove(0);
    let own_party =
        |name: Option<&str>| Some(KnownParty { name: name.map(str::to_owned), is_own: true });
    assert_eq!(wallet.prepare(&own.address).await.payee, own_party(None));
    engine.set_address_label(own.id, Some(String::from("Savings"))).await.unwrap();
    let prepared = wallet.prepare(&own.address).await;
    assert_eq!((prepared.payee, prepared.is_first_payment), (own_party(Some("Savings")), false));
    assert_eq!(
        wallet.prepare("EQAIsixsrb93f9kDyplo_bK5OdgW5r0WCcIJZdGOUG1B282S").await.payee,
        None
    );
}

#[tokio::test]
async fn an_address_that_people_share_is_named_by_its_tag() {
    const EXCHANGE: &str = "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY";
    let wallet = wallet(ChainId::Xrp).await;
    let engine = &wallet.harness.engine;
    let native = AssetId::Native(ChainId::Xrp);
    let payee = async |destination_tag| {
        let request = TxRequest { destination_tag, ..wallet.request(native, EXCHANGE) };
        engine.prepare_tx(request).await.unwrap().payee
    };
    wallet.see("deposit", native, TxDirection::Incoming, EXCHANGE, 5, Some(0)).await;
    engine.add_contact(ChainId::Xrp, EXCHANGE, Some("1"), "Mine", None).await.unwrap();
    assert_eq!(wallet.row("deposit").await.party, Some(contact("Mine")), "nobody else has it");
    engine.add_contact(ChainId::Xrp, EXCHANGE, Some("2"), "Theirs", None).await.unwrap();
    assert_eq!(wallet.row("deposit").await.party, None, "it could be either");
    assert_eq!(payee(Some(1)).await, Some(contact("Mine")));
    assert_eq!(payee(Some(2)).await, Some(contact("Theirs")));
    assert_eq!(payee(Some(3)).await, None);
    assert_eq!(payee(None).await, None, "both need a tag");
    engine.add_contact(ChainId::Xrp, EXCHANGE, None, "Exchange", None).await.unwrap();
    assert_eq!(payee(Some(3)).await, Some(contact("Exchange")));
    assert_eq!(wallet.row("deposit").await.party, Some(contact("Exchange")));
}

#[tokio::test]
async fn a_recipient_that_looks_like_a_known_address_is_warned_about() {
    let wallet = wallet(ETHEREUM).await;
    let engine = &wallet.harness.engine;
    let native = AssetId::Native(ETHEREUM);
    assert!(wallet.lookalike_warnings(IMITATION).await.is_empty());

    // A stranger can log a transfer of nothing, and a payment counts once a block has it.
    wallet.see("spoofed", native, TxDirection::Outgoing, KNOWN, 0, Some(0)).await;
    wallet.see("pending", native, TxDirection::Outgoing, KNOWN, 5, None).await;
    assert!(wallet.lookalike_warnings(IMITATION).await.is_empty());
    wallet.see("pending", native, TxDirection::Outgoing, KNOWN, 5, Some(1)).await;
    let known = listed(ETHEREUM, KNOWN);
    let [warning] = wallet.lookalike_warnings(IMITATION).await.try_into().unwrap();
    let expected = format!(
        "The recipient is another address than {known}, which you paid before, but both start and \
         end alike. Scammers create such addresses. Compare every character before you send."
    );
    assert_eq!(warning.message, expected);
    assert!(wallet.lookalike_warnings(KNOWN).await.is_empty());
    assert!(wallet.lookalike_warnings(&KNOWN.replace("bb", "BB")).await.is_empty());

    // On another network of the same family, and the closer of the two.
    let closer = KNOWN.replacen("0x1234b", "0x1234a", 1);
    engine.add_contact(ChainId::Polygon, &closer, None, "Bob", None).await.unwrap();
    let [warning] = wallet.lookalike_warnings(IMITATION).await.try_into().unwrap();
    assert!(warning.message.contains("your contact Bob"), "{}", warning.message);

    // The user really paid it, so it is no imitation any more.
    wallet.see("paid", native, TxDirection::Outgoing, IMITATION, 5, Some(2)).await;
    assert!(wallet.lookalike_warnings(IMITATION).await.is_empty());
    assert!(wallet.lookalike_warnings(KNOWN).await.is_empty());
}

/// What mytonwallet's `util/poisoningHash.test.ts` asks of its own check.
#[tokio::test]
async fn an_imitation_is_marked_in_the_history_and_the_original_never_is() {
    let wallet = wallet(ETHEREUM).await;
    let native = AssetId::Native(ETHEREUM);
    let lookalike = async |txid: &str| wallet.row(txid).await.lookalike_of;
    wallet.see("salary", native, TxDirection::Incoming, KNOWN, 500, Some(1)).await;
    assert_eq!(lookalike("salary").await, None);
    wallet.see("dust", native, TxDirection::Incoming, IMITATION, 1, Some(2)).await;
    assert_eq!(lookalike("dust").await, Some(listed(ETHEREUM, KNOWN)));
    assert_eq!(lookalike("salary").await, None, "it was seen first");
    let [warning] = wallet.lookalike_warnings(IMITATION).await.try_into().unwrap();
    assert!(warning.message.contains("which paid you before"), "{}", warning.message);
    assert!(wallet.lookalike_warnings(KNOWN).await.is_empty());

    wallet.see("refund", native, TxDirection::Outgoing, IMITATION, 5, Some(3)).await;
    assert_eq!(lookalike("refund").await, None, "the user chose where it goes");
    assert_eq!(lookalike("dust").await, None);
    assert_eq!(lookalike("salary").await, None, "it is still the one seen first");
    let [warning] = wallet.lookalike_warnings(KNOWN).await.try_into().unwrap();
    assert!(warning.message.contains("which you paid before"), "{}", warning.message);
}

#[tokio::test]
async fn a_first_payment_is_judged_by_who_gets_it_and_not_by_the_token() {
    let wallet = wallet(ETHEREUM).await;
    let engine = &wallet.harness.engine;
    let token = AssetId::Token(Token::Listed(TokenId::UsdcErc20));
    let is_first = async |to: &str| {
        engine.prepare_tx(wallet.request(token, to)).await.unwrap().is_first_payment
    };
    assert!(is_first(KNOWN).await);
    wallet.see("first", token, TxDirection::Outgoing, KNOWN, 5, None).await;
    assert!(!is_first(KNOWN).await);
    assert!(is_first(IMITATION).await);
}
