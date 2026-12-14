use crate::client_protocol::{Request, Sequence, ServerFrame, Version};
use prost::Message;
use prost_types::{ListValue, Struct, Value, value::Kind};
use serde::Serialize;
use serde_json::{Map, Number, Value as Json};

pub const SUBPROTOCOL: &str = "kraken.protobuf.v1";

// The binary envelope in proto/kraken/sync/v1/frame.proto. Commands and event
// bodies are validated by the same application types as JSON clients.
#[derive(Clone, PartialEq, Message)]
struct Frame {
    #[prost(uint32, tag = "1")]
    version: u32,
    #[prost(string, tag = "2")]
    request_id: String,
    #[prost(oneof = "Payload", tags = "3, 4, 5, 6, 7, 8, 9")]
    payload: Option<Payload>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum Payload {
    #[prost(message, tag = "3")]
    Command(Struct),
    #[prost(message, tag = "4")]
    Result(Struct),
    #[prost(message, tag = "5")]
    Error(ProtocolError),
    #[prost(message, tag = "6")]
    Event(Struct),
    #[prost(message, tag = "7")]
    OwnerRequest(owner::OwnerValue),
    #[prost(message, tag = "8")]
    OwnerReply(owner::OwnerValue),
    #[prost(bytes, tag = "9")]
    OwnerStream(Vec<u8>),
}

#[derive(Clone, PartialEq, Message)]
struct ProtocolError {
    #[prost(string, tag = "1")]
    code: String,
    #[prost(string, tag = "2")]
    message: String,
}

pub fn decode_request(bytes: &[u8]) -> Option<(String, Json)> {
    let frame = Frame::decode(bytes).ok()?;
    let Some(Payload::Command(command)) = frame.payload.filter(|_| frame.version == 1) else {
        return None;
    };
    Some((frame.request_id, Json::Object(struct_to_json(command)?)))
}

pub fn encode_request(request: &Request) -> Vec<u8> {
    Frame {
        version: request.version.into(),
        request_id: request.request_id.clone(),
        payload: Some(Payload::Command(wire_struct(&request.command))),
    }
    .encode_to_vec()
}

pub fn decode_server_frame(bytes: &[u8]) -> Option<ServerFrame> {
    let frame = Frame::decode(bytes).ok()?;
    let version = Version::try_from(frame.version).ok()?;
    let request_id = frame.request_id;
    match frame.payload? {
        Payload::Result(result) if !request_id.is_empty() => Some(ServerFrame::Reply {
            version,
            request_id,
            result: serde_json::from_value(Json::Object(struct_to_json(result)?)).ok()?,
        }),
        Payload::Error(error) if !request_id.is_empty() => Some(ServerFrame::Error {
            version,
            request_id,
            code: serde_json::from_value(Json::String(error.code)).ok()?,
            message: error.message,
        }),
        Payload::Event(event) if request_id.is_empty() => Some(ServerFrame::Event {
            version,
            event: serde_json::from_value(Json::Object(struct_to_json(event)?)).ok()?,
        }),
        _ => None,
    }
}

pub fn encode_server_frame(frame: &ServerFrame) -> Vec<u8> {
    let (request_id, payload) = match frame {
        ServerFrame::Reply {
            request_id, result, ..
        } => (request_id.clone(), Payload::Result(wire_struct(result))),
        ServerFrame::Event { event, .. } => (String::new(), Payload::Event(wire_struct(event))),
        ServerFrame::Error {
            request_id,
            code,
            message,
            ..
        } => {
            let code = serde_json::to_value(code).expect("serialize error code");
            (
                request_id.clone(),
                Payload::Error(ProtocolError {
                    code: code.as_str().expect("string error code").into(),
                    message: message.clone(),
                }),
            )
        }
    };
    Frame {
        version: 1,
        request_id,
        payload: Some(payload),
    }
    .encode_to_vec()
}

fn wire_struct(payload: &impl Serialize) -> Struct {
    let value = serde_json::to_value(payload).expect("serialize protocol body");
    let Json::Object(fields) = value else {
        unreachable!("protocol bodies are objects");
    };
    struct_from_json(fields)
}

fn struct_from_json(fields: Map<String, Json>) -> Struct {
    Struct {
        fields: fields
            .into_iter()
            .map(|(key, value)| (key, value_from_json(value)))
            .collect(),
    }
}

fn struct_to_json(value: Struct) -> Option<Map<String, Json>> {
    value
        .fields
        .into_iter()
        .map(|(key, value)| Some((key, value_to_json(value)?)))
        .collect()
}

fn value_from_json(value: Json) -> Value {
    let kind = match value {
        Json::Null => Kind::NullValue(0),
        Json::Bool(value) => Kind::BoolValue(value),
        Json::Number(value) => Kind::NumberValue(value.as_f64().expect("finite protocol number")),
        Json::String(value) => Kind::StringValue(value),
        Json::Array(values) => Kind::ListValue(ListValue {
            values: values.into_iter().map(value_from_json).collect(),
        }),
        Json::Object(fields) => Kind::StructValue(struct_from_json(fields)),
    };
    Value { kind: Some(kind) }
}

fn value_to_json(value: Value) -> Option<Json> {
    let value = match value.kind? {
        Kind::NullValue(0) => Json::Null,
        Kind::NullValue(_) => return None,
        Kind::BoolValue(value) => Json::Bool(value),
        Kind::NumberValue(value) => {
            if !value.is_finite() || value.abs() > Sequence::MAX as f64 {
                return None;
            }
            let value = if value.fract() == 0.0 {
                Number::from(value as i64)
            } else {
                Number::from_f64(value)?
            };
            Json::Number(value)
        }
        Kind::StringValue(value) => Json::String(value),
        Kind::StructValue(value) => Json::Object(struct_to_json(value)?),
        Kind::ListValue(value) => Json::Array(
            value
                .values
                .into_iter()
                .map(value_to_json)
                .collect::<Option<_>>()?,
        ),
    };
    Some(value)
}

#[path = "sync_proto_owner.rs"]
pub(crate) mod owner;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client_protocol::{Command, ErrorCode, Reply};

    #[test]
    fn installation_messages_use_the_browser_and_gateway_wire_codec() {
        let request = Request {
            version: Version::V1,
            request_id: "installation".into(),
            command: Command::DescribeInstallation,
        };
        let bytes = encode_request(&request);
        let (request_id, command) = decode_request(&bytes).unwrap();
        assert_eq!(request_id, request.request_id);
        assert_eq!(
            serde_json::from_value::<Command>(command).unwrap(),
            request.command
        );
        assert!(decode_server_frame(&bytes).is_none());

        for frame in [
            ServerFrame::Reply {
                version: Version::V1,
                request_id: request_id.clone(),
                result: Reply::Installation {
                    installation_id: "a3648721-df92-4eb8-bcdb-31f2dcc99e7b".into(),
                    name: "Workstation".into(),
                    online: false,
                },
            },
            ServerFrame::Error {
                version: Version::V1,
                request_id,
                code: ErrorCode::Unavailable,
                message: "No configured installation".into(),
            },
        ] {
            let bytes = encode_server_frame(&frame);
            assert_eq!(decode_server_frame(&bytes), Some(frame));
            assert!(decode_request(&bytes).is_none());
        }
    }
}
