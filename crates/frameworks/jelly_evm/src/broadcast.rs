use jelly_core::{RejectionKind, RetryPolicy};

/// What a node's refusal of a transaction means, or `None` for wording nobody recorded. No client
/// gives these a stable JSON-RPC error code.
///
/// Order matters. A replacement refusal also contains `underpriced`, which the fee row matches.
pub(crate) fn classify(message: &str) -> Option<(RejectionKind, RetryPolicy)> {
    let text = message.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));

    Some(
        if has(&[
            "already known",
            "alreadyknown",
            "already in the tx pool",
            "txpool: already exists",
            "duplicate transaction",
            "existing txn with same hash",
        ]) || (has(&["known transaction"]) && !has(&["unknown transaction"]))
        {
            (RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded)
        } else if has(&[
            "replacement transaction underpriced",
            "replacement fee too low",
            "gas price too low to replace",
            "could not replace existing tx",
            "replacementnotallowed",
        ]) {
            (RejectionKind::ReplacementUnderpriced, RetryPolicy::FinalEverywhere)
        } else if has(&["nonce too low", "nonce is too low", "old nonce", "oldnonce"]) {
            // The transaction itself may have used the nonce, because a gateway can deliver it
            // twice and pass on the refusal of the second copy.
            (RejectionKind::NonceTooLow, RetryPolicy::TryAnotherEndpoint)
        } else if has(&[
            "nonce too high",
            "nonce gap",
            "noncegap",
            "nonce is too high",
            "gapped-nonce",
        ]) {
            // A node that queues a future nonce answers with its hash, so this one holds nothing.
            (RejectionKind::NonceTooHigh, RetryPolicy::DidNotLand)
        } else if has(&[
            "in-flight transaction limit reached",
            "delegation authority has pending transaction",
        ]) {
            // An account delegated under EIP-7702 has one transaction pending at a time.
            (RejectionKind::TooLongMempoolChain, RetryPolicy::DidNotLand)
        } else if has(&["exceeds the configured cap"]) {
            // The node's own limit, so another node may still take it.
            (RejectionKind::Unclassified, RetryPolicy::DidNotLand)
        } else if has(&[
            "insufficient funds",
            "insufficient balance",
            "insufficientfunds",
            "insufficientbalance",
            "upfront gas cost exceeds account balance",
        ]) {
            (RejectionKind::InsufficientFunds, RetryPolicy::FinalEverywhere)
        } else if has(&[
            "intrinsic gas too low",
            "gas limit too low",
            "intrinsicgas",
            "intrinsic gas exceeds gas limit",
            "insufficient gas for floor data gas cost",
        ]) {
            (RejectionKind::GasTooLow, RetryPolicy::FinalEverywhere)
        } else if has(&[
            "fee cap less than block base fee",
            "max fee per gas less than block base fee",
            "gas price below minimum",
            "gas tip cap",
            "gasprice is less than gas price minimum",
            "gas price below configured minimum",
            "gas price below current base fee",
            "priority fee below minimum",
            "feetoolow",
            "fee too low",
            "underpriced",
        ]) {
            (RejectionKind::BelowRelayFee, RetryPolicy::FinalEverywhere)
        } else if has(&[
            "oversized data",
            "exceeds block gas limit",
            "tx too large",
            "transaction too large",
            "gas limit is too high",
            "gas limit too high",
        ]) {
            (RejectionKind::Unclassified, RetryPolicy::FinalEverywhere)
        } else if has(&["execution reverted", "always failing transaction"]) {
            (RejectionKind::Reverted, RetryPolicy::FinalEverywhere)
        } else {
            return None;
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORDED: [(&str, &str, RejectionKind, RetryPolicy); 40] = [
        (
            "geth",
            "nonce too low: address 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045, tx: 3 state: 5",
            RejectionKind::NonceTooLow,
            RetryPolicy::TryAnotherEndpoint,
        ),
        (
            "geth",
            "insufficient funds for gas * price + value: address 0xd8dA have 1000 want 2500",
            RejectionKind::InsufficientFunds,
            RetryPolicy::FinalEverywhere,
        ),
        ("geth", "already known", RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded),
        (
            "geth",
            "replacement transaction underpriced",
            RejectionKind::ReplacementUnderpriced,
            RetryPolicy::FinalEverywhere,
        ),
        ("geth", "oversized data", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
        ("geth", "nonce too high", RejectionKind::NonceTooHigh, RetryPolicy::DidNotLand),
        (
            "geth",
            "max fee per gas less than block base fee",
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        ("geth", "execution reverted", RejectionKind::Reverted, RetryPolicy::FinalEverywhere),
        (
            "erigon",
            "txpool: already exists",
            RejectionKind::AlreadyKnown,
            RetryPolicy::AlreadyLanded,
        ),
        (
            "reth",
            "transaction underpriced",
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        ("reth", "intrinsic gas too low", RejectionKind::GasTooLow, RetryPolicy::FinalEverywhere),
        (
            "bsc-geth",
            "gasprice is less than gas price minimum",
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        ("nethermind", "AlreadyKnown", RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded),
        (
            "nethermind",
            "OldNonce, Current nonce: 5, nonce of rejected tx: 3",
            RejectionKind::NonceTooLow,
            RetryPolicy::TryAnotherEndpoint,
        ),
        (
            "nethermind",
            "InsufficientFunds, Account balance: 0",
            RejectionKind::InsufficientFunds,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "in-flight transaction limit reached for delegated accounts",
            RejectionKind::TooLongMempoolChain,
            RetryPolicy::DidNotLand,
        ),
        (
            "erigon",
            "in-flight transaction limit reached for delegated account",
            RejectionKind::TooLongMempoolChain,
            RetryPolicy::DidNotLand,
        ),
        (
            "nethermind",
            "delegation authority has pending transaction",
            RejectionKind::TooLongMempoolChain,
            RetryPolicy::DidNotLand,
        ),
        (
            "geth",
            "gapped-nonce tx from delegated accounts",
            RejectionKind::NonceTooHigh,
            RetryPolicy::DidNotLand,
        ),
        (
            "erigon",
            "gapped-nonce transaction from delegated account",
            RejectionKind::NonceTooHigh,
            RetryPolicy::DidNotLand,
        ),
        (
            "geth",
            "tx fee (1.20 ether) exceeds the configured cap (1.00 ether)",
            RejectionKind::Unclassified,
            RetryPolicy::DidNotLand,
        ),
        (
            "geth",
            "insufficient gas for floor data gas cost: gas 21000, minimum needed 21400",
            RejectionKind::GasTooLow,
            RetryPolicy::FinalEverywhere,
        ),
        ("erigon", "IntrinsicGas", RejectionKind::GasTooLow, RetryPolicy::FinalEverywhere),
        (
            "besu",
            "Intrinsic gas exceeds gas limit",
            RejectionKind::GasTooLow,
            RetryPolicy::FinalEverywhere,
        ),
        ("erigon", "fee too low", RejectionKind::BelowRelayFee, RetryPolicy::FinalEverywhere),
        (
            "reth",
            "transaction priority fee below minimum required priority fee 1000000",
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "besu",
            "Gas price below configured minimum gas price",
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "besu",
            "Gas price below current base fee",
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "erigon",
            "gas limit is too high",
            RejectionKind::Unclassified,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "transaction gas limit too high (cap: 16777216, tx: 20000000)",
            RejectionKind::Unclassified,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "erigon",
            "could not replace existing tx",
            RejectionKind::ReplacementUnderpriced,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "nethermind",
            "ReplacementNotAllowed",
            RejectionKind::ReplacementUnderpriced,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "besu",
            "Upfront gas cost exceeds account balance",
            RejectionKind::InsufficientFunds,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "erigon",
            "existing txn with same hash",
            RejectionKind::AlreadyKnown,
            RetryPolicy::AlreadyLanded,
        ),
        (
            "bor",
            "transaction gas price below minimum: gas tip cap 1, minimum needed 25000000000",
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "arbitrum",
            "max fee per gas less than block base fee: address 0x5041ed759Dd4aFc3a72b8192C143F72f4724081A, maxFeePerGas: 1, baseFee: 2",
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "insufficient funds for transfer",
            RejectionKind::InsufficientFunds,
            RetryPolicy::FinalEverywhere,
        ),
        ("besu", "Known transaction", RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded),
        (
            "optimism",
            "FEE_TOO_LOW: replacement transaction underpriced",
            RejectionKind::ReplacementUnderpriced,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "optimism",
            "ALREADY_EXISTS: already known",
            RejectionKind::AlreadyKnown,
            RetryPolicy::AlreadyLanded,
        ),
    ];

    #[test]
    fn every_recorded_wording_resolves_to_one_kind_and_one_policy() {
        let misread: Vec<_> = RECORDED
            .into_iter()
            .map(|(client, message, kind, retry)| (client, message, Some((kind, retry))))
            .filter(|(_, message, expected)| classify(message) != *expected)
            .collect();
        assert!(misread.is_empty(), "{misread:#?}");
        assert_eq!(classify("some brand new client wording"), None);
    }

    #[test]
    fn bug_a_refusal_that_calls_the_transaction_unknown_is_not_read_as_already_known() {
        assert_eq!(
            classify("unknown transaction type"),
            None,
            "the node took nothing, so the send must not be reported as sent"
        );
        assert_eq!(
            classify("known transaction: 0x5c50"),
            Some((RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded))
        );
    }
}
