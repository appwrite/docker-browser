use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const DEFAULT_MAX_CONCURRENT_CAPTURES: usize = 3;

/// Parses `MAX_CONCURRENT_CAPTURES`. `0` disables the limit; omitted defaults to 3.
pub fn parse_max_concurrent_captures(value: Option<&str>) -> Result<usize, String> {
    let Some(raw) = value.filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_MAX_CONCURRENT_CAPTURES);
    };
    raw.parse::<usize>().map_err(|_| {
        format!("MAX_CONCURRENT_CAPTURES must be a non-negative integer, got \"{raw}\".")
    })
}

/// Optional concurrency limiter for in-flight browser captures.
/// Dropping the returned permit releases the slot immediately (including on request cancel).
#[derive(Clone)]
pub struct CaptureLimiter {
    semaphore: Option<Arc<Semaphore>>,
}

pub struct CapturePermit {
    _permit: Option<OwnedSemaphorePermit>,
}

impl CaptureLimiter {
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            semaphore: (max_concurrent > 0).then(|| Arc::new(Semaphore::new(max_concurrent))),
        }
    }

    pub async fn acquire(&self) -> CapturePermit {
        match &self.semaphore {
            Some(sem) => {
                let permit = sem
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("capture semaphore is never closed");
                CapturePermit {
                    _permit: Some(permit),
                }
            }
            None => CapturePermit { _permit: None },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn parses_max_concurrent_captures() {
        assert_eq!(parse_max_concurrent_captures(None).unwrap(), 3);
        assert_eq!(parse_max_concurrent_captures(Some("")).unwrap(), 3);
        assert_eq!(parse_max_concurrent_captures(Some("0")).unwrap(), 0);
        assert_eq!(parse_max_concurrent_captures(Some("5")).unwrap(), 5);
        assert!(parse_max_concurrent_captures(Some("-1")).is_err());
        assert!(parse_max_concurrent_captures(Some("abc")).is_err());
    }

    #[tokio::test]
    async fn bounds_concurrency_to_limit() {
        let limiter = CaptureLimiter::new(2);
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..6 {
            let l = limiter.clone();
            let a = active.clone();
            let p = peak.clone();
            handles.push(tokio::spawn(async move {
                let _permit = l.acquire().await;
                let now = a.fetch_add(1, Ordering::SeqCst) + 1;
                p.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                a.fetch_sub(1, Ordering::SeqCst);
            }));
        }

        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2);
    }
}
