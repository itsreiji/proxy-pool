use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use rand::RngExt;
use serde::{Deserialize, Serialize};

use crate::config::{EndpointConfig, PoolConfig, PoolMember};

/// How a pool picks one of its candidate endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    #[default]
    RoundRobin,
    Random,
    LeastUsed,
    Weighted,
    Sticky,
    Latency,
    Session,
}

/// One endpoint a pool may select, with the live values strategies rank on.
#[derive(Debug)]
pub struct Candidate<'a> {
    pub endpoint: &'a EndpointConfig,
    pub member: &'a PoolMember,
    pub in_flight: usize,
    pub latency_ms: Option<u64>,
}

/// The per-request keys that sticky and session selection remember.
#[derive(Debug, Clone, Copy)]
pub struct SelectionKey<'a> {
    /// CONNECT host, used by sticky.
    pub target: &'a str,
    /// Peer address, used by session.
    pub client: &'a str,
}

/// Upper bound on remembered sticky/session bindings.
const STICKY_CAPACITY: usize = 4096;

type StickyKey = (String, String);

#[derive(Debug)]
struct StickyEntry {
    endpoint: String,
    expires_at: Instant,
    /// Insertion order, used to evict the oldest entry.
    sequence: u64,
}

#[derive(Debug, Default)]
struct StickyMap {
    entries: HashMap<StickyKey, StickyEntry>,
    next_sequence: u64,
}

/// Mutable selection state shared by every pool: round-robin counters and
/// sticky/session bindings.
#[derive(Debug, Default)]
pub struct SelectionState {
    round_robin: Mutex<HashMap<String, u64>>,
    sticky: Mutex<StickyMap>,
}

impl SelectionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Picks a candidate index for `pool`, or `None` when there is nothing to
    /// pick from.
    ///
    /// Synchronous by design: the locks are held for a few map operations and
    /// never across an await.
    pub fn select(
        &self,
        pool: &PoolConfig,
        candidates: &[Candidate<'_>],
        key: &SelectionKey<'_>,
        now: Instant,
    ) -> Option<usize> {
        if candidates.is_empty() {
            return None;
        }
        match pool.strategy {
            Strategy::RoundRobin => Some(self.round_robin_index(pool, candidates.len())),
            Strategy::Random => Some(rand::rng().random_range(0..candidates.len())),
            Strategy::LeastUsed => Some(self.pick_lowest(pool, candidates, |c| c.in_flight)),
            Strategy::Weighted => Some(weighted_index(candidates)),
            Strategy::Sticky => Some(self.remembered_index(pool, candidates, key.target, now)),
            Strategy::Session => Some(self.remembered_index(pool, candidates, key.client, now)),
            Strategy::Latency => {
                if candidates.iter().any(|c| c.latency_ms.is_some()) {
                    Some(self.pick_lowest(pool, candidates, |c| c.latency_ms.unwrap_or(u64::MAX)))
                } else {
                    Some(self.round_robin_index(pool, candidates.len()))
                }
            }
        }
    }

    /// Advances the pool's round-robin counter and returns its slot.
    fn round_robin_index(&self, pool: &PoolConfig, len: usize) -> usize {
        let mut counters = self.lock_round_robin();
        let counter = counters.entry(pool.id.clone()).or_insert(0);
        let index = (*counter % len as u64) as usize;
        *counter = counter.wrapping_add(1);
        index
    }

    /// The candidate with the lowest rank; ties rotate by round-robin.
    fn pick_lowest<T: Ord>(
        &self,
        pool: &PoolConfig,
        candidates: &[Candidate<'_>],
        rank: impl Fn(&Candidate<'_>) -> T,
    ) -> usize {
        let lowest = candidates
            .iter()
            .map(&rank)
            .min()
            .expect("the candidate list is non-empty");
        let tied: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| rank(candidate) == lowest)
            .map(|(index, _)| index)
            .collect();
        tied[self.round_robin_index(pool, tied.len())]
    }

    /// Sticky/session selection: reuse a live binding whose endpoint is still
    /// a candidate, otherwise round-robin and remember the result.
    fn remembered_index(
        &self,
        pool: &PoolConfig,
        candidates: &[Candidate<'_>],
        key: &str,
        now: Instant,
    ) -> usize {
        let map_key = (pool.id.clone(), key.to_string());
        let remembered = self.lock_sticky().entries.get(&map_key).and_then(|entry| {
            if entry.expires_at <= now {
                return None;
            }
            candidates
                .iter()
                .position(|candidate| candidate.endpoint.id == entry.endpoint)
        });
        if let Some(index) = remembered {
            return index;
        }

        let index = self.round_robin_index(pool, candidates.len());
        let window = Duration::from_secs(pool.sticky_window_minutes.saturating_mul(60));
        // An absurd window must not panic the selection path.
        let expires_at = now.checked_add(window).unwrap_or(now);
        let mut sticky = self.lock_sticky();
        sticky.entries.retain(|_, entry| entry.expires_at > now);
        if sticky.entries.len() >= STICKY_CAPACITY {
            let oldest = sticky
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.sequence)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                sticky.entries.remove(&oldest);
            }
        }
        let sequence = sticky.next_sequence;
        sticky.next_sequence = sticky.next_sequence.wrapping_add(1);
        sticky.entries.insert(
            map_key,
            StickyEntry {
                endpoint: candidates[index].endpoint.id.clone(),
                expires_at,
                sequence,
            },
        );
        index
    }

    fn lock_round_robin(&self) -> MutexGuard<'_, HashMap<String, u64>> {
        self.round_robin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_sticky(&self) -> MutexGuard<'_, StickyMap> {
        self.sticky.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Weighted random index by member weight; uniform when every weight is zero
/// (config validation rejects zero weights, this only keeps the path total).
fn weighted_index(candidates: &[Candidate<'_>]) -> usize {
    let total: u64 = candidates
        .iter()
        .map(|candidate| u64::from(candidate.member.weight))
        .sum();
    if total == 0 {
        return rand::rng().random_range(0..candidates.len());
    }
    let mut pick = rand::rng().random_range(0..total);
    for (index, candidate) in candidates.iter().enumerate() {
        let weight = u64::from(candidate.member.weight);
        if pick < weight {
            return index;
        }
        pick -= weight;
    }
    // The weights sum to `total`, so the loop always returns.
    candidates.len() - 1
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::config::{EndpointConfig, PoolConfig, PoolMember};

    const ALL_STRATEGIES: [Strategy; 7] = [
        Strategy::RoundRobin,
        Strategy::Random,
        Strategy::LeastUsed,
        Strategy::Weighted,
        Strategy::Sticky,
        Strategy::Latency,
        Strategy::Session,
    ];

    fn endpoint(id: &str) -> EndpointConfig {
        EndpointConfig {
            id: id.into(),
            name: id.into(),
            ..EndpointConfig::default()
        }
    }

    fn member(endpoint: &str, weight: u32) -> PoolMember {
        PoolMember {
            endpoint: endpoint.into(),
            weight,
            ..PoolMember::default()
        }
    }

    fn pool(strategy: Strategy) -> PoolConfig {
        PoolConfig {
            id: "pool_test".into(),
            name: "test".into(),
            strategy,
            ..PoolConfig::default()
        }
    }

    fn key<'a>(target: &'a str, client: &'a str) -> SelectionKey<'a> {
        SelectionKey { target, client }
    }

    fn candidates<'a>(
        endpoints: &'a [EndpointConfig],
        members: &'a [PoolMember],
        in_flight: &[usize],
        latency_ms: &[Option<u64>],
    ) -> Vec<Candidate<'a>> {
        endpoints
            .iter()
            .zip(members)
            .enumerate()
            .map(|(index, (endpoint, member))| Candidate {
                endpoint,
                member,
                in_flight: in_flight[index],
                latency_ms: latency_ms[index],
            })
            .collect()
    }

    #[test]
    fn empty_candidates_return_none() {
        let state = SelectionState::new();
        let now = Instant::now();
        let key = key("example.com", "127.0.0.1:1000");
        for strategy in ALL_STRATEGIES {
            assert!(
                state.select(&pool(strategy), &[], &key, now).is_none(),
                "{strategy:?} must not select from an empty candidate set"
            );
        }
    }

    #[test]
    fn round_robin_cycles_through_candidates() {
        let endpoints = [endpoint("ep_a"), endpoint("ep_b"), endpoint("ep_c")];
        let members = [member("ep_a", 1), member("ep_b", 1), member("ep_c", 1)];
        let candidates = candidates(&endpoints, &members, &[0, 0, 0], &[None, None, None]);
        let state = SelectionState::new();
        let pool = pool(Strategy::RoundRobin);
        let now = Instant::now();
        let picked: Vec<usize> = (0..4)
            .map(|_| {
                state
                    .select(&pool, &candidates, &key("t", "c"), now)
                    .unwrap()
            })
            .collect();
        assert_eq!(picked, [0, 1, 2, 0]);
    }

    #[test]
    fn round_robin_counters_are_per_pool() {
        let endpoints = [endpoint("ep_a"), endpoint("ep_b")];
        let members = [member("ep_a", 1), member("ep_b", 1)];
        let candidates = candidates(&endpoints, &members, &[0, 0], &[None, None]);
        let state = SelectionState::new();
        let first_pool = pool(Strategy::RoundRobin);
        let mut second_pool = pool(Strategy::RoundRobin);
        second_pool.id = "pool_other".into();
        let now = Instant::now();
        assert_eq!(
            state.select(&first_pool, &candidates, &key("t", "c"), now),
            Some(0)
        );
        assert_eq!(
            state.select(&second_pool, &candidates, &key("t", "c"), now),
            Some(0),
            "a second pool has its own counter"
        );
    }

    #[test]
    fn random_always_returns_a_candidate() {
        let endpoints = [endpoint("ep_a"), endpoint("ep_b")];
        let members = [member("ep_a", 1), member("ep_b", 1)];
        let candidates = candidates(&endpoints, &members, &[0, 0], &[None, None]);
        let state = SelectionState::new();
        let pool = pool(Strategy::Random);
        let now = Instant::now();
        for _ in 0..100 {
            let index = state
                .select(&pool, &candidates, &key("t", "c"), now)
                .unwrap();
            assert!(index < candidates.len(), "index {index} is out of range");
        }
    }

    #[test]
    fn weighted_never_picks_a_zero_weight_member() {
        // weight 0 is rejected by config validation; the selector still has
        // to be defensive when handed one.
        let endpoints = [endpoint("ep_zero"), endpoint("ep_one")];
        let members = [member("ep_zero", 0), member("ep_one", 1)];
        let candidates = candidates(&endpoints, &members, &[0, 0], &[None, None]);
        let state = SelectionState::new();
        let pool = pool(Strategy::Weighted);
        let now = Instant::now();
        for _ in 0..100 {
            let index = state
                .select(&pool, &candidates, &key("t", "c"), now)
                .unwrap();
            assert_ne!(index, 0, "a zero-weight member must never be chosen");
        }
    }

    #[test]
    fn least_used_prefers_the_lowest_in_flight_and_round_robins_ties() {
        let endpoints = [endpoint("ep_a"), endpoint("ep_b"), endpoint("ep_c")];
        let members = [member("ep_a", 1), member("ep_b", 1), member("ep_c", 1)];
        let candidates = candidates(&endpoints, &members, &[3, 1, 1], &[None, None, None]);
        let state = SelectionState::new();
        let pool = pool(Strategy::LeastUsed);
        let now = Instant::now();
        let picked: Vec<usize> = (0..3)
            .map(|_| {
                state
                    .select(&pool, &candidates, &key("t", "c"), now)
                    .unwrap()
            })
            .collect();
        assert_eq!(picked, [1, 2, 1], "lowest in-flight, ties alternate");
    }

    #[test]
    fn latency_prefers_the_lowest_sample() {
        let endpoints = [endpoint("ep_a"), endpoint("ep_b"), endpoint("ep_c")];
        let members = [member("ep_a", 1), member("ep_b", 1), member("ep_c", 1)];
        let candidates = candidates(
            &endpoints,
            &members,
            &[0, 0, 0],
            &[Some(50), Some(10), None],
        );
        let state = SelectionState::new();
        let pool = pool(Strategy::Latency);
        let now = Instant::now();
        assert_eq!(
            state.select(&pool, &candidates, &key("t", "c"), now),
            Some(1)
        );
    }

    #[test]
    fn latency_ties_use_round_robin() {
        let endpoints = [endpoint("ep_a"), endpoint("ep_b"), endpoint("ep_c")];
        let members = [member("ep_a", 1), member("ep_b", 1), member("ep_c", 1)];
        let candidates = candidates(
            &endpoints,
            &members,
            &[0, 0, 0],
            &[Some(10), Some(10), None],
        );
        let state = SelectionState::new();
        let pool = pool(Strategy::Latency);
        let now = Instant::now();
        assert_eq!(
            state.select(&pool, &candidates, &key("t", "c"), now),
            Some(0)
        );
        assert_eq!(
            state.select(&pool, &candidates, &key("t", "c"), now),
            Some(1)
        );
    }

    #[test]
    fn latency_falls_back_to_round_robin_without_samples() {
        let endpoints = [endpoint("ep_a"), endpoint("ep_b"), endpoint("ep_c")];
        let members = [member("ep_a", 1), member("ep_b", 1), member("ep_c", 1)];
        let candidates = candidates(&endpoints, &members, &[0, 0, 0], &[None, None, None]);
        let state = SelectionState::new();
        let pool = pool(Strategy::Latency);
        let now = Instant::now();
        let picked: Vec<usize> = (0..4)
            .map(|_| {
                state
                    .select(&pool, &candidates, &key("t", "c"), now)
                    .unwrap()
            })
            .collect();
        assert_eq!(picked, [0, 1, 2, 0]);
    }

    #[test]
    fn sticky_keeps_a_target_for_the_window_and_expires() {
        let endpoints = [endpoint("ep_a"), endpoint("ep_b")];
        let members = [member("ep_a", 1), member("ep_b", 1)];
        let candidates = candidates(&endpoints, &members, &[0, 0], &[None, None]);
        let state = SelectionState::new();
        let pool = pool(Strategy::Sticky);
        let now = Instant::now();
        let key = key("example.com", "127.0.0.1:1000");
        let first = state.select(&pool, &candidates, &key, now).unwrap();
        let again = state
            .select(&pool, &candidates, &key, now + Duration::from_secs(60))
            .unwrap();
        assert_eq!(
            first, again,
            "the same target stays on one endpoint within the window"
        );
        let expired = state
            .select(&pool, &candidates, &key, now + Duration::from_secs(31 * 60))
            .unwrap();
        assert_ne!(first, expired, "an expired binding is replaced");
    }

    #[test]
    fn session_is_stable_per_client_and_independent_across_clients() {
        let endpoints = [endpoint("ep_a"), endpoint("ep_b")];
        let members = [member("ep_a", 1), member("ep_b", 1)];
        let candidates = candidates(&endpoints, &members, &[0, 0], &[None, None]);
        let state = SelectionState::new();
        let pool = pool(Strategy::Session);
        let now = Instant::now();
        let first_client = state
            .select(&pool, &candidates, &key("t", "10.0.0.1:1"), now)
            .unwrap();
        let second_client = state
            .select(&pool, &candidates, &key("t", "10.0.0.2:2"), now)
            .unwrap();
        assert_ne!(
            first_client, second_client,
            "different clients get independent slots"
        );
        assert_eq!(
            state
                .select(&pool, &candidates, &key("t", "10.0.0.1:1"), now)
                .unwrap(),
            first_client,
            "the same client keeps its endpoint"
        );
        assert_eq!(
            state
                .select(&pool, &candidates, &key("t", "10.0.0.2:2"), now)
                .unwrap(),
            second_client,
            "the second client keeps its endpoint"
        );
    }

    #[test]
    fn sticky_map_stays_bounded() {
        let endpoints = [endpoint("ep_a")];
        let members = [member("ep_a", 1)];
        let candidates = candidates(&endpoints, &members, &[0], &[None]);
        let state = SelectionState::new();
        let pool = pool(Strategy::Sticky);
        let now = Instant::now();
        for index in 0..(STICKY_CAPACITY + 32) {
            let target = format!("target-{index}.example");
            state
                .select(&pool, &candidates, &key(&target, "c"), now)
                .unwrap();
        }
        let sticky = state.sticky.lock().unwrap();
        assert_eq!(sticky.entries.len(), STICKY_CAPACITY);
        assert!(
            sticky.entries.contains_key(&(
                "pool_test".to_string(),
                format!("target-{}.example", STICKY_CAPACITY + 31)
            )),
            "the most recent target is remembered"
        );
        assert!(
            !sticky
                .entries
                .contains_key(&("pool_test".to_string(), "target-0.example".to_string())),
            "the oldest target was evicted"
        );
    }
}
