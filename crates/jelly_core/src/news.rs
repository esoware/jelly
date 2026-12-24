use std::collections::HashMap;
use std::time::Duration;

use crate::asset::AssetId;
use crate::clock::{Clock, Deadline};
use crate::token::Token;

/// Makes a token the user added news once a wait. The rereads find what it moves in between.
///
/// The balance of a rebasing or interest-bearing token, such as Aave's, can change on every pass
/// with no transfer behind it.
#[derive(Debug, Default)]
pub struct TokenNews {
    quiet_until: HashMap<AssetId, Deadline>,
}

impl TokenNews {
    /// Whether a changed balance is news. Always so for an asset Jelly ships.
    pub fn admit(&mut self, asset: AssetId, wait: Duration, clock: &dyn Clock) -> bool {
        if !matches!(asset, AssetId::Token(Token::Custom(_))) {
            return true;
        }
        let quiet_until = self.quiet_until.entry(asset).or_insert(Deadline::EXPIRED);
        if !quiet_until.is_expired(clock) {
            return false;
        }
        *quiet_until = clock.deadline_in(wait);
        true
    }

    /// Call when a transfer explains the last change, so the next one is news again.
    pub fn explain(&mut self, asset: AssetId) {
        self.quiet_until.remove(&asset);
    }
}
