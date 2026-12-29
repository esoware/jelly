use jelly_core::{
    Amount, AssetId, ChainId, RawTx, TxDirection, TxId, TxPayload, TxRecord, confirmations,
};

const TIP: u64 = 800_000;

mod formula {
    use super::{TIP, confirmations};

    #[test]
    fn an_unmined_transaction_has_no_confirmations() {
        assert_eq!(confirmations(None, TIP), 0);
        assert_eq!(confirmations(None, 0), 0);
    }

    #[test]
    fn a_transaction_at_the_tip_has_exactly_one_confirmation() {
        assert_eq!(confirmations(Some(TIP), TIP), 1);
        assert_eq!(confirmations(Some(0), 0), 1);
    }

    #[test]
    fn depth_counts_the_mining_block_itself() {
        assert_eq!(confirmations(Some(799_999), TIP), 2);
        assert_eq!(confirmations(Some(799_995), TIP), 6);
        assert_eq!(confirmations(Some(0), 5), 6);
    }

    #[test]
    fn a_height_above_the_cached_tip_counts_as_one_confirmation() {
        assert_eq!(confirmations(Some(800_001), TIP), 1);
        assert_eq!(confirmations(Some(u64::MAX), TIP), 1);
    }

    #[test]
    fn an_unreachable_depth_saturates_instead_of_wrapping() {
        assert_eq!(confirmations(Some(0), u64::MAX), u32::MAX);
    }
}

mod builder {
    use super::{Amount, AssetId, ChainId, TIP, TxDirection, TxId, TxRecord};

    #[test]
    fn confirmed_at_derives_the_count_from_the_tip_in_the_same_step() {
        let record = TxRecord::builder(
            AssetId::Native(ChainId::Litecoin),
            1,
            TxId::new(ChainId::Litecoin, "aa"),
            TxDirection::Outgoing,
            Amount::from_base_units(5),
        )
        .confirmed_at(TIP, Some(1_700_000_000), TIP)
        .build();
        assert_eq!(record.height, Some(TIP));
        assert_eq!(record.timestamp, Some(1_700_000_000));
        assert_eq!(record.confirmations, 1);
    }

    #[test]
    fn bug_a_height_the_database_cannot_hold_is_left_out() {
        for (height, is_kept) in [(i64::MAX.cast_unsigned(), true), (1 << 63, false)] {
            let record = TxRecord::builder(
                AssetId::Native(ChainId::Solana),
                1,
                TxId::new(ChainId::Solana, "aa"),
                TxDirection::Incoming,
                Amount::from_base_units(5),
            )
            .confirmed_at(height, None, TIP)
            .build();
            assert_eq!(record.height, is_kept.then_some(height));
        }
    }
}

mod opaque_bytes {
    use super::{RawTx, TxPayload};

    #[test]
    fn a_payload_reads_back_only_as_what_was_put_in_and_never_prints_it() {
        let payload = TxPayload::new(String::from("a plan"));
        assert_eq!(payload.read::<String>().map(String::as_str), Some("a plan"));
        assert_eq!(payload.read::<u32>(), None);
        assert_eq!(format!("{payload:?}"), "TxPayload(..)");
    }

    #[test]
    fn raw_bytes_report_their_length_and_not_their_contents() {
        let raw = RawTx::from_bytes(vec![0xde, 0xad]);
        assert_eq!(raw.as_bytes(), &[0xde, 0xad]);
        assert_eq!(format!("{raw:?}"), "RawTx(2 bytes)");
        assert_eq!(format!("{:?}", RawTx::from_bytes(Vec::new())), "RawTx(0 bytes)");
    }
}

mod sources {
    use jelly_core::test_util::TxRequestBuilder;

    use super::{Amount, AssetId, ChainId};

    #[test]
    fn only_a_request_from_exactly_one_address_has_a_sole_source() {
        let from = |sources: &[i64]| {
            TxRequestBuilder::new(
                7,
                "bc1qrecipient",
                AssetId::Native(ChainId::Bitcoin),
                Amount::ZERO,
            )
            .sources(sources)
            .build()
        };
        assert_eq!(from(&[7]).sole_source(), Some(7));
        assert_eq!(from(&[7, 3]).sole_source(), None);
        assert_eq!(from(&[]).sole_source(), None);
    }
}
