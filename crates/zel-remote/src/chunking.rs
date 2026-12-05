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

//! REAPI content-defined chunking with server-advertised parameters.

use std::io::{self, Read};
use std::sync::OnceLock;
use zel_proto::reapi::{chunking_function, CacheCapabilities, FastCdc2020Params, RepMaxCdcParams};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ChunkingFunction {
    #[default]
    Auto,
    FastCdc2020,
    RepMaxCdc,
}

impl ChunkingFunction {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Self::Auto),
            "fast_cdc_2020" => Ok(Self::FastCdc2020),
            "rep_max_cdc" => Ok(Self::RepMaxCdc),
            _ => Err(format!("Invalid remote cache chunking function: {value}")),
        }
    }
}

pub struct GearTable;

impl GearTable {
    pub fn values() -> &'static [u64; 256] {
        static TABLE: OnceLock<[u64; 256]> = OnceLock::new();
        TABLE.get_or_init(|| {
            std::array::from_fn(|i| {
                let hash = zel_util::md5::digest(&[i as u8; 64]);
                u64::from_be_bytes(hash[..8].try_into().unwrap())
            })
        })
    }
}

const MASKS: [u64; 26] = [
    0,
    0,
    0,
    0,
    0,
    0x0000000001804110,
    0x0000000001803110,
    0x0000000018035100,
    0x0000001800035300,
    0x0000019000353000,
    0x0000590003530000,
    0x0000d90003530000,
    0x0000d90103530000,
    0x0000d90303530000,
    0x0000d90313530000,
    0x0000d90f03530000,
    0x0000d90303537000,
    0x0000d90703537000,
    0x0000d90707537000,
    0x0000d91707537000,
    0x0000d91747537000,
    0x0000d91767537000,
    0x0000d93767537000,
    0x0000d93777537000,
    0x0000d93777577000,
    0x0000db3777577000,
];

#[derive(Debug, Clone)]
pub struct FastCdcChunker {
    average: usize,
    seed: u64,
}

impl FastCdcChunker {
    pub fn new(params: &FastCdc2020Params) -> Option<Self> {
        let average = usize::try_from(params.avg_chunk_size_bytes).ok()?;
        if !(1024..=8 * 1024 * 1024).contains(&average) || !average.is_power_of_two() {
            return None;
        }
        Some(Self {
            average,
            seed: u64::from(params.seed),
        })
    }

    pub fn cut(&self, data: &[u8]) -> usize {
        let minimum = self.average / 4;
        if data.len() <= minimum {
            return data.len();
        }
        let end = data.len().min(self.average * 4);
        let center = end.min(self.average);
        let bits = self.average.trailing_zeros() as usize;
        let gear = GearTable::values();
        let mut hash = 0u64;
        for (start, stop, mask) in [
            (minimum & !1, center & !1, MASKS[bits + 2]),
            (center & !1, end & !1, MASKS[bits - 2]),
        ] {
            for pos in (start..stop).step_by(2) {
                hash = (hash << 2).wrapping_add((gear[data[pos] as usize] << 1) ^ (self.seed << 1));
                if hash & (mask << 1) == 0 {
                    return pos;
                }
                hash = hash.wrapping_add(gear[data[pos + 1] as usize] ^ self.seed);
                if hash & mask == 0 {
                    return pos + 1;
                }
            }
        }
        end
    }
}

#[derive(Debug, Clone)]
pub struct RepMaxCdcChunker {
    minimum: usize,
    peek: usize,
}

impl RepMaxCdcChunker {
    pub fn new(params: &RepMaxCdcParams) -> Option<Self> {
        let minimum = usize::try_from(params.min_chunk_size_bytes).ok()?;
        let horizon = usize::try_from(params.horizon_size_bytes).ok()?;
        let peek = minimum.checked_mul(2)?.checked_add(horizon)?;
        // Ignore parameters exceeding the bounded buffering supported by this client.
        if minimum < 64 || peek > 64 * 1024 * 1024 {
            return None;
        }
        Some(Self { minimum, peek })
    }

    pub fn cut(&self, data: &[u8]) -> usize {
        if data.len() < 2 * self.minimum {
            return data.len();
        }
        let mut end = data.len().min(self.peek) - self.minimum;
        let gear = GearTable::values();
        let initial = data[self.minimum - 64..self.minimum]
            .iter()
            .fold(0u64, |hash, byte| {
                (hash << 1).wrapping_add(gear[*byte as usize])
            });
        loop {
            let mut hash = initial;
            let mut best_hash = hash;
            let mut best_cut = 0;
            for (i, byte) in data[self.minimum..end].iter().enumerate() {
                if i >= best_cut + self.minimum {
                    break;
                }
                hash = (hash << 1).wrapping_add(gear[*byte as usize]);
                if hash > best_hash {
                    best_hash = hash;
                    best_cut = i + 1;
                }
            }
            if best_cut < self.minimum {
                return self.minimum + best_cut;
            }
            // Repeated-maximum refinement preserves a later preferred cut while
            // finding the first cut within [minimum, 2 * minimum).
            end = best_cut;
        }
    }
}

#[derive(Debug, Clone)]
pub enum Chunker {
    Fast(FastCdcChunker),
    RepMax(RepMaxCdcChunker),
}

impl Chunker {
    pub fn negotiate(caps: &CacheCapabilities, function: ChunkingFunction) -> Option<Self> {
        let fast = || {
            caps.fast_cdc_2020_params
                .as_ref()
                .and_then(FastCdcChunker::new)
                .map(Self::Fast)
        };
        let rep = || {
            caps.rep_max_cdc_params
                .as_ref()
                .and_then(RepMaxCdcChunker::new)
                .map(Self::RepMax)
        };
        match function {
            ChunkingFunction::Auto => fast().or_else(rep),
            ChunkingFunction::FastCdc2020 => fast(),
            ChunkingFunction::RepMaxCdc => rep(),
        }
    }

    pub fn function(&self) -> i32 {
        match self {
            Self::Fast(_) => chunking_function::FAST_CDC_2020,
            Self::RepMax(_) => chunking_function::REP_MAX_CDC,
        }
    }

    pub fn threshold(&self) -> usize {
        match self {
            Self::Fast(c) => 4 * c.average,
            Self::RepMax(c) => 2 * c.minimum,
        }
    }

    fn peek(&self) -> usize {
        match self {
            Self::Fast(c) => 4 * c.average,
            Self::RepMax(c) => c.peek,
        }
    }

    pub fn cut(&self, data: &[u8]) -> usize {
        match self {
            Self::Fast(c) => c.cut(data),
            Self::RepMax(c) => c.cut(data),
        }
    }

    /// Bounded sliding buffer. Never reads an entire large file into memory.
    pub fn read_chunk(&self, input: &mut dyn Read, buffer: &mut Vec<u8>) -> io::Result<Vec<u8>> {
        let missing = self.peek() - buffer.len();
        input.take(missing as u64).read_to_end(buffer)?;
        let length = self.cut(buffer);
        let chunk = buffer[..length].to_vec();
        buffer.drain(..length);
        Ok(chunk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gear_and_parameter_validation() {
        assert_eq!(GearTable::values()[0], 0x3b5d3c7d207e37dc);
        assert_eq!(GearTable::values()[255], 0xaabd2b2a451504e1);
        assert!(FastCdcChunker::new(&FastCdc2020Params {
            avg_chunk_size_bytes: 1000,
            seed: 0
        })
        .is_none());
        assert!(RepMaxCdcChunker::new(&RepMaxCdcParams {
            min_chunk_size_bytes: 63,
            horizon_size_bytes: 0
        })
        .is_none());
        assert!(RepMaxCdcChunker::new(&RepMaxCdcParams {
            min_chunk_size_bytes: u64::MAX,
            horizon_size_bytes: 1
        })
        .is_none());
    }

    #[test]
    fn chunk_bounds_and_stream_reassembly() {
        let data: Vec<_> = (0..100_003)
            .map(|i| ((i * 17 + i / 251) % 256) as u8)
            .collect();
        for c in [
            Chunker::Fast(
                FastCdcChunker::new(&FastCdc2020Params {
                    avg_chunk_size_bytes: 1024,
                    seed: 666,
                })
                .unwrap(),
            ),
            Chunker::RepMax(
                RepMaxCdcChunker::new(&RepMaxCdcParams {
                    min_chunk_size_bytes: 256,
                    horizon_size_bytes: 2048,
                })
                .unwrap(),
            ),
        ] {
            let mut input = data.as_slice();
            let mut buffer = Vec::new();
            let mut assembled = Vec::new();
            loop {
                let chunk = c.read_chunk(&mut input, &mut buffer).unwrap();
                if chunk.is_empty() {
                    break;
                }
                assert!(chunk.len() <= c.threshold());
                if let Chunker::RepMax(r) = &c {
                    assert!((r.minimum..2 * r.minimum).contains(&chunk.len()));
                }
                assembled.extend(chunk);
            }
            assert_eq!(assembled, data);
        }
    }

    #[test]
    fn zero_horizon_uniform_repmax() {
        let c = RepMaxCdcChunker::new(&RepMaxCdcParams {
            min_chunk_size_bytes: 64,
            horizon_size_bytes: 0,
        })
        .unwrap();
        assert_eq!(c.cut(&[42; 128]), 64);
        assert_eq!(c.cut(&[42; 127]), 127);
    }

    #[test]
    fn canonical_reference_chunk_boundaries() {
        let data: Vec<_> = (0..16_001)
            .map(|i| ((i * 17 + i / 251) % 256) as u8)
            .collect();
        for (seed, expected) in [
            (0, vec![4096, 1687, 2259, 3278, 1237, 3444]),
            (666, vec![1262, 1511, 1508, 2524, 2985, 4096, 2115]),
        ] {
            let c = FastCdcChunker::new(&FastCdc2020Params {
                avg_chunk_size_bytes: 1024,
                seed,
            })
            .unwrap();
            let mut lengths = Vec::new();
            let mut remaining = data.as_slice();
            while !remaining.is_empty() {
                let size = c.cut(remaining);
                lengths.push(size);
                remaining = &remaining[size..];
            }
            assert_eq!(lengths, expected);
        }
        let c = RepMaxCdcChunker::new(&RepMaxCdcParams {
            min_chunk_size_bytes: 256,
            horizon_size_bytes: 2048,
        })
        .unwrap();
        let mut remaining = data.as_slice();
        for expected in [
            414, 409, 271, 271, 271, 271, 271, 271, 271, 271, 271, 419, 409, 271, 271, 271,
        ] {
            let size = c.cut(remaining);
            assert_eq!(size, expected);
            remaining = &remaining[size..];
        }
    }

    #[test]
    fn explicit_function_does_not_fall_back_to_another_algorithm() {
        let caps = CacheCapabilities {
            rep_max_cdc_params: Some(RepMaxCdcParams {
                min_chunk_size_bytes: 64,
                horizon_size_bytes: 512,
            }),
            fast_cdc_2020_params: Some(FastCdc2020Params {
                avg_chunk_size_bytes: 0,
                seed: 0,
            }),
            ..Default::default()
        };
        assert!(matches!(
            Chunker::negotiate(&caps, ChunkingFunction::Auto),
            Some(Chunker::RepMax(_))
        ));
        assert!(Chunker::negotiate(&caps, ChunkingFunction::FastCdc2020).is_none());
    }
}
