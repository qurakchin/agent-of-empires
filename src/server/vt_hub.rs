//! Daemon-owned warm cache and change notifications for live `VtChannel`s.
//!
//! Because tmux permits only one `pipe-pane` command per pane, `aoe-serve` is the
//! sole process that arms `VtChannel`s for daemon-managed sessions. Both browser
//! WebSockets and local TUI clients subscribe to `/sessions/{id}/live-ws`, sharing
//! the same in-process `Arc<VtChannel>` registered in `crate::tmux::vt::REGISTRY`.
//!
//! When the last viewer disconnects, `VtHub` retains the live channel for
//! [`WARM_TTL`] (bounded to [`MAX_WARM_CHANNELS`] LRU entries) so session switching
//! (`A -> B -> A`) and refreshes reuse the already-seeded pipe in ~0ms while the
//! dozens of idle sessions hold zero pipes and consume zero VT CPU.
//!
//! All `Arc` drops happen strictly **outside** the internal mutex because
//! `VtChannel::drop` can fork `tmux pipe-pane` to disarm the forwarder.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// How long an unused live `VtChannel` stays warm after a viewer disconnects.
pub(crate) const WARM_TTL: Duration = Duration::from_secs(12);
/// Maximum number of warm (idle) `VtChannel`s retained simultaneously.
pub(crate) const MAX_WARM_CHANNELS: usize = 8;
/// Background sweep cadence for expired or dead warm entries.
pub(crate) const SWEEP_INTERVAL: Duration = Duration::from_secs(2);
/// Capacity of per-session owner-change notification channels.
const OWNER_EVENT_CAPACITY: usize = 16;

/// Minimal lifecycle contract for a warm-cached channel, enabling deterministic
/// unit and concurrency stress tests without spawning tmux.
pub(crate) trait WarmChannel: Send + Sync + 'static {
    fn is_live(&self) -> bool;
}

#[cfg(unix)]
impl WarmChannel for crate::tmux::vt::VtChannel {
    fn is_live(&self) -> bool {
        self.is_alive()
    }
}

struct WarmEntry<C: WarmChannel> {
    channel: Arc<C>,
    last_used: Instant,
}

/// Generic LRU + TTL warm cache backing [`VtHub`].
pub(crate) struct WarmCache<C: WarmChannel> {
    warm_ttl: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<String, WarmEntry<C>>>,
}

impl<C: WarmChannel> WarmCache<C> {
    pub(crate) fn new(warm_ttl: Duration, max_entries: usize) -> Self {
        Self {
            warm_ttl,
            max_entries,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Retain `channel` as warm if it is still alive and `max_entries > 0`.
    /// Dead entries and LRU overflow are extracted and dropped outside the lock.
    pub(crate) fn retain_warm_at(&self, key: &str, channel: Arc<C>, now: Instant) {
        if !channel.is_live() || self.max_entries == 0 {
            self.evict(key);
            return;
        }
        let mut to_drop: Vec<Arc<C>> = Vec::new();
        {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Drop any dead entries first so they never consume LRU slots.
            let dead_keys: Vec<String> = guard
                .iter()
                .filter(|(_, entry)| !entry.channel.is_live())
                .map(|(k, _)| k.clone())
                .collect();
            for dead_key in dead_keys {
                if let Some(removed) = guard.remove(&dead_key) {
                    to_drop.push(removed.channel);
                }
            }
            if let Some(existing) = guard.insert(
                key.to_owned(),
                WarmEntry {
                    channel,
                    last_used: now,
                },
            ) {
                to_drop.push(existing.channel);
            }
            while guard.len() > self.max_entries {
                let oldest_key = guard
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(k, _)| k.clone());
                match oldest_key {
                    Some(k) => {
                        if let Some(removed) = guard.remove(&k) {
                            to_drop.push(removed.channel);
                        }
                    }
                    None => break,
                }
            }
        }
        drop(to_drop);
    }

    /// Touch a warm entry on access (returning the channel if still alive and fresh).
    #[cfg(test)]
    pub(crate) fn touch_at(&self, key: &str, now: Instant) -> Option<Arc<C>> {
        let mut dead: Option<Arc<C>> = None;
        let found = {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expired = guard.get(key).is_some_and(|entry| {
                !entry.channel.is_live() || now.duration_since(entry.last_used) >= self.warm_ttl
            });
            if expired {
                dead = guard.remove(key).map(|e| e.channel);
                None
            } else {
                guard.get_mut(key).map(|entry| {
                    entry.last_used = now;
                    Arc::clone(&entry.channel)
                })
            }
        };
        drop(dead);
        found
    }

    /// Immediately evict `key` and drop its channel outside the lock.
    pub(crate) fn evict(&self, key: &str) -> bool {
        let removed = {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(key).map(|e| e.channel)
        };
        let existed = removed.is_some();
        drop(removed);
        existed
    }

    /// Remove and drop all dead or TTL-expired warm entries outside the lock.
    pub(crate) fn sweep_expired_at(&self, now: Instant) -> usize {
        let to_drop: Vec<Arc<C>> = {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expired_keys: Vec<String> = guard
                .iter()
                .filter(|(_, entry)| {
                    !entry.channel.is_live() || now.duration_since(entry.last_used) >= self.warm_ttl
                })
                .map(|(k, _)| k.clone())
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|k| guard.remove(&k).map(|e| e.channel))
                .collect()
        };
        let count = to_drop.len();
        drop(to_drop);
        count
    }

    /// Remove and drop all warm entries outside the lock (daemon shutdown).
    pub(crate) fn clear(&self) -> usize {
        let to_drop: Vec<Arc<C>> = {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain().map(|(_, e)| e.channel).collect()
        };
        let count = to_drop.len();
        drop(to_drop);
        count
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// Process-wide daemon hub managing warm `VtChannel` retention and instant
/// `size_owner` change wakeups across co-resident Web and TUI subscribers.
pub(crate) struct VtHub {
    #[cfg(unix)]
    warm: WarmCache<crate::tmux::vt::VtChannel>,
    owner_events: Mutex<HashMap<String, broadcast::Sender<String>>>,
}

impl Default for VtHub {
    fn default() -> Self {
        Self::new()
    }
}

impl VtHub {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(unix)]
            warm: WarmCache::new(WARM_TTL, MAX_WARM_CHANNELS),
            owner_events: Mutex::new(HashMap::new()),
        }
    }

    /// Retain `channel` as warm. Dropping evicted/dead `VtChannel`s can fork `tmux`
    /// and join the reader thread, so async callers must use [`Self::retain_warm_async`].
    #[cfg(unix)]
    pub(crate) fn retain_warm(&self, tmux_name: &str, channel: Arc<crate::tmux::vt::VtChannel>) {
        self.warm.retain_warm_at(tmux_name, channel, Instant::now());
    }

    /// Offload [`Self::retain_warm`] onto Tokio's blocking pool so async workers
    /// never stall on `VtChannel::drop`.
    #[cfg(unix)]
    pub(crate) async fn retain_warm_async(
        self: &Arc<Self>,
        tmux_name: String,
        channel: Arc<crate::tmux::vt::VtChannel>,
    ) {
        let hub = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || {
            hub.retain_warm(&tmux_name, channel);
        })
        .await;
    }

    /// Evict the warm cache entry for `tmux_name` without closing active
    /// `owner_events` subscribers. Dropping the evicted `VtChannel` can fork
    /// `tmux` and join the reader thread, so async callers must use
    /// [`Self::evict_async`].
    pub(crate) fn evict(&self, tmux_name: &str) {
        #[cfg(unix)]
        self.warm.evict(tmux_name);
        let mut events = self
            .owner_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        events.retain(|_, tx| tx.receiver_count() > 0);
    }

    /// Offload [`Self::evict`] onto Tokio's blocking pool so async workers never
    /// stall on `VtChannel::drop`.
    pub(crate) async fn evict_async(self: &Arc<Self>, tmux_name: String) {
        let hub = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || {
            hub.evict(&tmux_name);
        })
        .await;
    }

    pub(crate) fn sweep_expired(&self) -> usize {
        let mut events = self
            .owner_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        events.retain(|_, tx| tx.receiver_count() > 0);
        drop(events);
        #[cfg(unix)]
        {
            self.warm.sweep_expired_at(Instant::now())
        }
        #[cfg(not(unix))]
        {
            0
        }
    }

    pub(crate) fn clear(&self) {
        #[cfg(unix)]
        self.warm.clear();
        let mut events = self
            .owner_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        events.clear();
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn warm_count(&self) -> usize {
        #[cfg(unix)]
        {
            self.warm.len()
        }
        #[cfg(not(unix))]
        {
            0
        }
    }

    /// Subscribe to immediate `size_owner` change notifications for `tmux_name`
    /// so claim/release transitions propagate in <5ms instead of waiting for the
    /// periodic heartbeat poll.
    pub(crate) fn subscribe_owner_changes(&self, tmux_name: &str) -> broadcast::Receiver<String> {
        let mut events = self
            .owner_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        events.retain(|_, tx| tx.receiver_count() > 0);
        events
            .entry(tmux_name.to_owned())
            .or_insert_with(|| broadcast::channel(OWNER_EVENT_CAPACITY).0)
            .subscribe()
    }

    /// Wake every other live subscriber watching `tmux_name` after a claim or release.
    /// `origin_owner_id` lets the initiating connection skip its own notification.
    pub(crate) fn notify_owner_changed(&self, tmux_name: &str, origin_owner_id: &str) {
        let tx = {
            let events = self
                .owner_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            events.get(tmux_name).cloned()
        };
        if let Some(tx) = tx {
            let _ = tx.send(origin_owner_id.to_owned());
        }
    }
}

/// Spawn the daemon background task that reaps expired/dead warm channels and
/// drops all remaining pipes promptly on shutdown.
pub(crate) fn spawn_reaper(hub: Arc<VtHub>, shutdown: CancellationToken) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    let hub = Arc::clone(&hub);
                    let _ = tokio::task::spawn_blocking(move || {
                        hub.sweep_expired();
                    })
                    .await;
                }
            }
        }
        let _ = tokio::task::spawn_blocking(move || {
            hub.clear();
        })
        .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FakeChannel {
        id: usize,
        alive: AtomicBool,
        drops: Arc<AtomicUsize>,
        cache_ref: Option<Arc<WarmCache<FakeChannel>>>,
    }

    impl FakeChannel {
        fn new(id: usize, drops: Arc<AtomicUsize>) -> Arc<Self> {
            Arc::new(Self {
                id,
                alive: AtomicBool::new(true),
                drops,
                cache_ref: None,
            })
        }
    }

    impl WarmChannel for FakeChannel {
        fn is_live(&self) -> bool {
            self.alive.load(Ordering::Relaxed)
        }
    }

    impl Drop for FakeChannel {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
            // Prove the cache mutex is never held during drop by re-entering it.
            if let Some(cache) = &self.cache_ref {
                let _ = cache.len();
            }
        }
    }

    #[test]
    fn retain_warm_hits_within_ttl_and_expires_after_ttl() {
        let cache = WarmCache::new(Duration::from_secs(12), 8);
        let drops = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();
        let ch = FakeChannel::new(1, drops.clone());
        cache.retain_warm_at("s1", ch, t0);
        assert_eq!(cache.len(), 1);
        assert_eq!(
            cache
                .touch_at("s1", t0 + Duration::from_secs(5))
                .map(|c| c.id),
            Some(1)
        );
        assert_eq!(drops.load(Ordering::Relaxed), 0);
        // Touching at t0+5 extends TTL until t0+17.
        assert_eq!(cache.sweep_expired_at(t0 + Duration::from_secs(12)), 0);
        assert_eq!(cache.sweep_expired_at(t0 + Duration::from_secs(16)), 0);
        assert_eq!(cache.sweep_expired_at(t0 + Duration::from_secs(17)), 1);
        assert_eq!(cache.len(), 0);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn retain_warm_evicts_lru_past_max_channels_outside_lock() {
        let cache = Arc::new(WarmCache::new(Duration::from_secs(60), 8));
        let drops = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();
        for i in 0..8 {
            let ch = Arc::new(FakeChannel {
                id: i,
                alive: AtomicBool::new(true),
                drops: drops.clone(),
                cache_ref: Some(cache.clone()),
            });
            cache.retain_warm_at(&format!("s{i}"), ch, t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(cache.len(), 8);
        // Touch s0 so s1 becomes the LRU victim.
        assert!(cache.touch_at("s0", t0 + Duration::from_secs(1)).is_some());
        let ch8 = Arc::new(FakeChannel {
            id: 8,
            alive: AtomicBool::new(true),
            drops: drops.clone(),
            cache_ref: Some(cache.clone()),
        });
        cache.retain_warm_at("s8", ch8, t0 + Duration::from_secs(2));
        assert_eq!(cache.len(), 8);
        assert!(cache.touch_at("s0", t0 + Duration::from_secs(3)).is_some());
        assert!(cache.touch_at("s1", t0 + Duration::from_secs(3)).is_none());
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn dead_channel_is_never_retained_and_pruned_on_sweep() {
        let cache = WarmCache::new(Duration::from_secs(60), 8);
        let drops = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();
        let dead = FakeChannel::new(1, drops.clone());
        dead.alive.store(false, Ordering::Relaxed);
        cache.retain_warm_at("dead", dead, t0);
        assert_eq!(cache.len(), 0);
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        let dying = FakeChannel::new(2, drops.clone());
        cache.retain_warm_at("dying", dying.clone(), t0);
        dying.alive.store(false, Ordering::Relaxed);
        drop(dying);
        assert_eq!(cache.sweep_expired_at(t0), 1);
        assert_eq!(drops.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn evict_and_clear_drop_outside_mutex() {
        let cache = Arc::new(WarmCache::new(Duration::from_secs(60), 8));
        let drops = Arc::new(AtomicUsize::new(0));
        let t0 = Instant::now();
        for i in 0..4 {
            let ch = Arc::new(FakeChannel {
                id: i,
                alive: AtomicBool::new(true),
                drops: drops.clone(),
                cache_ref: Some(cache.clone()),
            });
            cache.retain_warm_at(&format!("s{i}"), ch, t0);
        }
        assert!(cache.evict("s1"));
        assert!(!cache.evict("s1"));
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(cache.clear(), 3);
        assert_eq!(drops.load(Ordering::Relaxed), 4);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn fifty_way_concurrent_stress_has_no_deadlock_or_leak() {
        let cache = Arc::new(WarmCache::new(Duration::from_millis(50), 8));
        let drops = Arc::new(AtomicUsize::new(0));
        let created = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for t in 0..50usize {
            let cache = cache.clone();
            let drops = drops.clone();
            let created = created.clone();
            handles.push(std::thread::spawn(move || {
                for step in 0..20usize {
                    let key = format!("sess-{}", (t + step) % 10);
                    let id = created.fetch_add(1, Ordering::Relaxed);
                    let ch = Arc::new(FakeChannel {
                        id,
                        alive: AtomicBool::new(true),
                        drops: drops.clone(),
                        cache_ref: Some(cache.clone()),
                    });
                    let now = Instant::now();
                    cache.retain_warm_at(&key, ch, now);
                    if step % 3 == 0 {
                        let _ = cache.touch_at(&key, now);
                    }
                    if step % 5 == 0 {
                        cache.evict(&key);
                    }
                    if step % 7 == 0 {
                        cache.sweep_expired_at(now);
                    }
                }
            }));
        }
        for h in handles {
            h.join().expect("worker panicked");
        }
        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(
            drops.load(Ordering::Relaxed),
            created.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn owner_event_notifications_deliver_and_prune_on_drop() {
        let hub = VtHub::new();
        let mut rx1 = hub.subscribe_owner_changes("aoe_demo");
        let mut rx2 = hub.subscribe_owner_changes("aoe_demo");
        hub.notify_owner_changed("aoe_demo", "live-1");
        assert_eq!(rx1.try_recv().unwrap(), "live-1");
        assert_eq!(rx2.try_recv().unwrap(), "live-1");
        drop(rx1);
        drop(rx2);
        hub.sweep_expired();
        assert!(hub.owner_events.lock().unwrap().is_empty());
    }

    #[test]
    fn evict_preserves_active_owner_event_subscribers() {
        let hub = VtHub::new();
        let mut rx1 = hub.subscribe_owner_changes("aoe_demo");
        let mut rx2 = hub.subscribe_owner_changes("aoe_demo");
        hub.evict("aoe_demo");
        hub.notify_owner_changed("aoe_demo", "live-2");
        assert_eq!(rx1.try_recv().unwrap(), "live-2");
        assert_eq!(rx2.try_recv().unwrap(), "live-2");
    }

    #[tokio::test]
    async fn evict_async_completes_and_preserves_active_owner_events() {
        let hub = Arc::new(VtHub::new());
        let mut rx = hub.subscribe_owner_changes("aoe_async");
        hub.evict_async("aoe_async".to_owned()).await;
        hub.notify_owner_changed("aoe_async", "tui-7");
        assert_eq!(rx.try_recv().unwrap(), "tui-7");
    }
}
