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

//! Checked decoding of `FILE_NOTIFY_INFORMATION` records.

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Change {
    pub action: u32,
    pub name: String,
}

pub(super) fn parse(buffer: &[u8]) -> Result<Vec<Change>, &'static str> {
    if buffer.is_empty() {
        return Err("empty notification buffer");
    }

    let mut changes = Vec::new();
    let mut offset = 0usize;
    loop {
        let header = buffer
            .get(offset..offset.checked_add(12).ok_or("offset overflow")?)
            .ok_or("truncated notification header")?;
        let next = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
        let action = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let name_len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
        if !(1..=5).contains(&action) || name_len == 0 || !name_len.is_multiple_of(2) {
            return Err("invalid notification record");
        }
        let name_start = offset.checked_add(12).ok_or("offset overflow")?;
        let name_end = name_start.checked_add(name_len).ok_or("offset overflow")?;
        let name_bytes = buffer
            .get(name_start..name_end)
            .ok_or("truncated notification name")?;
        let utf16: Vec<u16> = name_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let name = String::from_utf16(&utf16).map_err(|_| "invalid UTF-16 notification name")?;
        if name.split(['\\', '/']).any(|part| {
            part.is_empty() || part == "." || part == ".." || part.contains(['\0', ':'])
        }) {
            return Err("invalid notification path");
        }
        changes.push(Change { action, name });
        if next == 0 {
            return Ok(changes);
        }
        if !next.is_multiple_of(4) || next < 12 + name_len {
            return Err("invalid notification offset");
        }
        offset = offset.checked_add(next).ok_or("offset overflow")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(action: u32, name: &str, next: u32) -> Vec<u8> {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let mut bytes = Vec::new();
        bytes.extend(next.to_le_bytes());
        bytes.extend(action.to_le_bytes());
        bytes.extend((utf16.len() as u32 * 2).to_le_bytes());
        for unit in utf16 {
            bytes.extend(unit.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn decodes_multiple_notifications() {
        let mut bytes = record(4, "a", 16);
        bytes.extend([0, 0]);
        bytes.extend(record(5, "dir\\b", 0));
        assert_eq!(
            parse(&bytes),
            Ok(vec![
                Change {
                    action: 4,
                    name: "a".into()
                },
                Change {
                    action: 5,
                    name: "dir\\b".into()
                }
            ])
        );
    }

    #[test]
    fn rejects_overflow_and_malformed_records() {
        assert!(parse(&[]).is_err());
        assert!(parse(&[0; 11]).is_err());
        assert!(parse(&record(6, "x", 0)).is_err());
        assert!(parse(&record(1, "../x", 0)).is_err());
        assert!(parse(&record(1, "x", 12)).is_err());
        let mut truncated = record(1, "x", 0);
        truncated.pop();
        assert!(parse(&truncated).is_err());
        let mut invalid_utf16 = record(1, "x", 0);
        invalid_utf16[12..14].copy_from_slice(&0xd800u16.to_le_bytes());
        assert!(parse(&invalid_utf16).is_err());
    }
}
