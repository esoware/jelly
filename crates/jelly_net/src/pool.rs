use std::collections::{HashMap, VecDeque};
use std::error::Error as _;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    ChainId, Clock, Deadline, EndpointAttempt, EndpointLabel, Transport, duration_millis,
};
use parking_lot::Mutex;
use tokio::time::sleep;

use crate::connect::{Connect, Identity};
use crate::endpoint::{Endpoint, EndpointOrigin};
use crate::error::{NetError, within};
use crate::health::HealthClass;
use crate::http::CONNECT_TIMEOUT;
use crate::pacer::Refusal;
use crate::runtime::NetRuntime;

const TARGET: &str = "jelly::net::pool";

/// How long a walk that has an answer to settle for sleeps for a better one. It outlasts the first
/// cooldowns of an endpoint that just failed, but not those of one that is down.
const SETTLE_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The error is the endpoint's answer.
    Accept,
    Rotate,
    /// The endpoint can't serve this request.
    Skip,
    /// Every endpoint would refuse this request.
    Fail,
}

/// What a walk settles for once every endpoint has fallen short.
#[derive(Debug)]
pub struct BestAnswer<T>(Mutex<Option<(u64, T)>>);

impl<T> Default for BestAnswer<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T> BestAnswer<T> {
    /// Keeps the highest ranked, and the first of equals. The attempt has to return the error,
    /// which takes the pool to the next endpoint.
    #[must_use]
    pub fn set_aside(&self, endpoint: &EndpointLabel, rank: u64, answer: T) -> NetError {
        let mut best = self.0.lock();
        if best.as_ref().is_none_or(|(known, _)| *known < rank) {
            *best = Some((rank, answer));
        }
        NetError::set_aside(endpoint, "another endpoint may have a better answer")
    }

    pub fn settle(self, answered: Result<T, NetError>) -> Result<T, NetError> {
        answered.or_else(|error| self.0.into_inner().map(|(_, answer)| answer).ok_or(error))
    }
}

/// Declaration order is preference order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Standing {
    Preferred,
    Fallback,
    Excluded,
}

const fn everywhere(_endpoint: &Endpoint) -> Standing {
    Standing::Preferred
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeoutPolicy {
    pub connect: Duration,
    pub per_attempt: Duration,
    pub walk: Duration,
    pub floor: Duration,
}

impl TimeoutPolicy {
    const DEFAULT: Self = Self {
        connect: CONNECT_TIMEOUT,
        per_attempt: Duration::from_secs(15),
        walk: Duration::from_secs(45),
        floor: Duration::from_millis(250),
    };

    /// Monero daemon block scans and output distribution calls are slow.
    const SLOW: Self = Self {
        per_attempt: Duration::from_secs(30),
        walk: Duration::from_secs(90),
        ..Self::DEFAULT
    };

    pub const fn for_transport(transport: Transport) -> Self {
        match transport {
            Transport::MoneroRpc => Self::SLOW,
            Transport::ElectrumSsl
            | Transport::HttpJsonrpc
            | Transport::WsJsonrpc
            | Transport::Blockbook
            | Transport::TronHttp
            | Transport::FeeApi
            | Transport::HistoryApi => Self::DEFAULT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rotation {
    Failover,
    Once,
}

enum Admission<C> {
    Verified { connection: Option<Arc<C>> },
    Disqualified { expected: String, found: String },
}

impl<C> Admission<C> {
    fn refusal(&self, endpoint: &Endpoint) -> Option<NetError> {
        match self {
            Self::Verified { .. } => None,
            Self::Disqualified { expected, found } => Some(NetError::WrongNetwork {
                endpoint: endpoint.label().clone(),
                expected: expected.clone(),
                found: found.clone(),
            }),
        }
    }
}

enum Failed {
    /// Bypasses the classifier. It judges the caller's request, and a host that hasn't
    /// proved its network can't answer one.
    Rotate(NetError),
    /// The connection didn't open, so the request never went out.
    Dial(NetError),
    /// The request may have reached the endpoint.
    Request(NetError),
}

pub struct Pool<C> {
    runtime: Arc<NetRuntime>,
    chain: ChainId,
    transport: Transport,
    timeouts: TimeoutPolicy,
    endpoints: Vec<Endpoint>,
    connector: Arc<dyn Connect<C>>,
    admissions: Mutex<HashMap<String, Admission<C>>>,
}

impl<C> fmt::Debug for Pool<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pool")
            .field("chain", &self.chain)
            .field("transport", &self.transport)
            .field("timeouts", &self.timeouts)
            .field("endpoints", &self.endpoints.len())
            .finish_non_exhaustive()
    }
}

impl<C: Send + Sync + 'static> Pool<C> {
    pub(crate) fn new(
        runtime: Arc<NetRuntime>,
        chain: ChainId,
        transport: Transport,
        connector: Arc<dyn Connect<C>>,
        endpoints: Vec<Endpoint>,
    ) -> Self {
        Self {
            runtime,
            chain,
            transport,
            timeouts: TimeoutPolicy::for_transport(transport),
            endpoints,
            connector,
            admissions: Mutex::new(HashMap::new()),
        }
    }

    pub const fn chain(&self) -> ChainId {
        self.chain
    }

    pub fn endpoints(&self) -> &[Endpoint] {
        &self.endpoints
    }

    pub async fn call<T, F, Fut>(
        &self,
        operation: &'static str,
        classify: fn(&NetError) -> Outcome,
        f: F,
    ) -> Result<T, NetError>
    where
        T: Send,
        F: Fn(Arc<C>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, NetError>> + Send,
    {
        self.walk(operation, classify, everywhere, Rotation::Failover, f).await
    }

    pub async fn call_ranked<T, F, Fut>(
        &self,
        operation: &'static str,
        classify: fn(&NetError) -> Outcome,
        standing: impl Fn(&Endpoint) -> Standing + Send,
        f: F,
    ) -> Result<T, NetError>
    where
        T: Send,
        F: Fn(Arc<C>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, NetError>> + Send,
    {
        self.walk(operation, classify, standing, Rotation::Failover, f).await
    }

    /// A failed send leaves its outcome unknown. The caller checks by txid, then resends
    /// the same bytes or gives up.
    ///
    /// An endpoint that never took the bytes doesn't count as the one attempt, so a failed dial
    /// or identity check moves on to the next one.
    pub async fn broadcast_once<T, F, Fut>(
        &self,
        operation: &'static str,
        classify: fn(&NetError) -> Outcome,
        f: F,
    ) -> Result<T, NetError>
    where
        T: Send,
        F: Fn(Arc<C>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, NetError>> + Send,
    {
        self.walk(operation, classify, everywhere, Rotation::Once, f).await
    }

    pub async fn call_at<T, F, Fut>(
        &self,
        url: &str,
        operation: &'static str,
        classify: fn(&NetError) -> Outcome,
        f: F,
    ) -> Result<T, NetError>
    where
        T: Send,
        F: Fn(Arc<C>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, NetError>> + Send,
    {
        let refusal = self
            .endpoints
            .iter()
            .find(|endpoint| endpoint.url() == url)
            .and_then(|endpoint| self.admissions.lock().get(url)?.refusal(endpoint));
        if let Some(error) = refusal {
            return Err(error);
        }
        let standing = |endpoint: &Endpoint| {
            if endpoint.url() == url { Standing::Preferred } else { Standing::Excluded }
        };
        self.walk(operation, classify, standing, Rotation::Once, f).await
    }

    pub async fn broadcast_once_ranked<T, F, Fut>(
        &self,
        operation: &'static str,
        classify: fn(&NetError) -> Outcome,
        standing: fn(&Endpoint) -> Standing,
        f: F,
    ) -> Result<T, NetError>
    where
        T: Send,
        F: Fn(Arc<C>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, NetError>> + Send,
    {
        self.walk(operation, classify, standing, Rotation::Once, f).await
    }

    async fn walk<T, F, Fut>(
        &self,
        operation: &'static str,
        classify: fn(&NetError) -> Outcome,
        standing: impl Fn(&Endpoint) -> Standing + Send,
        rotation: Rotation,
        f: F,
    ) -> Result<T, NetError>
    where
        T: Send,
        F: Fn(Arc<C>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, NetError>> + Send,
    {
        let mut queue = self.ordered(standing);
        if queue.is_empty() {
            return Err(NetError::NoEndpoints { chain: self.chain });
        }
        let deadline = self.clock().deadline_in(self.timeouts.walk);
        let mut sleep_left = self.timeouts.walk;
        let mut pin_wait_left = self.timeouts.per_attempt;
        let mut attempts: Vec<EndpointAttempt> = Vec::new();
        let mut has_sent = false;
        let mut ready_in: Option<Duration>;

        loop {
            let mut paced: VecDeque<&Endpoint> = VecDeque::new();
            ready_in = None;
            let mut is_pin_short_of_tokens = false;
            while let Some(endpoint) = queue.pop_front() {
                if has_sent && rotation == Rotation::Once {
                    break;
                }
                if deadline.remaining(self.clock()) < self.timeouts.floor {
                    break;
                }
                if self.is_disqualified(endpoint) {
                    continue;
                }
                // Our own pacing is no failure of the pin, so no other host learns of the request.
                if is_pin_short_of_tokens
                    && endpoint.origin() != EndpointOrigin::Pinned
                    && let Some(wait) = ready_in
                    && let Some(left) = pin_wait_left.checked_sub(wait)
                {
                    pin_wait_left = left;
                    queue.push_front(endpoint);
                    break;
                }
                let permit = match self.runtime.pacer().try_acquire(endpoint.url()) {
                    Ok(permit) => permit,
                    Err(Refusal { wait, is_short_of_tokens }) => {
                        ready_in = Some(ready_in.map_or(wait, |current| current.min(wait)));
                        is_pin_short_of_tokens |=
                            is_short_of_tokens && endpoint.origin() == EndpointOrigin::Pinned;
                        paced.push_back(endpoint);
                        continue;
                    }
                };
                let turn = deadline.min(self.clock().deadline_in(self.timeouts.per_attempt));
                let started_millis = self.clock().elapsed_millis();
                let result = self.attempt(endpoint, turn, &f).await;
                drop(permit);
                let (outcome, error) = match result {
                    Ok(value) => {
                        self.credit(endpoint, started_millis);
                        return Ok(value);
                    }
                    Err(Failed::Rotate(error)) => (Outcome::Rotate, error),
                    Err(Failed::Dial(error)) => (classify(&error), error),
                    Err(Failed::Request(error)) => {
                        has_sent |= !error.is_unsent();
                        let outcome = if let NetError::PassedOver { has_answer, .. } = error {
                            if has_answer {
                                sleep_left = sleep_left.min(SETTLE_WAIT);
                            }
                            Outcome::Skip
                        } else {
                            classify(&error)
                        };
                        (outcome, error)
                    }
                };
                match outcome {
                    Outcome::Accept => {
                        self.credit(endpoint, started_millis);
                        return Err(error);
                    }
                    Outcome::Fail => return Err(error),
                    Outcome::Rotate => attempts.push(self.penalize(endpoint, operation, &error)),
                    Outcome::Skip => attempts.push(EndpointAttempt::new(
                        endpoint.label().clone(),
                        error.kind(),
                        reason(&error),
                    )),
                }
            }

            // Time asleep counts against the walk even on a clock that doesn't see it.
            let Some(wait) = ready_in else { break };
            let left = deadline.remaining(self.clock()).min(sleep_left);
            if (has_sent && rotation == Rotation::Once)
                || left.saturating_sub(wait) < self.timeouts.floor
            {
                break;
            }
            sleep(wait).await;
            sleep_left -= wait;
            paced.append(&mut queue);
            queue = paced;
        }

        if attempts.is_empty() {
            let ready_in_millis = ready_in.map(duration_millis);
            tracing::debug!(
                target: TARGET,
                chain = self.chain.as_str(),
                operation,
                ready_in_millis,
                "no endpoint was ready, so nothing was sent"
            );
            return Err(NetError::NoneReady { chain: self.chain, operation });
        }
        let reasons: Vec<&str> = attempts.iter().map(|attempt| attempt.message.as_str()).collect();
        tracing::warn!(
            target: TARGET,
            chain = self.chain.as_str(),
            operation,
            attempts = attempts.len(),
            reasons = %reasons.join("; "),
            "no endpoint answered"
        );
        Err(NetError::AllFailed { chain: self.chain, operation, attempts, has_sent })
    }

    async fn attempt<T, F, Fut>(
        &self,
        endpoint: &Endpoint,
        turn: Deadline,
        f: &F,
    ) -> Result<T, Failed>
    where
        F: Fn(Arc<C>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<T, NetError>> + Send,
    {
        let connection = self.connection(endpoint, turn).await?;
        let left = turn.remaining(self.clock());
        within(endpoint.label(), left, f(connection)).await.map_err(Failed::Request)
    }

    async fn connection(&self, endpoint: &Endpoint, turn: Deadline) -> Result<Arc<C>, Failed> {
        if let Some(Admission::Verified { connection: Some(open) }) =
            self.admissions.lock().get(endpoint.url())
        {
            return Ok(Arc::clone(open));
        }
        let connection = self.dial(endpoint, turn).await?;
        if self.is_unverified(endpoint) {
            self.verify(endpoint, &connection, turn).await?;
        }
        self.admit(endpoint, &connection)?;
        Ok(connection)
    }

    /// A disqualification from a concurrent walk outlasts this walk's late confirmation.
    fn admit(&self, endpoint: &Endpoint, connection: &Arc<C>) -> Result<(), Failed> {
        let mut admissions = self.admissions.lock();
        let admission = admissions
            .entry(endpoint.url().to_owned())
            .or_insert(Admission::Verified { connection: None });
        if let Some(error) = admission.refusal(endpoint) {
            return Err(Failed::Rotate(error));
        }
        *admission = Admission::Verified { connection: Some(Arc::clone(connection)) };
        Ok(())
    }

    async fn dial(&self, endpoint: &Endpoint, turn: Deadline) -> Result<Arc<C>, Failed> {
        let budget = turn.remaining(self.clock()).min(self.timeouts.connect);
        within(endpoint.label(), budget, self.connector.connect(endpoint))
            .await
            .map_err(Failed::Dial)
    }

    async fn verify(
        &self,
        endpoint: &Endpoint,
        connection: &C,
        turn: Deadline,
    ) -> Result<(), Failed> {
        let budget = turn.remaining(self.clock());
        let identity =
            within(endpoint.label(), budget, self.connector.identify(endpoint, connection))
                .await
                .map_err(Failed::Rotate)?;
        match identity {
            Identity::Mismatch { expected, found } => {
                self.disqualify(endpoint, &expected, &found);
                Err(Failed::Rotate(NetError::WrongNetwork {
                    endpoint: endpoint.label().clone(),
                    expected,
                    found,
                }))
            }
            Identity::Confirmed { detail } => {
                tracing::debug!(
                    target: TARGET,
                    chain = self.chain.as_str(),
                    endpoint = %endpoint.label(),
                    identity = detail,
                    "endpoint identity confirmed"
                );
                Ok(())
            }
            Identity::Unchecked => Ok(()),
        }
    }

    fn credit(&self, endpoint: &Endpoint, started_millis: u64) {
        let latency_millis = self.clock().elapsed_millis() - started_millis;
        self.runtime.pacer().record_success(endpoint.url());
        self.runtime.health().record_success(endpoint, Duration::from_millis(latency_millis));
    }

    fn penalize(
        &self,
        endpoint: &Endpoint,
        operation: &'static str,
        error: &NetError,
    ) -> EndpointAttempt {
        tracing::debug!(
            target: TARGET,
            chain = self.chain.as_str(),
            operation,
            endpoint = %endpoint.label(),
            kind = error.kind().as_str(),
            "rotating to the next endpoint"
        );
        self.drop_connection(endpoint);
        self.runtime.pacer().record_failure(endpoint.url(), error.retry_after());
        self.runtime.health().record_failure(endpoint, error);
        EndpointAttempt::new(endpoint.label().clone(), error.kind(), reason(error))
    }

    /// Health beats origin, so a pin that's down can't block every request. An untried
    /// endpoint counts as healthy, so a proven fallback can't starve an unasked preferred
    /// one.
    fn ordered(&self, standing: impl Fn(&Endpoint) -> Standing) -> VecDeque<&Endpoint> {
        let mut keyed: Vec<_> = self
            .endpoints
            .iter()
            .enumerate()
            .filter_map(|(index, endpoint)| {
                let place = standing(endpoint);
                if place == Standing::Excluded {
                    return None;
                }
                let (class, latency_tier) = self.runtime.health().rank(self.chain, endpoint.url());
                let settled =
                    if class == HealthClass::Unknown { HealthClass::Healthy } else { class };
                Some(((settled, place, class, endpoint.origin(), latency_tier, index), endpoint))
            })
            .collect();
        keyed.sort_unstable_by_key(|(key, _)| *key);
        keyed.into_iter().map(|(_, endpoint)| endpoint).collect()
    }

    fn clock(&self) -> &dyn Clock {
        self.runtime.clock().as_ref()
    }

    fn is_unverified(&self, endpoint: &Endpoint) -> bool {
        !self.admissions.lock().contains_key(endpoint.url())
    }

    fn is_disqualified(&self, endpoint: &Endpoint) -> bool {
        matches!(self.admissions.lock().get(endpoint.url()), Some(Admission::Disqualified { .. }))
    }

    fn disqualify(&self, endpoint: &Endpoint, expected: &str, found: &str) {
        tracing::warn!(
            target: TARGET,
            chain = self.chain.as_str(),
            endpoint = %endpoint.label(),
            "endpoint serves another network and is disqualified for this session"
        );
        let disqualified =
            Admission::Disqualified { expected: expected.to_owned(), found: found.to_owned() };
        self.admissions.lock().insert(endpoint.url().to_owned(), disqualified);
    }

    fn drop_connection(&self, endpoint: &Endpoint) {
        if let Some(Admission::Verified { connection }) =
            self.admissions.lock().get_mut(endpoint.url())
        {
            *connection = None;
        }
    }
}

fn reason(error: &NetError) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(source) = cause {
        let message = source.to_string();
        if !message.is_empty() && !text.contains(&message) {
            text.push_str(": ");
            text.push_str(&message);
        }
        cause = source.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use jelly_core::test_util::FakeClock;

    use super::*;
    use crate::pacer::PacerPolicy;

    const URL: &str = "https://a.example";

    #[derive(Debug)]
    struct Connection;

    #[derive(Debug, Default)]
    struct RecordingConnector {
        connects: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Connect<Connection> for RecordingConnector {
        async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<Connection>, NetError> {
            self.connects.lock().push(endpoint.url().to_owned());
            Ok(Arc::new(Connection))
        }

        async fn identify(
            &self,
            _endpoint: &Endpoint,
            _connection: &Connection,
        ) -> Result<Identity, NetError> {
            Ok(Identity::Unchecked)
        }
    }

    const fn rotate(_: &NetError) -> Outcome {
        Outcome::Rotate
    }

    #[tokio::test(start_paused = true)]
    async fn a_walk_whose_endpoints_cool_down_past_its_budget_sends_nothing_and_says_so() {
        let policy = PacerPolicy {
            min_interval: Duration::from_millis(200),
            burst: 1,
            max_concurrent: 1,
            backoff_floor: Duration::from_secs(50),
            backoff_ceiling: Duration::from_secs(50),
        };
        let runtime = NetRuntime::with_pacing(Arc::new(FakeClock::default()), policy);
        let connector = Arc::new(RecordingConnector::default());
        let endpoint = Endpoint::parse(ChainId::Ethereum, Transport::HttpJsonrpc, URL)
            .expect("a canonical url");
        let pool = runtime.pool(
            ChainId::Ethereum,
            Transport::HttpJsonrpc,
            Arc::<RecordingConnector>::clone(&connector),
            vec![endpoint],
        );
        runtime.pacer().record_failure(URL, None);

        let error = pool
            .call("head", rotate, async |_connection| Ok(()))
            .await
            .expect_err("the only endpoint is cooling down");

        assert!(matches!(error, NetError::NoneReady { .. }), "{error}");
        assert!(error.is_unsent(), "{error}");
        assert!(connector.connects.lock().is_empty(), "nothing was sent");
        assert_eq!(
            runtime.health().entry(ChainId::Ethereum, URL).health.failures,
            0,
            "no endpoint's health moved"
        );
        assert!(runtime.pacer().ready_in(URL) > Duration::ZERO);
    }
}
