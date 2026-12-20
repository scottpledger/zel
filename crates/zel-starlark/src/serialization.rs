//! Serialization codecs for Starlark runtime values (`Value` and its containers).
//!
//! Mirrors Bazel's codecs for Starlark data (`StarlarkListCodec`, `DictCodec`, `DepsetCodec`,
//! `StructImplCodec`, ...): plain data round-trips; values that only make sense inside the
//! producing process — user function closures and host handles — have no codec, which makes the
//! enclosing Skyframe value non-serializable (`SerializationException.NoCodecException`) rather
//! than silently lossy.

use crate::bigint::BigInt;
use crate::types::depset::{Depset, DepsetOrder};
use crate::types::dict::StarlarkDict;
use crate::types::list::StarlarkList;
use crate::types::mutability::Mutability;
use crate::types::range::RangeList;
use crate::types::select::{SelectorElement, SelectorList};
use crate::types::set::StarlarkSet;
use crate::types::struct_value::StructValue;
use crate::types::value::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use zel_util::serialization::{Decode, Encode, Reader, Result, SerializationError, Writer};

mod tag {
    pub const NONE: u8 = 0;
    pub const BOOL: u8 = 1;
    pub const INT: u8 = 2;
    pub const FLOAT: u8 = 3;
    pub const STRING: u8 = 4;
    pub const LIST: u8 = 5;
    pub const TUPLE: u8 = 6;
    pub const DICT: u8 = 7;
    pub const SET: u8 = 8;
    pub const RANGE: u8 = 9;
    pub const DEPSET: u8 = 10;
    pub const SELECTOR_LIST: u8 = 11;
    pub const LABEL: u8 = 12;
    pub const STRUCT: u8 = 13;
    pub const PROVIDER: u8 = 14;
    pub const PROVIDER_INSTANCE: u8 = 15;
    pub const RULE_CALLABLE: u8 = 16;
    pub const BUILTIN_FUNCTION: u8 = 17;
    pub const HOST: u8 = 18;
    pub const HOST_REF: u8 = 19;
}

/// Codec for host-provided objects (`Value::Host(kind, id)`), registered by the embedder that
/// owns the object table (`zel-analysis`). Host handles are process-local, so the embedder
/// serializes the *objects* behind them and re-interns them on restore.
pub struct HostCodec {
    /// Writes the object behind `(kind, id)`; `NoCodec` for kinds that cannot leave the process.
    pub encode: fn(kind: &str, id: &str, w: &mut Writer) -> Result<()>,
    /// Re-creates the object for `kind` and returns the new handle value.
    pub decode: fn(kind: &str, r: &mut Reader<'_>) -> Result<Value>,
}

static HOST_CODEC: std::sync::OnceLock<HostCodec> = std::sync::OnceLock::new();

/// Installs the host object codec (first registration wins).
pub fn set_host_codec(codec: HostCodec) {
    let _ = HOST_CODEC.set(codec);
}

/// Bit set on depset ids derived from content, keeping them disjoint from the process-local
/// counter that hands out ids to freshly created depsets.
const CONTENT_ID_BIT: u64 = 1 << 63;

fn order_tag(order: DepsetOrder) -> u8 {
    match order {
        DepsetOrder::Default => 0,
        DepsetOrder::Postorder => 1,
        DepsetOrder::Preorder => 2,
        DepsetOrder::Topological => 3,
    }
}

fn order_from_tag(tag: u8) -> Result<DepsetOrder> {
    Ok(match tag {
        0 => DepsetOrder::Default,
        1 => DepsetOrder::Postorder,
        2 => DepsetOrder::Preorder,
        3 => DepsetOrder::Topological,
        other => {
            return Err(SerializationError::malformed(format!(
                "depset order tag {other}"
            )))
        }
    })
}

impl Encode for DepsetOrder {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_u8(order_tag(*self));
        Ok(())
    }
}

impl Decode for DepsetOrder {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        order_from_tag(r.read_u8()?)
    }
}

impl Encode for BigInt {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        w.write_str(&self.to_str_radix(10));
        Ok(())
    }
}

impl Decode for BigInt {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        BigInt::from_str_radix(&r.read_string()?, 10).map_err(SerializationError::malformed)
    }
}

impl Encode for Value {
    fn encode(&self, w: &mut Writer) -> Result<()> {
        match self {
            Value::None => w.write_u8(tag::NONE),
            Value::Bool(b) => {
                w.write_u8(tag::BOOL);
                w.write_bool(*b);
            }
            Value::Int(i) => {
                w.write_u8(tag::INT);
                i.encode(w)?;
            }
            Value::Float(f) => {
                w.write_u8(tag::FLOAT);
                w.write_f64(*f);
            }
            Value::String(s) => {
                w.write_u8(tag::STRING);
                w.write_str(s);
            }
            Value::List(l) => {
                w.write_u8(tag::LIST);
                w.write_arc(l, |l, w| {
                    // Snapshot under the lock; encoding may re-enter this container if it is cyclic.
                    let (frozen, elements) = {
                        let l = l.lock().unwrap();
                        (l.is_frozen(), l.elements.clone())
                    };
                    w.write_bool(frozen);
                    elements.encode(w)
                })?;
            }
            Value::Tuple(items) => {
                w.write_u8(tag::TUPLE);
                items.encode(w)?;
            }
            Value::Dict(d) => {
                w.write_u8(tag::DICT);
                w.write_arc(d, |d, w| {
                    let (frozen, entries) = {
                        let d = d.lock().unwrap();
                        (d.is_frozen(), d.entries.clone())
                    };
                    w.write_bool(frozen);
                    entries.encode(w)
                })?;
            }
            Value::Set(s) => {
                w.write_u8(tag::SET);
                w.write_arc(s, |s, w| {
                    let (frozen, elements) = {
                        let s = s.lock().unwrap();
                        (s.is_frozen(), s.elements.clone())
                    };
                    w.write_bool(frozen);
                    elements.encode(w)
                })?;
            }
            Value::Range(range) => {
                w.write_u8(tag::RANGE);
                range.start.encode(w)?;
                range.stop.encode(w)?;
                range.step.encode(w)?;
                range.len.encode(w)?;
            }
            Value::Depset(d) => {
                w.write_u8(tag::DEPSET);
                encode_depset(d, w)?;
            }
            Value::SelectorList(list) => {
                w.write_u8(tag::SELECTOR_LIST);
                w.write_usize(list.elements.len());
                for element in &list.elements {
                    match element {
                        SelectorElement::Select {
                            entries,
                            no_match_error,
                        } => {
                            w.write_u8(0);
                            entries.encode(w)?;
                            w.write_str(no_match_error);
                        }
                        SelectorElement::Native(value) => {
                            w.write_u8(1);
                            value.encode(w)?;
                        }
                    }
                }
            }
            Value::Label(label) => {
                w.write_u8(tag::LABEL);
                label.encode(w)?;
            }
            Value::Struct(s) => {
                w.write_u8(tag::STRUCT);
                w.write_arc(s, |s, w| {
                    s.fields.encode(w)?;
                    w.write_bool(s.is_attr);
                    w.write_bool(s.is_native);
                    s.opaque_class.encode(w)
                })?;
            }
            Value::Provider { name } => {
                w.write_u8(tag::PROVIDER);
                w.write_str(name);
            }
            Value::ProviderInstance {
                provider_name,
                fields,
            } => {
                w.write_u8(tag::PROVIDER_INSTANCE);
                w.write_str(provider_name);
                fields.encode(w)?;
            }
            Value::RuleCallable {
                rule_class,
                executable,
                test,
            } => {
                w.write_u8(tag::RULE_CALLABLE);
                w.write_str(rule_class);
                w.write_bool(*executable);
                w.write_bool(*test);
            }
            Value::BuiltinFunction(name) => {
                w.write_u8(tag::BUILTIN_FUNCTION);
                w.write_str(name);
            }
            Value::UserFunction(f) => {
                return Err(SerializationError::no_codec(format!(
                    "Starlark function '{}' (closures are process-local)",
                    f.name
                )))
            }
            Value::Host(kind, id) => {
                let name = format!("{kind}\u{0}{id}");
                if let Some(index) = w.lookup_named(&name) {
                    w.write_u8(tag::HOST_REF);
                    w.write_u64(index);
                    return Ok(());
                }
                let codec = HOST_CODEC.get().ok_or_else(|| {
                    SerializationError::no_codec(format!("host object of kind '{kind}'"))
                })?;
                w.write_u8(tag::HOST);
                w.write_str(kind);
                (codec.encode)(kind, id, w)?;
                w.define_named(name);
            }
        }
        Ok(())
    }
}

fn encode_depset(depset: &Arc<Depset>, w: &mut Writer) -> Result<()> {
    w.write_arc(depset, |d, w| {
        d.order.encode(w)?;
        let (node_order, depth, singleton) = d.layout();
        node_order.encode(w)?;
        d.direct.encode(w)?;
        w.write_usize(d.transitive.len());
        for child in &d.transitive {
            encode_depset(child, w)?;
        }
        d.elem_type.encode(w)?;
        w.write_u64(u64::from(depth));
        singleton.cloned().encode(w)
    })
}

fn decode_depset(r: &mut Reader<'_>) -> Result<Arc<Depset>> {
    r.read_arc(|r| {
        let order = DepsetOrder::decode(r)?;
        let node_order = DepsetOrder::decode(r)?;
        let direct = Vec::<Value>::decode(r)?;
        let len = r.read_len()?;
        let transitive = (0..len)
            .map(|_| decode_depset(r))
            .collect::<Result<Vec<_>>>()?;
        let elem_type = Option::<String>::decode(r)?;
        let depth = u32::try_from(r.read_u64()?)
            .map_err(|_| SerializationError::malformed("depset depth"))?;
        let singleton = Option::<Value>::decode(r)?;
        let id = if direct.is_empty() && transitive.is_empty() {
            // The canonical empty depsets keep their well-known per-order ids.
            let empty = Depset::new(order, Vec::new(), Vec::new())
                .map_err(|e| SerializationError::malformed(e.0))?;
            empty.id
        } else {
            content_id(order, node_order, &direct, &transitive, &elem_type, depth)?
        };
        Ok(Depset::from_layout(
            id, order, node_order, direct, transitive, elem_type, depth, singleton,
        ))
    })
}

/// Structural id: equal depset nodes (same order, elements and children) get equal ids no matter
/// which process produced them, so depset de-duplication keeps working across restored values.
fn content_id(
    order: DepsetOrder,
    node_order: DepsetOrder,
    direct: &[Value],
    transitive: &[Arc<Depset>],
    elem_type: &Option<String>,
    depth: u32,
) -> Result<u64> {
    let mut w = Writer::new();
    order.encode(&mut w)?;
    node_order.encode(&mut w)?;
    direct.encode(&mut w)?;
    for child in transitive {
        w.write_u64(child.id);
    }
    elem_type.encode(&mut w)?;
    w.write_u64(u64::from(depth));
    let digest = zel_util::sha256::digest(&w.into_bytes());
    Ok(u64::from_le_bytes(digest[..8].try_into().unwrap()) | CONTENT_ID_BIT)
}

impl Decode for Value {
    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.read_u8()? {
            tag::NONE => Value::None,
            tag::BOOL => Value::Bool(r.read_bool()?),
            tag::INT => Value::Int(BigInt::decode(r)?),
            tag::FLOAT => Value::Float(r.read_f64()?),
            tag::STRING => Value::String(r.read_string()?),
            tag::LIST => Value::List(r.read_arc(|r| {
                let frozen = r.read_bool()?;
                let mut list = StarlarkList::new(Vec::<Value>::decode(r)?);
                list.frozen = frozen;
                Ok(Mutex::new(list))
            })?),
            tag::TUPLE => Value::Tuple(Vec::decode(r)?),
            tag::DICT => Value::Dict(r.read_arc(|r| {
                let frozen = r.read_bool()?;
                Ok(Mutex::new(StarlarkDict {
                    frozen,
                    entries: Vec::<(Value, Value)>::decode(r)?,
                    iter_count: 0,
                    mutability: Mutability::create(),
                    observer: None,
                }))
            })?),
            tag::SET => Value::Set(r.read_arc(|r| {
                let frozen = r.read_bool()?;
                Ok(Mutex::new(StarlarkSet {
                    frozen,
                    elements: Vec::<Value>::decode(r)?,
                    iter_count: 0,
                    mutability: Mutability::create(),
                }))
            })?),
            tag::RANGE => Value::Range(RangeList {
                start: i64::decode(r)?,
                stop: i64::decode(r)?,
                step: i64::decode(r)?,
                len: usize::decode(r)?,
            }),
            tag::DEPSET => Value::Depset(decode_depset(r)?),
            tag::SELECTOR_LIST => {
                let len = r.read_len()?;
                let mut elements = Vec::with_capacity(len);
                for _ in 0..len {
                    elements.push(match r.read_u8()? {
                        0 => SelectorElement::Select {
                            entries: Vec::decode(r)?,
                            no_match_error: r.read_string()?,
                        },
                        1 => SelectorElement::Native(Value::decode(r)?),
                        other => {
                            return Err(SerializationError::malformed(format!(
                                "selector element tag {other}"
                            )))
                        }
                    });
                }
                Value::SelectorList(SelectorList { elements })
            }
            tag::LABEL => Value::Label(zel_cmdline::Label::decode(r)?),
            tag::STRUCT => Value::Struct(r.read_arc(|r| {
                Ok(StructValue {
                    fields: BTreeMap::decode(r)?,
                    is_attr: r.read_bool()?,
                    is_native: r.read_bool()?,
                    opaque_class: Option::decode(r)?,
                })
            })?),
            tag::PROVIDER => Value::Provider {
                name: r.read_string()?,
            },
            tag::PROVIDER_INSTANCE => Value::ProviderInstance {
                provider_name: r.read_string()?,
                fields: BTreeMap::decode(r)?,
            },
            tag::RULE_CALLABLE => Value::RuleCallable {
                rule_class: r.read_string()?,
                executable: r.read_bool()?,
                test: r.read_bool()?,
            },
            tag::BUILTIN_FUNCTION => Value::BuiltinFunction(r.read_string()?),
            tag::HOST => {
                let kind = r.read_string()?;
                let codec = HOST_CODEC.get().ok_or_else(|| {
                    SerializationError::malformed("no host codec registered".to_string())
                })?;
                let value = (codec.decode)(&kind, r)?;
                r.define_named(Arc::new(value.clone()));
                value
            }
            tag::HOST_REF => {
                let index = r.read_usize()?;
                r.named(index)?
                    .downcast_ref::<Value>()
                    .cloned()
                    .ok_or_else(|| SerializationError::malformed("host reference type"))?
            }
            other => {
                return Err(SerializationError::malformed(format!(
                    "unknown Starlark value tag {other}"
                )))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(value: &Value) -> Value {
        let mut w = Writer::new();
        value.encode(&mut w).unwrap();
        let bytes = w.into_bytes();
        let mut r = Reader::new(&bytes);
        let out = Value::decode(&mut r).unwrap();
        r.finish().unwrap();
        out
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    #[test]
    fn scalars_and_containers_roundtrip() {
        let list = Value::List(Arc::new(Mutex::new(StarlarkList::new(vec![
            Value::Int(BigInt::from_i64(-7)),
            Value::Float(2.5),
            s("x"),
            Value::None,
            Value::Bool(true),
        ]))));
        list.freeze();
        let out = roundtrip(&list);
        assert_eq!(out, list);
        assert!(out.is_immutable());

        let dict = Value::Dict(Arc::new(Mutex::new({
            let mut d = StarlarkDict::new();
            d.insert(s("k"), Value::Tuple(vec![s("a"), s("b")]))
                .unwrap();
            d
        })));
        assert_eq!(roundtrip(&dict), dict);
        let big = Value::Int(BigInt::from_str_radix("123456789012345678901234567890", 10).unwrap());
        assert_eq!(roundtrip(&big), big);
        let range = Value::Range(RangeList {
            start: 0,
            stop: 10,
            step: 3,
            len: 4,
        });
        assert_eq!(roundtrip(&range), range);
    }

    #[test]
    fn provider_instances_structs_and_selects_roundtrip() {
        let provider = Value::ProviderInstance {
            provider_name: "//a:b.bzl%MyInfo".to_string(),
            fields: BTreeMap::from([("files".to_string(), Value::Tuple(vec![s("f")]))]),
        };
        assert_eq!(roundtrip(&provider), provider);
        let st = Value::Struct(Arc::new(StructValue::new(BTreeMap::from([(
            "a".to_string(),
            s("b"),
        )]))));
        assert_eq!(roundtrip(&st), st);
        let select = Value::SelectorList(SelectorList::from_select(
            vec![("//conditions:default".to_string(), s("v"))],
            "no match".to_string(),
        ));
        assert_eq!(roundtrip(&select), select);
    }

    #[test]
    fn shared_containers_stay_shared() {
        let shared = Value::List(Arc::new(Mutex::new(StarlarkList::new(vec![s("x")]))));
        let pair = Value::Tuple(vec![shared.clone(), shared]);
        let Value::Tuple(items) = roundtrip(&pair) else {
            panic!("expected tuple")
        };
        let (Value::List(a), Value::List(b)) = (&items[0], &items[1]) else {
            panic!("expected lists")
        };
        assert!(Arc::ptr_eq(a, b));
    }

    #[test]
    fn depsets_roundtrip_with_structure_and_stable_content_ids() {
        let leaf =
            Arc::new(Depset::new(DepsetOrder::Default, vec![s("a"), s("b")], vec![]).unwrap());
        let root = Arc::new(
            Depset::new(
                DepsetOrder::Default,
                vec![s("c")],
                vec![leaf.clone(), leaf.clone()],
            )
            .unwrap(),
        );
        let value = Value::Depset(root.clone());
        let Value::Depset(back) = roundtrip(&value) else {
            panic!("expected depset")
        };
        assert_eq!(back.to_list(), root.to_list());
        assert_eq!(back.order, root.order);
        // Restored ids come from content, not the process counter, and are reproducible.
        assert!(back.id & CONTENT_ID_BIT != 0);
        let Value::Depset(again) = roundtrip(&value) else {
            panic!("expected depset")
        };
        assert_eq!(back.id, again.id);
        // A restored depset nested inside a new one still flattens/deduplicates correctly.
        let combined = Depset::new(
            DepsetOrder::Default,
            vec![s("d")],
            vec![back.clone(), again.clone()],
        )
        .unwrap();
        assert_eq!(combined.to_list().len(), 4);
    }

    #[test]
    fn empty_depset_keeps_canonical_id() {
        let empty = Value::Depset(Arc::new(
            Depset::new(DepsetOrder::Postorder, vec![], vec![]).unwrap(),
        ));
        let Value::Depset(back) = roundtrip(&empty) else {
            panic!("expected depset")
        };
        assert!(back.is_empty());
        assert_eq!(back.id, 2);
    }

    #[test]
    fn process_local_values_have_no_codec() {
        let mut w = Writer::new();
        let err = Value::Host("ctx".into(), "7".into())
            .encode(&mut w)
            .unwrap_err();
        // Without an embedder-registered codec every host object is process-local.
        assert!(matches!(err, SerializationError::NoCodec(_)), "{err}");
    }

    #[test]
    fn cyclic_containers_fail_instead_of_overflowing() {
        // The depth guard allows `MAX_NESTING` frames; give the test thread room for them
        // regardless of the harness's default stack size.
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(|| {
                let list = Value::List(Arc::new(Mutex::new(StarlarkList::new(vec![]))));
                if let Value::List(l) = &list {
                    l.lock().unwrap().append(list.clone()).unwrap();
                }
                let mut w = Writer::new();
                let err = list.encode(&mut w);
                assert!(matches!(err, Err(SerializationError::NoCodec(_))));
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
