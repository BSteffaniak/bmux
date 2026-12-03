//! `bmux-invite-v1:` cluster invites: one line that carries everything a new
//! machine needs to join.
//!
//! - a single-use pairing link to the issuer's host (`bmux-pair:`), whose
//!   pairing session the issuing `bmux cluster invite` approves,
//! - the issuer's host key, so a machine that already saved the issuer is
//!   not paired again,
//! - a signed single-use enrollment token.
//!
//! An invite is a bearer secret: whoever holds it can join until it expires.
//! It is printed only to the owner who asked for it.
use crate::membership::{SignedEnrollmentToken, encode_enrollment_token};
use serde::{Deserialize, Serialize};

pub const INVITE_PREFIX: &str = "bmux-invite-v1:";
/// Longest invite accepted, well above a real one.
const MAX_INVITE_BYTES: usize = 16 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    link: String,
    issuer_host_key: String,
    token: SignedEnrollmentToken,
}

/// A decoded invite. `Debug` leaves out its secrets.
#[derive(Clone)]
pub struct Invite {
    pub link: String,
    pub issuer_host_key: String,
    pub token: SignedEnrollmentToken,
}

impl std::fmt::Debug for Invite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invite")
            .field("issuer_host_key", &self.issuer_host_key)
            .field("issuer_endpoint", &self.token.claims.issuer_endpoint)
            .finish_non_exhaustive()
    }
}

impl Invite {
    /// The enrollment token in its `bmux-enroll-v1:` form.
    ///
    /// # Errors
    /// Fails when the token cannot be encoded.
    pub fn token_text(&self) -> Result<String, String> {
        encode_enrollment_token(&self.token)
    }

    /// The one-line form.
    ///
    /// # Errors
    /// Fails when the invite cannot be encoded.
    pub fn encode(&self) -> Result<String, String> {
        let payload = Payload {
            link: self.link.clone(),
            issuer_host_key: self.issuer_host_key.clone(),
            token: self.token.clone(),
        };
        let bytes = serde_json::to_vec(&payload)
            .map_err(|error| format!("failed encoding invite: {error}"))?;
        Ok(format!("{INVITE_PREFIX}{}", base64url_encode(&bytes)))
    }

    /// Decode an invite. Signature and expiry are checked by the caller
    /// (`decode_and_verify_enrollment_token`).
    ///
    /// # Errors
    /// Fails on a malformed invite.
    pub fn decode(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.len() > MAX_INVITE_BYTES {
            return Err("invite is too long".to_string());
        }
        let encoded = text
            .strip_prefix(INVITE_PREFIX)
            .ok_or_else(|| format!("an invite starts with {INVITE_PREFIX}"))?;
        let bytes = base64url_decode(encoded).ok_or_else(|| "invite is corrupt".to_string())?;
        // Never echo secret-bearing parser input.
        let payload: Payload =
            serde_json::from_slice(&bytes).map_err(|_| "invite is corrupt".to_string())?;
        if !payload.link.starts_with("bmux-pair:") {
            return Err("invite carries no pairing link".to_string());
        }
        Ok(Self {
            link: payload.link,
            issuer_host_key: payload.issuer_host_key,
            token: payload.token,
        })
    }
}

/// Whether `text` is an invite rather than a bare enrollment token.
#[must_use]
pub fn is_invite(text: &str) -> bool {
    text.trim().starts_with(INVITE_PREFIX)
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0_u32, |n, (index, byte)| {
            n | u32::from(*byte) << (16 - 8 * index)
        });
        for index in 0..=chunk.len() {
            out.push(char::from(
                ALPHABET[((n >> (18 - 6 * index)) & 0x3f) as usize],
            ));
        }
    }
    out
}

fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| {
        ALPHABET
            .iter()
            .position(|&a| a == c)
            .and_then(|v| u32::try_from(v).ok())
    };
    let bytes = text.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0_u32;
        for (index, c) in chunk.iter().enumerate() {
            n |= value(*c)? << (18 - 6 * index);
        }
        for index in 0..chunk.len() - 1 {
            out.push(((n >> (16 - 8 * index)) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::membership::EnrollmentClaims;

    fn token() -> SignedEnrollmentToken {
        SignedEnrollmentToken {
            claims: EnrollmentClaims {
                version: 1,
                cluster_id: "cluster:x".into(),
                issuer_node_id: "node:a".into(),
                issuer_public_key: "a".into(),
                issuer_endpoint: "laptop".into(),
                capabilities: crate::membership::initializer_capabilities(),
                request_id: "r".into(),
                nonce: "n".into(),
                issued_at_unix_ms: 1,
                expires_at_unix_ms: 2,
                cluster_name: Some("home".into()),
            },
            signature: vec![7; 64],
        }
    }

    #[test]
    fn base64url_round_trips_every_length() {
        for len in 0..40_u8 {
            let bytes: Vec<u8> = (0..len).map(|b| b.wrapping_mul(37)).collect();
            assert_eq!(base64url_decode(&base64url_encode(&bytes)), Some(bytes));
        }
        assert_eq!(base64url_decode("a"), None);
        assert_eq!(base64url_decode("a=bc"), None);
    }

    #[test]
    fn invites_round_trip_and_hide_secrets_from_debug() {
        let invite = Invite {
            link: "bmux-pair:secretsecret".into(),
            issuer_host_key: "hostkey".into(),
            token: token(),
        };
        let text = invite.encode().expect("encode");
        assert!(is_invite(&text));
        let decoded = Invite::decode(&format!("  {text}\n")).expect("decode");
        assert_eq!(decoded.link, invite.link);
        assert_eq!(decoded.token.claims.cluster_name.as_deref(), Some("home"));
        let shown = format!("{decoded:?}");
        assert!(!shown.contains("secretsecret"), "{shown}");
    }

    #[test]
    fn malformed_invites_are_refused_without_echoing_input() {
        assert!(Invite::decode("bmux-enroll-v1:00").is_err());
        let error = Invite::decode("bmux-invite-v1:c2VjcmV0").expect_err("corrupt");
        assert!(!error.contains("secret"), "{error}");
        assert!(!is_invite("bmux-enroll-v1:00"));
    }
}
