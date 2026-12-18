//! Rate limiting and bounded on-disk storage (`data_dir/crash_reports/`,
//! rotating to the newest 200 reports) for `POST /api/v1/diagnostics/reports`.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Sliding window for diagnostic report ingestion rate limiting.
const RATE_WINDOW: Duration = Duration::from_mins(10);
/// Maximum reports accepted from one client IP inside [`RATE_WINDOW`].
const MAX_REPORTS_PER_IP: usize = 10;
/// Maximum reports accepted globally across all clients inside [`RATE_WINDOW`].
const MAX_REPORTS_GLOBAL: usize = 60;
/// Hard ceiling on distinct client IPs tracked at once so attackers cannot OOM.
const MAX_TRACKED_IPS: usize = 4_096;
/// Maximum stored crash report files retained in `data_dir/crash_reports/`.
pub(crate) const MAX_STORED_REPORTS: usize = 200;

struct LimiterState {
    per_ip: HashMap<IpAddr, VecDeque<Instant>>,
    global: VecDeque<Instant>,
}

/// Bounded in-memory sliding-window rate limiter for public diagnostic report
/// ingestion.
pub(crate) struct ReportRateLimiter {
    window: Duration,
    per_ip_limit: usize,
    global_limit: usize,
    state: Mutex<LimiterState>,
}

impl Default for ReportRateLimiter {
    fn default() -> Self {
        Self::new(RATE_WINDOW, MAX_REPORTS_PER_IP, MAX_REPORTS_GLOBAL)
    }
}

impl ReportRateLimiter {
    pub(crate) fn new(window: Duration, per_ip_limit: usize, global_limit: usize) -> Self {
        Self {
            window,
            per_ip_limit,
            global_limit,
            state: Mutex::new(LimiterState {
                per_ip: HashMap::new(),
                global: VecDeque::new(),
            }),
        }
    }

    /// Admit one report from `ip` at `now`, returning `Err(retry_after_secs)`
    /// when either the per-IP or global budget is exhausted.
    pub(crate) fn check(&self, ip: IpAddr, now: Instant) -> Result<(), u64> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let cutoff = now.checked_sub(self.window);
        prune_queue(&mut guard.global, cutoff);
        if guard.global.len() >= self.global_limit {
            let wait = retry_after_for(&guard.global, self.window, now);
            return Err(wait);
        }

        if let Some(bucket) = guard.per_ip.get_mut(&ip) {
            prune_queue(bucket, cutoff);
            if bucket.len() >= self.per_ip_limit {
                let wait = retry_after_for(bucket, self.window, now);
                return Err(wait);
            }
            bucket.push_back(now);
        } else {
            if guard.per_ip.len() >= MAX_TRACKED_IPS {
                guard.per_ip.retain(|_, queue| {
                    prune_queue(queue, cutoff);
                    !queue.is_empty()
                });
            }
            if guard.per_ip.len() >= MAX_TRACKED_IPS
                && let Some(oldest_ip) = guard
                    .per_ip
                    .iter()
                    .min_by_key(|(_, queue)| queue.back().copied())
                    .map(|(addr, _)| *addr)
            {
                guard.per_ip.remove(&oldest_ip);
            }
            let mut bucket = VecDeque::with_capacity(self.per_ip_limit.min(16));
            bucket.push_back(now);
            guard.per_ip.insert(ip, bucket);
        }

        guard.global.push_back(now);
        Ok(())
    }
}

fn prune_queue(queue: &mut VecDeque<Instant>, cutoff: Option<Instant>) {
    let Some(cutoff) = cutoff else {
        return;
    };
    while queue.front().is_some_and(|&ts| ts <= cutoff) {
        queue.pop_front();
    }
}

fn retry_after_for(queue: &VecDeque<Instant>, window: Duration, now: Instant) -> u64 {
    let remaining = queue
        .front()
        .and_then(|&oldest| oldest.checked_add(window))
        .map_or(window, |until| until.saturating_duration_since(now));
    remaining.as_secs().max(1)
}

/// Atomically persist one sanitized diagnostic report JSON payload into
/// `<data_dir>/crash_reports/` and rotate older files down to `max_reports`.
pub(crate) fn persist_report(
    data_dir: &Path,
    received_at_ms: u64,
    seq: u64,
    bytes: &[u8],
    max_reports: usize,
) -> io::Result<PathBuf> {
    let dir = data_dir.join("crash_reports");
    let existed = dir.try_exists()?;
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = existed;

    let stem = format!("{received_at_ms:013}-{seq:06}");
    let tmp_path = dir.join(format!("{stem}.json.tmp"));
    let final_path = dir.join(format!("{stem}.json"));

    {
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
    }
    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&tmp_path, &final_path)?;

    prune_oldest_reports(&dir, max_reports)?;
    Ok(final_path)
}

fn is_json_filename(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn prune_oldest_reports(dir: &Path, max_reports: usize) -> io::Result<()> {
    let mut files: Vec<String> = Vec::new();
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if is_json_filename(&name) {
            files.push(name);
        }
    }
    if files.len() <= max_reports {
        return Ok(());
    }
    files.sort();
    let remove_count = files.len().saturating_sub(max_reports);
    for stale in files.into_iter().take(remove_count) {
        let _ = fs::remove_file(dir.join(stale));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn rate_limiter_enforces_per_ip_and_global_caps() {
        let limiter = ReportRateLimiter::new(Duration::from_secs(60), 2, 3);
        let now = Instant::now();
        let ip_a = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let ip_b = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

        assert!(limiter.check(ip_a, now).is_ok());
        assert!(limiter.check(ip_a, now).is_ok());
        let retry = limiter.check(ip_a, now).expect_err("per-ip cap");
        assert!(retry >= 1);

        assert!(limiter.check(ip_b, now).is_ok());
        assert!(limiter.check(ip_b, now).is_err(), "global cap reached");

        let later = now + Duration::from_secs(61);
        assert!(limiter.check(ip_a, later).is_ok());
    }

    #[test]
    fn persist_report_rotates_oldest_reports_past_cap() {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "timbre-crash-reports-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);

        for seq in 1_u64..=205 {
            let ms = 1_700_000_000_000_u64 + seq;
            persist_report(&dir, ms, seq, br#"{"ok":true}"#, MAX_STORED_REPORTS)
                .expect("persist report");
        }

        let mut names: Vec<String> = fs::read_dir(dir.join("crash_reports"))
            .expect("read dir")
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| is_json_filename(n))
            .collect();
        names.sort();
        assert_eq!(names.len(), MAX_STORED_REPORTS);
        assert_eq!(
            names.first().map(String::as_str),
            Some("1700000000006-000006.json")
        );
        assert_eq!(
            names.last().map(String::as_str),
            Some("1700000000205-000205.json")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
