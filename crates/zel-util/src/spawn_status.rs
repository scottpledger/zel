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

//! The non-success names of Bazel's `SpawnResult.Status`, as recorded in the execution log.

use std::fmt;
use std::str::FromStr;

/// A failed `SpawnResult.Status` (success has no name and is represented by `None` wherever an
/// `Option<SpawnFailureStatus>` is carried).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpawnFailureStatus {
    NonZeroExit,
    Timeout,
    OutOfMemory,
    ExecutionDenied,
    ExecutionDeniedCatastrophically,
    RemoteCacheFailed,
    ExecutionFailed,
    ExecutionFailedCatastrophically,
}

impl SpawnFailureStatus {
    /// The Bazel constant name, e.g. `NON_ZERO_EXIT`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NonZeroExit => "NON_ZERO_EXIT",
            Self::Timeout => "TIMEOUT",
            Self::OutOfMemory => "OUT_OF_MEMORY",
            Self::ExecutionDenied => "EXECUTION_DENIED",
            Self::ExecutionDeniedCatastrophically => "EXECUTION_DENIED_CATASTROPHICALLY",
            Self::RemoteCacheFailed => "REMOTE_CACHE_FAILED",
            Self::ExecutionFailed => "EXECUTION_FAILED",
            Self::ExecutionFailedCatastrophically => "EXECUTION_FAILED_CATASTROPHICALLY",
        }
    }
}

impl fmt::Display for SpawnFailureStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SpawnFailureStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "NON_ZERO_EXIT" => Self::NonZeroExit,
            "TIMEOUT" => Self::Timeout,
            "OUT_OF_MEMORY" => Self::OutOfMemory,
            "EXECUTION_DENIED" => Self::ExecutionDenied,
            "EXECUTION_DENIED_CATASTROPHICALLY" => Self::ExecutionDeniedCatastrophically,
            "REMOTE_CACHE_FAILED" => Self::RemoteCacheFailed,
            "EXECUTION_FAILED" => Self::ExecutionFailed,
            "EXECUTION_FAILED_CATASTROPHICALLY" => Self::ExecutionFailedCatastrophically,
            other => return Err(format!("unknown spawn status '{other}'")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for s in [
            SpawnFailureStatus::NonZeroExit,
            SpawnFailureStatus::Timeout,
            SpawnFailureStatus::OutOfMemory,
            SpawnFailureStatus::ExecutionDenied,
            SpawnFailureStatus::ExecutionDeniedCatastrophically,
            SpawnFailureStatus::RemoteCacheFailed,
            SpawnFailureStatus::ExecutionFailed,
            SpawnFailureStatus::ExecutionFailedCatastrophically,
        ] {
            assert_eq!(s.to_string().parse::<SpawnFailureStatus>(), Ok(s));
        }
        assert!("SUCCESS".parse::<SpawnFailureStatus>().is_err());
    }
}
