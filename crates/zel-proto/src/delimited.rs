// Copyright 2026 The Zel Authors. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Streaming varint-delimited protobuf messages.

use std::io::{self, Read, Write};

pub fn read<R: Read>(input: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut size = 0u64;
    for i in 0..10 {
        let mut byte = [0];
        match input.read_exact(&mut byte) {
            Ok(()) => {}
            Err(e) if i == 0 && e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated message length",
                ));
            }
            Err(e) => return Err(e),
        }
        if i == 9 && byte[0] > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid message length",
            ));
        }
        size |= u64::from(byte[0] & 0x7f) << (7 * i);
        if byte[0] & 0x80 == 0 {
            let size = usize::try_from(size).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "message length exceeds address space",
                )
            })?;
            let mut bytes = Vec::new();
            input.take(size as u64).read_to_end(&mut bytes)?;
            if bytes.len() != size {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated message",
                ));
            }
            return Ok(Some(bytes));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid message length",
    ))
}

pub fn write<W: Write>(output: &mut W, bytes: &[u8]) -> io::Result<()> {
    let mut length = Vec::new();
    crate::wire::encode_varint(bytes.len() as u64, &mut length);
    output.write_all(&length)?;
    output.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_round_trips_and_rejects_truncation_and_overflow() {
        let mut encoded = Vec::new();
        write(&mut encoded, &[7; 200]).unwrap();
        write(&mut encoded, &[]).unwrap();
        let mut input = encoded.as_slice();
        assert_eq!(read(&mut input).unwrap().unwrap(), vec![7; 200]);
        assert_eq!(read(&mut input).unwrap().unwrap(), []);
        assert!(read(&mut input).unwrap().is_none());
        assert_eq!(
            read(&mut [0x80].as_slice()).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            read(&mut [2, 1].as_slice()).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            read(&mut [0xff; 10].as_slice()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
