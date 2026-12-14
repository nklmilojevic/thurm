//! Managed chat types. Provider features are independent of daemon negotiation.

use serde::{Deserialize, Serialize};

/// A conversation that survives provider handoffs.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadId(pub String);

/// One agent session within a thread.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub String);

/// One exchange within an agent session.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TurnId(pub String);

/// Last applied sequence in a thread. Zero starts replay from the beginning.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SequenceCursor(pub u64);

/// Keep names on the wire so older postcard readers can skip future features.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderCapabilities(pub Vec<String>);

impl ProviderCapabilities {
    pub fn supports(&self, capability: ProviderCapability) -> bool {
        let name = match capability {
            ProviderCapability::ResumeSession => "resume_session",
            ProviderCapability::InterruptTurn => "interrupt_turn",
            ProviderCapability::Handoff => "handoff",
        };
        self.0.iter().any(|feature| feature == name)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ProviderCapability {
    ResumeSession,
    InterruptTurn,
    Handoff,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_envelopes_keep_json_payloads_in_postcard_strings() {
        let payload = r#"{"op":"list"}"#.to_owned();
        let json = serde_json::json!({"ManagedChat":{"payload":payload}});
        let req = crate::Request::ManagedChat { payload: payload.clone() };
        let res = crate::Response::ManagedChat { payload };
        let request = postcard::to_allocvec(&req).unwrap();
        let response = postcard::to_allocvec(&res).unwrap();
        assert!(request.starts_with(&postcard::to_allocvec(&137u32).unwrap()));
        assert!(response.starts_with(&postcard::to_allocvec(&56u32).unwrap()));
        let request: crate::Request = postcard::from_bytes(&request).unwrap();
        let response: crate::Response = postcard::from_bytes(&response).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), json);
        assert_eq!(serde_json::to_value(response).unwrap(), json);
    }

    #[test]
    fn chat_identity_and_cursor_round_trip() {
        let state = (
            ThreadId("thread".into()),
            SessionId("session".into()),
            TurnId("turn".into()),
            SequenceCursor(u64::MAX),
        );
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(
            json,
            serde_json::json!(["thread", "session", "turn", u64::MAX])
        );
        assert_eq!(state, serde_json::from_value(json).unwrap());
        let bytes = postcard::to_allocvec(&state).unwrap();
        let primitive = ("thread", "session", "turn", u64::MAX);
        assert_eq!(bytes, postcard::to_allocvec(&primitive).unwrap());
        assert_eq!(state, postcard::from_bytes(&bytes).unwrap());
    }

    #[test]
    fn missing_capabilities_enable_nothing() {
        #[derive(Deserialize)]
        struct Provider {
            #[serde(default)]
            capabilities: ProviderCapabilities,
        }

        let provider: Provider = serde_json::from_str("{}").unwrap();
        assert!(
            !provider
                .capabilities
                .supports(ProviderCapability::ResumeSession)
        );
        assert!(
            !provider
                .capabilities
                .supports(ProviderCapability::InterruptTurn)
        );
        assert!(!provider.capabilities.supports(ProviderCapability::Handoff));
    }

    #[test]
    fn unknown_capabilities_survive_without_enabling_known_features() {
        let json = r#"["resume_session","handoff_v2","interrupt_turn"]"#;
        let capabilities: ProviderCapabilities = serde_json::from_str(json).unwrap();
        let bytes = postcard::to_allocvec(&capabilities).unwrap();
        let names = vec!["resume_session", "handoff_v2", "interrupt_turn"];
        assert_eq!(bytes, postcard::to_allocvec(&names).unwrap());
        let decoded: ProviderCapabilities = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), json);
        assert!(decoded.supports(ProviderCapability::ResumeSession));
        assert!(decoded.supports(ProviderCapability::InterruptTurn));
        assert!(!decoded.supports(ProviderCapability::Handoff));
        let exact: ProviderCapabilities = serde_json::from_str(r#"["handoff"]"#).unwrap();
        assert!(exact.supports(ProviderCapability::Handoff));
    }
}
