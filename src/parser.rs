use std::collections::BTreeMap;

use crate::config::PoolModelOverride;
use crate::json::{parse_json, JsonValue};
use crate::state::ModelSpec;
use crate::time_util::{parse_relative_duration_secs, parse_rfc3339_utc};

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaBucket {
    pub pool: String,
    pub bucket_id: String,
    pub remaining_fraction: Option<f64>,
    pub end_time_utc: Option<i64>,
    pub timer_active: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageSnapshot {
    pub buckets: BTreeMap<String, QuotaBucket>,
    pub raw_excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    pub slug: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PingResult {
    pub conversation_id: Option<String>,
    pub response: String,
    pub total_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageParseError {
    AuthRequired(String),
    ApiKeyModeActive(String),
    Malformed(String),
}

pub fn parse_usage_output(raw: &str, now_utc: i64) -> Result<UsageSnapshot, UsageParseError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UsageParseError::Malformed(
            "agy usage returned empty output".to_string(),
        ));
    }

    let excerpt: String = trimmed.chars().take(400).collect();

    if let Ok(root) = parse_json(trimmed) {
        if let Some(obj) = root.as_object() {
            if let Some(status) = obj.get("status").and_then(JsonValue::as_str) {
                if !status.eq_ignore_ascii_case("SUCCESS") {
                    let err_msg = obj
                        .get("error")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("agy usage reported non-SUCCESS status")
                        .to_string();
                    return Err(classify_usage_error_text(&err_msg));
                }
                if let Some(resp) = obj.get("response").and_then(JsonValue::as_str) {
                    if let Ok(inner) = parse_usage_output(resp, now_utc) {
                        return Ok(inner);
                    }
                }
            }
        }

        let mut buckets = BTreeMap::new();
        extract_buckets_from_json(&root, now_utc, &mut buckets);
        if !buckets.is_empty() {
            return Ok(UsageSnapshot {
                buckets,
                raw_excerpt: excerpt,
            });
        }

        // If root JSON had a `response` string, try parsing it as plain text explicitly.
        if let Some(resp) = root.get("response").and_then(JsonValue::as_str) {
            let text_buckets = parse_usage_text_lines(resp, now_utc);
            if !text_buckets.is_empty() {
                return Ok(UsageSnapshot {
                    buckets: text_buckets,
                    raw_excerpt: excerpt,
                });
            }
        }

        return Err(UsageParseError::Malformed(format!(
            "no weekly quota buckets found in usage JSON: {}",
            excerpt
        )));
    }

    // Check plain-text auth or API key messages before text table parsing
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("not signed in")
        || lower.contains("authentication required")
        || lower.contains("login required")
        || lower.contains("agy login")
    {
        return Err(UsageParseError::AuthRequired(trimmed.to_string()));
    }
    if lower.contains("gemini api key") && lower.contains("not available") {
        return Err(UsageParseError::ApiKeyModeActive(trimmed.to_string()));
    }

    let text_buckets = parse_usage_text_lines(trimmed, now_utc);
    if !text_buckets.is_empty() {
        return Ok(UsageSnapshot {
            buckets: text_buckets,
            raw_excerpt: excerpt,
        });
    }

    Err(UsageParseError::Malformed(format!(
        "could not parse weekly quotas from usage output: {}",
        excerpt
    )))
}

fn classify_usage_error_text(msg: &str) -> UsageParseError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("gemini api key") || lower.contains("ai studio") {
        UsageParseError::ApiKeyModeActive(msg.to_string())
    } else if lower.contains("auth")
        || lower.contains("login")
        || lower.contains("sign in")
        || lower.contains("credential")
        || lower.contains("token")
    {
        UsageParseError::AuthRequired(msg.to_string())
    } else {
        UsageParseError::Malformed(msg.to_string())
    }
}

fn extract_buckets_from_json(
    val: &JsonValue,
    now_utc: i64,
    out: &mut BTreeMap<String, QuotaBucket>,
) {
    match val {
        JsonValue::Object(obj) => {
            // Check well-known container keys first
            for container_key in ["quota", "quotas", "buckets", "limits", "items", "data"] {
                if let Some(child) = obj.get(container_key) {
                    extract_buckets_from_json(child, now_utc, out);
                }
            }
            // Check if this object maps bucket_id -> bucket_obj
            for (k, v) in obj {
                if let Some(child_obj) = v.as_object() {
                    if looks_like_quota_entry(child_obj) {
                        if let Some(bucket) = parse_quota_entry_obj(Some(k), child_obj, now_utc) {
                            insert_bucket(out, bucket);
                        }
                    }
                }
            }
            // Check if this object itself is a single quota entry
            if looks_like_quota_entry(obj) {
                if let Some(bucket) = parse_quota_entry_obj(None, obj, now_utc) {
                    insert_bucket(out, bucket);
                }
            }
        }
        JsonValue::Array(arr) => {
            for item in arr {
                if let Some(obj) = item.as_object() {
                    if let Some(bucket) = parse_quota_entry_obj(None, obj, now_utc) {
                        insert_bucket(out, bucket);
                    } else {
                        extract_buckets_from_json(item, now_utc, out);
                    }
                }
            }
        }
        _ => {}
    }
}

fn looks_like_quota_entry(obj: &BTreeMap<String, JsonValue>) -> bool {
    obj.contains_key("reset_time")
        || obj.contains_key("resetTime")
        || obj.contains_key("resets_at")
        || obj.contains_key("resetsAt")
        || obj.contains_key("reset_in_seconds")
        || obj.contains_key("resetInSeconds")
        || obj.contains_key("remaining_fraction")
        || obj.contains_key("remainingFraction")
        || obj.contains_key("remaining_amount")
        || obj.contains_key("remaining_percentage")
        || obj.contains_key("remaining")
}

fn parse_quota_entry_obj(
    map_key: Option<&str>,
    obj: &BTreeMap<String, JsonValue>,
    now_utc: i64,
) -> Option<QuotaBucket> {
    if obj
        .get("disabled")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
    {
        return None;
    }

    let id_str = map_key
        .or_else(|| obj.get("bucket_id").and_then(JsonValue::as_str))
        .or_else(|| obj.get("bucketId").and_then(JsonValue::as_str))
        .or_else(|| obj.get("id").and_then(JsonValue::as_str))
        .or_else(|| obj.get("name").and_then(JsonValue::as_str))
        .or_else(|| obj.get("group").and_then(JsonValue::as_str))
        .or_else(|| obj.get("model_group").and_then(JsonValue::as_str))
        .or_else(|| obj.get("modelGroup").and_then(JsonValue::as_str))
        .unwrap_or("");

    let group_str = obj
        .get("group")
        .and_then(JsonValue::as_str)
        .or_else(|| obj.get("model_group").and_then(JsonValue::as_str))
        .or_else(|| obj.get("modelGroup").and_then(JsonValue::as_str))
        .or_else(|| obj.get("pool").and_then(JsonValue::as_str))
        .unwrap_or(id_str);

    let limit_str = obj
        .get("limit")
        .and_then(JsonValue::as_str)
        .or_else(|| obj.get("window").and_then(JsonValue::as_str))
        .or_else(|| obj.get("period").and_then(JsonValue::as_str))
        .or_else(|| obj.get("type").and_then(JsonValue::as_str))
        .or_else(|| obj.get("cadence").and_then(JsonValue::as_str))
        .unwrap_or("");

    let combined_label = format!("{} {} {}", id_str, group_str, limit_str).to_ascii_lowercase();
    if is_short_window_label(&combined_label) {
        return None;
    }

    let mut end_time_utc: Option<i64> = None;
    for k in [
        "reset_time",
        "resetTime",
        "reset_at",
        "resetAt",
        "resets_at",
        "resetsAt",
        "expires_at",
        "expiresAt",
    ] {
        if let Some(v) = obj.get(k) {
            if let Some(s) = v.as_str() {
                let s = s.trim();
                if !s.is_empty() {
                    if let Ok(ts) = parse_rfc3339_utc(s) {
                        end_time_utc = Some(ts);
                        break;
                    }
                    if let Some(rel) = parse_relative_duration_secs(s) {
                        if rel > 0 {
                            end_time_utc = Some(now_utc + rel);
                            break;
                        }
                    }
                }
            } else if let Some(n) = v.as_i64() {
                if n > 0 {
                    // Handle millisecond epoch timestamps cleanly if > 1e11
                    let ts = if n > 100_000_000_000 { n / 1000 } else { n };
                    end_time_utc = Some(ts);
                    break;
                }
            }
        }
    }

    let mut reset_in_secs: Option<i64> = None;
    for k in ["reset_in_seconds", "resetInSeconds", "resets_in_seconds"] {
        if let Some(v) = obj.get(k) {
            if let Some(n) = v.as_i64() {
                reset_in_secs = Some(n);
                if end_time_utc.is_none() && n > 0 {
                    end_time_utc = Some(now_utc + n);
                }
                break;
            }
        }
    }

    let is_explicit_weekly = combined_label.contains("week") || combined_label.contains("7d") || combined_label.contains("7-day");
    let is_long_duration = reset_in_secs.map(|s| s > 21_600).unwrap_or(false)
        || end_time_utc.map(|t| t - now_utc > 21_600).unwrap_or(false);

    if !(is_explicit_weekly || is_long_duration) {
        return None;
    }

    let remaining_fraction = extract_remaining_fraction(obj);

    let (normalized_end_time, timer_active) = match end_time_utc {
        Some(ts) if ts > now_utc => (Some(ts), true),
        _ => (None, false),
    };

    let pool_source = if !group_str.is_empty() {
        group_str
    } else {
        id_str
    };
    let pool = normalize_pool_name(pool_source);
    if pool.is_empty() {
        return None;
    }

    let bucket_id = if !id_str.is_empty() {
        id_str.to_string()
    } else {
        format!("{}-weekly", pool)
    };

    Some(QuotaBucket {
        pool,
        bucket_id,
        remaining_fraction,
        end_time_utc: normalized_end_time,
        timer_active,
    })
}

fn extract_remaining_fraction(obj: &BTreeMap<String, JsonValue>) -> Option<f64> {
    if let Some(f) = obj
        .get("remaining_fraction")
        .or_else(|| obj.get("remainingFraction"))
        .and_then(JsonValue::as_f64)
    {
        return Some(f.clamp(0.0, 1.0));
    }
    if let Some(pct) = obj
        .get("remaining_percentage")
        .or_else(|| obj.get("remainingPercentage"))
        .or_else(|| obj.get("remaining_percent"))
        .and_then(JsonValue::as_f64)
    {
        return Some((pct / 100.0).clamp(0.0, 1.0));
    }
    if let Some(s) = obj
        .get("remaining")
        .or_else(|| obj.get("left"))
        .and_then(JsonValue::as_str)
    {
        if let Some(pct_str) = s.trim().strip_suffix('%') {
            if let Ok(pct) = pct_str.trim().parse::<f64>() {
                return Some((pct / 100.0).clamp(0.0, 1.0));
            }
        }
    }
    None
}

fn parse_usage_text_lines(raw: &str, now_utc: i64) -> BTreeMap<String, QuotaBucket> {
    let mut out = BTreeMap::new();
    let mut current_group: Option<String> = None;

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();

        // Update current group header if line mentions a model group
        if lower.contains("gemini") {
            current_group = Some("gemini".to_string());
        } else if lower.contains("claude")
            || lower.contains("anthropic")
            || lower.contains("third-party")
            || lower.contains("third party")
            || lower.contains("partner")
            || lower.contains("gpt")
        {
            current_group = Some("claude".to_string());
        }

        if is_short_window_label(&lower) {
            continue;
        }
        let has_weekly = lower.contains("weekly") || lower.contains("week") || lower.contains("7d");
        if !has_weekly {
            continue;
        }

        let pool = if lower.contains("gemini") {
            "gemini".to_string()
        } else if lower.contains("claude") || lower.contains("gpt") || lower.contains("anthropic") {
            "claude".to_string()
        } else if let Some(ref g) = current_group {
            g.clone()
        } else {
            continue;
        };

        let mut end_time_utc: Option<i64> = None;
        for token in line.split(|c: char| c.is_whitespace() || c == ',' || c == '|' || c == '(' || c == ')') {
            if token.len() >= 20 && token.contains('T') {
                if let Ok(ts) = parse_rfc3339_utc(token) {
                    end_time_utc = Some(ts);
                    break;
                }
            }
        }
        if end_time_utc.is_none() {
            // Look after "resets in" / "reset in" / "resets"
            let search_slice = if let Some(idx) = lower.find("reset") {
                &line[idx..]
            } else {
                line
            };
            if let Some(rel) = parse_relative_duration_secs(search_slice) {
                if rel > 0 {
                    end_time_utc = Some(now_utc + rel);
                }
            }
        }

        let mut remaining_fraction: Option<f64> = None;
        for token in line.split_whitespace() {
            if let Some(pct_s) = token.trim_matches(|c: char| !c.is_ascii_digit() && c != '.' && c != '%').strip_suffix('%') {
                if let Ok(pct) = pct_s.parse::<f64>() {
                    remaining_fraction = Some((pct / 100.0).clamp(0.0, 1.0));
                    break;
                }
            }
        }

        let (norm_end, active) = match end_time_utc {
            Some(ts) if ts > now_utc => (Some(ts), true),
            _ => (None, false),
        };

        insert_bucket(
            &mut out,
            QuotaBucket {
                pool: pool.clone(),
                bucket_id: format!("{}-weekly", pool),
                remaining_fraction,
                end_time_utc: norm_end,
                timer_active: active,
            },
        );
    }

    out
}

fn insert_bucket(out: &mut BTreeMap<String, QuotaBucket>, bucket: QuotaBucket) {
    out.entry(bucket.pool.clone())
        .and_modify(|existing| {
            if !existing.timer_active && bucket.timer_active {
                *existing = bucket.clone();
            }
        })
        .or_insert(bucket);
}

fn is_short_window_label(lower: &str) -> bool {
    lower.contains("5h")
        || lower.contains("5-h")
        || lower.contains("5 hour")
        || lower.contains("five_hour")
        || lower.contains("five-hour")
        || lower.contains("five hour")
        || lower.contains("session")
}

pub fn normalize_pool_name(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("gemini") {
        return "gemini".to_string();
    }
    if lower.contains("claude")
        || lower.contains("anthropic")
        || lower.contains("gpt")
        || lower.contains("openai")
        || lower.contains("third-party")
        || lower.contains("third party")
        || lower.contains("partner")
    {
        return "claude".to_string();
    }

    let mut s = lower
        .replace("weekly", "")
        .replace("week", "")
        .replace("models", "")
        .replace("model", "");
    s = s
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string();
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

pub fn parse_models_output(raw: &str) -> Vec<ModelEntry> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    if let Ok(json_val) = parse_json(trimmed) {
        let mut out = Vec::new();
        let arr_opt = json_val
            .as_array()
            .or_else(|| json_val.get("models").and_then(JsonValue::as_array))
            .or_else(|| json_val.get("data").and_then(JsonValue::as_array));
        if let Some(arr) = arr_opt {
            for item in arr {
                if let Some(s) = item.as_str() {
                    out.push(ModelEntry {
                        slug: s.to_string(),
                        display_name: s.to_string(),
                    });
                } else if let Some(obj) = item.as_object() {
                    if let Some(slug) = obj
                        .get("slug")
                        .or_else(|| obj.get("id"))
                        .or_else(|| obj.get("model"))
                        .and_then(JsonValue::as_str)
                    {
                        let display = obj
                            .get("display_name")
                            .or_else(|| obj.get("displayName"))
                            .or_else(|| obj.get("name"))
                            .and_then(JsonValue::as_str)
                            .unwrap_or(slug);
                        out.push(ModelEntry {
                            slug: slug.to_string(),
                            display_name: display.to_string(),
                        });
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    let mut entries = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("...") {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let slug = match parts.next() {
            Some(s) if !s.is_empty() => s,
            _ => continue,
        };
        let lower_slug = slug.to_ascii_lowercase();
        if lower_slug == "slug" || lower_slug == "model" || lower_slug.ends_with(':') {
            continue;
        }
        if !slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
        {
            continue;
        }
        let display_name = parts.next().map(str::trim).unwrap_or(slug).to_string();
        entries.push(ModelEntry {
            slug: slug.to_string(),
            display_name,
        });
    }
    entries
}

pub fn select_cheapest_model(
    pool: &str,
    models: &[ModelEntry],
    override_cfg: Option<&PoolModelOverride>,
) -> Option<ModelSpec> {
    let norm_pool = pool.trim().to_ascii_lowercase();
    if let Some(ov) = override_cfg {
        return Some(ModelSpec {
            model: ov.model.clone(),
            effort: ov.effort.clone(),
            source: "config".to_string(),
        });
    }

    let mut best: Option<(u32, &ModelEntry)> = None;
    for entry in models {
        let slug = entry.slug.to_ascii_lowercase();
        let disp = entry.display_name.to_ascii_lowercase();

        // Orchestrator pairs planner + executor and rejects standalone --effort.
        if slug.contains("orchestrator") || disp.contains("orchestrator") {
            continue;
        }

        let score = if norm_pool == "gemini" {
            score_gemini_model(&slug)
        } else if norm_pool == "claude" {
            score_claude_model(&slug)
        } else if slug.contains(&norm_pool) {
            if slug.ends_with("-low") {
                Some(20)
            } else {
                Some(50)
            }
        } else {
            None
        };

        if let Some(sc) = score {
            match best {
                None => best = Some((sc, entry)),
                Some((best_sc, best_entry)) => {
                    if sc < best_sc || (sc == best_sc && entry.slug < best_entry.slug) {
                        best = Some((sc, entry));
                    }
                }
            }
        }
    }

    if let Some((_, chosen)) = best {
        let effort = derive_effort_flag(&chosen.slug);
        return Some(ModelSpec {
            model: chosen.slug.clone(),
            effort,
            source: "discovered".to_string(),
        });
    }

    // Safe fallback if `agy models` was empty/unavailable
    if norm_pool == "gemini" {
        Some(ModelSpec {
            model: "gemini-4-hydrogen-low".to_string(),
            effort: None,
            source: "fallback".to_string(),
        })
    } else {
        None
    }
}

fn score_gemini_model(slug: &str) -> Option<u32> {
    if !slug.starts_with("gemini") {
        return None;
    }
    if slug == "gemini-4-hydrogen-low" {
        return Some(10);
    }
    if slug.contains("hydrogen") && slug.ends_with("-low") {
        return Some(20);
    }
    if slug.contains("flash-lite") && slug.ends_with("-low") {
        return Some(25);
    }
    if slug.contains("flash-lite") {
        return Some(30);
    }
    if slug.contains("flash") && slug.ends_with("-low") {
        return Some(35);
    }
    if slug.contains("hydrogen") && slug.ends_with("-medium") {
        return Some(40);
    }
    if slug.contains("hydrogen") && !slug.ends_with("-high") && !slug.ends_with("-xhigh") {
        return Some(45);
    }
    if slug.contains("flash") && slug.ends_with("-medium") {
        return Some(50);
    }
    if slug.contains("flash") && !slug.ends_with("-high") && !slug.ends_with("-xhigh") {
        return Some(55);
    }
    if slug.ends_with("-low") {
        return Some(60);
    }
    if slug.contains("argon") && slug.ends_with("-medium") {
        return Some(65);
    }
    if !slug.ends_with("-high") && !slug.ends_with("-xhigh") && !slug.ends_with("-max") {
        return Some(75);
    }
    Some(90)
}

fn score_claude_model(slug: &str) -> Option<u32> {
    let is_partner = slug.starts_with("claude") || slug.starts_with("gpt");
    if !is_partner {
        return None;
    }
    if slug.contains("haiku") && slug.ends_with("-low") {
        return Some(10);
    }
    if slug.contains("haiku") {
        return Some(20);
    }
    if slug.contains("sonnet") && slug.ends_with("-low") {
        return Some(30);
    }
    if slug.contains("sonnet") && !slug.ends_with("-high") && !slug.ends_with("-xhigh") {
        return Some(40);
    }
    if slug.starts_with("claude") && slug.ends_with("-low") {
        return Some(50);
    }
    if slug.starts_with("claude") && !slug.ends_with("-high") && !slug.ends_with("-xhigh") {
        return Some(60);
    }
    if slug.starts_with("claude") {
        return Some(70);
    }
    if slug.contains("mini") || slug.contains("nano") {
        return Some(75);
    }
    if slug.ends_with("-low") {
        return Some(80);
    }
    Some(90)
}

fn derive_effort_flag(slug: &str) -> Option<String> {
    let lower = slug.to_ascii_lowercase();
    if lower.ends_with("-low")
        || lower.ends_with("-medium")
        || lower.ends_with("-high")
        || lower.ends_with("-xhigh")
        || lower.ends_with("-max")
    {
        // Effort is already encoded in the model slug.
        None
    } else {
        Some("low".to_string())
    }
}

pub fn parse_ping_output(raw: &str) -> Result<PingResult, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("agy -p returned empty stdout".to_string());
    }
    let val = parse_json(trimmed).map_err(|e| format!("invalid agy -p JSON: {}", e))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "agy -p JSON output was not an object".to_string())?;

    let status = obj
        .get("status")
        .and_then(JsonValue::as_str)
        .unwrap_or("UNKNOWN");
    if !status.eq_ignore_ascii_case("SUCCESS") {
        let err = obj
            .get("error")
            .and_then(JsonValue::as_str)
            .unwrap_or("unspecified agent error");
        return Err(format!("status={}: {}", status, err));
    }

    let conversation_id = obj
        .get("conversation_id")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let response = obj
        .get("response")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let total_tokens = obj
        .get("usage")
        .and_then(|u| u.get("total_tokens"))
        .and_then(JsonValue::as_u64);

    Ok(PingResult {
        conversation_id,
        response,
        total_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_statusline_style_quota_map_and_ignores_5h() {
        let raw = r#"{
            "quota": {
                "gemini-5h": {
                    "remaining_fraction": 0.85,
                    "reset_time": "2026-12-14T20:00:00Z",
                    "reset_in_seconds": 12000
                },
                "gemini-weekly": {
                    "remaining_fraction": 0.9378,
                    "reset_time": "2026-12-21T16:00:00Z",
                    "reset_in_seconds": 604700
                },
                "claude-weekly": {
                    "remaining_fraction": 1.0,
                    "reset_time": null,
                    "reset_in_seconds": 0
                }
            }
        }"#;
        let now = parse_rfc3339_utc("2026-12-14T16:01:40Z").unwrap();
        let snap = parse_usage_output(raw, now).expect("parsed map");

        assert_eq!(snap.buckets.len(), 2);
        let gemini = snap.buckets.get("gemini").unwrap();
        assert!(gemini.timer_active);
        assert_eq!(
            gemini.end_time_utc,
            Some(parse_rfc3339_utc("2026-12-21T16:00:00Z").unwrap())
        );
        assert_eq!(gemini.remaining_fraction, Some(0.9378));

        let claude = snap.buckets.get("claude").unwrap();
        assert!(!claude.timer_active);
        assert_eq!(claude.end_time_utc, None);
    }

    #[test]
    fn parses_array_style_usage_output() {
        let raw = r#"{
            "quotas": [
                {
                    "group": "Gemini models",
                    "limit": "5-Hour Limit",
                    "remaining_percentage": 100,
                    "reset_time": "2026-12-14T21:00:00Z"
                },
                {
                    "group": "Gemini models",
                    "limit": "Weekly Limit",
                    "remaining_percentage": 72,
                    "reset_time": "2026-12-20T09:15:00Z"
                },
                {
                    "group": "Claude and GPT models",
                    "limit": "Weekly Limit",
                    "remaining": "100%",
                    "reset_in_seconds": 604800
                }
            ]
        }"#;
        let now = parse_rfc3339_utc("2026-12-14T16:00:00Z").unwrap();
        let snap = parse_usage_output(raw, now).expect("parsed array");

        let g = snap.buckets.get("gemini").unwrap();
        assert!(g.timer_active);
        assert_eq!(g.remaining_fraction, Some(0.72));
        assert_eq!(
            g.end_time_utc,
            Some(parse_rfc3339_utc("2026-12-20T09:15:00Z").unwrap())
        );

        let c = snap.buckets.get("claude").unwrap();
        assert!(c.timer_active);
        assert_eq!(c.end_time_utc, Some(now + 604_800));
    }

    #[test]
    fn parses_headless_wrapped_plain_text_usage_and_errors() {
        let raw = r#"{
            "conversation_id": "",
            "status": "SUCCESS",
            "response": "Gemini Models\n  Five Hour Limit: 100% left\n  Weekly Limit: 91% left (resets in 6d 23h 50m)\nClaude Models\n  Weekly Limit: 100% left (not started)\n"
        }"#;
        let now = parse_rfc3339_utc("2026-12-14T16:00:00Z").unwrap();
        let snap = parse_usage_output(raw, now).expect("parsed wrapped text");
        let g = snap.buckets.get("gemini").unwrap();
        assert!(g.timer_active);
        assert_eq!(
            g.end_time_utc,
            Some(now + 6 * 86400 + 23 * 3600 + 50 * 60)
        );
        let c = snap.buckets.get("claude").unwrap();
        assert!(!c.timer_active);
        assert_eq!(c.end_time_utc, None);

        let err_raw = r#"{"status":"ERROR","error":"Authentication required: please run agy login"}"#;
        assert!(matches!(
            parse_usage_output(err_raw, now),
            Err(UsageParseError::AuthRequired(_))
        ));
    }

    #[test]
    fn parses_models_and_picks_cheapest_per_pool() {
        let raw = "\
gemini-4-neon-xhigh       Gemini 4 Neon (XHigh)\n\
gemini-4-neon-low         Gemini 4 Neon (Low)\n\
gemini-4-hydrogen-medium  Gemini 4 Hydrogen (Medium)\n\
gemini-4-hydrogen-low     Gemini 4 Hydrogen (Low)\n\
gemini-pro-orchestrator   Orchestrator (Carbon)\n\
claude-opus-5-5           Claude Opus 5.5\n\
claude-sonnet-5-5         Claude Sonnet 5.5\n";

        let entries = parse_models_output(raw);
        let g = select_cheapest_model("gemini", &entries, None).unwrap();
        assert_eq!(g.model, "gemini-4-hydrogen-low");
        assert_eq!(g.effort, None);

        let c = select_cheapest_model("claude", &entries, None).unwrap();
        assert_eq!(c.model, "claude-sonnet-5-5");
        assert_eq!(c.effort.as_deref(), Some("low"));
    }

    #[test]
    fn parses_ping_envelope() {
        let ok = r#"{
            "conversation_id": "055a398f-db14-4c5f-abbb-1bf03f8120a7",
            "status": "SUCCESS",
            "response": "ok\n",
            "usage": {"total_tokens": 112}
        }"#;
        let res = parse_ping_output(ok).expect("valid ping");
        assert_eq!(
            res.conversation_id.as_deref(),
            Some("055a398f-db14-4c5f-abbb-1bf03f8120a7")
        );
        assert_eq!(res.response, "ok");
        assert_eq!(res.total_tokens, Some(112));
    }
}
