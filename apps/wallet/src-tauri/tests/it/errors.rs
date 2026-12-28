use std::fs;
use std::io;
use std::sync::Arc;

use jelly_core::{
    Amount, AssetId, ChainError, ChainId, CoreError, EndpointAttempt, EndpointLabel, ErrorCode,
    FailureKind, PhraseLength, Rejection, RejectionKind, RetryPolicy, SkipReason, SystemClock,
    TxId, WalletColor,
};
use jelly_engine::{EngineDeps, PassphraseInput, StartupError, WalletEngine, test_util};
use jelly_lib::{IpcError, IpcErrorCode, IpcErrorDetail, ShellErrorCode};
use jelly_vault::{MasterKeyStore, test_util::MemoryKeyStore};
use serde_json::Value;
use tokio::task::spawn_blocking;

use crate::common::{PASSWORD, secret};

#[test]
fn the_interface_code_is_the_domain_code_plus_the_four_shell_states() {
    assert_eq!(ShellErrorCode::COUNT, 4);
    for code in ErrorCode::ALL {
        let widened = IpcErrorCode::from(code);
        assert_eq!(
            serde_json::to_value(widened).unwrap(),
            serde_json::to_value(code).unwrap(),
            "the interface's spelling of {code:?} differs from the domain's"
        );
    }
    let shell_codes: Vec<&str> = ShellErrorCode::ALL
        .into_iter()
        .filter(|code| ErrorCode::parse(code.as_str()).is_none())
        .map(|code| {
            let widened = IpcErrorCode::Shell(code);
            assert_eq!(serde_json::to_value(widened).unwrap(), code.as_str());
            code.as_str()
        })
        .collect();
    assert_eq!(
        shell_codes,
        ["starting", "prices_unavailable", "token_search_unavailable", "panic"],
        "only these four are the shell's own"
    );
}

#[tokio::test]
async fn each_shell_code_has_its_own_constructor() {
    let panicked: Result<(), _> = spawn_blocking(|| panic!("a command's work failed")).await;
    let errors = [
        IpcError::starting(),
        IpcError::prices_unavailable(),
        IpcError::token_search_unavailable(),
        IpcError::from(panicked.expect_err("the task panicked")),
    ];
    assert_eq!(errors.map(|error| error.code), ShellErrorCode::ALL.map(IpcErrorCode::Shell));
}

#[test]
fn a_failure_with_typed_facts_carries_them_in_its_detail() {
    let funds = IpcError::from(ChainError::InsufficientFunds {
        asset: AssetId::Native(ChainId::Bitcoin),
        needed: Amount::from_base_units(2),
        available: Amount::from_base_units(1),
    });
    assert_eq!(
        funds.detail.as_deref(),
        Some(&IpcErrorDetail::InsufficientFunds {
            asset: AssetId::Native(ChainId::Bitcoin),
            needed: Amount::from_base_units(2),
            available: Amount::from_base_units(1),
        })
    );

    let down = IpcError::from(ChainError::endpoints_down(
        ChainId::Bitcoin,
        "sync",
        vec![EndpointAttempt::new(
            EndpointLabel::new("https", "node.example", Some(443)),
            FailureKind::Timeout,
            "the endpoint did not answer",
        )],
    ));
    let Some(IpcErrorDetail::EndpointsDown { chain, attempts }) = down.detail.map(|detail| *detail)
    else {
        panic!("an endpoints-down failure carries its attempts");
    };
    assert_eq!(chain, ChainId::Bitcoin);
    assert_eq!(attempts.len(), 1);
    let attempt = attempts.first().expect("one attempt");
    assert_eq!(attempt.endpoint.host(), "node.example");
    assert_eq!(attempt.kind, FailureKind::Timeout);

    let rejected = IpcError::from(ChainError::Rejected(Rejection::new(
        RejectionKind::BelowRelayFee,
        RetryPolicy::DidNotLand,
        "min relay fee not met",
    )));
    assert_eq!(
        rejected.detail.as_deref(),
        Some(&IpcErrorDetail::Rejected { rejection: RejectionKind::BelowRelayFee })
    );

    let txid = TxId::new(ChainId::Bitcoin, "sent");
    let source = Box::new(ChainError::rpc("no server answered"));
    let unresolved = IpcError::from(CoreError::Unresolved { txid: txid.clone(), source });
    assert_eq!(unresolved.code, ErrorCode::Unresolved.into());
    assert_eq!(unresolved.detail.as_deref(), Some(&IpcErrorDetail::Unresolved { txid }));

    let schema = IpcError::from(StartupError::SchemaTooNew { found: 9, supported: 1 });
    assert_eq!(schema.code, ErrorCode::Storage.into());
    assert_eq!(
        schema.detail.as_deref(),
        Some(&IpcErrorDetail::SchemaTooNew { found: 9, supported: 1 })
    );

    let protocol = IpcError::from(ChainError::protocol_too_new(ChainId::Litecoin, "1.9"));
    assert_eq!(
        protocol.detail.as_deref(),
        Some(&IpcErrorDetail::ProtocolTooNew {
            chain: ChainId::Litecoin,
            version: String::from("1.9"),
        })
    );

    let confirmation =
        IpcError::from(CoreError::ConfirmationRequired { expected: String::from("first") });
    assert_eq!(confirmation.detail, None);

    let skipped = IpcError::from(CoreError::NoAdapter {
        chain: ChainId::Solana,
        reason: Some(SkipReason::NoEndpoints),
    });
    assert_eq!(
        skipped.detail.as_deref(),
        Some(&IpcErrorDetail::NoAdapter {
            chain: ChainId::Solana,
            reason: Some(SkipReason::NoEndpoints),
        })
    );

    let invalid = IpcError::from(CoreError::invalid_input("that page token is not ours"));
    assert_eq!(invalid.detail, None);
    assert!(invalid.message.contains("that page token is not ours"));
}

#[test]
fn a_nodes_own_words_reach_neither_the_detail_nor_the_message() {
    let error = IpcError::from(ChainError::Rejected(Rejection::new(
        RejectionKind::DoubleSpend,
        RetryPolicy::FinalEverywhere,
        "txn-mempool-conflict: 0000",
    )));
    let rendered = format!("{:?}", error.detail);
    assert!(!rendered.contains("txn-mempool-conflict"), "the wording reached the detail");
    assert!(!error.message.contains("txn-mempool-conflict"), "the wording reached the message");
    assert_eq!(error.message, "Jelly could not complete the request.");
}

#[test]
fn a_storage_failure_never_names_a_file() {
    let source = io::Error::other("C:\\Users\\me\\AppData\\Roaming\\jelly\\jelly.sqlite");
    let error = IpcError::from(CoreError::storage("the wallet database", source));
    assert_eq!(error.code, ErrorCode::Storage.into());
    for fragment in [".sqlite", ":\\", "/"] {
        assert!(!error.message.contains(fragment), "{fragment} reached the message");
    }
}

#[test]
fn bug_a_locked_and_a_damaged_database_reach_the_page_in_their_own_words() {
    for (error, message) in [
        (
            StartupError::DatabaseLocked,
            "Another program is using Jelly's files. Close any other copy of Jelly and try again.",
        ),
        (StartupError::Corrupt, "The wallet database is damaged, and Jelly could not replace it."),
    ] {
        let error = IpcError::from(error);
        // The page shows the message for this code alone.
        assert_eq!(error.code, ErrorCode::InvalidInput.into());
        assert_eq!(error.message, message);
    }
}

#[tokio::test]
async fn bug_each_kind_of_vault_damage_reaches_the_page_as_its_own_code() {
    let directory = tempfile::tempdir().unwrap();
    let keystore = Arc::new(MemoryKeyStore::new());
    let deps = EngineDeps {
        data_dir: directory.path().to_path_buf(),
        clock: Arc::new(SystemClock),
        keystore: Arc::<MemoryKeyStore>::clone(&keystore),
        builder: Arc::new(test_util::NullAdapterBuilder),
        table: jelly_chains::chains(),
    };
    let engine = WalletEngine::start(test_util::config(), deps).await.unwrap().engine;
    let color = WalletColor::default();
    let password = secret(PASSWORD);
    let created = engine
        .create_seed_wallet(
            "damaged",
            color,
            password,
            PhraseLength::Twelve,
            PassphraseInput::None,
            None,
        )
        .await
        .unwrap();
    let id = created.wallet.id;
    engine.lock_wallet().await;
    let path = test_util::vault_path(directory.path(), id);
    let whole = fs::read(&path).unwrap();
    let code = async || {
        let refused = engine.unlock_wallet(id, secret(PASSWORD), None).await;
        IpcError::from(refused.expect_err("a damaged vault doesn't open")).code
    };

    fs::write(&path, &whole[..whole.len() / 2]).unwrap();
    assert_eq!(code().await, ErrorCode::VaultUnreadable.into());

    fs::remove_file(&path).unwrap();
    assert_eq!(code().await, ErrorCode::VaultMissing.into());

    let mut newer: Value = serde_json::from_slice(&whole).unwrap();
    newer["format_version"] = Value::from(4u32);
    fs::write(&path, serde_json::to_vec(&newer).unwrap()).unwrap();
    assert_eq!(code().await, ErrorCode::VaultTooNew.into());

    fs::write(&path, &whole).unwrap();
    let master = keystore.get(&id.to_string()).unwrap().expect("a master key");
    keystore.delete(&id.to_string()).unwrap();
    assert_eq!(code().await, ErrorCode::MasterKeyMissing.into());

    keystore.put(&id.to_string(), &master).unwrap();
    engine.unlock_wallet(id, secret(PASSWORD), None).await.expect("the whole vault opens");
}
