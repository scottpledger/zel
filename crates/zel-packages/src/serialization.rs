//! Serialization codecs for converted attribute values.

use crate::attr::{AttrValue, SelectPart};
use zel_cmdline::Label;
use zel_starlark::BigInt;
use zel_util::serialization::{Decode, Encode, Reader, Result, SerializationError, Writer};

impl Encode for AttrValue {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            AttrValue::Unset => w.write_u8(0),
            AttrValue::Int(v) => {
                w.write_u8(1);
                v.encode(w)?;
            }
            AttrValue::BigInt(v) => {
                w.write_u8(2);
                v.encode(w)?;
            }
            AttrValue::Str(v) => {
                w.write_u8(3);
                v.encode(w)?;
            }
            AttrValue::Bool(v) => {
                w.write_u8(4);
                v.encode(w)?;
            }
            AttrValue::Tristate(v) => {
                w.write_u8(5);
                v.encode(w)?;
            }
            AttrValue::StrList(v) => {
                w.write_u8(6);
                v.encode(w)?;
            }
            AttrValue::IntList(v) => {
                w.write_u8(7);
                v.encode(w)?;
            }
            AttrValue::StrDict(v) => {
                w.write_u8(8);
                v.encode(w)?;
            }
            AttrValue::StrListDict(v) => {
                w.write_u8(9);
                v.encode(w)?;
            }
            AttrValue::LabelListDict(v) => {
                w.write_u8(10);
                v.encode(w)?;
            }
            AttrValue::Label(v) => {
                w.write_u8(11);
                v.encode(w)?;
            }
            AttrValue::LabelList(v) => {
                w.write_u8(12);
                v.encode(w)?;
            }
            AttrValue::LabelKeyedStrDict(v) => {
                w.write_u8(13);
                v.encode(w)?;
            }
            AttrValue::StrKeyedLabelDict(v) => {
                w.write_u8(14);
                v.encode(w)?;
            }
            AttrValue::Output(v) => {
                w.write_u8(15);
                v.encode(w)?;
            }
            AttrValue::OutputList(v) => {
                w.write_u8(16);
                v.encode(w)?;
            }
            AttrValue::Select(v) => {
                w.write_u8(17);
                v.encode(w)?;
            }
        }
        Ok(())
    }
}

impl Decode for AttrValue {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            0 => AttrValue::Unset,
            1 => AttrValue::Int(Decode::decode(r)?),
            2 => AttrValue::BigInt(BigInt::decode(r)?),
            3 => AttrValue::Str(Decode::decode(r)?),
            4 => AttrValue::Bool(Decode::decode(r)?),
            5 => AttrValue::Tristate(Decode::decode(r)?),
            6 => AttrValue::StrList(Decode::decode(r)?),
            7 => AttrValue::IntList(Decode::decode(r)?),
            8 => AttrValue::StrDict(Decode::decode(r)?),
            9 => AttrValue::StrListDict(Decode::decode(r)?),
            10 => AttrValue::LabelListDict(Decode::decode(r)?),
            11 => AttrValue::Label(Option::<Label>::decode(r)?),
            12 => AttrValue::LabelList(Decode::decode(r)?),
            13 => AttrValue::LabelKeyedStrDict(Decode::decode(r)?),
            14 => AttrValue::StrKeyedLabelDict(Decode::decode(r)?),
            15 => AttrValue::Output(Option::<Label>::decode(r)?),
            16 => AttrValue::OutputList(Decode::decode(r)?),
            17 => AttrValue::Select(Decode::decode(r)?),
            other => {
                return Err(SerializationError::malformed(format!(
                    "AttrValue tag {other}"
                )))
            }
        })
    }
}

impl Encode for SelectPart {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            SelectPart::Plain(v) => {
                w.write_u8(0);
                v.encode(w)
            }
            SelectPart::Select {
                entries,
                no_match_error,
            } => {
                w.write_u8(1);
                entries.encode(w)?;
                w.write_str(no_match_error);
                Ok(())
            }
        }
    }
}

impl Decode for SelectPart {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        match r.read_u8()? {
            0 => Ok(SelectPart::Plain(AttrValue::decode(r)?)),
            1 => Ok(SelectPart::Select {
                entries: Decode::decode(r)?,
                no_match_error: r.read_string()?,
            }),
            other => Err(SerializationError::malformed(format!(
                "SelectPart tag {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attr_values_roundtrip() {
        let label = Label::parse_canonical("//a:b").unwrap();
        let value = AttrValue::Select(vec![
            SelectPart::Plain(AttrValue::StrList(vec!["x".into()])),
            SelectPart::Select {
                entries: vec![(label.clone(), AttrValue::Label(Some(label)))],
                no_match_error: "none".into(),
            },
        ]);
        let mut w = Writer::new();
        value.encode(&mut w).unwrap();
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes);
        assert_eq!(AttrValue::decode(&mut r).unwrap(), value);
        r.finish().unwrap();
    }
}
