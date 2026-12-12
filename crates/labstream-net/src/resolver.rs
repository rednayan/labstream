//! The background resolver.
//!
//! A one-shot resolve sends a wave of queries, waits, and returns what it
//! found. A background resolver keeps sending waves and keeps a list that
//! grows when a stream appears and shrinks when one stops answering
//! (`src/resolver_impl.cpp:130-168`).
//!
//! An application uses this to show a live list of streams. `GetAllStreams`,
//! one of the example programs of liblsl, does exactly that.

use crate::info::StreamInfo;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long to wait between two waves.
///
/// `src/resolver_impl.cpp` adds `ContinuousResolveInterval` to
/// `MulticastMinRTT`, whose defaults are 0.5 and 0.5 (`src/api_config.cpp:307`
/// and `:311`).
fn wave_interval() -> Duration {
    let cfg = crate::config::get();
    let secs = cfg.continuous_resolve_interval + cfg.multicast_min_rtt;
    let clamped = if !secs.is_finite() || secs <= 0.0 {
        1.0
    } else {
        secs.min(3600.0)
    };
    Duration::from_secs_f64(clamped)
}

struct Shared {
    /// One entry for each stream, with the clock reading of the last answer.
    found: Mutex<HashMap<String, (StreamInfo, f64)>>,
    stop: AtomicBool,
    stopped: Mutex<bool>,
    wake: Condvar,
}

/// A resolver that keeps looking.
pub struct ContinuousResolver {
    shared: Arc<Shared>,
    /// How long a stream stays in the list after its last answer, in seconds.
    forget_after: f64,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ContinuousResolver {
    /// Start looking for streams that match a query.
    ///
    /// The thread stops when the resolver is dropped.
    pub fn new(query: &str, forget_after: f64) -> ContinuousResolver {
        let shared = Arc::new(Shared {
            found: Mutex::new(HashMap::new()),
            stop: AtomicBool::new(false),
            stopped: Mutex::new(false),
            wake: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let q = query.to_string();
        let worker = std::thread::spawn(move || wave_loop(&q, worker_shared));
        ContinuousResolver {
            shared,
            forget_after,
            worker: Some(worker),
        }
    }

    /// The streams that answered lately.
    ///
    /// A stream whose last answer is older than `forget_after` is removed
    /// here, not by the thread. liblsl does the same
    /// (`src/resolver_impl.cpp:151-168`), so a caller that never asks keeps
    /// every entry.
    pub fn results(&self, max: usize) -> Vec<StreamInfo> {
        let now = crate::clock();
        let mut map = self.shared.found.lock().unwrap();
        map.retain(|_, (_, seen)| *seen >= now - self.forget_after);
        map.values().take(max).map(|(i, _)| i.clone()).collect()
    }

    /// How many streams the resolver holds, without removing any.
    pub fn len(&self) -> usize {
        self.shared.found.lock().unwrap().len()
    }

    /// True when the resolver holds no stream.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for ContinuousResolver {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        {
            let mut stopped = self.shared.stopped.lock().unwrap();
            *stopped = true;
        }
        self.shared.wake.notify_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// Send a wave, collect the answers, wait, and repeat.
fn wave_loop(query: &str, shared: Arc<Shared>) {
    let cfg = crate::config::get();
    let mut wave = match crate::inlet::QueryWave::open() {
        Ok(w) => w,
        Err(_) => return,
    };
    let mut round: u32 = 0;
    while !shared.stop.load(Ordering::SeqCst) {
        let wave_start = Instant::now();
        wave.send(query);
        let empty = shared.found.lock().unwrap().is_empty();
        let run_fallback = match cfg.fallback_discovery {
            crate::config::FallbackDiscovery::Off => false,
            crate::config::FallbackDiscovery::Subnet => true,
            crate::config::FallbackDiscovery::Auto => round > 0 && empty,
        };
        if run_fallback {
            wave.send_fallback(query, round.saturating_sub(1));
        }
        let mut answers = wave.collect_until(Duration::from_millis(400), |_| false, &shared.stop);
        if !shared.stop.load(Ordering::SeqCst)
            && answers.is_empty()
            && run_fallback
            && !cfg.known_peers.is_empty()
        {
            answers =
                crate::inlet::probe_peers_tcp(&cfg.known_peers, query, Duration::from_millis(400));
        }
        if !answers.is_empty() {
            let now = crate::clock();
            let mut map = shared.found.lock().unwrap();
            for info in answers {
                map.insert(info.uid.clone(), (info, now));
            }
        }
        round = round.saturating_add(1);
        // Schedule the next wave relative to `wave_start` so the period matches
        // `src/resolver_impl.cpp:180-192` instead of adding collection time.
        let next_wave = wave_start + wave_interval();
        let mut stopped = shared.stopped.lock().unwrap();
        while !*stopped {
            let left = next_wave.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let (guard, _) = shared.wake.wait_timeout(stopped, left).unwrap();
            stopped = guard;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Outlet;
    use labstream_wire::Format;

    #[test]
    fn continuous_resolver_keeps_stream_alive_under_short_forget_after_and_joins_on_drop() {
        let mut info = StreamInfo::new("ContResPeriod", "EEG", 1, Format::Float32, 100.0);
        info.source_id = "cont-res-period-1".to_string();
        let Ok(_outlet) = Outlet::new(info) else {
            eprintln!("no local network; skipping");
            return;
        };
        let resolver = ContinuousResolver::new("source_id='cont-res-period-1'", 1.35);

        let deadline = Instant::now() + Duration::from_secs(3);
        while resolver.results(4).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !resolver.results(4).is_empty(),
            "expected stream to be discovered"
        );

        // Stay continuously visible across a full 1.0 s wave cycle with forget_after = 1.35 s.
        let check_end = Instant::now() + Duration::from_millis(1600);
        while Instant::now() < check_end {
            assert!(
                !resolver.results(4).is_empty(),
                "stream flickered out before forget_after expired"
            );
            std::thread::sleep(Duration::from_millis(100));
        }

        let t0 = Instant::now();
        drop(resolver);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "ContinuousResolver::drop took {:?}",
            t0.elapsed()
        );
    }
}
