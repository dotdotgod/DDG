//! Private Core → built-in Browser v1 commands. These types do not register an RPC
//! or authenticate a transport. The caller supplies the trusted assignment and
//! current parent independently of the wire message.

use std::{fmt, num::NonZeroU64};

use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};

use crate::id::parse_session_id;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct BrowserV1;

impl TryFrom<u32> for BrowserV1 {
    type Error = &'static str;

    fn try_from(version: u32) -> Result<Self, Self::Error> {
        if version == 1 {
            Ok(Self)
        } else {
            Err("unsupported browser protocol version")
        }
    }
}

impl From<BrowserV1> for u32 {
    fn from(_: BrowserV1) -> Self {
        1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BrowserMode {
    User,
    Agent,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    remote = "Self",
    tag = "op",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum BrowserCommand {
    Open {
        version: BrowserV1,
        app_instance: String,
        host_id: String,
        parent_id: String,
        generation: NonZeroU64,
        mode: BrowserMode,
    },
    Attach {
        version: BrowserV1,
        app_instance: String,
    },
    Detach {
        version: BrowserV1,
        app_instance: String,
    },
    Close {
        version: BrowserV1,
        app_instance: String,
    },
}

impl Serialize for BrowserCommand {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        BrowserCommand::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for BrowserCommand {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CommandMap;

        impl<'de> Visitor<'de> for CommandMap {
            type Value = BrowserCommand;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a browser command object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                BrowserCommand::deserialize(MapAccessDeserializer::new(map))
            }
        }

        // Internally tagged Serde enums also accept positional sequences by default.
        deserializer.deserialize_map(CommandMap)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct BrowserParent {
    pub host_id: String,
    pub session_id: String,
    pub run_generation: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserChildState {
    Unopened,
    Attached,
    Detached,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserCommandError {
    InvalidAssignment,
    ForeignInstance,
    ForeignParent,
    ParentGone,
    WrongMode,
    InvalidTransition,
}

/// Holds one Core-assigned instance for its entire lifetime, including after close.
#[derive(Debug)]
pub struct BrowserChild {
    app_instance: String,
    parent: BrowserParent,
    mode: BrowserMode,
    state: BrowserChildState,
}

impl BrowserChild {
    /// Only call with an independently assigned instance and authorized mode.
    pub fn new(
        app_instance: String,
        parent: BrowserParent,
        mode: BrowserMode,
    ) -> Result<Self, BrowserCommandError> {
        if !valid_opaque_id(&app_instance)
            || !valid_opaque_id(&parent.host_id)
            || parse_session_id(&parent.session_id).is_err()
        {
            return Err(BrowserCommandError::InvalidAssignment);
        }
        Ok(Self {
            app_instance,
            parent,
            mode,
            state: BrowserChildState::Unopened,
        })
    }

    pub fn state(&self) -> BrowserChildState {
        self.state
    }

    /// `None` for `current_parent` means Core has confirmed the bound run is gone,
    /// not merely that its liveness is unknown. Only Close can then succeed.
    /// `Ok(None)` is a repeated Close: do not issue cleanup a second time.
    /// A transition to Closed directs the caller to revoke access and clean up
    /// temporary resources. Detach changes only view attachment.
    pub fn apply(
        &mut self,
        command: &BrowserCommand,
        current_parent: Option<&BrowserParent>,
    ) -> Result<Option<BrowserChildState>, BrowserCommandError> {
        use BrowserChildState::*;
        use BrowserCommand::*;
        use BrowserCommandError::*;

        let app_instance = match command {
            Open { app_instance, .. }
            | Attach { app_instance, .. }
            | Detach { app_instance, .. }
            | Close { app_instance, .. } => app_instance,
        };
        // Exact matches against the validated assignment also reject malformed wire IDs.
        if app_instance != &self.app_instance {
            return Err(ForeignInstance);
        }
        match current_parent {
            Some(parent) if parent != &self.parent => return Err(ForeignParent),
            None if !matches!(command, Close { .. }) => return Err(ParentGone),
            _ => {}
        }
        let next = match (self.state, command) {
            (
                Unopened,
                Open {
                    host_id,
                    parent_id,
                    generation,
                    mode,
                    ..
                },
            ) => {
                if host_id != &self.parent.host_id
                    || parent_id != &self.parent.session_id
                    || generation != &self.parent.run_generation
                {
                    return Err(ForeignParent);
                }
                if mode != &self.mode {
                    return Err(WrongMode);
                }
                Attached
            }
            (Detached, Attach { .. }) => Attached,
            (Attached, Detach { .. }) => Detached,
            (Attached | Detached, Close { .. }) => Closed,
            (Closed, Close { .. }) => return Ok(None),
            _ => return Err(InvalidTransition),
        };
        self.state = next;
        Ok(Some(next))
    }
}

fn valid_opaque_id(id: &str) -> bool {
    !id.trim().is_empty() && id.trim() == id && !id.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use BrowserChildState::*;
    use BrowserCommandError::*;
    use serde_json::{Value, json};

    const INSTANCE: &str = "browser-1";
    const SESSION: &str = "ses_00000000000000000000000001";
    const OTHER_SESSION: &str = "ses_00000000000000000000000000";

    fn parent() -> BrowserParent {
        BrowserParent {
            host_id: "host-a".into(),
            session_id: SESSION.into(),
            run_generation: 7.try_into().unwrap(),
        }
    }

    fn open() -> Value {
        json!({"op": "open", "version": 1, "appInstance": INSTANCE, "hostId": "host-a",
            "parentId": SESSION, "generation": 7, "mode": "user"})
    }

    fn command(op: &str) -> Value {
        json!({"op": op, "version": 1, "appInstance": INSTANCE})
    }

    fn decode(value: Value) -> BrowserCommand {
        serde_json::from_value(value).unwrap()
    }

    fn child() -> BrowserChild {
        BrowserChild::new(INSTANCE.into(), parent(), BrowserMode::User).unwrap()
    }

    #[test]
    fn v1_wire_round_trips_and_rejects_unrecognized_shape() {
        let mut agent_open = open();
        agent_open["mode"] = json!("agent");
        for wire in [
            open(),
            agent_open,
            command("attach"),
            command("detach"),
            command("close"),
        ] {
            assert_eq!(serde_json::to_value(decode(wire.clone())).unwrap(), wire);
            let mut extra = wire.clone();
            extra["extra"] = json!(true);
            assert!(serde_json::from_value::<BrowserCommand>(extra).is_err());
            for version in [json!(0), json!(2), json!("1"), json!(1.0), Value::Null] {
                let mut invalid = wire.clone();
                invalid["version"] = version;
                assert!(serde_json::from_value::<BrowserCommand>(invalid).is_err());
            }
            let mut unversioned = wire;
            unversioned.as_object_mut().unwrap().remove("version");
            assert!(serde_json::from_value::<BrowserCommand>(unversioned).is_err());
        }
        for (field, value) in [
            ("generation", json!(0)),
            ("generation", json!("7")),
            ("mode", json!("admin")),
            ("op", json!("promote")),
            ("appInstance", Value::Null),
        ] {
            let mut invalid = open();
            invalid[field] = value;
            assert!(serde_json::from_value::<BrowserCommand>(invalid).is_err());
        }
        for field in ["hostId", "parentId", "generation", "mode", "appInstance"] {
            let mut incomplete = open();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<BrowserCommand>(incomplete).is_err());
        }
        assert!(serde_json::from_value::<BrowserCommand>(json!(["close", 1, INSTANCE])).is_err());
        assert!(
            serde_json::from_str::<BrowserCommand>(
                r#"{"op":"close","version":1,"version":1,"appInstance":"browser-1"}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn assignment_rejects_invalid_ids() {
        for id in ["", " ", " app", "app\0"] {
            assert!(matches!(
                BrowserChild::new(id.into(), parent(), BrowserMode::User),
                Err(InvalidAssignment)
            ));
        }
        for invalid in [
            BrowserParent {
                host_id: "".into(),
                ..parent()
            },
            BrowserParent {
                session_id: "invalid".into(),
                ..parent()
            },
        ] {
            assert!(matches!(
                BrowserChild::new(INSTANCE.into(), invalid, BrowserMode::User),
                Err(InvalidAssignment)
            ));
        }
    }

    #[test]
    fn open_requires_the_assigned_live_parent_instance_and_mode() {
        let parent = parent();
        let mut child = child();
        let valid = decode(open());
        assert_eq!(child.apply(&valid, None), Err(ParentGone));
        for (field, value, error) in [
            ("hostId", json!("host-b"), ForeignParent),
            ("parentId", json!(OTHER_SESSION), ForeignParent),
            ("parentId", json!("invalid"), ForeignParent),
            ("generation", json!(6), ForeignParent),
            ("appInstance", json!("browser-2"), ForeignInstance),
            ("mode", json!("agent"), WrongMode),
        ] {
            let mut invalid = open();
            invalid[field] = value;
            assert_eq!(child.apply(&decode(invalid), Some(&parent)), Err(error));
        }
        assert_eq!(child.state(), Unopened);
        assert_eq!(child.apply(&valid, Some(&parent)), Ok(Some(Attached)));
        assert_eq!(child.apply(&valid, Some(&parent)), Err(InvalidTransition));
    }

    #[test]
    fn detached_child_revalidates_parent_and_close_is_terminal() {
        let current = parent();
        let mut child = child();
        let open = decode(open());
        let attach = decode(command("attach"));
        let detach = decode(command("detach"));
        let close = decode(command("close"));
        for cmd in [&attach, &detach, &close] {
            assert_eq!(child.apply(cmd, Some(&current)), Err(InvalidTransition));
        }
        assert_eq!(child.apply(&open, Some(&current)), Ok(Some(Attached)));
        assert_eq!(child.apply(&attach, Some(&current)), Err(InvalidTransition));
        assert_eq!(child.apply(&detach, Some(&current)), Ok(Some(Detached)));
        assert_eq!(child.apply(&detach, Some(&current)), Err(InvalidTransition));
        assert_eq!(child.apply(&attach, None), Err(ParentGone));
        for foreign in [
            BrowserParent {
                host_id: "host-b".into(),
                ..parent()
            },
            BrowserParent {
                session_id: OTHER_SESSION.into(),
                ..parent()
            },
            BrowserParent {
                run_generation: 8.try_into().unwrap(),
                ..parent()
            },
        ] {
            assert_eq!(child.apply(&attach, Some(&foreign)), Err(ForeignParent));
            assert_eq!(child.apply(&close, Some(&foreign)), Err(ForeignParent));
        }
        assert_eq!(child.state(), Detached);
        assert_eq!(child.apply(&attach, Some(&current)), Ok(Some(Attached)));
        assert_eq!(child.apply(&detach, Some(&current)), Ok(Some(Detached)));
        assert_eq!(child.apply(&close, None), Ok(Some(Closed)));
        assert_eq!(child.apply(&close, None), Ok(None));
        assert_eq!(child.apply(&close, Some(&current)), Ok(None));
        for cmd in [&open, &attach, &detach] {
            assert_eq!(child.apply(cmd, Some(&current)), Err(InvalidTransition));
        }
        assert_eq!(child.state(), Closed);
    }

    #[test]
    fn close_from_attached_is_scoped_even_after_parent_exit() {
        let mut child = child();
        let current = parent();
        assert_eq!(
            child.apply(&decode(open()), Some(&current)),
            Ok(Some(Attached))
        );
        let mut wrong_instance = command("close");
        wrong_instance["appInstance"] = json!("browser-2");
        let wrong_instance = decode(wrong_instance);
        assert_eq!(child.apply(&wrong_instance, None), Err(ForeignInstance));
        assert_eq!(child.state(), Attached);
        assert_eq!(
            child.apply(&decode(command("close")), None),
            Ok(Some(Closed))
        );
        assert_eq!(child.apply(&wrong_instance, None), Err(ForeignInstance));
    }
}
