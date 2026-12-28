use std::time::Duration;

use jelly_core::{AssetId, Clock, Deadline, TokenNews};

use super::PassInputs;
use super::balances::Sheet;

/// Every pass reads the history for this long after a change, however many rows come back. A row
/// listed late belongs to an earlier change and says nothing about this one.
const NEWS_WINDOW: Duration = Duration::from_secs(120);

/// What an address's balances say about the history behind them.
#[derive(Debug, Default)]
pub(super) struct News {
    sheet: Option<Sheet>,
    until: Option<Deadline>,
    tokens: TokenNews,
}

impl News {
    /// Whether the coin or the nonce changed, which `is_news_at_first` says of the first sheet.
    pub(super) fn note(
        &mut self,
        inputs: &PassInputs<'_>,
        sheet: &Sheet,
        is_news_at_first: bool,
        token_wait: Duration,
    ) -> bool {
        let last = self.sheet.replace(sheet.clone());
        let has_coin_news = last.as_ref().map_or(is_news_at_first, |last| {
            (last.native, last.nonce) != (sheet.native, sheet.nonce)
        });
        let mut has_token_news = false;
        let before = last.map_or_default(|last| last.tokens);
        let changes = before.iter().zip(&sheet.tokens);
        for (token, (before, now)) in inputs.tokens.all().iter().zip(changes) {
            has_token_news |=
                before != now && self.tokens.admit(token.asset(), token_wait, inputs.clock);
        }
        if has_coin_news || has_token_news {
            self.until = Some(inputs.clock.deadline_in(NEWS_WINDOW));
        }
        has_coin_news
    }

    pub(super) fn is_fresh(&self, clock: &dyn Clock) -> bool {
        self.until.is_some_and(|until| !until.is_expired(clock))
    }

    pub(super) fn explain(&mut self, asset: AssetId) {
        self.tokens.explain(asset);
    }
}
