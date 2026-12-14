use super::{Frame, Payload};
use prost::Message;
use serde_json::{Number, Value};
use std::collections::HashMap;

#[derive(Clone, PartialEq, Message)]
pub(super) struct OwnerValue {
    #[prost(oneof = "Kind", tags = "1, 2, 3, 4, 5, 6, 7, 8")]
    kind: Option<Kind>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum Kind {
    #[prost(enumeration = "prost_types::NullValue", tag = "1")]
    Null(i32),
    #[prost(bool, tag = "2")]
    Boolean(bool),
    #[prost(sint64, tag = "3")]
    Integer(i64),
    #[prost(uint64, tag = "4")]
    Unsigned(u64),
    #[prost(double, tag = "5")]
    Real(f64),
    #[prost(string, tag = "6")]
    Text(String),
    #[prost(message, tag = "7")]
    Array(Array),
    #[prost(message, tag = "8")]
    Object(Object),
}

#[derive(Clone, PartialEq, Message)]
struct Array {
    #[prost(message, repeated, tag = "1")]
    values: Vec<OwnerValue>,
}

#[derive(Clone, PartialEq, Message)]
struct Object {
    #[prost(map = "string, message", tag = "1")]
    fields: HashMap<String, OwnerValue>,
}

pub(crate) enum Body {
    Request(Value),
    Reply(Value),
    Stream(Vec<u8>),
}

pub(crate) fn encode(id: &str, body: Body) -> Vec<u8> {
    let payload = match body {
        Body::Request(value) => Payload::OwnerRequest(OwnerValue::from(value)),
        Body::Reply(value) => Payload::OwnerReply(OwnerValue::from(value)),
        Body::Stream(bytes) => Payload::OwnerStream(bytes),
    };
    Frame {
        version: 1,
        request_id: id.into(),
        payload: Some(payload),
    }
    .encode_to_vec()
}

pub(crate) fn decode(bytes: &[u8]) -> Option<(String, Body)> {
    let frame = Frame::decode(bytes).ok()?;
    if frame.version != 1 || frame.request_id.is_empty() || frame.request_id.len() > 128 {
        return None;
    }
    let body = match frame.payload? {
        Payload::OwnerRequest(value) => Body::Request(value.into_json()?),
        Payload::OwnerReply(value) => Body::Reply(value.into_json()?),
        Payload::OwnerStream(bytes) => Body::Stream(bytes),
        _ => return None,
    };
    Some((frame.request_id, body))
}

impl From<Value> for OwnerValue {
    fn from(value: Value) -> Self {
        let kind = match value {
            Value::Null => Kind::Null(0),
            Value::Bool(value) => Kind::Boolean(value),
            Value::Number(value) => value
                .as_u64()
                .map(Kind::Unsigned)
                .or_else(|| value.as_i64().map(Kind::Integer))
                .unwrap_or_else(|| Kind::Real(value.as_f64().expect("finite number"))),
            Value::String(value) => Kind::Text(value),
            Value::Array(values) => Kind::Array(Array {
                values: values.into_iter().map(Self::from).collect(),
            }),
            Value::Object(fields) => Kind::Object(Object {
                fields: fields
                    .into_iter()
                    .map(|(key, value)| (key, Self::from(value)))
                    .collect(),
            }),
        };
        Self { kind: Some(kind) }
    }
}

impl OwnerValue {
    fn into_json(self) -> Option<Value> {
        Some(match self.kind? {
            Kind::Null(0) => Value::Null,
            Kind::Null(_) => return None,
            Kind::Boolean(value) => Value::Bool(value),
            Kind::Integer(value) => Value::Number(value.into()),
            Kind::Unsigned(value) => Value::Number(value.into()),
            Kind::Real(value) => Value::Number(Number::from_f64(value)?),
            Kind::Text(value) => Value::String(value),
            Kind::Array(array) => Value::Array(
                array
                    .values
                    .into_iter()
                    .map(Self::into_json)
                    .collect::<Option<_>>()?,
            ),
            Kind::Object(object) => Value::Object(
                object
                    .fields
                    .into_iter()
                    .map(|(key, value)| Some((key, value.into_json()?)))
                    .collect::<Option<_>>()?,
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_owner_data_without_float_rounding() {
        let data =
            serde_json::json!({"values": [u64::MAX, i64::MIN, 1.25, true, null, "line\nbreak"]});
        let wire = encode("test", Body::Request(data.clone()));
        let (id, Body::Request(decoded)) = decode(&wire).unwrap() else {
            panic!("expected request");
        };
        assert_eq!(id, "test");
        assert_eq!(decoded, data);
    }
}
