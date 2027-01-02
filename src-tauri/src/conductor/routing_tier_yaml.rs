// src-tauri/src/conductor/routing_tier_yaml.rs
//
// items.id=762 (option A, Jason's ruling of 2026-12-20; PLAN_762 C1): a routing
// tier as a .focus file, or a composition step's customization JSON, writes it.
// Either the old number (1 = local_only, 2 = anonymous_required,
// 3 = unrestricted, unchanged) or a ceiling name as ExternalAccess::from_str
// reads it (local_only, anonymous_required, anonymous_preferred, unrestricted).
// anonymous_preferred had no form before. Anything else is a LOAD error, never a
// silent local_only: 0, 4 and up, a negative or fractional number, a boolean, a
// list, a map, an empty string, and any other text (names are exact: no case
// folding, no trimming).
//
// requires_user_handoff keeps its old default, "the tier is 3": a step written
// as `unrestricted` gets the same default as one written as 3
// (is_unrestricted); every other value, anonymous_preferred included, defaults
// to no hand-off.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Deserializer, Visitor};
use serde::Deserialize;

use crate::conductor::tokens::ExternalAccess;

/// A routing tier as written: a number or a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RoutingTierYaml {
    Number(u64),
    Name(String),
}

impl RoutingTierYaml {
    /// The tier, or the error text the loader prefixes with the step or Focus.
    pub(crate) fn to_access(&self) -> Result<ExternalAccess, String> {
        match self {
            Self::Number(1) => Ok(ExternalAccess::LocalOnly),
            Self::Number(2) => Ok(ExternalAccess::AnonymousRequired),
            Self::Number(3) => Ok(ExternalAccess::Unrestricted),
            Self::Number(other) => Err(not_a_tier(&other.to_string())),
            Self::Name(name) => ExternalAccess::from_str(name).map_err(|_| not_a_tier(name)),
        }
    }

    /// The requires_user_handoff default: true for 3 and for `unrestricted`.
    pub(crate) fn is_unrestricted(&self) -> bool {
        matches!(self.to_access(), Ok(ExternalAccess::Unrestricted))
    }
}

impl From<u8> for RoutingTierYaml {
    fn from(n: u8) -> Self {
        Self::Number(u64::from(n))
    }
}

fn not_a_tier(value: &str) -> String {
    format!(
        "routing_tier value {value} is not 1, 2 or 3 or a ceiling name (local_only, \
         anonymous_required, anonymous_preferred, unrestricted)"
    )
}

impl<'de> Deserialize<'de> for RoutingTierYaml {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TierVisitor;

        impl<'de> Visitor<'de> for TierVisitor {
            type Value = RoutingTierYaml;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a routing tier: 1, 2, 3 or a ceiling name")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(RoutingTierYaml::Number(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u64::try_from(v)
                    .map(RoutingTierYaml::Number)
                    .map_err(|_| E::custom(not_a_tier(&v.to_string())))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RoutingTierYaml::Name(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RoutingTierYaml::Name(v))
            }
        }

        deserializer.deserialize_any(TierVisitor)
    }
}

#[cfg(test)]
#[path = "routing_tier_yaml_tests.rs"]
mod tests;
