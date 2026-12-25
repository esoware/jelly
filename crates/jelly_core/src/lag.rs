/// Whether a tip is too young to be `lag_blocks` behind, which proves the height it trails wrong.
///
/// The tip of a server that is truly behind is as old as the blocks it lacks. Those can come fast
/// by chance, and the fewer they are the likelier that is. Ten have to come in a quarter of the
/// time they should take, and fewer in a smaller share of it, which each happens less than twice in
/// a thousand. A single block can come at any moment, so a lag of one proves nothing.
pub fn is_too_young_to_lag(
    lag_blocks: u32,
    tip_age_seconds: i64,
    block_interval_seconds: u32,
) -> bool {
    let lag_blocks = i64::from(lag_blocks);
    let expected_seconds = lag_blocks * i64::from(block_interval_seconds);
    tip_age_seconds.max(0) < expected_seconds * (lag_blocks.min(10) - 1) / 36
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shorter_lag_takes_a_younger_tip_to_disprove() {
        for (lag_blocks, limit_seconds) in [(2, 33), (3, 100), (7, 700), (10, 1_500), (75, 11_250)]
        {
            assert!(is_too_young_to_lag(lag_blocks, limit_seconds - 1, 600), "{lag_blocks}");
            assert!(!is_too_young_to_lag(lag_blocks, limit_seconds, 600), "{lag_blocks}");
        }
    }

    #[test]
    fn a_lag_of_one_block_or_none_is_never_disproved() {
        for lag_blocks in [0, 1] {
            for tip_age_seconds in [-600, 0, 600] {
                assert!(!is_too_young_to_lag(lag_blocks, tip_age_seconds, 600), "{lag_blocks}");
            }
        }
    }

    #[test]
    fn the_largest_lag_does_not_overflow() {
        assert!(is_too_young_to_lag(u32::MAX, 0, 600));
        assert!(!is_too_young_to_lag(u32::MAX, i64::MAX, 600));
    }
}
