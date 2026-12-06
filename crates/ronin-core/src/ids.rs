//! Strongly typed, time-ordered identifiers.
//!
//! Stored as plain UUIDs; displayed with a type prefix (`run_0193…`) so an id pasted into a chat
//! or a log line says what it is. Parsing accepts both forms.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::RoninError;

macro_rules! id_type {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            pub const PREFIX: &'static str = $prefix;

            /// UUIDv7, so ids sort by creation time in every store.
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            pub const fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            pub const fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}_{}", $prefix, self.0.simple())
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }

        impl FromStr for $name {
            type Err = RoninError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let trimmed = s.trim();
                let raw = trimmed.strip_prefix(concat!($prefix, "_")).unwrap_or(trimmed);
                Uuid::parse_str(raw).map(Self).map_err(|e| {
                    RoninError::invalid_input(format!(
                        concat!("invalid ", stringify!($name), " `{}`: {}"),
                        s, e
                    ))
                })
            }
        }
    };
}

id_type!(
    /// Ronin's own id for a task, stable across re-pulls from the tracker.
    TaskId, "task"
);
id_type!(RunId, "run");
id_type!(StepId, "step");
id_type!(ArtifactId, "art");
id_type!(DraftId, "draft");
id_type!(AuditId, "audit");
id_type!(MemoryId, "mem");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_parse_round_trip() {
        let id = RunId::new();
        let shown = id.to_string();
        assert!(shown.starts_with("run_"));
        assert_eq!(shown.parse::<RunId>().unwrap(), id);
        assert_eq!(id.as_uuid().to_string().parse::<RunId>().unwrap(), id);
    }

    #[test]
    fn ids_sort_by_creation_time() {
        let a = TaskId::new();
        let b = TaskId::new();
        assert!(a < b);
    }

    #[test]
    fn rejects_garbage() {
        assert!("run_nope".parse::<RunId>().is_err());
    }
}
