use std::fmt;

use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

use crate::error::ProtocolError;

macro_rules! define_domain_id {
    ($(#[$meta:meta])* $name:ident, $label:expr) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Constructs a validated identifier from a non-empty string.
            ///
            /// # Errors
            /// Returns [`ProtocolError::InvalidIdentifier`] when `raw` is empty or whitespace-only.
            pub fn new(raw: impl Into<String>) -> Result<Self, ProtocolError> {
                let value = raw.into();
                if value.trim().is_empty() {
                    return Err(ProtocolError::InvalidIdentifier {
                        kind: $label,
                        reason: "identifier must not be empty or whitespace-only".to_owned(),
                    });
                }
                Ok(Self(value))
            }

            /// Generates a new time-ordered unique identifier.
            #[must_use]
            pub fn generate() -> Self {
                Self(Uuid::now_v7().to_string())
            }

            /// Returns the underlying string slice.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = ProtocolError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
    };
}

define_domain_id!(
    /// Unique identifier for a durable agent session log.
    SessionId,
    "SessionId"
);

define_domain_id!(
    /// Unique identifier for one runtime execution session/invocation.
    RunId,
    "RunId"
);

define_domain_id!(
    /// Unique identifier for a user-initiated or goal-driven turn inside a session.
    TurnId,
    "TurnId"
);

define_domain_id!(
    /// Unique identifier for one model step (one model call plus its tool batch).
    StepId,
    "StepId"
);

define_domain_id!(
    /// Unique identifier tracking a declared side effect across prepare, dispatch, and settlement.
    EffectId,
    "EffectId"
);

define_domain_id!(
    /// Unique identifier pairing a model-requested tool call with its recorded outcome.
    ToolCallId,
    "ToolCallId"
);

define_domain_id!(
    /// Deterministic or caller-supplied deduplication key bound to an effect execution.
    IdempotencyKey,
    "IdempotencyKey"
);

/// Monotonic zero-based sequence number for append-only session events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct EventSeq(u64);

impl EventSeq {
    /// Sequence number assigned to the first event in a session log.
    pub const ZERO: Self = Self(0);

    /// Wraps an explicit sequence number.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the raw integer value.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }

    /// Computes the immediate successor sequence number.
    ///
    /// # Errors
    /// Returns [`ProtocolError::SequenceOverflow`] if `self` is `u64::MAX`.
    pub const fn next(self) -> Result<Self, ProtocolError> {
        match self.0.checked_add(1) {
            Some(next) => Ok(Self(next)),
            None => Err(ProtocolError::SequenceOverflow),
        }
    }
}

impl fmt::Display for EventSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::EffectId;
    use super::EventSeq;
    use super::ProtocolError;
    use super::RunId;
    use super::SessionId;

    #[test]
    fn rejects_blank_identifiers() {
        assert!(matches!(
            SessionId::new(""),
            Err(ProtocolError::InvalidIdentifier {
                kind: "SessionId",
                ..
            })
        ));
        assert!(matches!(
            RunId::new("   \t\n "),
            Err(ProtocolError::InvalidIdentifier { kind: "RunId", .. })
        ));
    }

    #[test]
    fn generates_unique_ids_and_advances_event_seq() {
        let a = EffectId::generate();
        let b = EffectId::generate();
        assert_ne!(a, b);
        assert_eq!(EventSeq::ZERO.value(), 0);
        assert_eq!(EventSeq::ZERO.next(), Ok(EventSeq::new(1)));
        assert_eq!(
            EventSeq::new(u64::MAX).next(),
            Err(ProtocolError::SequenceOverflow)
        );
    }
}
