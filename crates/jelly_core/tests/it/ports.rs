use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    ChainAdapter, ChainError, ChainId, Clock, CoreError, CursorStore, Deadline, EventSink,
    KeyMaterial, PinStore, SecretText, SystemClock, test_util::FakeClock,
};

const fn assert_send_sync<T: Send + Sync>() {}

const _: () = assert_send_sync::<Arc<dyn Clock>>();
const _: () = assert_send_sync::<Arc<dyn EventSink>>();
const _: () = assert_send_sync::<Arc<dyn CursorStore>>();
const _: () = assert_send_sync::<Arc<dyn PinStore>>();
const _: () = assert_send_sync::<Arc<dyn ChainAdapter>>();
const _: () = assert_send_sync::<CoreError>();
const _: () = assert_send_sync::<ChainError>();
const _: () = assert_send_sync::<KeyMaterial>();
const _: () = assert_send_sync::<SecretText>();

mod clock {
    use jelly_core::duration_millis;

    use super::{Clock as _, Deadline, Duration, FakeClock, SystemClock};

    #[test]
    fn duration_milliseconds_truncate_and_saturate() {
        assert_eq!(duration_millis(Duration::ZERO), 0);
        assert_eq!(duration_millis(Duration::from_nanos(999_999)), 0);
        assert_eq!(duration_millis(Duration::from_micros(1_999)), 1);
        assert_eq!(duration_millis(Duration::from_millis(u64::MAX)), u64::MAX);
        assert_eq!(duration_millis(Duration::MAX), u64::MAX);
    }

    #[test]
    fn wall_clock_seconds_follow_the_millisecond_reading() {
        let clock = FakeClock::default();
        assert_eq!(clock.now_secs(), Ok(1_767_225_600));
        clock.advance(Duration::from_secs(90));
        assert_eq!(clock.now_secs(), Ok(1_767_225_690));
    }

    #[test]
    fn a_deadline_counts_down_on_the_monotonic_scale() {
        let clock = FakeClock::default();
        let deadline = clock.deadline_in(Duration::from_secs(30));
        assert_eq!(deadline.remaining(&clock), Duration::from_secs(30));
        assert!(!deadline.is_expired(&clock));

        clock.advance(Duration::from_secs(20));
        assert_eq!(deadline.remaining(&clock), Duration::from_secs(10));
        assert!(!deadline.is_expired(&clock));

        clock.advance(Duration::from_secs(10));
        assert_eq!(deadline.remaining(&clock), Duration::ZERO);
        assert!(deadline.is_expired(&clock));
    }

    #[test]
    fn a_budget_beyond_the_representable_range_saturates() {
        let clock = FakeClock::default();
        clock.advance(Duration::from_millis(1));
        assert_eq!(clock.deadline_in(Duration::from_secs(u64::MAX)), Deadline::NEVER);
    }

    #[test]
    fn the_expired_deadline_has_passed_on_a_clock_that_has_not_moved() {
        let clock = FakeClock::default();
        assert_eq!(clock.elapsed_millis(), 0);
        assert!(Deadline::EXPIRED.is_expired(&clock));
        assert_eq!(Deadline::EXPIRED.remaining(&clock), Duration::ZERO);
    }

    #[test]
    fn a_pass_is_cut_off_a_grace_past_its_deadline_even_one_already_passed() {
        let clock = FakeClock::default();
        let deadline = clock.deadline_in(Duration::from_secs(30));
        assert_eq!(deadline.cutoff(&clock), Duration::from_secs(30) + Deadline::GRACE);
        clock.advance(Duration::from_secs(3600));
        assert_eq!(deadline.cutoff(&clock), Deadline::GRACE);
        assert_eq!(Deadline::EXPIRED.cutoff(&clock), Deadline::GRACE);
    }

    #[test]
    fn the_system_clock_moves_forward_only() {
        let clock = SystemClock;
        let first = clock.elapsed_millis();
        let second = clock.elapsed_millis();
        assert!(second >= first);
        clock.now_secs().unwrap();
        clock.now_millis().unwrap();
    }
}

mod builds {
    use std::collections::BTreeMap;

    use jelly_core::{
        AdapterSet, BuildRequest, ChainOutcome, KeyService, SkipReason, test_util::build_request,
    };

    use super::{ChainId, SecretText};

    #[test]
    fn a_collected_set_keeps_each_chains_reason() {
        let set: AdapterSet = [
            (ChainId::Tron, ChainOutcome::Skipped(SkipReason::NoEndpoints)),
            (ChainId::Bitcoin, ChainOutcome::Skipped(SkipReason::BuildFailed)),
        ]
        .into_iter()
        .collect();
        assert!(set.built().is_empty());
        assert!(matches!(
            set.outcome(ChainId::Bitcoin),
            Some(ChainOutcome::Skipped(SkipReason::BuildFailed))
        ));
        assert!(matches!(
            set.outcome(ChainId::Tron),
            Some(ChainOutcome::Skipped(SkipReason::NoEndpoints))
        ));
        assert!(set.adapter(ChainId::Bitcoin).is_none());
    }

    #[test]
    fn a_blank_api_key_is_no_key_and_a_key_is_trimmed() {
        let request = BuildRequest {
            api_keys: BTreeMap::from([
                (KeyService::TronGrid, SecretText::new("   ".to_owned())),
                (KeyService::Etherscan, SecretText::new("  abc  ".to_owned())),
            ]),
            ..build_request(&[ChainId::Ethereum])
        };
        request.with_api_key(KeyService::TronGrid, |key| assert_eq!(key, None));
        request.with_api_key(KeyService::Etherscan, |key| assert_eq!(key, Some("abc")));
    }

    #[test]
    fn a_chain_without_a_recorded_birthday_scans_from_height_zero() {
        let request = build_request(&[ChainId::Ethereum]);
        assert_eq!(request.restore_height(ChainId::Monero), 0);
    }
}
