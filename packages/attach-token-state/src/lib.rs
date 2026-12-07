//! A host's attach tokens, as an activation port in both packaging modes.
//!
//! A server issues single-use attach tokens that bind a client's attach
//! stream to a session for a short time. The tokens are the host's: it
//! offers activations its token manager ([`offer`]) and a plugin that runs
//! attach streams takes it with [`AttachTokenPort::for_activation`]. In
//! process the port calls the host's manager; inside a dynamic library it
//! reaches the same manager through the plug-rt activation service
//! [`ATTACH_TOKENS_SERVICE`], answered while the call opens, so token calls
//! stay synchronous.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]

use std::sync::Arc;

use bmux_plugin::host_ports::{self, Route};
use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_session_models::SessionId;
use serde::{Deserialize, Serialize};
use switchy_uuid::Uuid;

/// The activation service a dynamic plugin's [`AttachTokenPort`] reaches.
pub const ATTACH_TOKENS_SERVICE: &str = "bmux.attach-tokens";

/// Attach grant returned by attach-token issuance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachGrant {
    #[serde(default)]
    pub context_id: Option<Uuid>,
    pub session_id: Uuid,
    pub attach_token: Uuid,
    pub expires_at_epoch_ms: u64,
}

/// Reasons an attach-token `consume` call can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttachTokenValidationError {
    /// Token not present in the manager.
    NotFound,
    /// Token was present but past its TTL; the manager evicted it.
    Expired,
    /// Token existed but was issued for a different session than the
    /// one the caller claimed.
    SessionMismatch,
}

/// A host's attach-token manager.
pub trait AttachTokens: Send + Sync {
    /// Issue a fresh attach grant for `session_id`.
    fn issue(&self, session_id: SessionId) -> AttachGrant;

    /// Consume (atomically validate and remove) a token previously issued
    /// for `session_id`.
    ///
    /// # Errors
    ///
    /// The token is missing, expired, or bound to a different session.
    fn consume(&self, session_id: SessionId, token: Uuid)
    -> Result<(), AttachTokenValidationError>;

    /// Drop every outstanding token for `session_id` (the session is gone).
    fn remove_for_session(&self, session_id: SessionId);
}

/// One token call across the packaging boundary.
#[derive(Serialize, Deserialize)]
enum Request {
    Issue(Uuid),
    Consume { session: Uuid, token: Uuid },
    RemoveForSession(Uuid),
}

struct Offered(Arc<dyn AttachTokens>);

/// Offer `tokens` to the activation of `capabilities`.
///
/// # Errors
/// It was already offered.
pub fn offer(
    capabilities: &ActivationCapabilities,
    tokens: Arc<dyn AttachTokens>,
) -> Result<(), bmux_plugin_sdk::PluginCommandError> {
    host_ports::offer(
        capabilities,
        ATTACH_TOKENS_SERVICE,
        Offered(Arc::clone(&tokens)),
        Arc::new(HostTokens(tokens)),
    )
}

/// A plugin's route to its host's attach tokens.
#[derive(Clone)]
pub struct AttachTokenPort(Route<Arc<dyn AttachTokens>>);

impl std::fmt::Debug for AttachTokenPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AttachTokenPort(..)")
    }
}

impl AttachTokenPort {
    /// The port the host offered this activation, if any.
    #[must_use]
    pub fn for_activation(capabilities: &ActivationCapabilities) -> Option<Self> {
        Some(Self(
            match host_ports::take::<Offered>(capabilities, ATTACH_TOKENS_SERVICE)? {
                Route::Local(Offered(tokens)) => Route::Local(tokens),
                Route::Remote { scope } => Route::Remote { scope },
            },
        ))
    }

    /// A port calling `tokens` directly (hosts and tests).
    #[must_use]
    pub fn local(tokens: Arc<dyn AttachTokens>) -> Self {
        Self(Route::Local(tokens))
    }

    fn query<T: serde::de::DeserializeOwned>(scope: u64, request: &Request) -> Option<T> {
        let request = bmux_plugin_sdk::encode_service_message(request).ok()?;
        let answer = host_ports::query(scope, ATTACH_TOKENS_SERVICE, &request)?;
        bmux_plugin_sdk::decode_service_message(&answer).ok()
    }

    /// Issue a fresh attach grant for `session_id`; `None` when the host
    /// did not answer.
    #[must_use]
    pub fn issue(&self, session_id: SessionId) -> Option<AttachGrant> {
        match &self.0 {
            Route::Local(tokens) => Some(tokens.issue(session_id)),
            Route::Remote { scope } => Self::query(*scope, &Request::Issue(session_id.0)),
        }
    }

    /// Consume a token previously issued for `session_id`.
    ///
    /// # Errors
    ///
    /// The token is missing, expired, or bound to a different session; a
    /// host that did not answer reports it missing.
    pub fn consume(
        &self,
        session_id: SessionId,
        token: Uuid,
    ) -> Result<(), AttachTokenValidationError> {
        match &self.0 {
            Route::Local(tokens) => tokens.consume(session_id, token),
            Route::Remote { scope } => Self::query(
                *scope,
                &Request::Consume {
                    session: session_id.0,
                    token,
                },
            )
            .unwrap_or(Err(AttachTokenValidationError::NotFound)),
        }
    }

    /// Drop every outstanding token for `session_id`.
    pub fn remove_for_session(&self, session_id: SessionId) {
        match &self.0 {
            Route::Local(tokens) => tokens.remove_for_session(session_id),
            Route::Remote { scope } => {
                let _: Option<()> = Self::query(*scope, &Request::RemoveForSession(session_id.0));
            }
        }
    }
}

struct HostTokens(Arc<dyn AttachTokens>);

impl HostTokens {
    fn answer(&self, request: &Request) -> Vec<u8> {
        let encoded = match *request {
            Request::Issue(session) => {
                bmux_plugin_sdk::encode_service_message(&self.0.issue(SessionId(session)))
            }
            Request::Consume { session, token } => {
                bmux_plugin_sdk::encode_service_message(&self.0.consume(SessionId(session), token))
            }
            Request::RemoveForSession(session) => {
                self.0.remove_for_session(SessionId(session));
                bmux_plugin_sdk::encode_service_message(&())
            }
        };
        encoded.unwrap_or_default()
    }
}

impl ScopeServices for HostTokens {
    fn provides(&self, name: &str) -> bool {
        name == ATTACH_TOKENS_SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != ATTACH_TOKENS_SERVICE {
            return None;
        }
        let request = bmux_plugin_sdk::decode_service_message::<Request>(&request).ok()?;
        Some(host_ports::answer(&events, self.answer(&request)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    impl AttachTokens for Recorder {
        fn issue(&self, session_id: SessionId) -> AttachGrant {
            self.0
                .lock()
                .unwrap()
                .push(format!("issue {}", session_id.0));
            AttachGrant {
                context_id: None,
                session_id: session_id.0,
                attach_token: Uuid::from_u128(7),
                expires_at_epoch_ms: 9,
            }
        }

        fn consume(
            &self,
            _session_id: SessionId,
            token: Uuid,
        ) -> Result<(), AttachTokenValidationError> {
            if token == Uuid::from_u128(7) {
                Ok(())
            } else {
                Err(AttachTokenValidationError::Expired)
            }
        }

        fn remove_for_session(&self, session_id: SessionId) {
            self.0
                .lock()
                .unwrap()
                .push(format!("remove {}", session_id.0));
        }
    }

    /// The host's answers decode as the port reads them across the boundary.
    #[test]
    fn host_answers_round_trip() {
        let host = HostTokens(Arc::new(Recorder::default()));
        let session = Uuid::from_u128(1);
        let grant: AttachGrant =
            bmux_plugin_sdk::decode_service_message(&host.answer(&Request::Issue(session)))
                .unwrap();
        assert_eq!(grant.attach_token, Uuid::from_u128(7));
        let refused: Result<(), AttachTokenValidationError> =
            bmux_plugin_sdk::decode_service_message(&host.answer(&Request::Consume {
                session,
                token: Uuid::from_u128(8),
            }))
            .unwrap();
        assert_eq!(refused, Err(AttachTokenValidationError::Expired));
        let _: () = bmux_plugin_sdk::decode_service_message(
            &host.answer(&Request::RemoveForSession(session)),
        )
        .unwrap();
    }
}
