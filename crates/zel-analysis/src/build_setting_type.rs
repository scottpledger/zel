// Copyright 2026 The Bazel Authors. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The type of a Starlark build setting (`config.<type>` / `label_flag`).

use std::fmt;
use std::str::FromStr;

/// The value type of a user-defined build setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BuildSettingType {
    Bool,
    Int,
    #[default]
    String,
    StringList,
    StringSet,
    Label,
    LabelList,
}

impl BuildSettingType {
    /// The `config.<name>` name of the type.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::String => "string",
            Self::StringList => "string_list",
            Self::StringSet => "string_set",
            Self::Label => "label",
            Self::LabelList => "label_list",
        }
    }

    /// Parses the `_build_setting` field of a `config.*` value. Anything that is not a value
    /// type (e.g. the `exec`/`target`/`none` transition markers) is treated as a string, as
    /// the former string-keyed dispatch did through its `_` arms.
    pub fn from_decl(s: &str) -> Self {
        s.parse().unwrap_or_default()
    }

    /// Whether values of this type are lists on the command line (comma-separated).
    pub const fn is_list(self) -> bool {
        matches!(self, Self::StringList | Self::StringSet | Self::LabelList)
    }
}

impl fmt::Display for BuildSettingType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BuildSettingType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "bool" => Self::Bool,
            "int" => Self::Int,
            "string" => Self::String,
            "string_list" => Self::StringList,
            "string_set" => Self::StringSet,
            "label" => Self::Label,
            "label_list" => Self::LabelList,
            other => return Err(format!("unknown build setting type '{other}'")),
        })
    }
}

// Serialized as the `config.<type>` name, exactly as the former `String` field was.
impl zel_util::serialization::Encode for BuildSettingType {
    fn encode(
        &self,
        w: &mut zel_util::serialization::Writer,
    ) -> zel_util::serialization::Result<()> {
        self.as_str().encode(w)
    }
}

impl zel_util::serialization::Decode for BuildSettingType {
    fn decode(
        r: &mut zel_util::serialization::Reader<'_>,
    ) -> zel_util::serialization::Result<Self> {
        let s = String::decode(r)?;
        s.parse()
            .map_err(zel_util::serialization::SerializationError::malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for t in [
            BuildSettingType::Bool,
            BuildSettingType::Int,
            BuildSettingType::String,
            BuildSettingType::StringList,
            BuildSettingType::StringSet,
            BuildSettingType::Label,
            BuildSettingType::LabelList,
        ] {
            assert_eq!(t.to_string().parse(), Ok(t));
        }
        assert_eq!(
            BuildSettingType::from_decl("exec"),
            BuildSettingType::String
        );
    }
}
