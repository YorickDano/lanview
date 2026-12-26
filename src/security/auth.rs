use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rand::Rng;
use rand::RngCore;
use rand::rngs::OsRng;
use subtle::ConstantTimeEq;

pub const SESSION_COOKIE_NAME: &str = "lanview_session";
pub const QR_TOKEN_TTL: Duration = Duration::from_secs(120);
pub const PIN_MAX_FAILURES: u32 = 5;
pub const PIN_LOCKOUT_DURATION: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone)]
pub struct AuthSecrets {
    pub pin: String,
    pub qr_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    InvalidToken,
    TokenExpired,
    TokenUsed,
    InvalidPin { remaining_attempts: u32 },
    RateLimited { retry_after_secs: u64 },
}

struct QrTokenState {
    value: String,
    created_at: Instant,
    used: bool,
}

struct PinFailureRecord {
    failures: u32,
    locked_until: Option<Instant>,
}

struct AuthState {
    pin: String,
    qr_token: QrTokenState,
    sessions: HashSet<String>,
    pin_failures: HashMap<IpAddr, PinFailureRecord>,
}

pub struct AuthManager {
    state: Mutex<AuthState>,
    qr_ttl: Duration,
}

impl AuthManager {
    pub fn new() -> Self {
        Self::with_qr_ttl(QR_TOKEN_TTL)
    }

    pub fn with_qr_ttl(qr_ttl: Duration) -> Self {
        let pin = generate_pin();
        let qr_token = generate_hex_token(16); // 128-bit
        Self {
            state: Mutex::new(AuthState {
                pin,
                qr_token: QrTokenState {
                    value: qr_token,
                    created_at: Instant::now(),
                    used: false,
                },
                sessions: HashSet::new(),
                pin_failures: HashMap::new(),
            }),
            qr_ttl,
        }
    }

    pub fn current_secrets(&self) -> AuthSecrets {
        let st = self.state.lock().unwrap();
        AuthSecrets {
            pin: st.pin.clone(),
            qr_token: st.qr_token.value.clone(),
        }
    }

    /// Invalidates all existing sessions and rotates both PIN and one-time QR token.
    pub fn rotate_all(&self) -> AuthSecrets {
        let mut st = self.state.lock().unwrap();
        st.sessions.clear();
        st.pin = generate_pin();
        st.qr_token = QrTokenState {
            value: generate_hex_token(16),
            created_at: Instant::now(),
            used: false,
        };
        AuthSecrets {
            pin: st.pin.clone(),
            qr_token: st.qr_token.value.clone(),
        }
    }

    /// Validates and immediately revokes the one-time QR token, issuing a 256-bit session cookie.
    pub fn exchange_qr_token(&self, candidate: &str) -> Result<String, AuthError> {
        self.exchange_qr_token_at(candidate, Instant::now())
    }

    fn exchange_qr_token_at(&self, candidate: &str, now: Instant) -> Result<String, AuthError> {
        let mut st = self.state.lock().unwrap();

        if !ct_str_eq(&st.qr_token.value, candidate) {
            return Err(AuthError::InvalidToken);
        }
        if st.qr_token.used {
            return Err(AuthError::TokenUsed);
        }
        if now.duration_since(st.qr_token.created_at) > self.qr_ttl {
            return Err(AuthError::TokenExpired);
        }

        st.qr_token.used = true;
        let session = generate_hex_token(32); // 256-bit
        st.sessions.insert(session.clone());
        Ok(session)
    }

    /// Verifies a 6-digit PIN with per-IP brute-force lockout (5 failures -> 5 min lockout).
    pub fn verify_pin(&self, client_ip: IpAddr, candidate: &str) -> Result<String, AuthError> {
        self.verify_pin_at(client_ip, candidate, Instant::now())
    }

    fn verify_pin_at(
        &self,
        client_ip: IpAddr,
        candidate: &str,
        now: Instant,
    ) -> Result<String, AuthError> {
        let mut st = self.state.lock().unwrap();

        if let Some(rec) = st.pin_failures.get_mut(&client_ip)
            && let Some(until) = rec.locked_until
        {
            if now < until {
                let retry_after_secs = until.duration_since(now).as_secs().max(1);
                return Err(AuthError::RateLimited { retry_after_secs });
            }
            // Lockout expired; reset counter.
            rec.failures = 0;
            rec.locked_until = None;
        }

        let trimmed = candidate.trim();
        if ct_str_eq(&st.pin, trimmed) {
            st.pin_failures.remove(&client_ip);
            let session = generate_hex_token(32);
            st.sessions.insert(session.clone());
            return Ok(session);
        }

        let rec = st.pin_failures.entry(client_ip).or_insert(PinFailureRecord {
            failures: 0,
            locked_until: None,
        });
        rec.failures = rec.failures.saturating_add(1);
        if rec.failures >= PIN_MAX_FAILURES {
            rec.locked_until = Some(now + PIN_LOCKOUT_DURATION);
            return Err(AuthError::RateLimited {
                retry_after_secs: PIN_LOCKOUT_DURATION.as_secs(),
            });
        }

        Err(AuthError::InvalidPin {
            remaining_attempts: PIN_MAX_FAILURES - rec.failures,
        })
    }

    /// Validates the `lanview_session` cookie using constant-time comparison across active sessions.
    pub fn validate_session_cookie(&self, cookie_header: Option<&str>) -> bool {
        let Some(token) = extract_session_cookie(cookie_header) else {
            return false;
        };
        let st = self.state.lock().unwrap();
        let mut matched = 0u8;
        for active in &st.sessions {
            if ct_str_eq(active, token) {
                matched |= 1;
            }
        }
        matched == 1
    }

    pub fn build_set_cookie_header(session_token: &str) -> String {
        format!("{SESSION_COOKIE_NAME}={session_token}; HttpOnly; SameSite=Strict; Path=/")
    }
}

impl Default for AuthManager {
    fn default() -> Self {
        Self::new()
    }
}

pub fn extract_session_cookie(cookie_header: Option<&str>) -> Option<&str> {
    let header = cookie_header?;
    for part in header.split(';') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix(SESSION_COOKIE_NAME)
            && let Some(val) = val.strip_prefix('=')
        {
            let val = val.trim();
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

/// Validates that the WebSocket upgrade `Origin` header matches the request `Host` header
/// to prevent Cross-Site WebSocket Hijacking (CSWSH).
pub fn validate_ws_origin(host_header: Option<&str>, origin_header: Option<&str>) -> bool {
    let (Some(host), Some(origin)) = (host_header, origin_header) else {
        return false;
    };
    let host = host.trim();
    let origin = origin.trim();
    if host.is_empty() || origin.is_empty() {
        return false;
    }

    let origin_authority = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));

    let Some(authority) = origin_authority else {
        return false;
    };

    // Origin must not contain a path/query/fragment beyond host[:port].
    let authority = authority.trim_end_matches('/');
    if authority.contains('/') || authority.contains('?') || authority.contains('#') {
        return false;
    }

    authority.eq_ignore_ascii_case(host)
}

/// Returns true if `ip` is in RFC1918 private ranges, link-local, or loopback.
pub fn is_allowed_source_ip(ip: IpAddr, allow_non_private: bool) -> bool {
    if allow_non_private {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => is_private_or_local_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_private_or_local_v4(mapped);
            }
            is_private_or_local_v6(v6)
        }
    }
}

fn is_private_or_local_v4(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_loopback() || ip.is_link_local()
}

fn is_private_or_local_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    let seg0 = ip.segments()[0];
    // Unique local (fc00::/7) or link-local (fe80::/10)
    (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
}

fn ct_str_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    bool::from(ab.ct_eq(bb))
}

fn generate_pin() -> String {
    let n: u32 = OsRng.gen_range(0..1_000_000);
    format!("{n:06}")
}

fn generate_hex_token(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    OsRng.fill_bytes(&mut buf);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn qr_token_is_single_use_and_grants_session() {
        let auth = AuthManager::new();
        let secrets = auth.current_secrets();

        let session = auth
            .exchange_qr_token(&secrets.qr_token)
            .expect("first exchange succeeds");
        assert_eq!(session.len(), 64);

        let cookie_hdr = format!("{SESSION_COOKIE_NAME}={session}");
        assert!(auth.validate_session_cookie(Some(&cookie_hdr)));

        // Reusing the one-time token must fail.
        assert_eq!(
            auth.exchange_qr_token(&secrets.qr_token),
            Err(AuthError::TokenUsed)
        );
    }

    #[test]
    fn qr_token_expires_after_ttl() {
        let auth = AuthManager::with_qr_ttl(Duration::from_secs(10));
        let token = auth.current_secrets().qr_token;
        let future = Instant::now() + Duration::from_secs(11);
        assert_eq!(
            auth.exchange_qr_token_at(&token, future),
            Err(AuthError::TokenExpired)
        );
    }

    #[test]
    fn pin_rate_limiter_locks_out_after_five_failures() {
        let auth = AuthManager::new();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 25));
        let wrong = if auth.current_secrets().pin == "000000" {
            "111111"
        } else {
            "000000"
        };

        for attempt in 1..PIN_MAX_FAILURES {
            assert_eq!(
                auth.verify_pin(ip, wrong),
                Err(AuthError::InvalidPin {
                    remaining_attempts: PIN_MAX_FAILURES - attempt
                })
            );
        }

        // 5th failure triggers lockout.
        assert!(matches!(
            auth.verify_pin(ip, wrong),
            Err(AuthError::RateLimited { .. })
        ));

        // 6th attempt even with correct PIN is still locked out.
        let correct = auth.current_secrets().pin;
        assert!(matches!(
            auth.verify_pin(ip, &correct),
            Err(AuthError::RateLimited { .. })
        ));

        // After lockout window expires, correct PIN succeeds.
        let after_lockout = Instant::now() + PIN_LOCKOUT_DURATION + Duration::from_secs(1);
        assert!(auth.verify_pin_at(ip, &correct, after_lockout).is_ok());
    }

    #[test]
    fn rotate_all_invalidates_existing_sessions() {
        let auth = AuthManager::new();
        let old_token = auth.current_secrets().qr_token;
        let session = auth.exchange_qr_token(&old_token).expect("exchange");
        let hdr = format!("{SESSION_COOKIE_NAME}={session}");
        assert!(auth.validate_session_cookie(Some(&hdr)));

        let rotated = auth.rotate_all();
        assert_ne!(rotated.qr_token, old_token);
        assert!(!auth.validate_session_cookie(Some(&hdr)));
    }

    #[test]
    fn source_ip_filter_rfc1918_matrix() {
        assert!(is_allowed_source_ip(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
            false
        ));
        assert!(is_allowed_source_ip(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
            false
        ));
        assert!(is_allowed_source_ip(
            IpAddr::V4(Ipv4Addr::new(172, 16, 4, 2)),
            false
        ));
        assert!(is_allowed_source_ip(
            IpAddr::V4(Ipv4Addr::new(169, 254, 10, 1)),
            false
        ));
        assert!(is_allowed_source_ip(
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            false
        ));
        assert!(is_allowed_source_ip(
            IpAddr::V6(Ipv4Addr::new(192, 168, 1, 42).to_ipv6_mapped()),
            false
        ));

        // Public IPs blocked unless allow_non_private is set.
        assert!(!is_allowed_source_ip(
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            false
        ));
        assert!(!is_allowed_source_ip(
            IpAddr::V4(Ipv4Addr::new(172, 32, 0, 1)),
            false
        ));
        assert!(!is_allowed_source_ip(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888)),
            false
        ));
        assert!(is_allowed_source_ip(
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            true
        ));
    }

    #[test]
    fn ws_origin_validation_blocks_cswsh() {
        assert!(validate_ws_origin(
            Some("192.168.1.42:8787"),
            Some("http://192.168.1.42:8787")
        ));
        assert!(validate_ws_origin(
            Some("192.168.1.42:8787"),
            Some("https://192.168.1.42:8787")
        ));
        assert!(!validate_ws_origin(
            Some("192.168.1.42:8787"),
            Some("http://evil.example")
        ));
        assert!(!validate_ws_origin(
            Some("192.168.1.42:8787"),
            Some("http://192.168.1.42:9999")
        ));
        assert!(!validate_ws_origin(Some("192.168.1.42:8787"), None));
        assert!(!validate_ws_origin(None, Some("http://192.168.1.42:8787")));
    }
}
