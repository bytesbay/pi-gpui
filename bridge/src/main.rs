//! pi-gpui-bridge: the native (Rust) bridge Pi GPUI loads into pi-rust.
//!
//! Pi GPUI starts pi with `--extension <this binary>`; pi-rust runs it as a
//! native extension (JSON-RPC 2.0 over stdio; see pi-rust
//! docs/extensions/native-protocol.md). It fills the same two gaps in pi
//! RPC that extensions/pi-gpui-bridge.ts fills for the TypeScript pi:
//!
//! 1. Moving within the session tree: the app sends
//!    `/pi-gpui-navigate <entryId> [summarize]` as a prompt and reloads the
//!    transcript when pi answers "handled".
//! 2. Usage details for the context popover: the last turn's tokens, the
//!    prompt cache lifetime, whether the provider bills a subscription, and
//!    plan limits from provider response headers, published as JSON through
//!    `ui.setStatus("pi-gpui:usage", ...)`, which RPC forwards.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const STATUS_KEY: &str = "pi-gpui:usage";
const PROTOCOL_VERSION: u64 = 1;
/// How long to wait for a host call (ui.setStatus, session.getBranch, ...).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct PlanLimits {
    provider: String,
    limits: Vec<Value>,
}

struct State {
    next_id: Mutex<u64>,
    /// Our in-flight host calls: request id -> channel the response is sent on.
    pending: Mutex<HashMap<u64, mpsc::Sender<Value>>>,
    stdout: Mutex<std::io::Stdout>,
    /// Plan limits learned from provider response headers, per provider.
    limits: Mutex<Option<PlanLimits>>,
    /// Host request ids the host cancelled; answered with -32800.
    cancelled: Mutex<HashSet<u64>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

fn log_error(message: &str) {
    eprintln!("error: {message}");
}

fn main() {
    let state = Arc::new(State {
        next_id: Mutex::new(1),
        pending: Mutex::new(HashMap::new()),
        stdout: Mutex::new(std::io::stdout()),
        limits: Mutex::new(None),
        cancelled: Mutex::new(HashSet::new()),
    });
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            log_error(&format!("parse error: {line}"));
            continue;
        };
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let id = message.get("id").and_then(Value::as_u64);
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        if method.is_empty() {
            // A response to one of our own requests.
            if let Some(id) = id {
                if let Some(sender) = state.pending.lock().unwrap().remove(&id) {
                    let _ = sender.send(message);
                }
            }
            continue;
        }
        match method.as_str() {
            "initialize" => {
                if let Some(id) = id {
                    reply(
                        &state,
                        id,
                        Ok(json!({
                            "protocolVersion": PROTOCOL_VERSION,
                            "commands": [{
                                "name": "pi-gpui-navigate",
                                "description": "Internal: used by Pi GPUI to move within the session tree"
                            }],
                            "events": [
                                "session_start",
                                "model_select",
                                "agent_settled",
                                "after_provider_response"
                            ]
                        })),
                    );
                }
            }
            "initialized" => {}
            "event" => {
                let state = state.clone();
                let _ = thread::spawn(move || handle_event(&state, id, params));
            }
            "command.run" => {
                let state = state.clone();
                let _ = thread::spawn(move || handle_command(&state, id, params));
            }
            "shutdown" => {
                if let Some(id) = id {
                    reply(&state, id, Ok(Value::Null));
                }
            }
            "$/cancelRequest" => {
                if let Some(id) = params.get("id").and_then(Value::as_u64) {
                    state.cancelled.lock().unwrap().insert(id);
                }
            }
            other => {
                if let Some(id) = id {
                    reply(&state, id, Err((-32601, format!("Unknown method {other}"))));
                }
            }
        }
    }
    // stdin closed: the host is shutting down.
}

fn handle_event(state: &Arc<State>, id: Option<u64>, params: Value) {
    let name = params["name"].as_str().unwrap_or_default();
    let event = params.get("event").cloned().unwrap_or(Value::Null);
    let ctx = params.get("ctx").cloned().unwrap_or(Value::Null);
    match name {
        "session_start" | "model_select" | "agent_settled" => publish(state, &ctx),
        "after_provider_response" => {
            let provider = ctx["model"]["provider"].as_str();
            let status = event["status"].as_u64();
            if let (Some(provider), Some(status)) = (provider, status)
                && (200..300).contains(&status)
            {
                let headers = event.get("headers").cloned().unwrap_or(json!({}));
                let parsed = parse_plan_limits(&headers);
                if !parsed.is_empty() {
                    *state.limits.lock().unwrap() = Some(PlanLimits {
                        provider: provider.to_string(),
                        limits: parsed,
                    });
                    publish(state, &ctx);
                }
            }
        }
        _ => {}
    }
    reply_if(state, id, Ok(Value::Null));
}

fn handle_command(state: &Arc<State>, id: Option<u64>, params: Value) {
    let name = params["name"].as_str().unwrap_or_default();
    if name != "pi-gpui-navigate" {
        reply_if(state, id, Err((-32601, format!("Unknown command {name}"))));
        return;
    }
    let args = params["args"].as_str().unwrap_or_default();
    let mut parts = args.trim().split_whitespace();
    let Some(target) = parts.next() else {
        reply_if(state, id, Ok(Value::Null));
        return;
    };
    let summarize = matches!(parts.next(), Some("summarize"));
    // Wait for the agent to settle before moving, as the TS bridge does.
    let _ = call(
        state,
        "pi.call",
        json!({"target": "ctx", "method": "waitForIdle", "args": []}),
    );
    let result = call(
        state,
        "pi.call",
        json!({
            "target": "ctx",
            "method": "navigateTree",
            "args": [target, {"summarize": summarize}]
        }),
    );
    match result {
        Ok(value) => reply_if(state, id, Ok(value)),
        Err(message) => {
            log_error(&message);
            reply_if(state, id, Err((-32000, message)));
        }
    }
}

/// Publish the usage details for the context popover, mirroring the TS
/// bridge's publish().
fn publish(state: &Arc<State>, ctx: &Value) {
    let model = ctx.get("model").cloned().unwrap_or(Value::Null);
    let Some(provider) = model["provider"].as_str() else {
        return;
    };
    let Some(model_id) = model["id"].as_str() else {
        return;
    };
    if ctx["hasUI"].as_bool() != Some(true) {
        return;
    }
    // The ctx snapshot strips promptCache; the registry's live model has it.
    let full_model = call(
        state,
        "pi.call",
        json!({
            "target": "ctx.modelRegistry",
            "method": "find",
            "args": [provider, model_id]
        }),
    )
    .ok();
    let Some(branch) = call(state, "session.getBranch", json!({})).ok() else {
        return;
    };
    let last = latest_assistant_usage(&branch);
    let mut touched_at = None;
    if let Some(last) = &last
        && last["provider"] == json!(provider)
        && last["model"] == json!(model_id)
    {
        touched_at = last["at"].as_u64();
        if let Some(entries) = branch.as_array() {
            for entry in entries {
                if entry["type"] != "usage"
                    || entry["kind"] != "cache_warm"
                    || entry["provider"] != json!(provider)
                {
                    continue;
                }
                if let Some(at) = parse_iso_ms(entry["timestamp"].as_str()) {
                    touched_at = Some(touched_at.map_or(at, |current| current.max(at)));
                }
            }
        }
    }
    let retention = if std::env::var("PI_CACHE_RETENTION").as_deref() == Ok("long") {
        "long"
    } else {
        "short"
    };
    let mut subscription = provider == "kimi-coding";
    if !subscription {
        subscription = call(
            state,
            "pi.call",
            json!({
                "target": "ctx.modelRegistry",
                "method": "isUsingOAuth",
                "args": [{"provider": provider, "id": model_id}]
            }),
        )
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    }
    let cache_seconds = full_model
        .as_ref()
        .and_then(|model| model["promptCache"].get(retention))
        .and_then(Value::as_u64);
    let limits = state
        .limits
        .lock()
        .unwrap()
        .as_ref()
        .filter(|limits| limits.provider == provider)
        .map(|limits| limits.limits.clone());
    let payload = json!({
        "subscription": subscription,
        "lastTurn": last.as_ref().and_then(|last| last["counts"].as_object()).cloned(),
        "cacheSeconds": cache_seconds,
        "cacheTouchedAt": touched_at,
        "limits": limits,
    });
    let _ = call(
        state,
        "ui.setStatus",
        json!({"key": STATUS_KEY, "text": payload.to_string()}),
    );
}

/// The last assistant message in the branch with usable usage, as the TS
/// bridge's latestAssistantUsage() computes it.
fn latest_assistant_usage(branch: &Value) -> Option<Value> {
    let entries = branch.as_array()?;
    for entry in entries.iter().rev() {
        if entry["type"] != "message" {
            continue;
        }
        let message = &entry["message"];
        if message["role"] != "assistant" {
            continue;
        }
        let stop = message["stopReason"].as_str().unwrap_or_default();
        if stop == "aborted" || stop == "error" {
            continue;
        }
        let usage = &message["usage"];
        let input = usage["input"].as_u64().unwrap_or(0);
        let output = usage["output"].as_u64().unwrap_or(0);
        let cache_read = usage["cacheRead"].as_u64().unwrap_or(0);
        let cache_write = usage["cacheWrite"].as_u64().unwrap_or(0);
        if input + output + cache_read + cache_write == 0 {
            continue;
        }
        return Some(json!({
            "counts": {
                "input": input,
                "output": output,
                "cacheRead": cache_read,
                "cacheWrite": cache_write
            },
            "provider": message["provider"],
            "model": message["model"],
            "at": message["timestamp"]
        }));
    }
    None
}

/// Plan limits from provider response headers, mirroring the TS bridge's
/// parsePlanLimits().
fn parse_plan_limits(raw: &Value) -> Vec<Value> {
    let mut headers: HashMap<String, String> = HashMap::new();
    if let Some(object) = raw.as_object() {
        for (key, value) in object {
            if let Some(text) = value.as_str() {
                headers.insert(key.to_lowercase(), text.to_string());
            }
        }
    }
    let number = |name: &str| -> Option<f64> {
        headers.get(name).and_then(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return None;
            }
            let parsed: f64 = trimmed.parse().ok()?;
            parsed.is_finite().then_some(parsed)
        })
    };
    let mut limits = Vec::new();
    for slot in ["primary", "secondary"] {
        let window_minutes = number(&format!("x-codex-{slot}-window-minutes"));
        let used_percent = number(&format!("x-codex-{slot}-used-percent"));
        let Some(window_minutes) = window_minutes else {
            continue;
        };
        if window_minutes == 0.0 {
            continue;
        }
        let Some(used_percent) = used_percent else {
            continue;
        };
        let reset_at = number(&format!("x-codex-{slot}-reset-at"));
        let reset_after = number(&format!("x-codex-{slot}-reset-after-seconds"));
        let resets_at = reset_at
            .filter(|value| *value != 0.0)
            .map(|value| value * 1000.0)
            .or_else(|| reset_after.map(|value| now_ms() as f64 + value * 1000.0));
        limits.push(json!({
            "windowMinutes": window_minutes,
            "usedPercent": used_percent,
            "resetsAt": resets_at
        }));
    }
    for (slot, window_minutes) in [("5h", 300.0), ("7d", 10080.0)] {
        let utilization = number(&format!("anthropic-ratelimit-unified-{slot}-utilization"));
        let Some(utilization) = utilization else {
            continue;
        };
        let reset = number(&format!("anthropic-ratelimit-unified-{slot}-reset"));
        limits.push(json!({
            "windowMinutes": window_minutes,
            "usedPercent": utilization * 100.0,
            "resetsAt": reset.map(|value| value * 1000.0)
        }));
    }
    limits
}

/// Milliseconds for an ISO 8601 date-time (`Z`, offset, or no zone as UTC),
/// like `Date.parse`. Ported from pi-rust's session::ids::parse_iso.
fn parse_iso_ms(text: Option<&str>) -> Option<u64> {
    let text = text?.trim();
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    if text.as_bytes().get(4) != Some(&b'-') || text.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    let mut millis = days_from_civil(year, month, day) * 86_400_000;
    let rest = &text[10..];
    if rest.is_empty() {
        return u64::try_from(millis).ok();
    }
    let rest = rest.strip_prefix(['T', ' '])?;
    let (hour, minute) = (rest.get(0..2)?.parse::<i64>().ok()?, rest.get(3..5)?.parse::<i64>().ok()?);
    let mut rest = &rest[5..];
    let mut seconds = 0;
    if let Some(after) = rest.strip_prefix(':') {
        seconds = after.get(0..2)?.parse::<i64>().ok()?;
        rest = &after[2..];
    }
    let mut fraction = 0;
    if let Some(after) = rest.strip_prefix('.') {
        let digits = after.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(after.len());
        let padded = format!("{:0<3}", &after[..digits.min(3)]);
        fraction = padded.parse::<i64>().ok()?;
        rest = &after[digits..];
    }
    millis += ((hour * 60 + minute) * 60 + seconds) * 1000 + fraction;
    let offset = match rest {
        "" | "Z" | "z" => 0,
        zone => {
            let sign = match zone.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let zone = zone[1..].replace(':', "");
            let hours = zone.get(0..2)?.parse::<i64>().ok()?;
            let minutes = zone.get(2..4).map_or(Some(0), |text| text.parse::<i64>().ok())?;
            sign * (hours * 60 + minutes) * 60_000
        }
    };
    u64::try_from(millis - offset).ok()
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm), as
/// used by pi-rust.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Send a request to the host and wait for its response.
fn call(state: &Arc<State>, method: &str, params: Value) -> Result<Value, String> {
    let mut next = state.next_id.lock().unwrap();
    *next += 1;
    let id = *next;
    drop(next);
    let (sender, receiver) = mpsc::channel();
    state.pending.lock().unwrap().insert(id, sender);
    let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
    let mut stdout = state.stdout.lock().unwrap();
    if let Err(error) = writeln!(stdout, "{line}") {
        state.pending.lock().unwrap().remove(&id);
        return Err(format!("write to host failed: {error}"));
    }
    if let Err(error) = stdout.flush() {
        state.pending.lock().unwrap().remove(&id);
        return Err(format!("flush to host failed: {error}"));
    }
    match receiver.recv_timeout(REQUEST_TIMEOUT) {
        Ok(response) => {
            if let Some(error) = response.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("host call failed")
                    .to_string();
                return Err(message);
            }
            Ok(response.get("result").cloned().unwrap_or(Value::Null))
        }
        Err(_) => {
            state.pending.lock().unwrap().remove(&id);
            Err(format!("timed out waiting for {method}"))
        }
    }
}

/// Answer a host request, or with -32800 if the host cancelled it meanwhile.
fn reply(state: &Arc<State>, id: u64, result: Result<Value, (i64, String)>) {
    let message = if state.cancelled.lock().unwrap().remove(&id) {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32800, "message": "Cancelled"}})
    } else {
        match result {
            Ok(value) => json!({"jsonrpc": "2.0", "id": id, "result": value}),
            Err((code, message)) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": code, "message": message}
            }),
        }
    };
    let line = message.to_string();
    let mut stdout = state.stdout.lock().unwrap();
    if let Err(error) = writeln!(stdout, "{line}") {
        log_error(&format!("write to host failed: {error}"));
    }
    let _ = stdout.flush();
}

fn reply_if(state: &Arc<State>, id: Option<u64>, result: Result<Value, (i64, String)>) {
    if let Some(id) = id {
        reply(state, id, result);
    }
}
