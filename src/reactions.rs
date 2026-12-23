//! Message reactions: the names offered to agents and the keys Teams stores.

use std::borrow::Cow;

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_KINDS: usize = 128;
const MAX_KEY: usize = 128;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReactionKind {
    Like,
    Heart,
    Laugh,
    Surprised,
    Sad,
    Angry,
    Eyes,
    Check,
    Clap,
    Thanks,
    Party,
    Rocket,
}

impl ReactionKind {
    const ALL: [Self; 12] = [
        Self::Like,
        Self::Heart,
        Self::Laugh,
        Self::Surprised,
        Self::Sad,
        Self::Angry,
        Self::Eyes,
        Self::Check,
        Self::Clap,
        Self::Thanks,
        Self::Party,
        Self::Rocket,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Like => "like",
            Self::Heart => "heart",
            Self::Laugh => "laugh",
            Self::Surprised => "surprised",
            Self::Sad => "sad",
            Self::Angry => "angry",
            Self::Eyes => "eyes",
            Self::Check => "check",
            Self::Clap => "clap",
            Self::Thanks => "thanks",
            Self::Party => "party",
            Self::Rocket => "rocket",
        }
    }

    /// Identifier used by the native chat service. It is not the emoji itself.
    pub fn native_key(self) -> &'static str {
        match self {
            Self::Eyes => "1f440_eyes",
            Self::Check => "2705_whiteheavycheckmark",
            Self::Clap => "clappinghands",
            Self::Thanks => "praying",
            Self::Party => "1f389_partypopper",
            Self::Rocket => "launch",
            other => other.name(),
        }
    }
}

/// One kind of reaction on a fetched message.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Reaction {
    /// A [`ReactionKind`] name, or the service key for any other reaction.
    pub reaction: String,
    pub count: u64,
    /// Whether the signed-in account is among the people who reacted.
    pub mine: bool,
}

pub fn has_own(reactions: Option<&[Reaction]>, kind: ReactionKind) -> bool {
    reactions
        .unwrap_or_default()
        .iter()
        .any(|reaction| reaction.mine && reaction.reaction == kind.name())
}

/// Reads the `emotions` property, which the service sends as a list or as
/// JSON text. Entries that nobody holds any more are left out.
pub fn from_native(properties: Option<&Value>, account_id: &str) -> Vec<Reaction> {
    let own = format!("8:orgid:{account_id}");
    list(properties.and_then(|properties| properties.get("emotions")))
        .iter()
        .take(MAX_KINDS)
        .filter_map(|entry| {
            let key = entry.get("key")?.as_str()?;
            if key.is_empty() || key.len() > MAX_KEY || key.chars().any(char::is_control) {
                return None;
            }
            let users = list(entry.get("users"));
            if users.is_empty() {
                return None;
            }
            let name = ReactionKind::ALL
                .iter()
                .find(|kind| kind.native_key().eq_ignore_ascii_case(key))
                .map_or(key, |kind| kind.name());
            Some(Reaction {
                reaction: name.to_owned(),
                count: users.len() as u64,
                mine: users.iter().any(|user| {
                    user.get("mri")
                        .and_then(Value::as_str)
                        .is_some_and(|mri| mri.eq_ignore_ascii_case(&own))
                }),
            })
        })
        .collect()
}

fn list(value: Option<&Value>) -> Cow<'_, [Value]> {
    match value {
        Some(Value::Array(items)) => Cow::Borrowed(items),
        Some(Value::String(text)) => Cow::Owned(serde_json::from_str(text).unwrap_or_default()),
        _ => Cow::Borrowed(&[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reactions_are_read_from_a_list_or_json_text() {
        let emotions = json!([
            {"key":"like","users":[{"mri":"8:orgid:PEER"},{"mri":"8:orgid:ME"}]},
            {"key":"1f440_eyes","users":[{"mri":"8:orgid:peer"}]},
            {"key":"1f98a_fox","users":[{"mri":"8:orgid:peer"}]},
            {"key":"heart","users":[]}
        ]);
        let expected = from_native(Some(&json!({"emotions": emotions})), "me");
        assert_eq!(
            serde_json::to_value(&expected).unwrap(),
            json!([
                {"reaction":"like","count":2,"mine":true},
                {"reaction":"eyes","count":1,"mine":false},
                {"reaction":"1f98a_fox","count":1,"mine":false}
            ])
        );
        let encoded = json!({"emotions": emotions.to_string()});
        assert_eq!(from_native(Some(&encoded), "me"), expected);
        assert!(has_own(Some(&expected), ReactionKind::Like));
        assert!(!has_own(Some(&expected), ReactionKind::Eyes));
        assert!(from_native(Some(&json!({"emotions": "not json"})), "me").is_empty());
        assert!(from_native(None, "me").is_empty());
    }
}
