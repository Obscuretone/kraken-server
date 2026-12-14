use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const BUCKET_LIMIT: usize = 16;
const DEFAULT_BUCKET: &str = "codex";
const CLAUDE_BUCKET: &str = "claude";
const MODEL_SCOPED_LIMIT: usize = 6;
const LATEST_RESET: i64 = 253_402_300_800;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Quota {
    buckets: BTreeMap<String, Bucket>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Bucket {
    pub label: String,
    pub primary: Option<Window>,
    pub secondary: Option<Window>,
    /// Lowercase model family a Claude weekly window applies to, such as `opus`.
    model: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Window {
    pub used_percent: u8,
    pub minutes: Option<i64>,
    pub resets_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Codex,
    Claude,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageState {
    NotConfigured,
    Unavailable,
    SignedOut,
    NoPlan,
    Ready,
    Refreshing,
    RefreshFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct UsageStatus {
    pub codex: UsageState,
    pub claude: UsageState,
}

impl UsageStatus {
    pub fn for_provider(self, provider: Provider) -> UsageState {
        match provider {
            Provider::Codex => self.codex,
            Provider::Claude => self.claude,
        }
    }

    pub fn is_refreshing(self) -> bool {
        self.codex == UsageState::Refreshing || self.claude == UsageState::Refreshing
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct OwnerQuota {
    pub status: UsageStatus,
    pub usage: Quota,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
        }
    }
}

fn is_claude(id: &str) -> bool {
    id == CLAUDE_BUCKET || id.starts_with("claude-")
}

impl Quota {
    pub fn read(value: &Value) -> Option<Self> {
        let mut quota = Self::default();
        let fallback = &value["rateLimits"];
        quota.set(bucket_id(&fallback["limitId"]), fallback, false);
        if let Some(buckets) = value["rateLimitsByLimitId"].as_object() {
            for (id, bucket) in buckets {
                quota.set(id, bucket, false);
            }
        }
        (!quota.buckets.is_empty()).then_some(quota)
    }

    pub fn update(&mut self, value: &Value) -> bool {
        self.set(bucket_id(&value["limitId"]), value, true)
    }

    /// Replaces the Claude buckets with a Claude Code `get_usage` answer. Its
    /// utilization is a 0–100 percentage and reset times are ISO 8601.
    pub fn set_claude_usage(&mut self, usage: &Value) {
        self.buckets.retain(|id, _| !is_claude(id));
        if usage["rate_limits_available"] != true {
            return;
        }
        let limits = &usage["rate_limits"];
        let plan = usage["subscription_type"]
            .as_str()
            .filter(|plan| {
                !plan.is_empty() && plan.len() <= 20 && plan.bytes().all(|b| b.is_ascii_alphanumeric())
            })
            .map_or_else(|| "Claude".to_owned(), |plan| format!("Claude {}", capitalized(plan)));
        let session = percent_window(&limits["five_hour"], Some(300));
        let weekly = percent_window(&limits["seven_day"], Some(10_080));
        if session.is_some() || weekly.is_some() {
            self.put(CLAUDE_BUCKET, plan, None, session, weekly);
        }
        for (key, id, label, model) in [
            ("seven_day_opus", "claude-opus", "Claude Opus weekly", "opus"),
            ("seven_day_sonnet", "claude-sonnet", "Claude Sonnet weekly", "sonnet"),
        ] {
            if let Some(window) = percent_window(&limits[key], Some(10_080)) {
                self.put(id, label.into(), Some(model.into()), Some(window), None);
            }
        }
        for entry in limits["model_scoped"]
            .as_array()
            .into_iter()
            .flatten()
            .take(MODEL_SCOPED_LIMIT)
        {
            let Some(name) = entry["display_name"].as_str().map(str::trim).filter(|name| {
                !name.is_empty()
                    && name.len() <= 40
                    && name.chars().all(|ch| ch.is_alphanumeric() || ch == ' ' || ch == '.')
            }) else {
                continue;
            };
            if let Some(window) = percent_window(entry, Some(10_080)) {
                let key = name.to_lowercase();
                self.put(
                    &format!("claude-model-{}", key.replace(' ', "-")),
                    format!("Claude {name} weekly"),
                    Some(key),
                    Some(window),
                    None,
                );
            }
        }
    }

    /// Records a Claude Code `rate_limit_info` payload from a turn. Its
    /// utilization values are 0–1 fractions and `resetsAt` is in Unix seconds.
    pub fn update_claude(&mut self, info: &Value) -> bool {
        let mut changed = false;
        for (key, minutes, primary) in [("five_hour", 300, true), ("seven_day", 10_080, false)] {
            let window = &info["unifiedWindows"][key];
            if let Some(fraction) = window["utilization"].as_f64().filter(|f| f.is_finite()) {
                let window = Window {
                    used_percent: percent(fraction * 100.),
                    minutes: Some(minutes),
                    resets_at: reset(window["resetsAt"].as_i64()),
                };
                changed |= self.put_window(CLAUDE_BUCKET, "Claude", None, primary, window);
            }
        }
        if changed {
            return true;
        }
        let used = match info["utilization"].as_f64() {
            Some(fraction) if fraction.is_finite() => fraction * 100.,
            _ if info["status"].as_str() == Some("rejected") => 100.,
            _ => return false,
        };
        let (id, label, model, minutes, primary) = match info["rateLimitType"].as_str() {
            Some("five_hour") => (CLAUDE_BUCKET, "Claude", None, Some(300), true),
            Some("seven_day") => (CLAUDE_BUCKET, "Claude", None, Some(10_080), false),
            Some("seven_day_opus") => {
                ("claude-opus", "Claude Opus weekly", Some("opus"), Some(10_080), true)
            }
            Some("seven_day_sonnet") => {
                ("claude-sonnet", "Claude Sonnet weekly", Some("sonnet"), Some(10_080), true)
            }
            Some("overage") => ("claude-overage", "Claude extra usage", None, None, true),
            _ => return false,
        };
        let window = Window {
            used_percent: percent(used),
            minutes,
            resets_at: reset(info["resetsAt"].as_i64()),
        };
        self.put_window(id, label, model, primary, window)
    }

    /// Adds another snapshot's buckets, replacing any with the same ID.
    pub fn absorb(&mut self, other: &Self) {
        for (id, bucket) in &other.buckets {
            if self.buckets.len() < BUCKET_LIMIT || self.buckets.contains_key(id) {
                self.buckets.insert(id.clone(), bucket.clone());
            }
        }
    }

    pub fn buckets(&self) -> impl Iterator<Item = (&str, &Bucket)> {
        let default = self
            .buckets
            .get(DEFAULT_BUCKET)
            .into_iter()
            .map(|b| (DEFAULT_BUCKET, b));
        default.chain(
            self.buckets
                .iter()
                .filter_map(|(id, bucket)| (id != DEFAULT_BUCKET).then_some((id.as_str(), bucket))),
        )
    }

    pub fn buckets_for(&self, provider: Provider) -> impl Iterator<Item = (&str, &Bucket)> {
        self.buckets()
            .filter(move |(id, _)| is_claude(id) == (provider == Provider::Claude))
    }

    /// The window closest to its limit for the provider in use, with its
    /// bucket label. For Claude this covers the plan's five-hour and weekly
    /// windows plus any weekly window for the selected model, matched by
    /// family name (a `model` of "Claude · Opus 5.5" matches the Opus window).
    pub fn summary_for(&self, provider: Provider, model: Option<&str>) -> Option<(&str, Window)> {
        self.summary_where(provider, model, |_| true)
    }

    pub fn has_remaining(&self, provider: Provider, model: Option<&str>, now: i64) -> bool {
        self.summary_where(provider, model, |window| window.resets_at.is_none_or(|reset| reset > now))
            .is_some_and(|(_, window)| window.used_percent < 100)
    }

    fn summary_where(
        &self,
        provider: Provider,
        model: Option<&str>,
        include: impl Fn(&Window) -> bool,
    ) -> Option<(&str, Window)> {
        match provider {
            Provider::Codex => {
                let (_, bucket) = self.buckets_for(provider).next()?;
                [bucket.primary, bucket.secondary]
                    .into_iter()
                    .flatten()
                    .filter(include)
                    .max_by_key(|window| window.used_percent)
                    .map(|window| (bucket.label.as_str(), window))
            }
            Provider::Claude => {
                let model = model.map(str::to_lowercase);
                self.buckets_for(provider)
                    .filter(|(id, bucket)| {
                        *id == CLAUDE_BUCKET
                            || bucket.model.as_deref().is_some_and(|family| {
                                model.as_deref().is_some_and(|name| name.contains(family))
                            })
                    })
                    .flat_map(|(_, bucket)| {
                        [bucket.primary, bucket.secondary]
                            .into_iter()
                            .flatten()
                            .map(move |window| (bucket.label.as_str(), window))
                    })
                    .filter(|(_, window)| include(window))
                    .max_by_key(|(_, window)| window.used_percent)
            }
        }
    }

    fn put(
        &mut self,
        id: &str,
        label: String,
        model: Option<String>,
        primary: Option<Window>,
        secondary: Option<Window>,
    ) {
        if self.buckets.len() < BUCKET_LIMIT || self.buckets.contains_key(id) {
            self.buckets.insert(
                id.to_owned(),
                Bucket {
                    label,
                    primary,
                    secondary,
                    model,
                },
            );
        }
    }

    fn put_window(
        &mut self,
        id: &str,
        label: &str,
        model: Option<&str>,
        primary: bool,
        window: Window,
    ) -> bool {
        if self.buckets.len() >= BUCKET_LIMIT && !self.buckets.contains_key(id) {
            return false;
        }
        let bucket = self.buckets.entry(id.to_owned()).or_default();
        if bucket.label.is_empty() {
            bucket.label = label.into();
        }
        if bucket.model.is_none() {
            bucket.model = model.map(str::to_owned);
        }
        if primary {
            bucket.primary = Some(window);
        } else {
            bucket.secondary = Some(window);
        }
        true
    }

    fn set(&mut self, id: &str, value: &Value, sparse: bool) -> bool {
        if id.is_empty()
            || id.len() > 128
            || is_claude(id)
            || !value.is_object()
            || (self.buckets.len() >= BUCKET_LIMIT && !self.buckets.contains_key(id))
        {
            return false;
        }
        let bucket = self.buckets.entry(id.to_owned()).or_default();
        if bucket.label.is_empty() || value["limitName"].is_string() {
            bucket.label = value["limitName"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(if id == DEFAULT_BUCKET { "Codex" } else { id })
                .chars()
                .filter(|character| !character.is_control())
                .take(60)
                .collect();
        }
        for (key, window) in [
            ("primary", &mut bucket.primary),
            ("secondary", &mut bucket.secondary),
        ] {
            let next = &value[key];
            if let Some(used) = next["usedPercent"].as_i64() {
                let previous = sparse.then_some(*window).flatten();
                *window = Some(Window {
                    used_percent: used.clamp(0, 100) as u8,
                    minutes: next["windowDurationMins"]
                        .as_i64()
                        .filter(|minutes| *minutes > 0)
                        .or(previous.and_then(|old| old.minutes)),
                    resets_at: reset(next["resetsAt"].as_i64())
                        .or(previous.and_then(|old| old.resets_at)),
                });
            } else if !sparse {
                *window = None;
            }
        }
        true
    }
}

fn bucket_id(value: &Value) -> &str {
    value.as_str().unwrap_or(DEFAULT_BUCKET)
}

fn percent(value: f64) -> u8 {
    value.round().clamp(0., 100.) as u8
}

fn reset(seconds: Option<i64>) -> Option<i64> {
    seconds.filter(|seconds| *seconds > 0 && *seconds < LATEST_RESET)
}

fn percent_window(value: &Value, minutes: Option<i64>) -> Option<Window> {
    let used = value["utilization"].as_f64().filter(|used| used.is_finite())?;
    Some(Window {
        used_percent: percent(used),
        minutes,
        resets_at: reset(value["resets_at"].as_str().and_then(parse_iso8601)),
    })
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect()
    })
}

/// Parses `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM)` into Unix seconds.
fn parse_iso8601(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let number = |from: usize, to: usize| -> Option<i64> {
        let part = text.get(from..to)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        rest = &fraction[digits..];
    }
    let offset = match rest {
        "Z" | "z" => 0,
        _ if rest.len() == 6 && rest.as_bytes()[3] == b':' => {
            let sign = match rest.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let hours = rest.get(1..3)?.parse::<i64>().ok()?;
            let minutes = rest.get(4..6)?.parse::<i64>().ok()?;
            sign * (hours * 3600 + minutes * 60)
        }
        _ => return None,
    };
    // Days from the civil calendar date (proleptic Gregorian).
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_claude_reset_times() {
        assert_eq!(parse_iso8601("2030-03-17T17:46:40Z"), Some(1_900_000_000));
        assert_eq!(parse_iso8601("2030-03-17T17:46:40.123456Z"), Some(1_900_000_000));
        assert_eq!(parse_iso8601("2028-02-29T23:59:59-05:00"), Some(1_835_499_599));
        assert_eq!(parse_iso8601("1970-01-01T00:00:00+00:00"), Some(0));
        for bad in ["2030-13-01T00:00:00Z", "2030-03-17", "2030-03-17T17:46:40", "x030-03-17T17:46:40Z"] {
            assert_eq!(parse_iso8601(bad), None, "{bad}");
        }
    }

    #[test]
    fn claude_usage_follows_the_selected_model_and_stays_apart_from_codex() {
        let mut claude = Quota::default();
        claude.set_claude_usage(&json!({
            "subscription_type":"max","rate_limits_available":true,
            "rate_limits":{
                "five_hour":{"utilization":42.0,"resets_at":"2030-03-17T17:46:40Z"},
                "seven_day":{"utilization":10.5,"resets_at":null},
                "seven_day_opus":{"utilization":81,"resets_at":null},
                "seven_day_sonnet":null,
                "model_scoped":[{"display_name":"Fable","utilization":95,"resets_at":null},
                                {"display_name":"<bad>","utilization":1,"resets_at":null}]
            }
        }));
        let summary = |quota: &Quota, provider, model| {
            quota
                .summary_for(provider, model)
                .map(|(label, window)| (label.to_owned(), window.used_percent))
        };
        assert_eq!(summary(&claude, Provider::Claude, None), Some(("Claude Max".into(), 42)));
        assert_eq!(
            summary(&claude, Provider::Claude, Some("Claude · Opus 5.5")),
            Some(("Claude Opus weekly".into(), 81))
        );
        assert_eq!(
            summary(&claude, Provider::Claude, Some("Claude · Fable 5.2")),
            Some(("Claude Fable weekly".into(), 95))
        );
        assert_eq!(
            summary(&claude, Provider::Claude, Some("Claude · Haiku 5.5")),
            Some(("Claude Max".into(), 42))
        );
        let five_hour = claude.buckets().find(|(id, _)| *id == "claude").unwrap().1.primary.unwrap();
        assert_eq!(five_hour.resets_at, Some(1_900_000_000));

        let mut combined = Quota::read(&json!({"rateLimits":{
            "primary":{"usedPercent":10,"windowDurationMins":300}
        }}))
        .unwrap();
        combined.absorb(&claude);
        assert_eq!(summary(&combined, Provider::Codex, None), Some(("Codex".into(), 10)));
        assert_eq!(summary(&combined, Provider::Claude, None), Some(("Claude Max".into(), 42)));
        assert_eq!(summary(&Quota::default(), Provider::Claude, None), None);

        claude.set_claude_usage(&json!({"rate_limits_available":false,"rate_limits":null}));
        assert_eq!(summary(&claude, Provider::Claude, Some("Claude · Opus 5.5")), None);
    }

    #[test]
    fn turn_events_update_both_claude_windows_and_keep_model_windows() {
        let mut claude = Quota::default();
        claude.set_claude_usage(&json!({"rate_limits_available":true,"rate_limits":{
            "seven_day_opus":{"utilization":30,"resets_at":null}
        }}));
        assert!(!claude.update_claude(&json!({"status":"allowed","rateLimitType":"five_hour"})));
        assert!(claude.update_claude(&json!({
            "status":"allowed_warning","rateLimitType":"five_hour","utilization":0.426,
            "unifiedWindows":{
                "five_hour":{"utilization":0.426,"resetsAt":1_900_000_000},
                "seven_day":{"utilization":0.9,"resetsAt":1_900_500_000}
            }
        })));
        let bucket = claude.buckets().find(|(id, _)| *id == "claude").unwrap().1;
        assert_eq!(bucket.primary.unwrap().used_percent, 43);
        assert_eq!(bucket.secondary.unwrap().used_percent, 90);
        assert_eq!(
            claude.summary_for(Provider::Claude, Some("Claude · Opus 5.5")).unwrap().1.used_percent,
            90
        );
        assert!(claude.update_claude(&json!({"status":"rejected","rateLimitType":"seven_day_opus"})));
        assert_eq!(
            claude.summary_for(Provider::Claude, Some("Claude · Opus 5.5")).unwrap().0,
            "Claude Opus weekly"
        );
    }

    #[test]
    fn remaining_quota_uses_current_plan_and_matching_model_windows() {
        let mut quota = Quota::read(&json!({"rateLimits":{
            "primary":{"usedPercent":100,"resetsAt":100},
            "secondary":{"usedPercent":40,"resetsAt":200}
        }})).unwrap();
        quota.set_claude_usage(&json!({"rate_limits_available":true,"rate_limits":{
            "five_hour":{"utilization":10},
            "seven_day_opus":{"utilization":100}
        }}));
        assert!(!quota.has_remaining(Provider::Codex, None, 99));
        assert!(quota.has_remaining(Provider::Codex, None, 100));
        assert!(!quota.has_remaining(Provider::Codex, None, 200));
        assert!(!quota.has_remaining(Provider::Claude, Some("Default (Opus)"), 99));
        assert!(quota.has_remaining(Provider::Claude, Some("Sonnet"), 99));
    }
}
