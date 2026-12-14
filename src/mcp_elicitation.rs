use jiff::civil::{Date, DateTime};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fmt;
use url::Url;

const MAX_FIELDS: usize = 16;
const MAX_OPTIONS: usize = 24;
const MAX_TEXT_BYTES: usize = 4096;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Elicitation {
    pub server: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_approval: Option<ToolApproval>,
    #[serde(flatten)]
    pub mode: Mode,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
pub struct ToolApproval {
    pub tool: String,
    pub connector: Option<String>,
    pub arguments: Option<String>,
    pub can_allow_for_session: bool,
}

impl fmt::Debug for ToolApproval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolApproval")
            .field("tool", &self.tool)
            .field("can_allow_for_session", &self.can_allow_for_session)
            .finish_non_exhaustive()
    }
}

impl ToolApproval {
    fn parse(meta: &Value) -> Option<Self> {
        if meta["codex_approval_kind"] != "mcp_tool_call" {
            return None;
        }
        let tool = plain(&meta["tool_name"], 256)?;
        if tool.trim().is_empty() || tool.chars().any(char::is_control) {
            return None;
        }
        let arguments = meta
            .get("tool_params")
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::to_string_pretty(value).ok())
            .map(|mut arguments| {
                const LIMIT: usize = 16_384;
                if arguments.len() > LIMIT {
                    arguments.truncate(arguments.floor_char_boundary(LIMIT));
                    arguments.push_str("\n… (remaining arguments omitted)");
                }
                arguments
            });
        let persist = &meta["persist"];
        Some(Self {
            tool,
            connector: plain(&meta["connector_name"], 160)
                .filter(|name| !name.trim().is_empty() && !name.chars().any(char::is_control)),
            arguments,
            can_allow_for_session: persist == "session"
                || persist
                    .as_array()
                    .is_some_and(|choices| choices.iter().any(|choice| choice == "session")),
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Mode {
    Form { fields: Vec<Field> },
    Url { url: String, host: String },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Field {
    pub name: String,
    pub title: String,
    pub description: String,
    pub required: bool,
    pub default: Option<Value>,
    #[serde(flatten)]
    pub kind: FieldKind,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FieldKind {
    Text {
        format: Option<String>,
        min: Option<usize>,
        max: Option<usize>,
    },
    Number {
        integer: bool,
        min: Option<Value>,
        max: Option<Value>,
    },
    Boolean,
    Choice {
        options: Vec<Choice>,
    },
    MultiChoice {
        options: Vec<Choice>,
        min: Option<usize>,
        max: Option<usize>,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Choice {
    pub value: String,
    pub title: String,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Accept { content: Option<Map<String, Value>> },
    AllowForSession,
    Decline,
    Cancel,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accept { .. } => f.write_str("Accept { content: [redacted] }"),
            Self::AllowForSession => f.write_str("AllowForSession"),
            Self::Decline => f.write_str("Decline"),
            Self::Cancel => f.write_str("Cancel"),
        }
    }
}

impl Response {
    pub(crate) fn wire(self) -> Value {
        match self {
            Self::Accept { content } => json!({"action":"accept","content":content}),
            Self::AllowForSession => {
                json!({"action":"accept","content":null,"_meta":{"persist":"session"}})
            }
            Self::Decline => json!({"action":"decline","content":null}),
            Self::Cancel => json!({"action":"cancel","content":null}),
        }
    }
}

impl Elicitation {
    pub(crate) fn parse(params: &Value) -> Option<Self> {
        let server = plain(&params["serverName"], 150)?;
        let message = plain(&params["message"], 3000)?;
        if server.trim().is_empty()
            || server.chars().any(char::is_control)
            || message.trim().is_empty()
        {
            return None;
        }
        let mode = match params.get("mode").map(Value::as_str) {
            None | Some(Some("form")) => Mode::Form {
                fields: form_fields(&params["requestedSchema"])?,
            },
            Some(Some("url")) => {
                let url = params["url"].as_str()?;
                let parsed = web_destination(url)?;
                if plain(&params["elicitationId"], 512)?.trim().is_empty() {
                    return None;
                }
                Mode::Url {
                    host: parsed.host_str()?.into(),
                    url: parsed.into(),
                }
            }
            _ => return None,
        };
        let tool_approval = match &mode {
            Mode::Form { fields } if fields.is_empty() => ToolApproval::parse(&params["_meta"]),
            _ => None,
        };
        Some(Self {
            server,
            message,
            tool_approval,
            mode,
        })
    }

    pub fn accepts(&self, response: &Response) -> bool {
        let content = match response {
            Response::Accept { content } => content,
            Response::AllowForSession => {
                return self
                    .tool_approval
                    .as_ref()
                    .is_some_and(|approval| approval.can_allow_for_session);
            }
            Response::Decline | Response::Cancel => return true,
        };
        match (&self.mode, content) {
            (Mode::Url { .. }, None) => true,
            (Mode::Form { fields }, None) => fields.is_empty() && self.tool_approval.is_some(),
            (Mode::Form { fields }, Some(content)) => {
                content.len() <= fields.len()
                    && content
                        .keys()
                        .all(|name| fields.iter().any(|field| field.name == *name))
                    && fields.iter().all(|field| match content.get(&field.name) {
                        Some(value) => field.kind.accepts(value),
                        None => !field.required,
                    })
            }
            _ => false,
        }
    }
}

/// Return the browser's canonical destination without fetching it.
pub fn web_destination(raw: &str) -> Option<Url> {
    if raw.len() > 2048
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    let host = parsed.host_str()?;
    let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    (scheme == "https" || scheme == "http" && local).then_some(parsed)
}

fn plain(value: &Value, limit: usize) -> Option<String> {
    let value = value.as_str()?;
    (value.len() <= limit
        && !value
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t'))
    .then(|| value.into())
}

fn form_fields(schema: &Value) -> Option<Vec<Field>> {
    let object = schema.as_object()?;
    if schema["type"] != "object"
        || object
            .keys()
            .any(|key| !matches!(key.as_str(), "type" | "properties" | "required" | "$schema"))
    {
        return None;
    }
    let properties = schema["properties"].as_object()?;
    let mut required = HashSet::new();
    if !schema["required"].is_null() {
        for entry in schema["required"].as_array()? {
            if !required.insert(entry.as_str()?) {
                return None;
            }
        }
    }
    if properties.len() > MAX_FIELDS || required.iter().any(|name| !properties.contains_key(*name))
    {
        return None;
    }
    properties
        .iter()
        .map(|(name, schema)| field(name, schema, required.contains(name.as_str())))
        .collect()
}

fn field(name: &str, schema: &Value, required: bool) -> Option<Field> {
    if name.is_empty() || name.len() > 150 || name.chars().any(char::is_control) {
        return None;
    }
    let kind = match schema["type"].as_str()? {
        "string" if schema.get("enum").is_some() || schema.get("oneOf").is_some() => {
            FieldKind::Choice {
                options: options(schema, "oneOf")?,
            }
        }
        "string" => {
            let format = schema["format"].as_str();
            if !schema["format"].is_null()
                && !matches!(format, Some("email" | "uri" | "date" | "date-time"))
            {
                return None;
            }
            let (min, max) = lengths(schema, "minLength", "maxLength")?;
            FieldKind::Text {
                format: format.map(str::to_owned),
                min,
                max,
            }
        }
        "number" | "integer" => {
            let min = schema
                .get("minimum")
                .filter(|value| !value.is_null())
                .cloned();
            let max = schema
                .get("maximum")
                .filter(|value| !value.is_null())
                .cloned();
            if min.iter().chain(&max).any(|value| value.as_f64().is_none())
                || min
                    .as_ref()
                    .and_then(Value::as_f64)
                    .zip(max.as_ref().and_then(Value::as_f64))
                    .is_some_and(|(min, max)| min > max)
            {
                return None;
            }
            FieldKind::Number {
                integer: schema["type"] == "integer",
                min,
                max,
            }
        }
        "boolean" => FieldKind::Boolean,
        "array" => {
            let (min, max) = lengths(schema, "minItems", "maxItems")?;
            let items = &schema["items"];
            if items
                .as_object()?
                .keys()
                .any(|key| !matches!(key.as_str(), "type" | "enum" | "anyOf"))
                || !items["type"].is_null() && items["type"] != "string"
            {
                return None;
            }
            FieldKind::MultiChoice {
                options: options(items, "anyOf")?,
                min,
                max,
            }
        }
        _ => return None,
    };
    let constraints: &[&str] = match kind {
        FieldKind::Text { .. } => &["format", "minLength", "maxLength"],
        FieldKind::Number { .. } => &["minimum", "maximum"],
        FieldKind::Boolean => &[],
        FieldKind::Choice { .. } => &["enum", "enumNames", "oneOf"],
        FieldKind::MultiChoice { .. } => &["items", "minItems", "maxItems"],
    };
    if schema.as_object()?.keys().any(|key| {
        !matches!(key.as_str(), "type" | "title" | "description" | "default")
            && !constraints.contains(&key.as_str())
    }) {
        return None;
    }
    Some(Field {
        name: name.into(),
        title: if schema["title"].is_null() {
            name.into()
        } else {
            plain(&schema["title"], 160)?
        },
        description: if schema["description"].is_null() {
            String::new()
        } else {
            plain(&schema["description"], 1000)?
        },
        required,
        default: schema
            .get("default")
            .filter(|value| kind.accepts(value))
            .cloned(),
        kind,
    })
}

fn lengths(schema: &Value, minimum: &str, maximum: &str) -> Option<(Option<usize>, Option<usize>)> {
    let bound = |key| {
        let value = &schema[key];
        if value.is_null() {
            Some(None)
        } else {
            Some(Some(usize::try_from(value.as_u64()?).ok()?))
        }
    };
    let (min, max) = (bound(minimum)?, bound(maximum)?);
    (!min.zip(max).is_some_and(|(min, max)| min > max)).then_some((min, max))
}

fn options(schema: &Value, alternative: &str) -> Option<Vec<Choice>> {
    if !schema["enum"].is_null() && !schema[alternative].is_null() {
        return None;
    }
    let mut seen = HashSet::new();
    let list = if let Some(values) = schema[alternative].as_array() {
        if values.len() > MAX_OPTIONS {
            return None;
        }
        values
            .iter()
            .map(|entry| {
                if entry.as_object()?.len() != 2 {
                    return None;
                }
                Some(Choice {
                    value: plain(&entry["const"], 250)?,
                    title: plain(&entry["title"], 250)?,
                })
            })
            .collect::<Option<Vec<_>>>()?
    } else {
        let values = schema["enum"].as_array()?;
        if values.len() > MAX_OPTIONS {
            return None;
        }
        let titles = if schema["enumNames"].is_null() {
            None
        } else {
            Some(schema["enumNames"].as_array()?)
        };
        if titles.is_some_and(|titles| titles.len() != values.len()) {
            return None;
        }
        values
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let value = plain(entry, 250)?;
                let title = titles
                    .map_or_else(|| Some(value.clone()), |titles| plain(&titles[index], 250))?;
                Some(Choice { value, title })
            })
            .collect::<Option<Vec<_>>>()?
    };
    (!list.is_empty() && list.iter().all(|option| seen.insert(option.value.as_str())))
        .then_some(list)
}

fn length_allowed(length: usize, min: Option<usize>, max: Option<usize>) -> bool {
    min.is_none_or(|min| length >= min) && max.is_none_or(|max| length <= max)
}

fn rfc3339_datetime(text: &str) -> bool {
    let Some((wall_time, suffix)) = text.split_at_checked(19) else {
        return false;
    };
    // Jiff's Temporal parser accepts extra formats. Keep the MCP field's
    // existing RFC 3339 shape, including a required time-zone offset.
    if !wall_time.bytes().enumerate().all(|(index, byte)| match index {
        4 | 7 => byte == b'-',
        10 => matches!(byte, b'T' | b't' | b' '),
        13 | 16 => byte == b':',
        _ => byte.is_ascii_digit(),
    }) || wall_time.parse::<DateTime>().is_err()
    {
        return false;
    }
    let zone = if let Some(fraction) = suffix.strip_prefix('.') {
        let zone = fraction.trim_start_matches(|ch: char| ch.is_ascii_digit());
        if zone.len() == fraction.len() {
            return false;
        }
        zone
    } else {
        suffix
    };
    if matches!(zone, "Z" | "z") {
        return true;
    }
    let Some(offset) = zone.strip_prefix(['+', '-', '−']) else {
        return false;
    };
    matches!(offset.as_bytes(), [tens @ b'0'..=b'2', ones @ b'0'..=b'9', b':', b'0'..=b'5', b'0'..=b'9']
        if *tens < b'2' || *ones <= b'3')
}

impl FieldKind {
    pub fn accepts(&self, value: &Value) -> bool {
        match self {
            Self::Text { format, min, max } => value.as_str().is_some_and(|text| {
                text.len() <= MAX_TEXT_BYTES
                    && length_allowed(text.chars().count(), *min, *max)
                    && match format.as_deref() {
                        Some("uri") => {
                            !text.chars().any(|c| c.is_control() || c.is_whitespace())
                                && Url::parse(text).is_ok()
                        }
                        Some("email") => text.rsplit_once('@').is_some_and(|(name, host)| {
                            !name.is_empty()
                                && !name.contains('@')
                                && !host.is_empty()
                                && !text.chars().any(|c| c.is_control() || c.is_whitespace())
                        }),
                        Some("date") => {
                            text.len() == 10 && Date::strptime("%Y-%m-%d", text).is_ok()
                        }
                        Some("date-time") => rfc3339_datetime(text),
                        _ => true,
                    }
            }),
            Self::Number { integer, min, max } => value.as_f64().is_some_and(|number| {
                number.is_finite()
                    && number.abs() <= 9_007_199_254_740_991.
                    && (!integer || number.fract() == 0.)
                    && min
                        .as_ref()
                        .and_then(Value::as_f64)
                        .is_none_or(|min| number >= min)
                    && max
                        .as_ref()
                        .and_then(Value::as_f64)
                        .is_none_or(|max| number <= max)
            }),
            Self::Boolean => value.is_boolean(),
            Self::Choice { options } => value
                .as_str()
                .is_some_and(|id| options.iter().any(|option| option.value == id)),
            Self::MultiChoice { options, min, max } => value.as_array().is_some_and(|values| {
                let mut seen = HashSet::new();
                values.len() <= options.len()
                    && length_allowed(values.len(), *min, *max)
                    && values.iter().all(|value| {
                        value.as_str().is_some_and(|id| {
                            seen.insert(id) && options.iter().any(|option| option.value == id)
                        })
                    })
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_mcp_calendar_dates_and_rfc3339_date_times() {
        let field = |format: &str| FieldKind::Text {
            format: Some(format.into()),
            min: None,
            max: None,
        };
        let date = field("date");
        assert!(date.accepts(&json!("2024-02-29")));
        assert!(!date.accepts(&json!("2025-02-29")));
        assert!(!date.accepts(&json!("2024-02-29Z")));
        let date_time = field("date-time");
        for text in [
            "2024-02-29T13:42:05Z",
            "2024-02-29t13:42:05z",
            "2024-02-29 13:42:05.123456789012+05:45",
            "2024-02-29T13:42:05−03:30",
            "2016-12-31T23:59:60Z",
            "9999-12-31T23:59:59-23:59",
        ] {
            assert!(date_time.accepts(&json!(text)), "rejected {text}");
        }
        for text in [
            "2025-02-29T13:42:05Z",
            "2024-02-29T13:42:05",
            "2024-02-29T13:42Z",
            "2024-02-29T13:42:05.Z",
            "2024-02-29T13:42:05+0545",
            "2024-02-29T13:42:05+24:00",
            "2024-02-29T13:42:05+02:60",
            "2024-02-29T13:42:05Z[UTC]",
        ] {
            assert!(!date_time.accepts(&json!(text)), "accepted {text}");
        }
    }
}
