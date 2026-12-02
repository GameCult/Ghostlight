//! What stands between the unauthenticated sign-in routes and the open internet.
//!
//! Browser binding. A Heimdall attempt handle is redeemable by whoever holds
//! it, so `begin` also mints a random secret, returns it to the beginning
//! browser as an HttpOnly cookie, and keeps only its hash against the handle.
//! `complete` must present that cookie, once, before the attempt expires: a
//! handle begun in one browser cannot be completed from another. This is the
//! OAuth `state` pattern (RFC 6749 section 10.12, CSRF on the redirect) and
//! the same binding PKCE (RFC 7636) gives a code: the party that starts the
//! flow holds a secret the interceptor never sees.
//!
//! Throttle. A fixed-window per-client counter on the same routes. Clients are
//! keyed by what the caller passes, which behind the reverse proxy is the
//! `X-Real-IP` value nginx sets.

use crate::app_session::secret_hash;
use chrono::{DateTime, Utc};
use rand::RngCore;
use std::{collections::HashMap, sync::Mutex};

pub(crate) const BEGIN_COOKIE: &str = "ghostlight_auth";
/// How long a begun sign-in may stay open, whatever Heimdall allows.
pub(crate) const BEGIN_TTL_SECONDS: i64 = 600;
const MAX_PENDING: usize = 4096;
const WINDOW_SECONDS: i64 = 60;
const MAX_PER_WINDOW: u32 = 30;
const MAX_CLIENTS: usize = 8192;

struct Pending {
    secret_hash: String,
    expires_at: DateTime<Utc>,
    /// The invite the browser presented at begin, held in memory only and for
    /// no longer than the attempt lives. Spent by `catalog.sign_in` at complete.
    invite: Option<String>,
}

#[derive(Default)]
pub(crate) struct AuthGuard {
    pending: Mutex<HashMap<String, Pending>>,
    windows: Mutex<HashMap<String, (i64, u32)>>,
}

impl AuthGuard {
    /// Opens a binding for `handle` and returns the secret for the browser's
    /// cookie, or `None` when too many sign-ins are already open.
    pub(crate) fn start(
        &self,
        handle: &str,
        invite: Option<String>,
        expires_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<String> {
        let mut pending = self.pending.lock().expect("auth guard");
        pending.retain(|_, attempt| attempt.expires_at > now);
        if pending.len() >= MAX_PENDING {
            return None;
        }
        let mut bytes = [0_u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let secret: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        pending.insert(
            handle.to_owned(),
            Pending {
                secret_hash: secret_hash(&secret),
                expires_at,
                invite,
            },
        );
        Some(secret)
    }

    /// Whether `secret` is the live binding for `handle`; spends nothing.
    pub(crate) fn matches(&self, handle: &str, secret: &str, now: DateTime<Utc>) -> bool {
        self.pending
            .lock()
            .expect("auth guard")
            .get(handle)
            .is_some_and(|attempt| attempt.expires_at > now && attempt.secret_hash == secret_hash(secret))
    }

    /// Spends the binding: `Some` exactly once for a live, matching secret,
    /// carrying the invite bound at begin; `None` when this is not that
    /// browser's attempt.
    pub(crate) fn consume(&self, handle: &str, secret: &str, now: DateTime<Utc>) -> Option<Option<String>> {
        let mut pending = self.pending.lock().expect("auth guard");
        if !pending
            .get(handle)
            .is_some_and(|attempt| attempt.expires_at > now && attempt.secret_hash == secret_hash(secret))
        {
            return None;
        }
        pending.remove(handle).map(|attempt| attempt.invite)
    }

    /// Counts one request from `client`; false once it has used its window.
    pub(crate) fn allow(&self, client: &str, now: DateTime<Utc>) -> bool {
        let window = now.timestamp().div_euclid(WINDOW_SECONDS);
        let mut windows = self.windows.lock().expect("auth guard");
        if windows.len() >= MAX_CLIENTS {
            windows.retain(|_, (started, _)| *started == window);
            if windows.len() >= MAX_CLIENTS && !windows.contains_key(client) {
                return false;
            }
        }
        let entry = windows.entry(client.to_owned()).or_insert((window, 0));
        if entry.0 != window {
            *entry = (window, 0);
        }
        entry.1 += 1;
        entry.1 <= MAX_PER_WINDOW
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn a_binding_is_spent_once_and_only_by_its_own_secret_and_handle() {
        let guard = AuthGuard::default();
        let now = Utc::now();
        let secret = guard.start("handle-a", None, now + Duration::minutes(5), now).unwrap();
        let other = guard.start("handle-b", None, now + Duration::minutes(5), now).unwrap();
        assert_ne!(secret, other);
        assert_eq!(secret.len(), 64);
        assert!(guard.matches("handle-a", &secret, now));
        assert!(!guard.matches("handle-a", &other, now), "another begin's secret");
        assert!(!guard.matches("handle-a", "", now));
        assert!(!guard.matches("handle-unknown", &secret, now));
        assert!(guard.consume("handle-a", &other, now).is_none());
        assert!(guard.matches("handle-a", &secret, now), "a refused spend keeps the binding");
        assert!(guard.consume("handle-a", &secret, now).is_some());
        assert!(guard.consume("handle-a", &secret, now).is_none(), "single use");
        assert!(!guard.matches("handle-a", &secret, now));
        assert!(guard.consume("handle-b", &other, now).is_some(), "the other binding is untouched");
    }

    #[test]
    fn the_invite_bound_at_begin_comes_back_once_to_the_beginning_browser_alone() {
        let guard = AuthGuard::default();
        let now = Utc::now();
        let soon = now + Duration::minutes(5);
        let secret = guard.start("h", Some("tok".into()), soon, now).unwrap();
        let other = guard.start("g", None, soon, now).unwrap();
        assert_eq!(guard.consume("h", &other, now), None, "another browser gets nothing and spends nothing");
        assert_eq!(guard.consume("h", &secret, now), Some(Some("tok".into())));
        assert_eq!(guard.consume("h", &secret, now), None);
        assert_eq!(guard.consume("g", &other, now), Some(None), "no invite bound is still this browser's");
    }

    #[test]
    fn a_binding_expires() {
        let guard = AuthGuard::default();
        let now = Utc::now();
        let expiry = now + Duration::minutes(5);
        let secret = guard.start("h", None, expiry, now).unwrap();
        assert!(guard.matches("h", &secret, expiry - Duration::seconds(1)));
        assert!(!guard.matches("h", &secret, expiry));
        assert!(guard.consume("h", &secret, expiry).is_none());
        assert!(guard.consume("h", &secret, expiry + Duration::hours(1)).is_none());
    }

    #[test]
    fn expired_bindings_are_dropped_and_the_open_set_is_bounded() {
        let guard = AuthGuard::default();
        let now = Utc::now();
        for index in 0..MAX_PENDING {
            assert!(guard.start(&format!("h{index}"), None, now + Duration::minutes(1), now).is_some());
        }
        assert!(guard.start("one-too-many", None, now + Duration::minutes(1), now).is_none());
        let later = now + Duration::minutes(2);
        assert!(guard.start("after-expiry", None, later + Duration::minutes(1), later).is_some());
        assert_eq!(guard.pending.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_client_gets_a_fixed_window_and_clients_are_counted_apart() {
        let guard = AuthGuard::default();
        let start = DateTime::<Utc>::from_timestamp(1_000_020, 0).unwrap();
        assert_eq!(start.timestamp() % WINDOW_SECONDS, 0);
        for _ in 0..MAX_PER_WINDOW {
            assert!(guard.allow("203.0.113.9", start));
        }
        assert!(!guard.allow("203.0.113.9", start + Duration::seconds(59)));
        assert!(guard.allow("203.0.113.10", start + Duration::seconds(59)), "another client");
        assert!(guard.allow("203.0.113.9", start + Duration::seconds(60)), "the next window");
    }

    #[test]
    fn a_full_client_table_forgets_old_windows_and_refuses_strangers_not_counts() {
        let guard = AuthGuard::default();
        let start = DateTime::<Utc>::from_timestamp(1_000_020, 0).unwrap();
        for index in 0..MAX_CLIENTS {
            guard.allow(&format!("old{index}"), start);
        }
        let later = start + Duration::seconds(WINDOW_SECONDS);
        for _ in 0..MAX_PER_WINDOW {
            assert!(guard.allow("busy", later));
        }
        for index in 0..MAX_CLIENTS {
            guard.allow(&format!("fresh{index}"), later);
        }
        assert!(!guard.allow("busy", later), "pruning keeps the current window's counts");
        assert!(guard.windows.lock().unwrap().len() <= MAX_CLIENTS);
        assert!(!guard.allow("brand-new", later), "a full table refuses a stranger rather than forget everyone");
    }

    #[test]
    fn a_binding_is_dead_at_its_expiry_instant_and_dropped_by_the_next_start() {
        let guard = AuthGuard::default();
        let now = Utc::now();
        guard.start("old", None, now + Duration::minutes(1), now).unwrap();
        let at_expiry = now + Duration::minutes(1);
        guard.start("new", None, at_expiry + Duration::minutes(1), at_expiry).unwrap();
        assert_eq!(guard.pending.lock().unwrap().len(), 1, "expiry is exclusive");
    }
}
