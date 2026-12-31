use std::collections::{HashMap, VecDeque};
use std::error::Error as _;
use std::fmt;
use std::mem::take;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use jelly_core::{
    ChainId, Clock, Deadline, EndpointAttempt, EndpointLabel, FailureKind, Transport,
    duration_millis,
};
use parking_lot::Mutex;
use tokio::time::{sleep, timeout};

use crate::connect::{Connect, Identity};
use crate::endpoint::{Endpoint, EndpointOrigin};
use crate::error::{NetError, within};
use crate::health::HealthClass;
use crate::pacer::Refusal;
use crate::proxy::PROXIED_CONNECT_TIMEOUT;
use crate::runtime::NetRuntime;

const TARGET: &str = "jelly::net::pool";

/// Outlasts the first cooldowns after a failure, but not those of an endpoint that is down.
const SETTLE_WAIT: Duration = Duration::from_secs(2);

const ATTEMPT_FLOOR: Duration = Duration::from_millis(250);

const MAX_DIALS: usize = 4;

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

#[derive(Debug)]
pub struct BestAnswer<T>(Mutex<Option<(u64, T)>>);

impl<T> Default for BestAnswer<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T> BestAnswer<T> {
    /// The attempt has to return the error, which takes the pool to the next endpoint.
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
    /// Ahead of a pin, for the endpoint an earlier answer came from.
    First,
    Preferred,
    Fallback,
    Excluded,
}

const fn everywhere(_endpoint: &Endpoint) -> Standing {
    Standing::Preferred
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeoutPolicy {
    pub per_attempt: Duration,
    pub walk: Duration,
}

impl TimeoutPolicy {
    const DEFAULT: Self =
        Self { per_attempt: Duration::from_secs(15), walk: Duration::from_secs(45) };

    /// A fee quote waits for this walk before it asks the Electrum server, which can price it too.
    const FEE: Self = Self { per_attempt: Duration::from_secs(5), walk: Duration::from_secs(10) };

    /// Monero daemon block scans and output distribution calls are slow.
    const SLOW: Self = Self { per_attempt: Duration::from_secs(30), walk: Duration::from_secs(90) };

    pub const fn for_transport(transport: Transport) -> Self {
        match transport {
            Transport::MoneroRpc => Self::SLOW,
            Transport::FeeApi => Self::FEE,
            Transport::ElectrumSsl
            | Transport::HttpJsonrpc
            | Transport::WsJsonrpc
            | Transport::Blockbook
            | Transport::TronHttp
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

#[derive(Clone, Copy)]
struct Candidate<'a> {
    endpoint: &'a Endpoint,
    standing: Standing,
}

impl Candidate<'_> {
    /// An endpoint the user set up gets its full time, and a fallback waits until nothing better is
    /// left.
    fn can_overlap(self, dialing: &[Dial<'_>]) -> bool {
        let is_shipped =
            |candidate: Candidate<'_>| candidate.endpoint.origin() == EndpointOrigin::Default;
        dialing.len() < MAX_DIALS
            && is_shipped(self)
            && dialing
                .iter()
                .all(|open| is_shipped(open.candidate) && open.candidate.standing == self.standing)
    }
}

#[derive(Clone, Copy)]
struct Dial<'a> {
    candidate: Candidate<'a>,
    turn: Deadline,
    started_millis: u64,
    /// Still open when the delay ran out. A dial that fails brings in the next one sooner.
    is_overdue: bool,
}

pub struct Pool<C> {
    runtime: Arc<NetRuntime>,
    chain: ChainId,
    transport: Transport,
    timeouts: TimeoutPolicy,
    /// How long a read waits for a shipped endpoint to connect before it dials the next one too.
    next_dial_delay: Option<Duration>,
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
            next_dial_delay: None,
            endpoints,
            connector,
            admissions: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) const fn set_next_dial_delay(&mut self, delay: Duration) {
        self.next_dial_delay = Some(delay);
    }

    pub const fn chain(&self) -> ChainId {
        self.chain
    }

    pub fn endpoints(&self) -> &[Endpoint] {
        &self.endpoints
    }

    pub fn is_cooling_down(&self, url: &str) -> bool {
        self.runtime.pacer().is_cooling_down(url)
    }

    /// The intervals of shipped endpoints are for a caller without a key.
    pub fn lift_min_intervals(&self) {
        for endpoint in &self.endpoints {
            self.runtime.pacer().set_min_interval(endpoint.url(), None);
        }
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
        standing: impl Fn(&Endpoint) -> Standing + Send,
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
        let mut queue = self.ordered(standing, rotation);
        if queue.is_empty() {
            return Err(NetError::NoEndpoints { chain: self.chain });
        }
        let deadline = self.clock().deadline_in(self.timeouts.walk);
        let mut sleep_left = self.timeouts.walk;
        let mut token_wait_left = self.timeouts.per_attempt;
        let mut attempts: Vec<EndpointAttempt> = Vec::new();
        // Counted against no endpoint until the walk shows that this computer is online.
        let mut unreached: Vec<(&Endpoint, NetError)> = Vec::new();
        let mut has_sent = false;
        let is_lone_read = rotation == Rotation::Failover && queue.len() == 1;
        let mut ready_in: Option<Duration>;
        let next_dial_delay = self.next_dial_delay.filter(|_| rotation == Rotation::Failover);
        let mut opening = FuturesUnordered::new();
        let mut dialing: Vec<Dial<'_>> = Vec::new();

        loop {
            let mut paced: VecDeque<Candidate<'_>> = VecDeque::new();
            ready_in = None;
            let mut is_one_short_of_tokens = false;
            let mut is_next_due = false;
            loop {
                while let Some(candidate) = queue.pop_front_if(|next| {
                    dialing.is_empty()
                        || (is_next_due && !is_one_short_of_tokens && next.can_overlap(&dialing))
                }) {
                    let endpoint = candidate.endpoint;
                    if has_sent && rotation == Rotation::Once {
                        break;
                    }
                    if deadline.remaining(self.clock()) < ATTEMPT_FLOOR {
                        break;
                    }
                    if self.is_disqualified(endpoint) {
                        continue;
                    }
                    // Our own pacing is no failure of an endpoint, so no other host learns of the
                    // request.
                    if is_one_short_of_tokens
                        && let Some(wait) = ready_in
                        && let Some(left) = token_wait_left.checked_sub(wait)
                    {
                        token_wait_left = left;
                        queue.push_front(candidate);
                        break;
                    }
                    let permit = match self.runtime.pacer().try_acquire(endpoint.url()) {
                        Ok(permit) => permit,
                        Err(Refusal { wait, is_short_of_tokens }) => {
                            ready_in = Some(ready_in.map_or(wait, |current| current.min(wait)));
                            is_one_short_of_tokens |= is_short_of_tokens;
                            paced.push_back(candidate);
                            continue;
                        }
                    };
                    let dial = Dial {
                        candidate,
                        turn: deadline.min(self.clock().deadline_in(self.timeouts.per_attempt)),
                        started_millis: self.clock().elapsed_millis(),
                        is_overdue: false,
                    };
                    dialing.push(dial);
                    opening.push(async move {
                        let opened = self.connection(endpoint, dial.turn).await;
                        (dial, permit, opened)
                    });
                    is_next_due = false;
                }

                let head_start = next_dial_delay.filter(|_| !is_next_due).unwrap_or(Duration::MAX);
                let Ok(finished) = timeout(head_start, opening.next()).await else {
                    is_next_due = true;
                    for open in &mut dialing {
                        open.is_overdue = true;
                    }
                    continue;
                };
                let Some((dial, permit, opened)) = finished else { break };
                let Dial { candidate, turn, started_millis, .. } = dial;
                let endpoint = candidate.endpoint;
                is_next_due = true;
                let place = dialing
                    .iter()
                    .position(|open| ptr::eq(open.candidate.endpoint, endpoint))
                    .expect("a dial is listed until it ends");
                dialing.remove(place);
                let mut silent: Vec<Dial<'_>> = Vec::new();
                let result = match opened {
                    Ok(connection) => {
                        // Nothing polls the other dials during the request, so they would time out
                        // on endpoints that are up.
                        opening.clear();
                        silent = take(&mut dialing);
                        for open in silent.iter().rev() {
                            queue.push_front(open.candidate);
                        }
                        silent.truncate(place);
                        silent.retain(|open| open.is_overdue);
                        let left = turn.remaining(self.clock());
                        within(endpoint.label(), left, f(connection)).await.map_err(Failed::Request)
                    }
                    Err(failed) => Err(failed),
                };
                drop(permit);
                let (outcome, error) = match result {
                    Ok(value) => {
                        self.blame(operation, &unreached, &silent);
                        self.credit(endpoint, started_millis);
                        return Ok(value);
                    }
                    Err(Failed::Rotate(error)) => (Outcome::Rotate, error),
                    Err(Failed::Dial(error)) => (classify(&error), error),
                    Err(Failed::Request(error @ NetError::PassedOver { has_answer, .. })) => {
                        if has_answer {
                            sleep_left = sleep_left.min(SETTLE_WAIT);
                        }
                        (Outcome::Skip, error)
                    }
                    Err(Failed::Request(error)) => {
                        has_sent |= !error.is_unsent();
                        (classify(&error), error)
                    }
                };
                match outcome {
                    Outcome::Accept => {
                        self.blame(operation, &unreached, &silent);
                        self.credit(endpoint, started_millis);
                        return Err(error);
                    }
                    Outcome::Fail => {
                        self.blame(operation, &unreached, &silent);
                        return Err(error);
                    }
                    Outcome::Rotate => {
                        // With nowhere else to go, a read asks its one endpoint a second time. A
                        // timeout has already used up the user's patience.
                        let should_ask_again = is_lone_read
                            && attempts.is_empty()
                            && matches!(
                                error.kind(),
                                FailureKind::Connect
                                    | FailureKind::Transport
                                    | FailureKind::RateLimited
                                    | FailureKind::Unavailable
                                    | FailureKind::Server
                            );
                        if is_lone_read {
                            attempts.clear();
                        }
                        let is_counted = self.penalize(endpoint, operation, started_millis, &error);
                        attempts.push(EndpointAttempt::new(
                            endpoint.label().clone(),
                            error.kind(),
                            reason(&error),
                        ));
                        if is_counted && error.kind().is_unreachable() {
                            unreached.push((endpoint, error));
                        } else if is_counted {
                            self.runtime.health().record_failure(endpoint, &error);
                        }
                        if should_ask_again {
                            sleep_left = sleep_left.min(SETTLE_WAIT);
                            queue.push_back(candidate);
                        }
                    }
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
            if (has_sent && rotation == Rotation::Once) || left.saturating_sub(wait) < ATTEMPT_FLOOR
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
        let was_asked = |endpoint: &Endpoint| {
            attempts.iter().any(|attempt| attempt.endpoint == *endpoint.label())
        };
        // Most likely this computer is offline, and none of them is at fault.
        let is_none_reached = attempts.iter().all(|attempt| attempt.kind.is_unreachable());
        if is_none_reached {
            for endpoint in &self.endpoints {
                if was_asked(endpoint) {
                    self.runtime.pacer().forgive(endpoint.url());
                }
            }
        }
        let is_every_one_asked = self
            .endpoints
            .iter()
            .all(|endpoint| was_asked(endpoint) || self.is_disqualified(endpoint));
        if !(is_none_reached && is_every_one_asked) {
            self.blame(operation, &unreached, &[]);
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
        let known = admissions.get(endpoint.url());
        if let Some(error) = known.and_then(|admission| admission.refusal(endpoint)) {
            return Err(Failed::Rotate(error));
        }
        let verified = Admission::Verified { connection: Some(Arc::clone(connection)) };
        admissions.insert(endpoint.url().to_owned(), verified);
        Ok(())
    }

    async fn dial(&self, endpoint: &Endpoint, turn: Deadline) -> Result<Arc<C>, Failed> {
        // A dialer with a direct route gives up earlier by itself.
        let budget = turn.remaining(self.clock()).min(PROXIED_CONNECT_TIMEOUT);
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
                // At a URL the user added, another network can answer by the next unlock. An
                // Electrum client asks again on every connection anyway.
                if endpoint.origin() == EndpointOrigin::Default
                    && self.transport != Transport::ElectrumSsl
                {
                    let admissions = self.admissions.lock();
                    let known = admissions.get(endpoint.url());
                    if !matches!(known, Some(Admission::Disqualified { .. })) {
                        self.runtime.record_proof(self.chain, endpoint.url());
                    }
                }
                // The check was a request too, and the permit is for one.
                let wait = self.runtime.pacer().take_turn(endpoint.url());
                // tokio rounds even an empty sleep up to its next timer tick.
                if !wait.is_zero() {
                    sleep(wait).await;
                }
                Ok(())
            }
            Identity::Unchecked => Ok(()),
        }
    }

    fn credit(&self, endpoint: &Endpoint, started_millis: u64) {
        let latency_millis = self.clock().elapsed_millis() - started_millis;
        self.runtime.pacer().record_success(endpoint.url(), started_millis);
        self.runtime.health().record_success(endpoint, Duration::from_millis(latency_millis));
    }

    /// Whether the failure counts against the endpoint's health.
    fn penalize(
        &self,
        endpoint: &Endpoint,
        operation: &'static str,
        started_millis: u64,
        error: &NetError,
    ) -> bool {
        tracing::debug!(
            target: TARGET,
            chain = self.chain.as_str(),
            operation,
            endpoint = %endpoint.label(),
            kind = error.kind().as_str(),
            "rotating to the next endpoint"
        );
        if error.kind().is_unreachable() {
            self.drop_connection(endpoint);
        }
        let is_counted = self.runtime.pacer().record_failure(
            endpoint.url(),
            started_millis,
            error.retry_after(),
        );
        // A rate limit says how often to ask, not whether the endpoint is any good.
        is_counted && error.kind() != FailureKind::RateLimited
    }

    /// `silent` were still being dialed when an endpoint dialed after them connected.
    fn blame(
        &self,
        operation: &'static str,
        unreached: &[(&Endpoint, NetError)],
        silent: &[Dial<'_>],
    ) {
        for (endpoint, error) in unreached {
            self.runtime.health().record_failure(endpoint, error);
        }
        for dial in silent {
            let endpoint = dial.candidate.endpoint;
            // A concurrent walk can have connected to it since.
            let is_connected = matches!(
                self.admissions.lock().get(endpoint.url()),
                Some(Admission::Verified { connection: Some(_) })
            );
            if is_connected {
                continue;
            }
            let waited_millis = self.clock().elapsed_millis() - dial.started_millis;
            let error = NetError::timed_out(endpoint.label(), Duration::from_millis(waited_millis));
            if self.penalize(endpoint, operation, dial.started_millis, &error) {
                self.runtime.health().record_failure(endpoint, &error);
            }
        }
    }

    /// An untried endpoint counts as healthy, so a proven fallback can't starve an unasked preferred
    /// one.
    ///
    /// So does a pin, for a read, and only its cooldown sends the read elsewhere. A broadcast goes by
    /// health, since a pin that hangs would leave its outcome unknown.
    fn ordered(
        &self,
        standing: impl Fn(&Endpoint) -> Standing,
        rotation: Rotation,
    ) -> VecDeque<Candidate<'_>> {
        let mut keyed: Vec<_> = self
            .endpoints
            .iter()
            .enumerate()
            .filter_map(|(index, endpoint)| {
                let standing = standing(endpoint);
                if standing == Standing::Excluded {
                    return None;
                }
                let (class, latency_tier) = self.runtime.health().rank(self.chain, endpoint.url());
                let is_pinned_read =
                    rotation == Rotation::Failover && endpoint.origin() == EndpointOrigin::Pinned;
                let class = if is_pinned_read { HealthClass::Healthy } else { class };
                let settled =
                    if class == HealthClass::Unknown { HealthClass::Healthy } else { class };
                let key = (settled, standing, class, endpoint.origin(), latency_tier, index);
                Some((key, Candidate { endpoint, standing }))
            })
            .collect();
        keyed.sort_unstable_by_key(|(key, _)| *key);
        keyed.into_iter().map(|(_, candidate)| candidate).collect()
    }

    fn clock(&self) -> &dyn Clock {
        self.runtime.clock().as_ref()
    }

    fn is_unverified(&self, endpoint: &Endpoint) -> bool {
        !self.admissions.lock().contains_key(endpoint.url())
            && !self.runtime.is_proven(self.chain, endpoint.url())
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
        // Under one lock, or a late confirmation could leave its proof behind.
        let mut admissions = self.admissions.lock();
        admissions.insert(endpoint.url().to_owned(), disqualified);
        self.runtime.forget_proof(self.chain, endpoint.url());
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

    #[derive(Debug)]
    struct Checked;

    #[async_trait]
    impl Connect<()> for Checked {
        async fn connect(&self, _endpoint: &Endpoint) -> Result<Arc<()>, NetError> {
            Ok(Arc::new(()))
        }

        async fn identify(
            &self,
            _endpoint: &Endpoint,
            _connection: &(),
        ) -> Result<Identity, NetError> {
            Ok(Identity::confirmed("chain id 1"))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pool_that_knows_the_network_of_an_endpoint_waits_for_no_second_turn() {
        const INTERVAL: Duration = Duration::from_millis(1_100);
        let clock = Arc::new(FakeClock::default());
        let runtime =
            NetRuntime::with_pacing(Arc::<FakeClock>::clone(&clock), PacerPolicy::UNTHROTTLED);
        let (chain, transport) = (ChainId::Ton, Transport::HttpJsonrpc);
        let endpoint = Endpoint::parse(chain, transport, "https://a.example").expect("a url");
        runtime.pacer().set_min_interval(endpoint.url(), Some(INTERVAL));
        for budget_millis in [1_101, 1] {
            let pool = runtime.pool(chain, transport, Arc::new(Checked), vec![endpoint.clone()]);
            let asked = pool.call("head", |_| Outcome::Rotate, async |_connection| Ok(()));
            let answered = timeout(Duration::from_millis(budget_millis), asked).await;
            answered.expect("no wait past its turn").expect("the endpoint answers");
            clock.advance(INTERVAL * 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_disqualified_endpoint_has_to_prove_its_network_again() {
        let clock = Arc::new(FakeClock::default());
        let runtime = NetRuntime::with_pacing(clock, PacerPolicy::UNTHROTTLED);
        let (chain, transport) = (ChainId::Ethereum, Transport::HttpJsonrpc);
        let endpoint = Endpoint::parse(chain, transport, "https://a.example").expect("a url");
        let pool = runtime.pool(chain, transport, Arc::new(Checked), vec![endpoint.clone()]);
        let asked = pool.call("head", |_| Outcome::Rotate, async |_connection| Ok(()));
        asked.await.expect("the endpoint answers");
        assert!(runtime.is_proven(chain, endpoint.url()));

        pool.disqualify(&endpoint, "1", "56");
        assert!(!runtime.is_proven(chain, endpoint.url()));
    }

    #[tokio::test(start_paused = true)]
    async fn the_request_after_an_identity_check_waits_for_a_turn_of_its_own() {
        const INTERVAL: Duration = Duration::from_millis(1_100);
        for (min_interval, budget_millis, is_enough) in
            [(None, 1, true), (Some(INTERVAL), 1_099, false), (Some(INTERVAL), 1_101, true)]
        {
            let clock = Arc::new(FakeClock::default());
            let runtime = NetRuntime::with_pacing(clock, PacerPolicy::UNTHROTTLED);
            let (chain, transport) = (ChainId::Ethereum, Transport::HttpJsonrpc);
            let endpoint = Endpoint::parse(chain, transport, "https://a.example").expect("a url");
            runtime.pacer().set_min_interval(endpoint.url(), min_interval);
            let pool = runtime.pool(chain, transport, Arc::new(Checked), vec![endpoint]);
            let asked = pool.call("head", |_| Outcome::Rotate, async |_connection| Ok(()));
            let answered = timeout(Duration::from_millis(budget_millis), asked).await;
            assert_eq!(answered.is_ok(), is_enough, "{budget_millis}");
        }
    }
}
