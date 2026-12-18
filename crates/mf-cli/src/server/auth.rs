//! Bearer token verification and short-lived WebSocket ticket management.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

/// Lifetime of a single-use browser WebSocket ticket.
pub const WS_TICKET_TTL: Duration = Duration::from_secs(30);
const MAX_ACTIVE_TICKETS: usize = 256;

/// Authentication policy for the HTTP and WebSocket server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthConfig {
    /// Require `Authorization: Bearer <token>` (or a single-use WS ticket) on protected routes.
    Token(String),
    /// Disable authentication (permitted only for loopback TCP or Unix domain sockets).
    Disabled,
}

impl AuthConfig {
    pub fn generate() -> Self {
        Self::Token(generate_secret_hex())
    }

    pub fn token(&self) -> Option<&str> {
        match self {
            Self::Token(token) => Some(token.as_str()),
            Self::Disabled => None,
        }
    }

    /// Reject disabled auth or weak tokens when binding a non-loopback TCP socket.
    pub fn validate_for_tcp(&self, addr: SocketAddr) -> Result<(), &'static str> {
        let non_loopback = !addr.ip().is_loopback();
        match self {
            Self::Disabled if non_loopback => Err(
                "refusing to bind a non-loopback TCP address without authentication; provide --token, --token-file, MF_TOKEN, or --generate-token",
            ),
            Self::Token(token) if token.trim().is_empty() => {
                Err("authentication token must not be blank")
            }
            Self::Token(token) if non_loopback && token.len() < 16 => Err(
                "authentication token for a non-loopback TCP address must be at least 16 characters",
            ),
            _ => Ok(()),
        }
    }

    pub fn verify_bearer(&self, header_value: Option<&str>) -> bool {
        let Self::Token(expected) = self else {
            return true;
        };
        let Some(value) = header_value else {
            return false;
        };
        let Some(candidate) = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
        else {
            return false;
        };
        constant_time_str_eq(expected, candidate.trim())
    }
}

/// Generate a 256-bit cryptographically random hex token.
pub fn generate_secret_hex() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS CSPRNG is available");
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// Bounded store of single-use WebSocket upgrade tickets.
#[derive(Default)]
pub struct WsTicketStore {
    tickets: Mutex<BTreeMap<String, Instant>>,
}

impl WsTicketStore {
    pub fn issue(&self) -> String {
        let now = Instant::now();
        let mut tickets = self
            .tickets
            .lock()
            .expect("ws ticket lock was not poisoned");
        tickets.retain(|_, expires| *expires > now);
        while tickets.len() >= MAX_ACTIVE_TICKETS {
            tickets.pop_first();
        }
        let ticket = generate_secret_hex();
        tickets.insert(ticket.clone(), now + WS_TICKET_TTL);
        ticket
    }

    pub fn redeem(&self, ticket: &str) -> bool {
        let now = Instant::now();
        let mut tickets = self
            .tickets
            .lock()
            .expect("ws ticket lock was not poisoned");
        tickets.retain(|_, expires| *expires > now);
        tickets.remove(ticket).is_some_and(|expires| expires > now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn non_loopback_requires_non_trivial_token() {
        let public = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8787);
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787);
        assert!(AuthConfig::Disabled.validate_for_tcp(public).is_err());
        assert!(AuthConfig::Disabled.validate_for_tcp(loopback).is_ok());
        assert!(AuthConfig::Disabled.token().is_none());
        assert_eq!(AuthConfig::Token("abc".into()).token(), Some("abc"));
        assert!(
            AuthConfig::Token("   ".into())
                .validate_for_tcp(loopback)
                .is_err()
        );
        assert!(
            AuthConfig::Token(String::new())
                .validate_for_tcp(public)
                .is_err()
        );
        assert!(
            AuthConfig::Token("short".into())
                .validate_for_tcp(public)
                .is_err()
        );
        assert!(AuthConfig::generate().validate_for_tcp(public).is_ok());
    }

    #[test]
    fn bearer_and_tickets_enforce_exact_and_single_use_semantics() {
        assert!(AuthConfig::Disabled.verify_bearer(None));

        let auth = AuthConfig::Token("0123456789abcdef".into());
        assert!(auth.verify_bearer(Some("Bearer 0123456789abcdef")));
        assert!(auth.verify_bearer(Some("bearer  0123456789abcdef ")));
        assert!(!auth.verify_bearer(Some("Basic 0123456789abcdef")));
        assert!(!auth.verify_bearer(Some("0123456789abcdef")));
        assert!(!auth.verify_bearer(Some("Bearer wrong")));
        assert!(!auth.verify_bearer(None));

        let store = WsTicketStore::default();
        let ticket = store.issue();
        assert!(store.redeem(&ticket));
        assert!(!store.redeem(&ticket));
    }

    #[test]
    fn ticket_store_bounds_active_tickets_and_evicts_expired() {
        let store = WsTicketStore::default();
        if let Some(past) = Instant::now().checked_sub(Duration::from_secs(1)) {
            store.tickets.lock().unwrap().insert("expired".into(), past);
            assert!(!store.redeem("expired"));
        }

        let mut last = String::new();
        for _ in 0..(MAX_ACTIVE_TICKETS + 5) {
            last = store.issue();
        }
        assert_eq!(store.tickets.lock().unwrap().len(), MAX_ACTIVE_TICKETS);
        assert!(store.redeem(&last));
        assert!(!store.redeem(&last));
    }
}
