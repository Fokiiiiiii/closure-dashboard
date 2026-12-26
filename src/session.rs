use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

pub const AGE: u64 = 7 * 24 * 60 * 60;
#[must_use]
pub fn snowflake(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}
#[must_use]
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
#[must_use]
pub fn sign(id: &str, secret: &str, time: u64) -> String {
    let data = format!("{id}.{}", time.saturating_add(AGE));
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!());
    mac.update(data.as_bytes());
    format!(
        "{data}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}
#[must_use]
pub fn verify(cookie: &str, secret: &str, time: u64) -> Option<String> {
    let (data, signature) = cookie.rsplit_once('.')?;
    let (id, expiry) = data.split_once('.')?;
    if !snowflake(id) || expiry.parse::<u64>().ok()? <= time {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(signature).ok()?;
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(data.as_bytes());
    let expected = mac.finalize().into_bytes();
    if bytes.len() != expected.len() || !bool::from(bytes.as_slice().ct_eq(expected.as_slice())) {
        return None;
    }
    Some(id.to_owned())
}

/// How long a sign-in at Discord may take.
pub const STATE_AGE: u64 = 600;

fn state_mac(data: &str, secret: &str) -> Option<Hmac<Sha256>> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes()).ok()?;
    // Set apart from the sessions, which are signed with the same secret.
    mac.update(b"oauth-state:");
    mac.update(data.as_bytes());
    Some(mac)
}

/// The `state` of a sign-in at Discord: `token` (URL-safe, with no dot) and when it ends, signed.
#[must_use]
pub fn sign_state(token: &str, secret: &str, time: u64) -> String {
    let data = format!("{token}.{}", time.saturating_add(STATE_AGE));
    let signature = state_mac(&data, secret)
        .map(|mac| URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
        .unwrap_or_default();
    format!("{data}.{signature}")
}

/// The token of a `state` this dashboard made and that has not ended.
#[must_use]
pub fn verify_state<'a>(state: &'a str, secret: &str, time: u64) -> Option<&'a str> {
    let (data, signature) = state.rsplit_once('.')?;
    let (token, expiry) = data.split_once('.')?;
    if token.is_empty() || expiry.parse::<u64>().ok()? <= time {
        return None;
    }
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    state_mac(data, secret)?.verify_slice(&signature).ok()?;
    Some(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sessions_reject_tampering_and_expiry() {
        let c = sign("123", "secret", 100);
        assert_eq!(verify(&c, "secret", 100).as_deref(), Some("123"));
        assert!(verify(&(c.clone() + "x"), "secret", 100).is_none());
        assert!(verify(&c, "other", 100).is_none());
        assert!(verify(&c, "secret", 100 + AGE).is_none());
    }
    #[test]
    fn a_sign_in_state_is_made_here_and_ends() {
        let state = sign_state("abc", "secret", 100);
        assert_eq!(verify_state(&state, "secret", 100), Some("abc"));
        assert_eq!(verify_state(&state, "secret", 100 + STATE_AGE), None);
        assert_eq!(verify_state(&state, "other", 100), None);
        assert_eq!(verify_state("abc", "secret", 100), None);
        assert_eq!(
            verify_state(&sign("123", "secret", 100), "secret", 100),
            None
        );
        assert!(verify(&state, "secret", 100).is_none());
    }
}
