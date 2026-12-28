use std::fmt::Debug;
use std::fs;

use jelly_core::{ChainId, CoreError};
use serde_json::{Value, json};

use crate::common::{PASSWORD, harness, secret};

const CHECKSUMMED: &str = "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed";
const BAD_CHECKSUM: &str = "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAeD";
const BITCOIN: &str = "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu";
const XRP: &str = "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY";
const NOT_BITCOIN: &str = "This address belongs to Ethereum or another chain with the same format. Enter an address for Bitcoin.";

fn is_invalid(outcome: &Result<impl Debug, CoreError>, wanted: &str) -> bool {
    matches!(outcome, Err(CoreError::InvalidInput { detail }) if detail == wanted)
}

#[tokio::test]
async fn a_contact_is_saved_in_its_canonical_spelling_with_a_trimmed_name() {
    let harness = harness().await;
    harness.seed_wallet("book").await;

    let lowercase = CHECKSUMMED.to_ascii_lowercase();
    let saved = harness
        .engine
        .add_contact(ChainId::Ethereum, &format!("  {lowercase} "), None, "  Alice ", Some("  "))
        .await
        .unwrap();
    assert_eq!(saved.address, CHECKSUMMED);
    assert_eq!(saved.name, "Alice");
    assert_eq!(saved.note, None);

    let listed = harness.engine.list_contacts().await.unwrap();
    assert_eq!(listed, vec![saved]);
}

#[tokio::test]
async fn an_address_the_chain_refuses_never_reaches_the_book() {
    let harness = harness().await;
    harness.seed_wallet("strict").await;

    let typo =
        harness.engine.add_contact(ChainId::Ethereum, BAD_CHECKSUM, None, "Typo", None).await;
    assert!(
        is_invalid(&typo, "The Ethereum address checksum is incorrect. Check the address."),
        "{typo:?}"
    );
    let wrong_chain =
        harness.engine.add_contact(ChainId::Bitcoin, CHECKSUMMED, None, "Wrong", None).await;
    assert!(is_invalid(&wrong_chain, NOT_BITCOIN), "{wrong_chain:?}");
    let nameless = harness.engine.add_contact(ChainId::Bitcoin, BITCOIN, None, " ", None).await;
    assert!(is_invalid(&nameless, "Enter a name for this contact."), "{nameless:?}");

    assert!(harness.engine.list_contacts().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_same_address_on_one_chain_is_saved_once() {
    let harness = harness().await;
    harness.seed_wallet("dupes").await;
    harness.engine.add_contact(ChainId::Ethereum, CHECKSUMMED, None, "First", None).await.unwrap();

    let lowercase = CHECKSUMMED.to_ascii_lowercase();
    let again =
        harness.engine.add_contact(ChainId::Ethereum, &lowercase, None, "Second", None).await;
    assert!(matches!(again, Err(CoreError::AlreadyExists { entity: "contact" })), "{again:?}");

    harness.engine.add_contact(ChainId::Bsc, CHECKSUMMED, None, "Same key", None).await.unwrap();
}

#[tokio::test]
async fn an_edit_checks_the_new_address_against_the_saved_chain() {
    let harness = harness().await;
    harness.seed_wallet("edits").await;
    let saved =
        harness.engine.add_contact(ChainId::Bitcoin, BITCOIN, None, "Bob", None).await.unwrap();

    let refused = harness.engine.update_contact(saved.id, CHECKSUMMED, None, "Bob", None).await;
    assert!(is_invalid(&refused, NOT_BITCOIN), "{refused:?}");

    let edited = harness
        .engine
        .update_contact(saved.id, &format!(" {BITCOIN}"), None, "Robert ", Some(" Payroll "))
        .await
        .unwrap();
    assert_eq!(edited.chain, ChainId::Bitcoin);
    assert_eq!(edited.address, BITCOIN);
    assert_eq!(edited.name, "Robert");
    assert_eq!(edited.note.as_deref(), Some("Payroll"));

    harness.engine.delete_contact(saved.id).await.unwrap();
    assert!(harness.engine.list_contacts().await.unwrap().is_empty());
    let missing = harness.engine.delete_contact(saved.id).await;
    assert!(matches!(missing, Err(CoreError::NotFound { .. })), "{missing:?}");
}

#[tokio::test]
async fn each_wallet_keeps_its_own_book() {
    let harness = harness().await;
    let first = harness.seed_wallet("first").await;
    let kept =
        harness.engine.add_contact(ChainId::Bitcoin, BITCOIN, None, "Kept", None).await.unwrap();

    harness.seed_wallet("second").await;
    assert!(harness.engine.list_contacts().await.unwrap().is_empty());
    let reached = harness.engine.update_contact(kept.id, BITCOIN, None, "Taken", None).await;
    assert!(matches!(reached, Err(CoreError::NotFound { .. })), "{reached:?}");
    let removed = harness.engine.delete_contact(kept.id).await;
    assert!(matches!(removed, Err(CoreError::NotFound { .. })), "{removed:?}");

    harness.engine.unlock_wallet(first.wallet.id, secret(PASSWORD), None).await.unwrap();
    assert_eq!(harness.engine.list_contacts().await.unwrap(), vec![kept]);
}

#[tokio::test]
async fn a_locked_wallet_has_no_book_to_read_or_write() {
    let harness = harness().await;
    harness.seed_wallet("locked").await;
    let saved =
        harness.engine.add_contact(ChainId::Bitcoin, BITCOIN, None, "Hidden", None).await.unwrap();
    harness.engine.lock_wallet().await;

    assert!(matches!(harness.engine.list_contacts().await, Err(CoreError::Locked)));
    let added =
        harness.engine.add_contact(ChainId::Ethereum, CHECKSUMMED, None, "Late", None).await;
    assert!(matches!(added, Err(CoreError::Locked)), "{added:?}");
    let removed = harness.engine.delete_contact(saved.id).await;
    assert!(matches!(removed, Err(CoreError::Locked)), "{removed:?}");
}

/// Exchanges credit a TON deposit by its comment.
#[tokio::test]
async fn bug_a_contact_never_silently_loses_the_comment_its_payment_request_carries() {
    const ACCOUNT: &str = "UQDYW_1eScJVxtitoBRksvoV9cCYo4uKGWLVNIHB1JqRRyQx";
    let harness = harness().await;
    harness.seed_wallet("book").await;
    let engine = &harness.engine;

    let request = format!("ton://transfer/{ACCOUNT}?text=deposit-4711");
    let saved = engine.add_contact(ChainId::Ton, &request, None, "Exchange", None).await.unwrap();
    assert_eq!(
        (saved.address.as_str(), saved.reference.as_deref()),
        (ACCOUNT, Some("deposit-4711"))
    );

    let typed = Some(" deposit-4712 ");
    let other = engine.add_contact(ChainId::Ton, ACCOUNT, typed, "Other", None).await.unwrap();
    assert_eq!(other.reference.as_deref(), Some("deposit-4712"), "one address, two deposits");
    let again = engine.add_contact(ChainId::Ton, &request, None, "Again", None).await;
    assert!(matches!(again, Err(CoreError::AlreadyExists { .. })), "{again:?}");

    let clash = engine.update_contact(other.id, &request, typed, "Other", None).await;
    let wanted =
        "The address already includes another destination tag or comment. Clear one of them.";
    assert!(is_invalid(&clash, wanted), "{clash:?}");
    let cleared = engine.update_contact(other.id, ACCOUNT, Some(" "), "Other", None).await.unwrap();
    assert_eq!(cleared.reference, None);
}

#[tokio::test]
async fn a_reference_is_kept_only_where_a_payment_can_carry_it() {
    let harness = harness().await;
    harness.seed_wallet("book").await;
    let engine = &harness.engine;
    let refused = engine.add_contact(ChainId::Bitcoin, BITCOIN, Some("7"), "Shop", None).await;
    let wanted = "This chain has no destination tag or comment.";
    assert!(is_invalid(&refused, wanted), "{refused:?}");
    for tag in ["seven", "-1", "+1", "4294967296"] {
        let refused = engine.add_contact(ChainId::Xrp, XRP, Some(tag), "Shop", None).await;
        let wanted = "Enter a whole number from 0 to 4294967295.";
        assert!(is_invalid(&refused, wanted), "{tag}: {refused:?}");
    }
    let long = "a".repeat(1_025);
    let ton = "UQDYW_1eScJVxtitoBRksvoV9cCYo4uKGWLVNIHB1JqRRyQx";
    let refused = engine.add_contact(ChainId::Ton, ton, Some(&long), "Shop", None).await;
    assert!(is_invalid(&refused, "Use a comment of at most 1024 bytes."), "{refused:?}");
}

#[tokio::test]
async fn a_request_that_only_suggests_an_amount_is_saved_as_its_address() {
    const ADDRESS: &str = "UQDYW_1eScJVxtitoBRksvoV9cCYo4uKGWLVNIHB1JqRRyQx";
    let harness = harness().await;
    harness.seed_wallet("book").await;

    let request = format!("ton://transfer/{ADDRESS}?amount=100&text=");
    let saved =
        harness.engine.add_contact(ChainId::Ton, &request, None, "Friend", None).await.unwrap();
    assert_eq!(saved.address, ADDRESS);
}

#[tokio::test]
async fn an_xrp_contact_keeps_its_tag_in_every_form() {
    let harness = harness().await;
    harness.seed_wallet("book").await;
    let engine = &harness.engine;
    let link = format!("xrpl:{XRP}?dt=123&amount=5");
    for (address, reference, tag) in
        [(link.as_str(), None, Some("123")), (XRP, Some("0"), Some("0")), (XRP, None, None)]
    {
        let saved = engine.add_contact(ChainId::Xrp, address, reference, "Shop", None).await;
        let saved = saved.unwrap();
        assert_eq!((saved.address.as_str(), saved.reference.as_deref()), (XRP, tag));
    }
    let listed = engine.list_contacts().await.unwrap();
    assert_eq!(listed.len(), 3);
    let edited = listed.iter().find(|contact| contact.reference.as_deref() == Some("123"));
    let edited = engine.update_contact(edited.unwrap().id, XRP, Some("124"), "Shop", None).await;
    assert_eq!(edited.unwrap().reference.as_deref(), Some("124"));
}

#[tokio::test]
async fn contacts_and_labels_are_written_to_a_file_that_replaces_no_other() {
    let harness = harness().await;
    harness.seed_wallet("book").await;
    let engine = &harness.engine;
    engine.add_contact(ChainId::Ethereum, CHECKSUMMED, None, "Alice", Some("Rent")).await.unwrap();
    engine.add_contact(ChainId::Bitcoin, BITCOIN, None, "Bob", None).await.unwrap();
    engine.add_contact(ChainId::Xrp, XRP, Some("7"), "Shop", None).await.unwrap();
    let label = Some("Savings".to_owned());
    let labeled = engine.add_address(ChainId::Bitcoin, None, label).await.unwrap();
    engine.add_address(ChainId::Ethereum, None, None).await.unwrap();

    let folder = tempfile::tempdir().unwrap();
    let missing = folder.path().join("Downloads");
    let first = engine.save_contacts_file(missing.clone()).await.unwrap();
    let wanted = json!({
        "contacts": [
            { "chain": "bitcoin", "address": BITCOIN, "reference": null, "name": "Bob", "note": null },
            { "chain": "ethereum", "address": CHECKSUMMED, "reference": null, "name": "Alice", "note": "Rent" },
            { "chain": "xrp", "address": XRP, "reference": "7", "name": "Shop", "note": null },
        ],
        "labels": [{ "chain": "bitcoin", "address": labeled.address, "label": "Savings" }],
    });
    let read = |path| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
    assert_eq!(read(&first), wanted);

    fs::write(&first, b"mine").unwrap();
    let second = engine.save_contacts_file(missing).await.unwrap();
    assert_ne!(first, second);
    assert_eq!(fs::read(&first).unwrap(), b"mine");
    assert_eq!(read(&second), wanted);
}

#[tokio::test]
async fn a_locked_wallet_saves_no_contacts_file() {
    let harness = harness().await;
    harness.seed_wallet("book").await;
    harness.engine.lock_wallet().await;
    let folder = tempfile::tempdir().unwrap();
    let outcome = harness.engine.save_contacts_file(folder.path().to_path_buf()).await;
    assert!(matches!(outcome, Err(CoreError::Locked)), "{outcome:?}");
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
}
