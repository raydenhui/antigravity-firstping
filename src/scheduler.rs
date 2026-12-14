use std::path::PathBuf;

use crate::agy::{AgyClient, AgyError};
use crate::config::Config;
use crate::log::Logger;
use crate::parser::{select_cheapest_model, UsageSnapshot};
use crate::platform::Sleeper;
use crate::state::{AppState, EndTimeSource, ModelSpec, PoolState};
use crate::time_util::{format_duration_human, format_rfc3339_utc, now_unix_secs, SECONDS_PER_WEEK};
use crate::webhook::Notifier;

/// If the daemon starts more than 10 minutes after a stored end_time (e.g., machine was powered off),
/// check usage first (when within the 1/day cap) so we don't fire if the user already started a week manually.
const STALE_EXPIRY_PRECHECK_SECS: i64 = 600;

pub trait Clock {
    fn now_utc(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_utc(&self) -> i64 {
        now_unix_secs()
    }
}

pub trait Delay {
    /// Wait `secs` seconds. Return `false` if interrupted by shutdown signal.
    fn wait_secs(&self, secs: u64) -> bool;
}

pub struct SleeperDelay<'a>(pub &'a Sleeper);

impl<'a> Delay for SleeperDelay<'a> {
    fn wait_secs(&self, secs: u64) -> bool {
        self.0.sleep_secs(secs)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    SleepUntil(i64),
    Interrupted,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepStats {
    pub usage_fetches: u32,
    pub pings_sent: u32,
    pub errors: u32,
}

pub struct Scheduler<'a, C: AgyClient, K: Clock, D: Delay, N: Notifier> {
    pub config: &'a Config,
    pub state_path: PathBuf,
    pub state: AppState,
    pub client: &'a C,
    pub clock: &'a K,
    pub delay: &'a D,
    pub logger: &'a Logger,
    pub notifier: &'a N,
}

impl<'a, C: AgyClient, K: Clock, D: Delay, N: Notifier> Scheduler<'a, C, K, D, N> {
    pub fn can_fetch_usage(&self, now: i64) -> bool {
        match self.state.last_usage_fetch_utc {
            None => true,
            Some(last) => now - last >= self.config.min_usage_fetch_interval_secs,
        }
    }

    pub fn next_allowed_usage_fetch_utc(&self, now: i64) -> i64 {
        match self.state.last_usage_fetch_utc {
            None => now,
            Some(last) => (last + self.config.min_usage_fetch_interval_secs).max(now),
        }
    }

    pub fn run_step(&mut self, dry_run: bool, force_sync: bool) -> (StepOutcome, StepStats) {
        let mut stats = StepStats::default();
        let now = self.clock.now_utc();

        // Step 1: Initial cold-start fetch, missing explicitly configured pools,
        // deferred post-ping sync (once 24h elapsed), or stale post-outage expiry check.
        let missing_configured_pool = self
            .config
            .pools
            .iter()
            .any(|p| !self.state.pools.contains_key(p));
        let has_stale_expiry = self.has_stale_expired_pool(now);
        let initial_or_deferred_sync = self.state.pools.is_empty()
            || missing_configured_pool
            || self.state.needs_usage_sync
            || has_stale_expiry;

        let retry_ready = self.sync_retry_ready(now);

        if (force_sync || (initial_or_deferred_sync && self.can_fetch_usage(now)))
            && (force_sync || retry_ready)
        {
            match self.sync_from_server(now, dry_run) {
                Ok(()) => {
                    stats.usage_fetches += 1;
                }
                Err(err) => {
                    stats.errors += 1;
                    return self.handle_sync_failure(now, &err, dry_run, stats);
                }
            }
        }

        // Refresh `now` after potential network call.
        let now = self.clock.now_utc();

        // Ensure explicitly configured pools exist in state even if omitted by a partial response.
        for req_pool in &self.config.pools {
            self.state
                .pools
                .entry(req_pool.clone())
                .or_insert_with(|| PoolState::new(format!("{}-weekly", req_pool)));
        }

        // Step 2: Check which tracked pools have no active timer OR whose stored end_time + buffer passed.
        let candidate_pools: Vec<String> = self
            .state
            .pools
            .iter()
            .filter(|(pool_name, _)| self.config.should_track_pool(pool_name))
            .filter(|(_, p)| match p.end_time_utc {
                None => true,
                Some(end_ts) => now >= end_ts + self.config.safety_buffer_secs,
            })
            .map(|(name, _)| name.clone())
            .collect();

        let mut pinged_any = false;
        for pool_name in candidate_pools {
            let pstate = match self.state.pools.get(&pool_name) {
                Some(p) => p.clone(),
                None => continue,
            };

            if let Some(retry_at) = pstate.next_retry_utc {
                if now < retry_at {
                    continue;
                }
            }

            if let Some(last_ping) = pstate.last_ping_utc {
                let elapsed = now - last_ping;
                if elapsed < self.config.min_ping_interval_secs {
                    self.logger.warn(&format!(
                        "pool '{}' skipped due to {}s cooldown ({}s remaining)",
                        pool_name,
                        self.config.min_ping_interval_secs,
                        self.config.min_ping_interval_secs - elapsed
                    ));
                    continue;
                }
            }

            let spec = match self.resolve_model_for_pool(&pool_name) {
                Ok(s) => s,
                Err(msg) => {
                    stats.errors += 1;
                    self.record_pool_failure(&pool_name, now, msg);
                    continue;
                }
            };

            if dry_run {
                self.logger.info(&format!(
                    "[dry-run] would ping pool '{}' with model '{}' (effort={:?})",
                    pool_name, spec.model, spec.effort
                ));
                continue;
            }

            self.logger.info(&format!(
                "firing minimal first-ping for pool '{}' using model '{}' (effort={:?})",
                pool_name, spec.model, spec.effort
            ));

            match self.client.send_minimal_ping(
                &spec.model,
                spec.effort.as_deref(),
                &self.config.prompt,
            ) {
                Ok(ping_res) => {
                    stats.pings_sent += 1;
                    pinged_any = true;
                    let completed_at = self.clock.now_utc();
                    let provisional_end = completed_at + SECONDS_PER_WEEK;

                    if let Some(entry) = self.state.pools.get_mut(&pool_name) {
                        entry.end_time_utc = Some(provisional_end);
                        entry.end_time_source = EndTimeSource::EstimatedPostPing;
                        entry.last_ping_utc = Some(completed_at);
                        entry.last_ping_model = Some(spec.model.clone());
                        entry.last_ping_conversation_id = ping_res.conversation_id.clone();
                        entry.consecutive_failures = 0;
                        entry.last_error = None;
                        entry.next_retry_utc = None;
                    }

                    self.logger.info(&format!(
                        "ping succeeded for pool '{}' (tokens={:?}); provisional end_time={}",
                        pool_name,
                        ping_res.total_tokens,
                        format_rfc3339_utc(provisional_end)
                    ));
                    self.notifier.notify(
                        "ping_success",
                        Some(&pool_name),
                        &format!(
                            "Started weekly timer for '{}' via model '{}'",
                            pool_name, spec.model
                        ),
                        Some(provisional_end),
                    );
                }
                Err(err) => {
                    stats.errors += 1;
                    if err.is_auth_error() {
                        self.logger.error(&format!(
                            "auth error while pinging pool '{}': {}",
                            pool_name, err
                        ));
                        self.notifier.notify(
                            "auth_required",
                            Some(&pool_name),
                            err.message(),
                            None,
                        );
                    } else {
                        self.logger.error(&format!(
                            "ping failed for pool '{}': {}",
                            pool_name, err
                        ));
                    }
                    if matches!(err, AgyError::InvalidModel(_))
                        && self.state.discovered_models.remove(&pool_name).is_some()
                    {
                        self.logger.warn(&format!(
                            "invalidated cached model for pool '{}' after InvalidModel error",
                            pool_name
                        ));
                    }
                    self.record_pool_failure(&pool_name, now, err.message().to_string());
                }
            }
        }

        // Step 3: Post-ping authoritative usage sync (strictly respecting 1/day ceiling!).
        if pinged_any && !dry_run {
            let sync_check_now = self.clock.now_utc();
            if self.can_fetch_usage(sync_check_now) {
                if !self.delay.wait_secs(self.config.post_ping_sync_delay_secs) {
                    let _ = self.persist_if_not_dry(dry_run);
                    return (StepOutcome::Interrupted, stats);
                }
                let post_wait_now = self.clock.now_utc();
                match self.sync_from_server(post_wait_now, false) {
                    Ok(()) => {
                        stats.usage_fetches += 1;
                    }
                    Err(err) => {
                        stats.errors += 1;
                        self.logger.warn(&format!(
                            "post-ping usage sync failed (keeping provisional 7d end_time): {}",
                            err
                        ));
                        self.state.needs_usage_sync = true;
                        let _ = self.record_sync_failure(post_wait_now, &err);
                    }
                }
            } else {
                self.state.needs_usage_sync = true;
                let sync_at = self.next_allowed_usage_fetch_utc(sync_check_now);
                self.logger.info(&format!(
                    "deferring authoritative usage sync until {} to enforce max 1 fetch/day",
                    format_rfc3339_utc(sync_at)
                ));
            }
        }

        if let Err(e) = self.persist_if_not_dry(dry_run) {
            self.logger.error(&format!("failed to persist state: {}", e));
        }

        let final_now = self.clock.now_utc();
        let next_wake = self.compute_next_wakeup_utc(final_now);
        self.logger.info(&format!(
            "sleeping until {} (in {})",
            format_rfc3339_utc(next_wake),
            format_duration_human((next_wake - final_now).max(0))
        ));
        (StepOutcome::SleepUntil(next_wake), stats)
    }

    fn has_stale_expired_pool(&self, now: i64) -> bool {
        self.state.pools.iter().any(|(name, p)| {
            self.config.should_track_pool(name)
                && p.end_time_utc
                    .map(|end_ts| now > end_ts + self.config.safety_buffer_secs + STALE_EXPIRY_PRECHECK_SECS)
                    .unwrap_or(false)
        })
    }

    fn sync_retry_ready(&self, now: i64) -> bool {
        self.state
            .sync_next_retry_utc
            .map(|t| now >= t)
            .unwrap_or(true)
    }

    fn sync_from_server(&mut self, now: i64, dry_run: bool) -> Result<(), AgyError> {
        let auth = self.client.check_auth()?;
        if auth.byok_active_in_settings {
            return Err(AgyError::ByokOverrideActive(auth.detail));
        }
        if !auth.logged_in {
            return Err(AgyError::AuthRequired(auth.detail));
        }

        // Refresh cheapest model selection on server syncs while preserving cache on transient failures.
        match self.client.list_models() {
            Ok(models) => {
                let mut target_pools: Vec<String> =
                    vec!["gemini".to_string(), "claude".to_string()];
                for p in &self.config.pools {
                    if !target_pools.iter().any(|existing| existing == p) {
                        target_pools.push(p.clone());
                    }
                }
                for pool in target_pools {
                    let ov = self.config.pool_models.get(&pool);
                    if let Some(spec) = select_cheapest_model(&pool, &models, ov) {
                        self.state.discovered_models.insert(pool, spec);
                    }
                }
            }
            Err(err) => {
                self.logger.warn(&format!(
                    "could not list `agy models` (will use defaults if needed): {}",
                    err
                ));
            }
        }

        let snap = self.client.fetch_usage(now)?;
        self.apply_usage_snapshot(now, &snap, dry_run);
        Ok(())
    }

    fn apply_usage_snapshot(&mut self, now: i64, snap: &UsageSnapshot, dry_run: bool) {
        if !dry_run {
            self.state.last_usage_fetch_utc = Some(now);
            self.state.needs_usage_sync = false;
            self.state.sync_consecutive_failures = 0;
            self.state.sync_next_retry_utc = None;
            self.state.sync_last_error = None;
        }

        for (pool_name, bucket) in &snap.buckets {
            if !self.config.should_track_pool(pool_name) {
                continue;
            }
            let entry = self
                .state
                .pools
                .entry(pool_name.clone())
                .or_insert_with(|| PoolState::new(bucket.bucket_id.clone()));

            entry.bucket_id = bucket.bucket_id.clone();
            entry.remaining_fraction = bucket.remaining_fraction;
            entry.consecutive_failures = 0;
            entry.last_error = None;
            entry.next_retry_utc = None;

            if bucket.timer_active {
                entry.end_time_utc = bucket.end_time_utc;
                entry.end_time_source = EndTimeSource::Server;
                if let Some(end_ts) = entry.end_time_utc {
                    self.logger.info(&format!(
                        "synced pool '{}' from server: end_time={} (in {})",
                        pool_name,
                        format_rfc3339_utc(end_ts),
                        format_duration_human((end_ts - now).max(0))
                    ));
                }
            } else {
                entry.end_time_utc = None;
                entry.end_time_source = EndTimeSource::None;
                self.logger.info(&format!(
                    "synced pool '{}' from server: no weekly timer started yet",
                    pool_name
                ));
            }
        }
    }

    fn resolve_model_for_pool(&mut self, pool: &str) -> Result<ModelSpec, String> {
        if let Some(ov) = self.config.pool_models.get(pool) {
            return Ok(ModelSpec {
                model: ov.model.clone(),
                effort: ov.effort.clone(),
                source: "config".to_string(),
            });
        }
        if let Some(cached) = self.state.discovered_models.get(pool) {
            return Ok(cached.clone());
        }
        if let Ok(models) = self.client.list_models() {
            if let Some(spec) = select_cheapest_model(pool, &models, None) {
                self.state
                    .discovered_models
                    .insert(pool.to_string(), spec.clone());
                return Ok(spec);
            }
        }
        select_cheapest_model(pool, &[], None).ok_or_else(|| {
            format!(
                "no available model found for pool '{}'; set pool_models.{} in config.json",
                pool, pool
            )
        })
    }

    fn record_sync_failure(&mut self, now: i64, err: &AgyError) -> i64 {
        self.state.sync_consecutive_failures =
            self.state.sync_consecutive_failures.saturating_add(1);
        self.state.sync_last_error = Some(err.message().to_string());
        let failures = self.state.sync_consecutive_failures;
        let backoff = if failures <= self.config.max_retries {
            self.backoff_delay_secs(failures)
        } else {
            self.logger.error(&format!(
                "usage sync circuit breaker tripped after {} failures; cooling down {}s",
                failures, self.config.error_cooldown_secs
            ));
            self.notifier.notify(
                "error",
                None,
                &format!("Usage sync failed {} times: {}", failures, err.message()),
                None,
            );
            self.config.error_cooldown_secs
        };
        let retry_at = now + backoff;
        self.state.sync_next_retry_utc = Some(retry_at);
        retry_at
    }

    fn handle_sync_failure(
        &mut self,
        now: i64,
        err: &AgyError,
        dry_run: bool,
        stats: StepStats,
    ) -> (StepOutcome, StepStats) {
        if err.is_auth_error() {
            self.logger.error(&format!("authentication check failed: {}", err));
            self.notifier.notify("auth_required", None, err.message(), None);
        } else {
            self.logger.error(&format!("usage sync failed: {}", err));
        }

        let retry_at = self.record_sync_failure(now, err);
        let _ = self.persist_if_not_dry(dry_run);
        self.logger.warn(&format!(
            "retrying usage sync at {} (in {})",
            format_rfc3339_utc(retry_at),
            format_duration_human((retry_at - now).max(0))
        ));

        if self.state.pools.is_empty()
            || err.is_auth_error()
            || self.has_stale_expired_pool(now)
        {
            return (StepOutcome::SleepUntil(retry_at), stats);
        }

        let wake = self.compute_next_wakeup_utc(now);
        (StepOutcome::SleepUntil(wake), stats)
    }

    fn record_pool_failure(&mut self, pool_name: &str, now: i64, err_msg: String) {
        let max_retries = self.config.max_retries;
        let error_cooldown = self.config.error_cooldown_secs;

        let failures = {
            let entry = self
                .state
                .pools
                .entry(pool_name.to_string())
                .or_insert_with(|| PoolState::new(format!("{}-weekly", pool_name)));
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            entry.last_error = Some(err_msg.clone());
            entry.consecutive_failures
        };

        let delay = if failures <= max_retries {
            self.backoff_delay_secs(failures)
        } else {
            self.logger.error(&format!(
                "circuit breaker tripped for pool '{}' after {} failures; cooling down {}s",
                pool_name, failures, error_cooldown
            ));
            self.notifier.notify(
                "error",
                Some(pool_name),
                &format!("Circuit breaker after {} failures: {}", failures, err_msg),
                None,
            );
            error_cooldown
        };
        if let Some(entry) = self.state.pools.get_mut(pool_name) {
            entry.next_retry_utc = Some(now + delay);
        }
    }

    fn backoff_delay_secs(&self, failure_count: u32) -> i64 {
        if self.config.retry_backoff_secs.is_empty() {
            return self.config.error_cooldown_secs;
        }
        let idx = (failure_count.saturating_sub(1) as usize)
            .min(self.config.retry_backoff_secs.len() - 1);
        self.config.retry_backoff_secs[idx] as i64
    }

    pub fn compute_next_wakeup_utc(&self, now: i64) -> i64 {
        compute_next_wakeup_utc(self.config, &self.state, now)
            .unwrap_or_else(|| now + self.config.error_cooldown_secs)
    }

    fn persist_if_not_dry(&self, dry_run: bool) -> Result<(), String> {
        if dry_run {
            return Ok(());
        }
        self.state.save_atomic(&self.state_path)
    }
}

/// Computes the next scheduled UTC wakeup timestamp from stored timers, ping cooldowns, and sync state.
pub fn compute_next_wakeup_utc(config: &Config, state: &AppState, now: i64) -> Option<i64> {
    let mut earliest: Option<i64> = None;
    let mut consider = |ts: i64| {
        earliest = Some(match earliest {
            Some(cur) => cur.min(ts),
            None => ts,
        });
    };

    for (name, p) in &state.pools {
        if !config.should_track_pool(name) {
            continue;
        }
        if let Some(retry_at) = p.next_retry_utc {
            consider(retry_at.max(now + 1));
            continue;
        }
        if let Some(end_ts) = p.end_time_utc {
            let mut target = end_ts + config.safety_buffer_secs;
            if target <= now {
                if let Some(last_ping) = p.last_ping_utc {
                    target = target.max(last_ping + config.min_ping_interval_secs);
                }
            }
            consider(target.max(now + 1));
        } else if let Some(last_ping) = p.last_ping_utc {
            consider((last_ping + config.min_ping_interval_secs).max(now + 1));
        }
    }

    if state.needs_usage_sync || state.sync_next_retry_utc.is_some() {
        let mut sync_wake = match state.last_usage_fetch_utc {
            None => now,
            Some(last) => (last + config.min_usage_fetch_interval_secs).max(now),
        };
        if let Some(retry_at) = state.sync_next_retry_utc {
            sync_wake = sync_wake.max(retry_at);
        }
        consider(sync_wake.max(now + 1));
    }

    earliest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agy::AuthStatus;
    use crate::log::LogLevel;
    use crate::parser::{ModelEntry, PingResult, QuotaBucket};
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::collections::VecDeque;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct FakeClock(Cell<i64>);
    impl FakeClock {
        fn new(t: i64) -> Self {
            Self(Cell::new(t))
        }
        fn set(&self, t: i64) {
            self.0.set(t);
        }
    }
    impl Clock for FakeClock {
        fn now_utc(&self) -> i64 {
            self.0.get()
        }
    }

    struct InstantDelay<'a>(&'a FakeClock);
    impl<'a> Delay for InstantDelay<'a> {
        fn wait_secs(&self, secs: u64) -> bool {
            self.0.set(self.0.now_utc() + secs as i64);
            true
        }
    }

    struct NullNotifier;
    impl Notifier for NullNotifier {
        fn notify(&self, _: &str, _: Option<&str>, _: &str, _: Option<i64>) {}
    }

    struct MockAgyClient {
        usage_queue: RefCell<VecDeque<Result<UsageSnapshot, AgyError>>>,
        ping_queue: RefCell<VecDeque<Result<PingResult, AgyError>>>,
        ping_calls: RefCell<Vec<(String, Option<String>, String)>>,
        usage_calls: Cell<u32>,
    }

    impl MockAgyClient {
        fn new() -> Self {
            Self {
                usage_queue: RefCell::new(VecDeque::new()),
                ping_queue: RefCell::new(VecDeque::new()),
                ping_calls: RefCell::new(Vec::new()),
                usage_calls: Cell::new(0),
            }
        }
    }

    impl AgyClient for MockAgyClient {
        fn check_auth(&self) -> Result<AuthStatus, AgyError> {
            Ok(AuthStatus {
                logged_in: true,
                byok_active_in_settings: false,
                byok_env_present: false,
                detail: "ok".to_string(),
            })
        }
        fn run_login(&self, _: bool) -> Result<(), AgyError> {
            Ok(())
        }
        fn agy_version(&self) -> Result<String, AgyError> {
            Ok("1.5.24".to_string())
        }
        fn fetch_usage_raw(&self) -> Result<String, AgyError> {
            Ok("{}".to_string())
        }
        fn fetch_usage(&self, _: i64) -> Result<UsageSnapshot, AgyError> {
            self.usage_calls.set(self.usage_calls.get() + 1);
            self.usage_queue
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(AgyError::CommandFailed("no mock usage queued".into())))
        }
        fn list_models(&self) -> Result<Vec<ModelEntry>, AgyError> {
            Ok(vec![
                ModelEntry {
                    slug: "gemini-4-hydrogen-low".into(),
                    display_name: "Gemini 4 Hydrogen (Low)".into(),
                },
                ModelEntry {
                    slug: "claude-sonnet-5-5".into(),
                    display_name: "Claude Sonnet 5.5".into(),
                },
            ])
        }
        fn send_minimal_ping(
            &self,
            model: &str,
            effort: Option<&str>,
            prompt: &str,
        ) -> Result<PingResult, AgyError> {
            self.ping_calls.borrow_mut().push((
                model.to_string(),
                effort.map(|s| s.to_string()),
                prompt.to_string(),
            ));
            self.ping_queue
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| {
                    Ok(PingResult {
                        conversation_id: Some("conv-1".into()),
                        response: "ok".into(),
                        total_tokens: Some(50),
                    })
                })
        }
    }

    fn snap_with(items: Vec<(&str, Option<i64>)>) -> UsageSnapshot {
        let mut buckets = BTreeMap::new();
        for (pool, end) in items {
            buckets.insert(
                pool.to_string(),
                QuotaBucket {
                    pool: pool.to_string(),
                    bucket_id: format!("{}-weekly", pool),
                    remaining_fraction: Some(1.0),
                    end_time_utc: end,
                    timer_active: end.is_some(),
                },
            );
        }
        UsageSnapshot {
            buckets,
            raw_excerpt: String::new(),
        }
    }

    fn temp_state_path(tag: &str) -> PathBuf {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("firstping_sched_{}_{}", tag, uniq))
            .join("state.json")
    }

    #[test]
    fn cold_start_without_timer_pings_once_and_respects_daily_fetch_cap() {
        let cfg = Config::default();
        let clock = FakeClock::new(1_800_000_000);
        let delay = InstantDelay(&clock);
        let logger = Logger::new(None, LogLevel::Error);
        let notifier = NullNotifier;
        let client = MockAgyClient::new();
        client
            .usage_queue
            .borrow_mut()
            .push_back(Ok(snap_with(vec![("gemini", None)])));

        let state_path = temp_state_path("cold_no_timer");
        let mut sched = Scheduler {
            config: &cfg,
            state_path: state_path.clone(),
            state: AppState::default(),
            client: &client,
            clock: &clock,
            delay: &delay,
            logger: &logger,
            notifier: &notifier,
        };

        let (outcome, stats) = sched.run_step(false, false);
        // Must have fetched usage ONCE on cold start, pinged immediately using gemini-4-hydrogen-low,
        // and NOT done a 2nd usage fetch in the same 24h window!
        assert_eq!(stats.usage_fetches, 1);
        assert_eq!(stats.pings_sent, 1);
        assert_eq!(client.usage_calls.get(), 1);
        assert_eq!(
            client.ping_calls.borrow()[0].0,
            "gemini-4-hydrogen-low"
        );
        assert!(sched.state.needs_usage_sync);
        assert_eq!(
            outcome,
            StepOutcome::SleepUntil(1_800_000_000 + 86_400)
        );

        // 24 hours later, wakes up solely to sync exact server end_time, ZERO extra pings!
        clock.set(1_800_000_000 + 86_400);
        let server_end = 1_800_000_000 + SECONDS_PER_WEEK;
        client
            .usage_queue
            .borrow_mut()
            .push_back(Ok(snap_with(vec![("gemini", Some(server_end))])));

        let (outcome2, stats2) = sched.run_step(false, false);
        assert_eq!(stats2.usage_fetches, 1);
        assert_eq!(stats2.pings_sent, 0);
        assert!(!sched.state.needs_usage_sync);
        assert_eq!(
            outcome2,
            StepOutcome::SleepUntil(server_end + cfg.safety_buffer_secs)
        );

        let _ = std::fs::remove_dir_all(state_path.parent().unwrap());
    }

    #[test]
    fn restart_with_active_stored_timer_performs_zero_server_fetches() {
        let cfg = Config::default();
        let clock = FakeClock::new(1_800_100_000);
        let delay = InstantDelay(&clock);
        let logger = Logger::new(None, LogLevel::Error);
        let notifier = NullNotifier;
        let client = MockAgyClient::new();

        let state_path = temp_state_path("restart_zero_fetch");
        let mut st = AppState::default();
        st.last_usage_fetch_utc = Some(1_800_000_000);
        let mut p = PoolState::new("gemini-weekly".into());
        p.end_time_utc = Some(1_800_600_000);
        p.end_time_source = EndTimeSource::Server;
        st.pools.insert("gemini".into(), p);
        st.save_atomic(&state_path).unwrap();

        let reloaded = AppState::load(&state_path).unwrap();
        let mut sched = Scheduler {
            config: &cfg,
            state_path: state_path.clone(),
            state: reloaded,
            client: &client,
            clock: &clock,
            delay: &delay,
            logger: &logger,
            notifier: &notifier,
        };

        let (outcome, stats) = sched.run_step(false, false);
        assert_eq!(stats.usage_fetches, 0);
        assert_eq!(stats.pings_sent, 0);
        assert_eq!(client.usage_calls.get(), 0);
        assert_eq!(
            outcome,
            StepOutcome::SleepUntil(1_800_600_000 + cfg.safety_buffer_secs)
        );

        let _ = std::fs::remove_dir_all(state_path.parent().unwrap());
    }

    #[test]
    fn expiry_triggers_ping_then_single_sync_and_enforces_24h_cap_on_second_pool() {
        let cfg = Config::default();
        let start = 1_800_000_000;
        let g_end = start + 500_000;
        let c_end = g_end + 3_600; // Claude expires 1 hour after Gemini!

        let clock = FakeClock::new(g_end + cfg.safety_buffer_secs);
        let delay = InstantDelay(&clock);
        let logger = Logger::new(None, LogLevel::Error);
        let notifier = NullNotifier;
        let client = MockAgyClient::new();

        let mut st = AppState::default();
        st.last_usage_fetch_utc = Some(start);
        let mut gp = PoolState::new("gemini-weekly".into());
        gp.end_time_utc = Some(g_end);
        gp.end_time_source = EndTimeSource::Server;
        let mut cp = PoolState::new("claude-weekly".into());
        cp.end_time_utc = Some(c_end);
        cp.end_time_source = EndTimeSource::Server;
        st.pools.insert("gemini".into(), gp);
        st.pools.insert("claude".into(), cp);

        let new_g_end = g_end + cfg.safety_buffer_secs + 5 + SECONDS_PER_WEEK;
        client
            .usage_queue
            .borrow_mut()
            .push_back(Ok(snap_with(vec![
                ("gemini", Some(new_g_end)),
                ("claude", Some(c_end)),
            ])));

        let state_path = temp_state_path("staggered_pools");
        let mut sched = Scheduler {
            config: &cfg,
            state_path: state_path.clone(),
            state: st,
            client: &client,
            clock: &clock,
            delay: &delay,
            logger: &logger,
            notifier: &notifier,
        };

        // Gemini expires -> pings Gemini -> syncs ONCE -> next wakeup is Claude expiry
        let (out1, st1) = sched.run_step(false, false);
        assert_eq!(st1.pings_sent, 1);
        assert_eq!(st1.usage_fetches, 1);
        assert_eq!(out1, StepOutcome::SleepUntil(c_end + cfg.safety_buffer_secs));

        // 1 hour later, Claude expires -> pings Claude IMMEDIATELY,
        // but CANNOT fetch usage because Gemini's fetch was 1 hour ago (<24h)!
        clock.set(c_end + cfg.safety_buffer_secs);
        let (out2, st2) = sched.run_step(false, false);
        assert_eq!(st2.pings_sent, 1);
        assert_eq!(st2.usage_fetches, 0);
        assert!(sched.state.needs_usage_sync);
        assert_eq!(
            sched.state.pools.get("claude").unwrap().end_time_source,
            EndTimeSource::EstimatedPostPing
        );
        // Wakes up 24h after Gemini's usage fetch to sync Claude's exact end_time.
        let expected_sync_wake = sched.state.last_usage_fetch_utc.unwrap() + 86_400;
        assert_eq!(out2, StepOutcome::SleepUntil(expected_sync_wake));

        let _ = std::fs::remove_dir_all(state_path.parent().unwrap());
    }

    #[test]
    fn circuit_breaker_caps_retries_then_enters_error_cooldown() {
        let cfg = Config::default(); // max_retries = 3, backoff = [30, 120, 300], cooldown = 3600
        let clock = FakeClock::new(1_800_000_000);
        let delay = InstantDelay(&clock);
        let logger = Logger::new(None, LogLevel::Error);
        let notifier = NullNotifier;
        let client = MockAgyClient::new();
        for _ in 0..4 {
            client
                .ping_queue
                .borrow_mut()
                .push_back(Err(AgyError::CommandFailed("network down".into())));
        }

        let mut st = AppState::default();
        st.last_usage_fetch_utc = Some(1_800_000_000);
        st.pools
            .insert("gemini".into(), PoolState::new("gemini-weekly".into()));

        let state_path = temp_state_path("circuit_breaker");
        let mut sched = Scheduler {
            config: &cfg,
            state_path: state_path.clone(),
            state: st,
            client: &client,
            clock: &clock,
            delay: &delay,
            logger: &logger,
            notifier: &notifier,
        };

        let (o1, _) = sched.run_step(false, false);
        assert_eq!(o1, StepOutcome::SleepUntil(1_800_000_000 + 30));
        clock.set(1_800_000_030);
        let (o2, _) = sched.run_step(false, false);
        assert_eq!(o2, StepOutcome::SleepUntil(1_800_000_030 + 120));
        clock.set(1_800_000_150);
        let (o3, _) = sched.run_step(false, false);
        assert_eq!(o3, StepOutcome::SleepUntil(1_800_000_150 + 300));
        clock.set(1_800_000_450);
        let (o4, _) = sched.run_step(false, false);
        assert_eq!(o4, StepOutcome::SleepUntil(1_800_000_450 + 3600));
        assert_eq!(
            sched.state.pools.get("gemini").unwrap().consecutive_failures,
            4
        );

        let _ = std::fs::remove_dir_all(state_path.parent().unwrap());
    }

    #[test]
    fn cold_start_sync_failures_escalate_to_circuit_breaker() {
        let cfg = Config::default();
        let clock = FakeClock::new(1_800_000_000);
        let delay = InstantDelay(&clock);
        let logger = Logger::new(None, LogLevel::Error);
        let notifier = NullNotifier;
        let client = MockAgyClient::new();
        for _ in 0..4 {
            client
                .usage_queue
                .borrow_mut()
                .push_back(Err(AgyError::CommandFailed("usage endpoint down".into())));
        }

        let state_path = temp_state_path("init_circuit_breaker");
        let mut sched = Scheduler {
            config: &cfg,
            state_path: state_path.clone(),
            state: AppState::default(),
            client: &client,
            clock: &clock,
            delay: &delay,
            logger: &logger,
            notifier: &notifier,
        };

        let (o1, _) = sched.run_step(false, false);
        assert_eq!(o1, StepOutcome::SleepUntil(1_800_000_000 + 30));
        clock.set(1_800_000_030);
        let (o2, _) = sched.run_step(false, false);
        assert_eq!(o2, StepOutcome::SleepUntil(1_800_000_030 + 120));
        clock.set(1_800_000_150);
        let (o3, _) = sched.run_step(false, false);
        assert_eq!(o3, StepOutcome::SleepUntil(1_800_000_150 + 300));
        clock.set(1_800_000_450);
        let (o4, _) = sched.run_step(false, false);
        assert_eq!(o4, StepOutcome::SleepUntil(1_800_000_450 + 3600));
        assert_eq!(sched.state.sync_consecutive_failures, 4);

        let _ = std::fs::remove_dir_all(state_path.parent().unwrap());
    }

    #[test]
    fn deferred_multi_pool_sync_failures_honor_backoff_and_circuit_breaker() {
        let cfg = Config::default();
        let t0 = 1_800_000_000;
        let clock = FakeClock::new(t0);
        let delay = InstantDelay(&clock);
        let logger = Logger::new(None, LogLevel::Error);
        let notifier = NullNotifier;
        let client = MockAgyClient::new();
        for _ in 0..4 {
            client
                .usage_queue
                .borrow_mut()
                .push_back(Err(AgyError::CommandFailed("usage endpoint down".into())));
        }

        let mut st = AppState::default();
        st.last_usage_fetch_utc = Some(t0 - 86_400);
        st.needs_usage_sync = true;
        let mut claude = PoolState::new("claude-weekly".into());
        claude.end_time_utc = Some(t0 + 500_000);
        claude.end_time_source = EndTimeSource::Server;
        let mut gemini = PoolState::new("gemini-weekly".into());
        gemini.end_time_utc = Some(t0 + 500_000);
        gemini.end_time_source = EndTimeSource::Server;
        st.pools.insert("claude".into(), claude);
        st.pools.insert("gemini".into(), gemini);

        let state_path = temp_state_path("multi_pool_sync_backoff");
        let mut sched = Scheduler {
            config: &cfg,
            state_path: state_path.clone(),
            state: st,
            client: &client,
            clock: &clock,
            delay: &delay,
            logger: &logger,
            notifier: &notifier,
        };

        let (o1, _) = sched.run_step(false, false);
        assert_eq!(o1, StepOutcome::SleepUntil(t0 + 30));
        clock.set(t0 + 30);
        let (o2, _) = sched.run_step(false, false);
        assert_eq!(o2, StepOutcome::SleepUntil(t0 + 30 + 120));
        clock.set(t0 + 150);
        let (o3, _) = sched.run_step(false, false);
        assert_eq!(o3, StepOutcome::SleepUntil(t0 + 150 + 300));
        clock.set(t0 + 450);
        let (o4, _) = sched.run_step(false, false);
        assert_eq!(o4, StepOutcome::SleepUntil(t0 + 450 + 3600));

        assert_eq!(sched.state.sync_consecutive_failures, 4);
        assert_eq!(sched.state.pools.get("claude").unwrap().consecutive_failures, 0);
        assert_eq!(sched.state.pools.get("gemini").unwrap().consecutive_failures, 0);

        let _ = std::fs::remove_dir_all(state_path.parent().unwrap());
    }

    #[test]
    fn invalid_model_error_invalidates_cached_model_and_rediscovers() {
        let cfg = Config::default();
        let t0 = 1_800_000_000;
        let clock = FakeClock::new(t0);
        let delay = InstantDelay(&clock);
        let logger = Logger::new(None, LogLevel::Error);
        let notifier = NullNotifier;
        let client = MockAgyClient::new();
        client
            .ping_queue
            .borrow_mut()
            .push_back(Err(AgyError::InvalidModel("invalid model: gemini-retired-low".into())));
        client.ping_queue.borrow_mut().push_back(Ok(PingResult {
            conversation_id: Some("conv-new".into()),
            response: "ok".into(),
            total_tokens: Some(40),
        }));

        let mut st = AppState::default();
        st.last_usage_fetch_utc = Some(t0);
        st.discovered_models.insert(
            "gemini".into(),
            ModelSpec {
                model: "gemini-retired-low".into(),
                effort: None,
                source: "discovered".into(),
            },
        );
        st.pools
            .insert("gemini".into(), PoolState::new("gemini-weekly".into()));

        let state_path = temp_state_path("invalid_model_rediscover");
        let mut sched = Scheduler {
            config: &cfg,
            state_path: state_path.clone(),
            state: st,
            client: &client,
            clock: &clock,
            delay: &delay,
            logger: &logger,
            notifier: &notifier,
        };

        let (o1, st1) = sched.run_step(false, false);
        assert_eq!(st1.pings_sent, 0);
        assert_eq!(st1.errors, 1);
        assert!(!sched.state.discovered_models.contains_key("gemini"));
        assert_eq!(o1, StepOutcome::SleepUntil(t0 + 30));

        clock.set(t0 + 30);
        let (_, st2) = sched.run_step(false, false);
        assert_eq!(st2.pings_sent, 1);
        assert_eq!(
            client.ping_calls.borrow()[1].0,
            "gemini-4-hydrogen-low"
        );
        assert_eq!(
            sched.state.discovered_models.get("gemini").unwrap().model,
            "gemini-4-hydrogen-low"
        );

        let _ = std::fs::remove_dir_all(state_path.parent().unwrap());
    }
}
