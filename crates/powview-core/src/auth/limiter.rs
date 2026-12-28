//! The in-memory limit of failed sign-ins, per client network.
//!
//! The limit counts the failed attempts of each client network inside a window. The server layer
//! keeps one [`LoginLimiter`] behind its own lock and calls it before and after every password
//! check.

use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

use indexmap::IndexMap;

/// Failed sign-ins of one client are remembered for this long.
pub(crate) const LOGIN_WINDOW: Duration = Duration::from_mins(15);

/// This many failures in the window block even a correct password.
pub(crate) const LOGIN_LIMIT: usize = 10;

/// At most this many clients are tracked.
pub(crate) const MAX_TRACKED_CLIENTS: usize = 10_000;

/// Stale entries are swept at most this often.
pub(crate) const LOGIN_SWEEP_INTERVAL: Duration = Duration::from_mins(1);

/// One client has too many failed sign-ins. HTTP answers 429 with
/// `retry_after_sec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitError {
    /// Seconds until the oldest failure leaves the window, rounded up.
    pub retry_after_sec: u64,
}

impl std::fmt::Display for RateLimitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Too many failed sign-in attempts. Try again later.")
    }
}

impl std::error::Error for RateLimitError {}

/// Who a failed sign-in counts for: an IPv4 address, or the /64 network of an IPv6 address.
///
/// An IPv6 client usually has a whole /64 network and can use another address of it for every
/// attempt. An IPv4 address that arrived over IPv6 (`::ffff:192.0.2.1`) is that IPv4 address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClientNetwork(IpAddr);

impl From<IpAddr> for ClientNetwork {
    fn from(address: IpAddr) -> Self {
        Self(match address.to_canonical() {
            IpAddr::V6(address) => {
                Ipv6Addr::from_bits(address.to_bits() & (u128::MAX << 64)).into()
            }
            address @ IpAddr::V4(_) => address,
        })
    }
}

/// In-memory failed sign-in tracking, one bucket per client.
///
/// The failures live in memory only; a restart clears them. The methods take `&mut self`, so the
/// server layer can keep one limiter behind its own lock.
///
/// The server calls [`check`](Self::check) and then [`record_failure`](Self::record_failure) under
/// one lock before it verifies a password, and [`clear`](Self::clear) after a success. Each attempt
/// is counted before its password is checked, so attempts that run at the same time cannot all
/// pass the limit.
#[derive(Debug, Default)]
pub struct LoginLimiter {
    /// Least recently failed first.
    failures: IndexMap<ClientNetwork, Vec<Instant>>,
    /// The last sweep, or `None` before the first one, so the first check sweeps.
    last_sweep: Option<Instant>,
}

impl LoginLimiter {
    /// An empty limiter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Refuses a client that has ten failures inside the 15 minute window. Call it before any
    /// password check. The failures that left the window are forgotten.
    ///
    /// # Errors
    /// [`RateLimitError`] with the seconds, rounded up, until the oldest failure
    /// falls out of the window.
    pub fn check(&mut self, client: ClientNetwork, now: Instant) -> Result<(), RateLimitError> {
        self.sweep(now);
        let Some(times) = self.failures.get_mut(&client) else {
            return Ok(());
        };
        times.retain(|at| now.saturating_duration_since(*at) < LOGIN_WINDOW);
        if times.len() < LOGIN_LIMIT {
            return Ok(());
        }
        // Every kept failure is inside the window, so the oldest one has time left.
        let elapsed = now.saturating_duration_since(times[0]);
        let remaining = LOGIN_WINDOW.saturating_sub(elapsed);
        let retry_after_sec = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
        Err(RateLimitError { retry_after_sec })
    }

    /// Counts one failed attempt at `at`, without a password check.
    ///
    /// The server counts an attempt right after [`check`](Self::check), so the attempt is in the
    /// count before its password is verified. A successful sign-in then calls
    /// [`clear`](Self::clear). Over [`MAX_TRACKED_CLIENTS`], the client whose last failure is the
    /// oldest is forgotten.
    pub fn record_failure(&mut self, client: ClientNetwork, at: Instant) {
        // Taken out and put back, so the client moves to the end.
        let mut times = self.failures.shift_remove(&client).unwrap_or_default();
        times.push(at);
        self.failures.insert(client, times);
        while self.failures.len() > MAX_TRACKED_CLIENTS {
            self.failures.shift_remove_index(0);
        }
    }

    /// Forgets every failure of this client, like a successful sign-in.
    pub fn clear(&mut self, client: ClientNetwork) {
        self.failures.shift_remove(&client);
    }

    /// Drops entries whose failures are all outside the window, at most once
    /// per [`LOGIN_SWEEP_INTERVAL`].
    fn sweep(&mut self, now: Instant) {
        if self
            .last_sweep
            .is_some_and(|last| now.saturating_duration_since(last) < LOGIN_SWEEP_INTERVAL)
        {
            return;
        }
        self.last_sweep = Some(now);
        self.failures.retain(|_, times| {
            times.retain(|at| now.saturating_duration_since(*at) < LOGIN_WINDOW);
            !times.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    impl LoginLimiter {
        /// The tracked clients, least recently failed first.
        fn tracked(&self) -> Vec<ClientNetwork> {
            self.failures.keys().copied().collect()
        }
    }

    /// The client of an address.
    fn client(address: &str) -> ClientNetwork {
        address.parse::<IpAddr>().expect("an address").into()
    }

    /// The client number `index` of many.
    fn client_at(index: usize) -> ClientNetwork {
        let number = u32::try_from(index).expect("a small index");
        IpAddr::V4(Ipv4Addr::from_bits(0x0A00_0000 + number)).into()
    }

    #[test]
    fn failures_outside_the_window_are_swept_at_most_once_a_minute() {
        let start = Instant::now();
        let mut limiter = LoginLimiter::new();
        // a failed sign-in, the way the server drives the limiter
        let fail = |limiter: &mut LoginLimiter, address: &str, now: Instant| {
            limiter
                .check(client(address), now)
                .expect("under the limit");
            limiter.record_failure(client(address), now);
        };
        for address in ["198.51.100.50", "198.51.100.51", "198.51.100.52"] {
            fail(&mut limiter, address, start);
        }
        assert_eq!(
            limiter.tracked(),
            ["198.51.100.50", "198.51.100.51", "198.51.100.52"].map(client)
        );

        let later = start + Duration::from_secs(16 * 60);
        fail(&mut limiter, "198.51.100.99", later);
        assert_eq!(limiter.tracked(), [client("198.51.100.99")]);
    }

    #[test]
    fn a_check_neither_reorders_nor_evicts() {
        let now = Instant::now();
        let mut limiter = LoginLimiter::new();
        for index in 0..MAX_TRACKED_CLIENTS {
            limiter.record_failure(client_at(index), now);
        }
        limiter.check(client_at(0), now).expect("under the limit");
        let tracked = limiter.tracked();
        assert_eq!(tracked.len(), MAX_TRACKED_CLIENTS);
        assert_eq!(tracked[0], client_at(0));
        // The next recorded failure therefore evicts index 0, not index 1.
        limiter.record_failure(client_at(MAX_TRACKED_CLIENTS), now);
        let tracked = limiter.tracked();
        assert_eq!(tracked.len(), MAX_TRACKED_CLIENTS);
        assert!(!tracked.contains(&client_at(0)));
        assert!(tracked.contains(&client_at(1)));
    }

    #[test]
    fn tracked_clients_are_capped_and_the_least_recently_failed_is_dropped() {
        let now = Instant::now();
        let mut limiter = LoginLimiter::new();
        for index in 0..MAX_TRACKED_CLIENTS {
            limiter.record_failure(client_at(index), now);
        }
        assert_eq!(limiter.tracked().len(), MAX_TRACKED_CLIENTS);

        let first = client_at(0);
        limiter.record_failure(first, now);
        let extra = client_at(MAX_TRACKED_CLIENTS);
        limiter.record_failure(extra, now);

        let tracked = limiter.tracked();
        assert_eq!(tracked.len(), MAX_TRACKED_CLIENTS);
        assert!(tracked.contains(&first));
        assert!(!tracked.contains(&client_at(1)));
        assert!(tracked.contains(&extra));
    }

    #[test]
    fn retry_after_counts_the_time_left_in_whole_seconds_rounded_up() {
        let start = Instant::now();
        let mut limiter = LoginLimiter::new();
        for _ in 0..LOGIN_LIMIT {
            limiter.record_failure(client("198.51.100.60"), start);
        }
        // Exactly one second after the first failure, 899 seconds are left.
        let error = limiter
            .check(client("198.51.100.60"), start + Duration::from_secs(1))
            .expect_err("over the limit");
        assert_eq!(error.retry_after_sec, 899);
        // A millisecond later, 899.999 seconds are left, which rounds up to 900.
        let error = limiter
            .check(client("198.51.100.60"), start + Duration::from_millis(1))
            .expect_err("over the limit");
        assert_eq!(error.retry_after_sec, 900);
        // Once the window has passed, the address may try again.
        assert!(
            limiter
                .check(client("198.51.100.60"), start + LOGIN_WINDOW)
                .is_ok()
        );
    }

    #[test]
    fn an_ipv6_client_is_its_network_and_a_mapped_address_is_its_ipv4_address() {
        assert_eq!(client("2001:db8:1:2::5"), client("2001:db8:1:2:ffff::9"));
        assert_ne!(client("2001:db8:1:2::5"), client("2001:db8:1:3::5"));
        assert_eq!(client("::ffff:192.0.2.1"), client("192.0.2.1"));
        assert_ne!(client("192.0.2.1"), client("192.0.2.2"));

        let now = Instant::now();
        let mut limiter = LoginLimiter::new();
        for host in 0..LOGIN_LIMIT {
            limiter.record_failure(client(&format!("2001:db8:1:2::{host:x}")), now);
        }
        assert!(limiter.check(client("2001:db8:1:2::ffff"), now).is_err());
        assert!(limiter.check(client("2001:db8:1:3::1"), now).is_ok());
    }
}
