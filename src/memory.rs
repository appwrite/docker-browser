use std::fs;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MEMORY_BUDGET_EXCEEDED: &str = "Chromium exceeded the memory budget and was restarted.";

const CGROUP_PATH: &str = "/sys/fs/cgroup";
const DEFAULT_BUDGET: f64 = 0.85;
const DEFAULT_IDLE_BUDGET: f64 = 0.35;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const SETTLE_DURATION: Duration = Duration::from_secs(1);
const MEBIBYTE: f64 = 1024.0 * 1024.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryUsage {
    pub used: u64,
    pub limit: u64,
}

pub type AsyncCallback = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
pub type MemoryReader = Arc<dyn Fn() -> Option<MemoryUsage> + Send + Sync>;

pub fn read_cgroup_memory() -> Option<MemoryUsage> {
    let limit_raw = fs::read_to_string(format!("{CGROUP_PATH}/memory.max")).ok()?;
    let limit_trimmed = limit_raw.trim();
    if limit_trimmed == "max" {
        return None;
    }
    let limit: u64 = limit_trimmed.parse().ok()?;

    let current: u64 = fs::read_to_string(format!("{CGROUP_PATH}/memory.current"))
        .ok()?
        .trim()
        .parse()
        .ok()?;

    let stat = fs::read_to_string(format!("{CGROUP_PATH}/memory.stat")).ok()?;
    let inactive_file = stat
        .lines()
        .find_map(|line| {
            line.strip_prefix("inactive_file ")?
                .trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0);

    Some(MemoryUsage {
        used: current.saturating_sub(inactive_file),
        limit,
    })
}

pub fn parse_memory_fraction(
    value: Option<&str>,
    default: f64,
    env_name: &str,
) -> Result<f64, String> {
    let Some(raw) = value.filter(|s| !s.is_empty()) else {
        return Ok(default);
    };
    let budget: f64 = raw.parse().map_err(|_| {
        format!("{env_name} must be a fraction of the memory limit between 0 and 1, got \"{raw}\".")
    })?;
    if !(budget > 0.0 && budget <= 1.0) {
        return Err(format!(
            "{env_name} must be a fraction of the memory limit between 0 and 1, got \"{raw}\"."
        ));
    }
    Ok(budget)
}

pub fn parse_memory_budget(value: Option<&str>) -> Result<f64, String> {
    parse_memory_fraction(value, DEFAULT_BUDGET, "MEMORY_BUDGET")
}

pub fn parse_memory_idle_budget(value: Option<&str>) -> Result<f64, String> {
    parse_memory_fraction(value, DEFAULT_IDLE_BUDGET, "MEMORY_IDLE_BUDGET")
}

struct GuardInner {
    read: MemoryReader,
    budget: f64,
    idle_budget: f64,
    restart: AsyncCallback,
    sleep: AsyncCallback,
    enabled: bool,
    state: Mutex<PollState>,
}

struct PollState {
    tracked: Vec<Arc<AtomicBool>>,
    polling: bool,
    settled_at: Option<Instant>,
}

#[derive(Clone)]
pub struct MemoryGuard {
    inner: Arc<GuardInner>,
}

pub struct TrackedCapture {
    inner: Arc<GuardInner>,
    exceeded: Arc<AtomicBool>,
    released: bool,
}

impl TrackedCapture {
    pub fn exceeded(&self) -> bool {
        self.exceeded.load(Ordering::SeqCst)
    }

    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;

        let became_idle = {
            let mut st = self.inner.state.lock().unwrap();
            if let Some(pos) = st
                .tracked
                .iter()
                .position(|entry| Arc::ptr_eq(entry, &self.exceeded))
            {
                st.tracked.swap_remove(pos);
            }
            st.tracked.is_empty()
        };

        // When the last capture finishes and working set is still elevated above
        // the idle budget, sleep Chromium immediately to return memory to the OS.
        if became_idle
            && self.inner.enabled
            && !self.exceeded()
            && let Some(usage) = (self.inner.read)()
            && (usage.used as f64) >= (usage.limit as f64) * self.inner.idle_budget
        {
            let used_mib = (usage.used as f64 / MEBIBYTE).round() as u64;
            let limit_mib = (usage.limit as f64 / MEBIBYTE).round() as u64;
            println!(
                "Memory idle budget exceeded: {used_mib} of {limit_mib} MiB, sleeping Chromium"
            );
            let sleep = Arc::clone(&self.inner.sleep);
            tokio::spawn(async move {
                sleep().await;
            });
        }
    }
}

impl Drop for TrackedCapture {
    fn drop(&mut self) {
        self.release();
    }
}

impl MemoryGuard {
    pub fn new(
        read: MemoryReader,
        budget: f64,
        idle_budget: f64,
        restart: AsyncCallback,
        sleep: AsyncCallback,
    ) -> Self {
        let enabled = read().is_some();
        Self {
            inner: Arc::new(GuardInner {
                read,
                budget,
                idle_budget,
                restart,
                sleep,
                enabled,
                state: Mutex::new(PollState {
                    tracked: Vec::new(),
                    polling: false,
                    settled_at: None,
                }),
            }),
        }
    }

    pub fn track(&self) -> TrackedCapture {
        let flag = Arc::new(AtomicBool::new(false));
        let start_poller = {
            let mut st = self.inner.state.lock().unwrap();
            st.tracked.push(Arc::clone(&flag));
            if self.inner.enabled && !st.polling {
                st.polling = true;
                true
            } else {
                false
            }
        };

        if start_poller {
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(POLL_INTERVAL);
                // First tick fires immediately; wait one interval to match setInterval.
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    let should_restart = {
                        let mut st = inner.state.lock().unwrap();
                        if st.tracked.is_empty() {
                            st.polling = false;
                            break;
                        }
                        if st.settled_at.is_some_and(|t| Instant::now() < t) {
                            false
                        } else if let Some(usage) = (inner.read)() {
                            if (usage.used as f64) >= (usage.limit as f64) * inner.budget {
                                for entry in &st.tracked {
                                    entry.store(true, Ordering::SeqCst);
                                }
                                st.settled_at = Some(Instant::now() + SETTLE_DURATION);
                                let used_mib = (usage.used as f64 / MEBIBYTE).round() as u64;
                                let limit_mib = (usage.limit as f64 / MEBIBYTE).round() as u64;
                                println!(
                                    "Memory budget exceeded: {used_mib} of {limit_mib} MiB, restarting Chromium"
                                );
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    };

                    if should_restart {
                        let restart = Arc::clone(&inner.restart);
                        tokio::spawn(async move {
                            restart().await;
                        });
                    }
                }
            });
        }

        TrackedCapture {
            inner: Arc::clone(&self.inner),
            exceeded: flag,
            released: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn parses_budget_values() {
        assert_eq!(parse_memory_budget(None).unwrap(), 0.85);
        assert_eq!(parse_memory_budget(Some("")).unwrap(), 0.85);
        assert_eq!(parse_memory_budget(Some("0.5")).unwrap(), 0.5);
        assert_eq!(parse_memory_budget(Some("1")).unwrap(), 1.0);
        assert!(parse_memory_budget(Some("0")).is_err());
        assert!(parse_memory_budget(Some("1.1")).is_err());
        assert!(parse_memory_budget(Some("abc")).is_err());

        assert_eq!(parse_memory_idle_budget(None).unwrap(), 0.35);
    }

    #[tokio::test]
    async fn triggers_restart_over_budget_and_sleep_over_idle_budget() {
        let used = Arc::new(std::sync::atomic::AtomicU64::new(400));
        let restarts = Arc::new(AtomicUsize::new(0));
        let sleeps = Arc::new(AtomicUsize::new(0));

        let used_r = Arc::clone(&used);
        let restarts_cb = Arc::clone(&restarts);
        let sleeps_cb = Arc::clone(&sleeps);

        let guard = MemoryGuard::new(
            Arc::new(move || {
                Some(MemoryUsage {
                    used: used_r.load(Ordering::SeqCst),
                    limit: 1000,
                })
            }),
            0.85,
            0.35,
            Arc::new(move || {
                let r = Arc::clone(&restarts_cb);
                Box::pin(async move {
                    r.fetch_add(1, Ordering::SeqCst);
                })
            }),
            Arc::new(move || {
                let s = Arc::clone(&sleeps_cb);
                Box::pin(async move {
                    s.fetch_add(1, Ordering::SeqCst);
                })
            }),
        );

        // Idle budget check on release (400 >= 350)
        {
            let capture = guard.track();
            assert!(!capture.exceeded());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(sleeps.load(Ordering::SeqCst), 1);
        assert_eq!(restarts.load(Ordering::SeqCst), 0);

        // Hard budget check during capture (900 >= 850)
        used.store(900, Ordering::SeqCst);
        let capture = guard.track();
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(capture.exceeded());
        assert_eq!(restarts.load(Ordering::SeqCst), 1);
    }
}
