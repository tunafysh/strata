use std::io::Cursor;

use anyhow::{Context, Result, bail};
use rmpv::Value as MessagePackValue;
use serde_json::{Map, Number, Value, json};

use crate::protocol::generated::DynamicValue;

const MSGPACK_EXTENSION_KEY: &str = "$terraform_msgpack_extension";
const MSGPACK_BINARY_KEY: &str = "$terraform_msgpack_binary";

/// Decodes a Terraform `DynamicValue` (JSON or MessagePack) into `serde_json::Value`.
///
/// MessagePack binary and extension values are preserved using `$terraform_msgpack_*` markers
/// so they survive round-tripping through JSON state.
pub fn decode_dynamic(value: &DynamicValue) -> Result<Value> {
    match (value.json.is_empty(), value.msgpack.is_empty()) {
        (false, true) => serde_json::from_slice(&value.json)
            .context("Terraform dynamic value contains invalid JSON"),
        (true, false) => {
            let mut cursor = Cursor::new(value.msgpack.as_slice());
            let decoded = rmpv::decode::read_value(&mut cursor)
                .context("Terraform dynamic value contains invalid MessagePack")?;
            if cursor.position() != value.msgpack.len() as u64 {
                bail!("Terraform dynamic value contains trailing MessagePack bytes");
            }
            messagepack_to_json(decoded)
        }
        (true, true) => bail!("Terraform dynamic value has neither JSON nor MessagePack data"),
        (false, false) => {
            bail!("Terraform dynamic value ambiguously contains JSON and MessagePack")
        }
    }
}

/// Encodes a `serde_json::Value` into a Terraform `DynamicValue`, switching to MessagePack
/// when `$terraform_msgpack_extension` or `$terraform_msgpack_binary` markers are present.
pub fn encode_dynamic(value: &Value) -> Result<DynamicValue> {
    if requires_messagepack_encoding(value) {
        let value = json_to_messagepack(value)?;
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, &value)
            .context("failed to encode Terraform dynamic value as MessagePack")?;
        Ok(DynamicValue {
            msgpack: bytes,
            json: Vec::new(),
        })
    } else {
        Ok(DynamicValue {
            json: serde_json::to_vec(value)
                .context("failed to encode Terraform dynamic value as JSON")?,
            msgpack: Vec::new(),
        })
    }
}

/// Encodes a Terraform DynamicValue using its MessagePack wire representation.
pub(crate) fn encode_dynamic_msgpack(value: &Value) -> Result<DynamicValue> {
    let value = json_to_messagepack(value)?;
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, &value)
        .context("failed to encode Terraform dynamic value as MessagePack")?;
    Ok(DynamicValue {
        msgpack: bytes,
        json: Vec::new(),
    })
}

fn messagepack_to_json(value: MessagePackValue) -> Result<Value> {
    match value {
        MessagePackValue::Nil => Ok(Value::Null),
        MessagePackValue::Boolean(value) => Ok(Value::Bool(value)),
        MessagePackValue::Integer(value) => {
            if let Some(value) = value.as_i64() {
                Ok(Value::Number(Number::from(value)))
            } else if let Some(value) = value.as_u64() {
                Ok(Value::Number(Number::from(value)))
            } else {
                bail!("Terraform dynamic value contains an out-of-range integer")
            }
        }
        MessagePackValue::F32(value) => Number::from_f64(value as f64)
            .map(Value::Number)
            .context("Terraform dynamic value contains a non-finite float"),
        MessagePackValue::F64(value) => Number::from_f64(value)
            .map(Value::Number)
            .context("Terraform dynamic value contains a non-finite float"),
        MessagePackValue::String(value) => {
            Ok(Value::String(value.into_str().context(
                "Terraform dynamic value contains an invalid UTF-8 string",
            )?))
        }
        MessagePackValue::Binary(bytes) => Ok(json!({
            MSGPACK_BINARY_KEY: hex_encode(&bytes),
        })),
        MessagePackValue::Array(values) => values
            .into_iter()
            .map(messagepack_to_json)
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        MessagePackValue::Map(values) => {
            let mut object = Map::new();
            for (key, value) in values {
                let key = key
                    .as_str()
                    .context("Terraform dynamic object has a non-string key")?;
                object.insert(key.to_owned(), messagepack_to_json(value)?);
            }
            Ok(Value::Object(object))
        }
        MessagePackValue::Ext(kind, bytes) => Ok(json!({
            MSGPACK_EXTENSION_KEY: {
                "kind": kind,
                "data": hex_encode(&bytes),
            }
        })),
    }
}

fn json_to_messagepack(value: &Value) -> Result<MessagePackValue> {
    match value {
        Value::Null => Ok(MessagePackValue::Nil),
        Value::Bool(value) => Ok(MessagePackValue::Boolean(*value)),
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                Ok(MessagePackValue::from(value))
            } else if let Some(value) = value.as_u64() {
                Ok(MessagePackValue::from(value))
            } else {
                Ok(MessagePackValue::from(
                    value
                        .as_f64()
                        .context("invalid floating-point Terraform value")?,
                ))
            }
        }
        Value::String(value) => Ok(MessagePackValue::from(value.clone())),
        Value::Array(values) => values
            .iter()
            .map(json_to_messagepack)
            .collect::<Result<Vec<_>>>()
            .map(MessagePackValue::Array),
        Value::Object(object) => {
            if let Some(extension) = object.get(MSGPACK_EXTENSION_KEY) {
                let kind = extension
                    .get("kind")
                    .and_then(Value::as_i64)
                    .and_then(|kind| i8::try_from(kind).ok())
                    .context("invalid Terraform MessagePack extension kind")?;
                let bytes = extension
                    .get("data")
                    .and_then(Value::as_str)
                    .context("invalid Terraform MessagePack extension data")?;
                return Ok(MessagePackValue::Ext(kind, hex_decode(bytes)?));
            }
            if let Some(binary) = object.get(MSGPACK_BINARY_KEY) {
                let bytes = binary
                    .as_str()
                    .context("invalid Terraform MessagePack binary value")?;
                return Ok(MessagePackValue::Binary(hex_decode(bytes)?));
            }
            let values = object
                .iter()
                .map(|(key, value)| {
                    Ok((
                        MessagePackValue::from(key.clone()),
                        json_to_messagepack(value)?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(MessagePackValue::Map(values))
        }
    }
}

fn requires_messagepack_encoding(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object.contains_key(MSGPACK_EXTENSION_KEY)
                || object.contains_key(MSGPACK_BINARY_KEY)
                || object.values().any(requires_messagepack_encoding)
        }
        Value::Array(values) => values.iter().any(requires_messagepack_encoding),
        _ => false,
    }
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

pub(crate) fn hex_decode(encoded: &str) -> Result<Vec<u8>> {
    if !encoded.len().is_multiple_of(2) {
        bail!("invalid hexadecimal Terraform MessagePack data");
    }
    encoded
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = hex_nibble(pair[0])?;
            let low = hex_nibble(pair[1])?;
            Ok((high << 4) | low)
        })
        .collect()
}

fn hex_nibble(value: u8) -> Result<u8> {
    match value {
        b'0'..=b'9' => Ok(value - b'0'),
        b'a'..=b'f' => Ok(value - b'a' + 10),
        b'A'..=b'F' => Ok(value - b'A' + 10),
        _ => bail!("invalid hexadecimal Terraform MessagePack data"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_json_null_numbers_and_nested_values() {
        let value = json!({
            "null": null,
            "number": 12.5,
            "nested": [true, {"value": "ok"}],
        });

        assert_eq!(
            decode_dynamic(&encode_dynamic(&value).unwrap()).unwrap(),
            value
        );
    }

    #[test]
    fn preserves_unknown_extension_values_across_json_state_boundary() {
        let messagepack = MessagePackValue::Map(vec![(
            MessagePackValue::from("unknown"),
            MessagePackValue::Ext(7, vec![1, 2, 255]),
        )]);
        let mut bytes = Vec::new();
        rmpv::encode::write_value(&mut bytes, &messagepack).unwrap();
        let decoded = decode_dynamic(&DynamicValue {
            msgpack: bytes,
            json: Vec::new(),
        })
        .unwrap();

        assert_eq!(
            decode_dynamic(&encode_dynamic(&decoded).unwrap()).unwrap(),
            decoded
        );
    }

    #[test]
    fn rejects_ambiguous_or_empty_dynamic_values() {
        assert!(decode_dynamic(&DynamicValue::default()).is_err());
        assert!(
            decode_dynamic(&DynamicValue {
                json: b"null".to_vec(),
                msgpack: vec![0xc0],
            })
            .is_err()
        );
    }
}
