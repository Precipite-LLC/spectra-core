//! A value read or written by the runtime's own type for it. Both ways it is
//! one JSON form: a number that fits a `u128` its decimal in a string, a run
//! of `u8`s their hex, a struct an object by its field names, and an enum
//! `{"variant", "fields"}`. A struct of one unnamed field is that field.
//! Read, a variant with no fields is its name alone, an `Option` is its
//! content or null, and a primitive no item core reads holds is its bytes in
//! hex. Written are the types the calls core builds take; any other is
//! refused.
use super::*;
use parity_scale_codec::Encode;

/// The most elements a sequence or an array may hold. A run of `u8`s, which
/// is taken whole, may be as long as its input.
const MAX_ELEMENTS: u32 = 100_000;
/// The most levels a value's type may nest.
const MAX_DEPTH: usize = 64;

/// A number as [`Layout::value`] reads one.
pub(crate) fn number(value: &Value) -> Result<u128, ApiError> {
    value
        .as_str()
        .ok_or_else(unsupported)?
        .parse()
        .map_err(ApiError::decode)
}

/// [`number`] of a `u32`.
pub(crate) fn u32_number(value: &Value) -> Result<u32, ApiError> {
    u32::try_from(number(value)?).map_err(ApiError::decode)
}

/// A 32-byte account id as [`Layout::value`] reads one.
pub(crate) fn account_id(value: &Value) -> Result<[u8; 32], ApiError> {
    value
        .as_str()
        .and_then(|text| hex::decode(text).ok())
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(unsupported)
}

impl Layout {
    /// The value of type `id` that `bytes` are, whole.
    pub(super) fn decode_value(&self, id: u32, bytes: &[u8]) -> Result<Value, ApiError> {
        let mut input = bytes;
        let value = self.value(id, &mut input, 0)?;
        if !input.is_empty() {
            return Err(unsupported());
        }
        Ok(value)
    }

    /// The value of type `id` at the head of `input`, which is left after it.
    pub(super) fn value(
        &self,
        id: u32,
        input: &mut &[u8],
        depth: usize,
    ) -> Result<Value, ApiError> {
        if depth > MAX_DEPTH {
            return Err(unsupported());
        }
        Ok(match &self.ty(id)?.type_def {
            TypeDef::Composite(c) => {
                if c.fields.len() == 1 && c.fields[0].name.is_none() {
                    self.value(c.fields[0].ty.id, input, depth + 1)?
                } else {
                    let mut result = serde_json::Map::new();
                    for (i, f) in c.fields.iter().enumerate() {
                        result.insert(
                            f.name.clone().unwrap_or_else(|| i.to_string()),
                            self.value(f.ty.id, input, depth + 1)?,
                        );
                    }
                    Value::Object(result)
                }
            }
            TypeDef::Tuple(t) => Value::Array(
                t.fields
                    .iter()
                    .map(|f| self.value(f.id, input, depth + 1))
                    .collect::<Result<_, _>>()?,
            ),
            TypeDef::Variant(v) => {
                let index = take_byte(input)?;
                let variant = v
                    .variants
                    .iter()
                    .find(|v| v.index == index)
                    .ok_or_else(unsupported)?;
                let mut fields = variant
                    .fields
                    .iter()
                    .map(|f| self.value(f.ty.id, input, depth + 1))
                    .collect::<Result<Vec<_>, _>>()?;
                match (variant.name.as_str(), fields.len()) {
                    ("None", 0) => Value::Null,
                    ("Some", 1) => fields.remove(0),
                    (name, 0) => json!(name),
                    (name, _) => json!({"variant": name, "fields": fields}),
                }
            }
            TypeDef::Sequence(s) => {
                let count = Compact::<u32>::decode(input).map_err(ApiError::decode)?.0;
                self.elements(s.type_param.id, count, input, depth)?
            }
            TypeDef::Array(a) => self.elements(a.type_param.id, a.len, input, depth)?,
            TypeDef::Compact(_) => json!(
                Compact::<u128>::decode(input)
                    .map_err(ApiError::decode)?
                    .0
                    .to_string()
            ),
            TypeDef::Primitive(p) => {
                let size = match p {
                    TypeDefPrimitive::Bool => {
                        return Ok(json!(bool::decode(input).map_err(ApiError::decode)?));
                    }
                    TypeDefPrimitive::Str => {
                        return Ok(json!(String::decode(input).map_err(ApiError::decode)?));
                    }
                    TypeDefPrimitive::U8 | TypeDefPrimitive::I8 => 1,
                    TypeDefPrimitive::U16 | TypeDefPrimitive::I16 => 2,
                    TypeDefPrimitive::U32 | TypeDefPrimitive::I32 | TypeDefPrimitive::Char => 4,
                    TypeDefPrimitive::U64 | TypeDefPrimitive::I64 => 8,
                    TypeDefPrimitive::U128 | TypeDefPrimitive::I128 => 16,
                    TypeDefPrimitive::U256 | TypeDefPrimitive::I256 => 32,
                };
                let bytes = take(input, size)?;
                match p {
                    TypeDefPrimitive::U8
                    | TypeDefPrimitive::U16
                    | TypeDefPrimitive::U32
                    | TypeDefPrimitive::U64
                    | TypeDefPrimitive::U128 => {
                        let mut word = [0; 16];
                        word[..size].copy_from_slice(bytes);
                        json!(u128::from_le_bytes(word).to_string())
                    }
                    _ => json!(hex::encode(bytes)),
                }
            }
            TypeDef::BitSequence(b) => {
                let bits = Compact::<u32>::decode(input).map_err(ApiError::decode)?.0 as usize;
                let width = match self.ty(b.bit_store_type.id)?.type_def {
                    TypeDef::Primitive(TypeDefPrimitive::U8) => 1,
                    TypeDef::Primitive(TypeDefPrimitive::U16) => 2,
                    TypeDef::Primitive(TypeDefPrimitive::U32) => 4,
                    TypeDef::Primitive(TypeDefPrimitive::U64) => 8,
                    _ => return Err(unsupported()),
                };
                json!(hex::encode(take(input, bits.div_ceil(width * 8) * width)?))
            }
        })
    }

    /// `count` values of type `id`, end to end.
    fn elements(
        &self,
        id: u32,
        count: u32,
        input: &mut &[u8],
        depth: usize,
    ) -> Result<Value, ApiError> {
        if self.primitive(id, TypeDefPrimitive::U8) {
            return Ok(json!(hex::encode(take(input, count as usize)?)));
        }
        if count > MAX_ELEMENTS {
            return Err(unsupported());
        }
        Ok(Value::Array(
            (0..count)
                .map(|_| self.value(id, input, depth + 1))
                .collect::<Result<_, _>>()?,
        ))
    }

    /// Append `value`, in the form [`Self::value`] reads, as type `id` lays
    /// it out.
    pub(super) fn encode_value(
        &self,
        id: u32,
        value: &Value,
        out: &mut Vec<u8>,
        depth: usize,
    ) -> Result<(), ApiError> {
        if depth > MAX_DEPTH {
            return Err(unsupported());
        }
        match &self.ty(id)?.type_def {
            TypeDef::Composite(c) if c.fields.len() == 1 && c.fields[0].name.is_none() => {
                self.encode_value(c.fields[0].ty.id, value, out, depth + 1)?
            }
            TypeDef::Compact(c) if self.primitive(c.type_param.id, TypeDefPrimitive::U128) => {
                out.extend(Compact(number(value)?).encode())
            }
            TypeDef::Compact(c) if self.primitive(c.type_param.id, TypeDefPrimitive::U32) => {
                out.extend(Compact(u32_number(value)?).encode())
            }
            TypeDef::Primitive(TypeDefPrimitive::U128) => out.extend(number(value)?.to_le_bytes()),
            TypeDef::Primitive(TypeDefPrimitive::U32) => {
                out.extend(u32_number(value)?.to_le_bytes())
            }
            TypeDef::Array(a)
                if a.len == 32 && self.primitive(a.type_param.id, TypeDefPrimitive::U8) =>
            {
                out.extend(account_id(value)?)
            }
            TypeDef::Variant(v) => {
                let name = value["variant"].as_str().ok_or_else(unsupported)?;
                let fields = value["fields"].as_array().ok_or_else(unsupported)?;
                let variant = v
                    .variants
                    .iter()
                    .find(|v| v.name == name && v.fields.len() == fields.len())
                    .ok_or_else(unsupported)?;
                out.push(variant.index);
                for (field, value) in variant.fields.iter().zip(fields) {
                    self.encode_value(field.ty.id, value, out, depth + 1)?;
                }
            }
            _ => return Err(unsupported()),
        }
        Ok(())
    }
}

/// The next `size` bytes of `input`, which is left after them.
fn take<'a>(input: &mut &'a [u8], size: usize) -> Result<&'a [u8], ApiError> {
    let (taken, rest) = input
        .split_at_checked(size)
        .or_decode("Truncated SCALE value")?;
    *input = rest;
    Ok(taken)
}

pub(super) fn take_byte(input: &mut &[u8]) -> Result<u8, ApiError> {
    Ok(take(input, 1)?[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> Metadata {
        Metadata::decode(crate::api::substrate_json_rpc::tests::fixture(
            Chain::Polkadot,
        ))
        .unwrap()
    }

    /// A layout of `types` alone, each its own id.
    fn of(types: Vec<TypeDef<PortableForm>>) -> Layout {
        Layout {
            types: PortableRegistry {
                types: (0..)
                    .zip(types)
                    .map(|(id, type_def)| scale_info::PortableType {
                        id,
                        ty: scale_info::Type {
                            path: Default::default(),
                            type_params: Vec::new(),
                            type_def,
                            docs: Vec::new(),
                        },
                    })
                    .collect(),
            },
            pallets: Vec::new(),
        }
    }

    /// Each argument of the pool calls that carry an account, an amount in
    /// either width and an enum is read back as it was written.
    #[test]
    fn what_is_written_by_a_type_is_read_back_by_it() {
        let metadata = metadata();
        let pools = metadata.pallet("NominationPools").unwrap();
        let calls = metadata
            .variants(pools.calls.as_ref().unwrap().ty.id)
            .unwrap();
        let member = json!({"variant": "Id", "fields": ["07".repeat(32)]});
        for (name, arguments) in [
            ("join", vec![json!("10000000000"), json!("7")]),
            (
                "bond_extra",
                vec![json!({"variant": "FreeBalance", "fields": [u128::MAX.to_string()]})],
            ),
            ("unbond", vec![member.clone(), json!("50000000000")]),
            ("withdraw_unbonded", vec![member, json!("0")]),
        ] {
            let call = calls.iter().find(|v| v.name == name).unwrap();
            assert_eq!(call.fields.len(), arguments.len(), "{name}");
            for (field, argument) in call.fields.iter().zip(arguments) {
                let mut bytes = Vec::new();
                metadata
                    .encode_value(field.ty.id, &argument, &mut bytes, 0)
                    .unwrap();
                assert_eq!(
                    metadata.decode_value(field.ty.id, &bytes).unwrap(),
                    argument,
                    "{name}"
                );
            }
        }
    }

    /// Every type an event may carry is stepped over whole, whether or not
    /// core reads it, and a value cut short is refused.
    #[test]
    fn every_type_is_read_whole() {
        let primitive = TypeDef::Primitive;
        let layout = of(vec![
            primitive(TypeDefPrimitive::I32),
            primitive(TypeDefPrimitive::Char),
            primitive(TypeDefPrimitive::I128),
            primitive(TypeDefPrimitive::U256),
            primitive(TypeDefPrimitive::Str),
            primitive(TypeDefPrimitive::Bool),
            primitive(TypeDefPrimitive::U16),
            TypeDef::BitSequence(scale_info::TypeDefBitSequence {
                bit_store_type: 6.into(),
                bit_order_type: 5.into(),
            }),
        ]);
        for (id, bytes, expected) in [
            (0, (-2i32).encode(), json!("feffffff")),
            (1, u32::from('é').encode(), json!("e9000000")),
            (2, (-1i128).encode(), json!("ff".repeat(16))),
            (3, vec![1; 32], json!("01".repeat(32))),
            (4, "é".encode(), json!("é")),
            (5, true.encode(), json!(true)),
            (6, 258u16.encode(), json!("258")),
            // Seventeen bits take two `u16`s.
            (7, vec![17 << 2, 1, 2, 3, 4], json!("01020304")),
        ] {
            assert_eq!(layout.decode_value(id, &bytes).unwrap(), expected, "{id}");
            assert!(
                layout.decode_value(id, &bytes[..bytes.len() - 1]).is_err(),
                "{id}"
            );
        }
        assert!(layout.decode_value(5, &[2]).is_err());
    }

    /// A run of bytes is as long as its input, and is refused where it says
    /// it is longer; any other sequence ends at `MAX_ELEMENTS`.
    #[test]
    fn a_sequence_is_bounded() {
        let layout = of(vec![
            TypeDef::Primitive(TypeDefPrimitive::U8),
            TypeDef::Sequence(scale_info::TypeDefSequence::new(0.into())),
            TypeDef::Primitive(TypeDefPrimitive::Bool),
            TypeDef::Sequence(scale_info::TypeDefSequence::new(2.into())),
        ]);
        let most = MAX_ELEMENTS as usize;
        let mut run = vec![1u8; most + 1].encode();
        assert_eq!(
            layout.decode_value(1, &run).unwrap(),
            json!("01".repeat(most + 1))
        );
        run.pop();
        assert!(layout.decode_value(1, &run).is_err());
        assert!(layout.decode_value(3, &vec![true; most].encode()).is_ok());
        assert!(
            layout
                .decode_value(3, &vec![true; most + 1].encode())
                .is_err()
        );
    }
}
