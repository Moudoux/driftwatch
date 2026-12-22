//! The MCP tools. Each answers only for the machines and containers in the
//! key's scope; what isn't in it is answered as if it didn't exist.

use std::collections::BTreeMap;

use futures_util::future::join_all;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::Caller;
use super::keys::Permissions;
use crate::control::App;
use crate::control::db::now;
use crate::control::machines::MachineView;
use crate::docker::{MAX_RANGE_LINES, now_micros};
use crate::filter::{self, Exclude, FilterSpec, Streams, glob_match, valid_glob};
use crate::model::{ContainerInfo, LogRange, RangeQuery, StreamKind};

const DEFAULT_LINES: u64 = 200;
const MAX_LINES: u64 = 2000;
const DEFAULT_MATCHES: u64 = 100;
const MAX_MATCHES: u64 = 1000;
const MAX_SEARCH_CONTAINERS: usize = 20;
/// Longest line returned to the agent.
const MAX_LINE: usize = 4000;

/// A failure, given to the agent as `isError` with this text.
#[derive(Debug)]
struct ToolError(String);

fn err<T>(msg: impl Into<String>) -> Result<T, ToolError> {
    Err(ToolError(msg.into()))
}

/// The answer, and a line for the key's activity log.
type ToolResult = Result<(Value, String), ToolError>;

fn tool(name: &str, title: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        },
        "annotations": { "readOnlyHint": true, "openWorldHint": false },
    })
}

const TIME_HELP: &str =
    "RFC 3339 (2026-12-19T10:00:00Z), Unix seconds, or relative to now: 30s, 15m, 2h, 1d.";

pub fn names(perms: &Permissions) -> Vec<&'static str> {
    let mut n = vec!["list_machines", "list_containers"];
    if perms.logs {
        n.extend(["get_logs", "search_logs"]);
    }
    if perms.usage {
        n.push("get_usage");
    }
    if perms.notifications {
        n.push("list_notifications");
    }
    n
}

pub fn list(perms: &Permissions) -> Vec<Value> {
    let machine = json!({ "type": "string", "description": "A machine id from list_machines." });
    let stream = json!({
        "type": "string", "enum": ["any", "stdout", "stderr"],
        "description": "Only lines from this output stream. Default any.",
    });
    let since = json!({ "type": "string", "description": format!("Only lines at or after this time. {TIME_HELP}") });
    let until = json!({ "type": "string", "description": format!("Only lines before this time. {TIME_HELP}") });
    let mut out = vec![
        tool(
            "list_machines",
            "List machines",
            "Every machine in this key's scope: whether Driftwatch can reach it (and the error \
             if not), when it was last seen, its OS, CPUs, memory and Docker version, and how \
             many of its containers are running.",
            json!({}),
            &[],
        ),
        tool(
            "list_containers",
            "List containers",
            "The containers on one machine, or on every machine: name, image, state (running, \
             exited, restarting, ...), Docker's status text (uptime, exit code, health), compose \
             project and service, and when it was created.",
            json!({ "machine": { "type": "string", "description": "A machine id; leave out for every machine." } }),
            &[],
        ),
    ];
    if perms.logs {
        out.push(tool(
            "get_logs",
            "Read logs",
            "The newest log lines of one container, oldest first, optionally in a time range. \
             Each line is `<time> [stderr] <message>`; stdout lines have no marker.",
            json!({
                "machine": machine,
                "container": { "type": "string", "description": "A container name from list_containers." },
                "lines": { "type": "integer", "minimum": 1, "maximum": MAX_LINES, "description": format!("How many of the newest lines. Default {DEFAULT_LINES}.") },
                "since": since,
                "until": until,
                "stream": stream,
            }),
            &["machine", "container"],
        ));
        out.push(tool(
            "search_logs",
            "Search logs",
            "Finds log lines containing a text (or matching a regular expression) in one or \
             more containers of a machine, in a time range (default: the last hour). Returns \
             the newest matches across them, oldest first, as `<time> <container> [stderr] \
             <message>`, and how many matched in each container. Searching is done on the \
             machine, so long ranges of busy containers may stop early: `incomplete` lists \
             those, with how far they got.",
            json!({
                "machine": machine,
                "containers": {
                    "type": "array", "items": { "type": "string" }, "maxItems": MAX_SEARCH_CONTAINERS,
                    "description": format!("Container names, or patterns with * and ?. Default: every container in scope (at most {MAX_SEARCH_CONTAINERS}).")
                },
                "pattern": { "type": "string", "description": "The text to look for. Case-insensitive unless case_sensitive." },
                "regex": { "type": "boolean", "description": "pattern (and exclude) are regular expressions (Rust regex syntax). Default false." },
                "case_sensitive": { "type": "boolean", "description": "Default false." },
                "exclude": {
                    "type": "array", "items": { "type": "string" }, "maxItems": filter::MAX_EXCLUDES,
                    "description": "Skip lines that also contain (or, with regex, match) any of these. Same regex and case_sensitive as pattern."
                },
                "since": since,
                "until": until,
                "stream": stream,
                "limit": { "type": "integer", "minimum": 1, "maximum": MAX_MATCHES, "description": format!("How many of the newest matches. Default {DEFAULT_MATCHES}.") },
            }),
            &["machine", "pattern"],
        ));
    }
    if perms.usage {
        out.push(tool(
            "get_usage",
            "Machine and container usage",
            "CPU (percent of one core per 100), memory, disk and network use of a machine, \
             and CPU, memory and network of each running container, measured now over about \
             a second (or from the open web UI).",
            json!({ "machine": machine }),
            &["machine"],
        ));
    }
    if perms.notifications {
        out.push(tool(
            "list_notifications",
            "Notification rules and history",
            "The notification rules (what Driftwatch tells the user about through Switchboard) \
             and the latest notifications sent, newest first, with whether each was delivered. \
             Useful to see what went wrong and when. Alerts about the hosts themselves \
             (logins, updates, services) are left out.",
            json!({ "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "How many notifications. Default 30." } }),
            &[],
        ));
    }
    out
}

pub async fn call(app: &App, caller: &Caller, name: &str, args: &Value) -> Option<Value> {
    let args = match args {
        Value::Object(m) => m.clone(),
        Value::Null => Map::new(),
        _ => return Some(error_result("The arguments must be an object.")),
    };
    if !names(&caller.perms).contains(&name) {
        return None;
    }
    let p = &caller.perms;
    let out = match name {
        "list_machines" => list_machines(app, p).await,
        "list_containers" => list_containers(app, p, &args).await,
        "get_logs" => get_logs(app, p, &args).await,
        "search_logs" => search_logs(app, p, &args).await,
        "get_usage" => get_usage(app, p, &args).await,
        "list_notifications" => list_notifications(app, &args),
        _ => return None,
    };
    let (ok, summary) = match &out {
        Ok((_, s)) => (true, s.clone()),
        Err(ToolError(e)) => (false, e.clone()),
    };
    tracing::info!(key_id = caller.key_id, tool = name, ok, "MCP tool call");
    if let Err(e) = app.db.insert_mcp_audit(caller.key_id, name, ok, &summary) {
        tracing::warn!("couldn't record an MCP call: {e:#}");
    }
    Some(match out {
        Ok((v, _)) => json!({
            "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }],
            "structuredContent": v,
            "isError": false,
        }),
        Err(ToolError(msg)) => error_result(&msg),
    })
}

fn error_result(msg: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": msg }], "isError": true })
}

// ---- arguments ----

fn string<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => err(format!("{key} must be a string.")),
    }
}

fn required<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, ToolError> {
    string(args, key)?
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ToolError(format!("{key} is required.")))
}

fn flag(args: &Map<String, Value>, key: &str) -> Result<bool, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => err(format!("{key} must be true or false.")),
    }
}

fn count(args: &Map<String, Value>, key: &str, default: u64, max: u64) -> Result<u64, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => match v.as_u64() {
            Some(n) if (1..=max).contains(&n) => Ok(n),
            _ => err(format!("{key} must be a whole number from 1 to {max}.")),
        },
    }
}

fn streams(args: &Map<String, Value>) -> Result<Streams, ToolError> {
    match string(args, "stream")? {
        None | Some("any") => Ok(Streams::Any),
        Some("stdout") => Ok(Streams::Stdout),
        Some("stderr") => Ok(Streams::Stderr),
        Some(_) => err("stream must be any, stdout or stderr."),
    }
}

/// A time as Unix microseconds.
fn parse_time(raw: &str, now_us: i64) -> Result<i64, ToolError> {
    let s = raw.trim();
    if s.is_empty() {
        return err(format!("A time is empty. {TIME_HELP}"));
    }
    if s == "now" {
        return Ok(now_us);
    }
    if let Ok(t) = OffsetDateTime::parse(s, &Rfc3339) {
        return Ok((t.unix_timestamp_nanos() / 1000) as i64);
    }
    if let Ok(secs) = s.parse::<i64>() {
        return Ok(secs.saturating_mul(1_000_000));
    }
    let unit = s.chars().last().unwrap_or(' ');
    let n: Option<i64> = s[..s.len() - unit.len_utf8()].trim().parse().ok();
    let secs = match (n, unit) {
        (Some(n), 's') => n,
        (Some(n), 'm') => n * 60,
        (Some(n), 'h') => n * 3600,
        (Some(n), 'd') => n * 86_400,
        (Some(n), 'w') => n * 7 * 86_400,
        _ => {
            return err(format!(
                "Can't read the time \"{}\". {TIME_HELP}",
                crate::control::notify::shorten(s, 40)
            ));
        }
    };
    Ok(now_us - secs.max(0) * 1_000_000)
}

/// RFC 3339 in UTC with microseconds, always six digits so lines align.
fn iso(micros: i64) -> String {
    let whole = iso_secs(micros.div_euclid(1_000_000));
    match whole.strip_suffix('Z') {
        Some(base) => format!("{base}.{:06}Z", micros.rem_euclid(1_000_000)),
        None => whole,
    }
}

/// RFC 3339 in UTC, whole seconds.
fn iso_secs(secs: i64) -> String {
    OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_default()
}

/// The time range asked for, within what the key may read.
fn range(
    p: &Permissions,
    args: &Map<String, Value>,
    default_since: Option<i64>,
) -> Result<(Option<i64>, Option<i64>), ToolError> {
    let now_us = now_micros();
    let since = match string(args, "since")? {
        Some(s) => Some(parse_time(s, now_us)?),
        None => default_since,
    };
    let until = string(args, "until")?
        .map(|s| parse_time(s, now_us))
        .transpose()?;
    let since = match (since, p.oldest_log()) {
        (Some(s), Some(o)) => Some(s.max(o)),
        (s, o) => s.or(o),
    };
    if let (Some(s), Some(u)) = (since, until)
        && s >= u
    {
        return err("since must be before until.");
    }
    Ok((since, until))
}

// ---- scope ----

async fn machine_view(app: &App, p: &Permissions, id: &str) -> Result<MachineView, ToolError> {
    app.registry
        .views()
        .await
        .into_iter()
        .find(|m| m.id == id && p.machine(&m.id))
        .ok_or_else(|| {
            ToolError(format!(
                "There is no machine \"{}\". list_machines gives the ids.",
                crate::control::notify::shorten(id, 64)
            ))
        })
}

fn visible<'a>(p: &Permissions, m: &'a MachineView) -> impl Iterator<Item = &'a ContainerInfo> {
    m.status
        .containers
        .iter()
        .filter(move |c| p.container(&c.name))
}

fn find_container<'a>(
    p: &Permissions,
    m: &'a MachineView,
    name: &str,
) -> Result<&'a ContainerInfo, ToolError> {
    visible(p, m)
        .find(|c| c.name == name || (name.len() >= 12 && c.id.starts_with(name)))
        .ok_or_else(|| {
            ToolError(format!(
                "There is no container \"{}\" on {}. list_containers gives the names.",
                crate::control::notify::shorten(name, 64),
                m.id
            ))
        })
}

fn container_json(c: &ContainerInfo) -> Value {
    json!({
        "name": c.name,
        "image": c.image,
        "state": c.state,
        "status": c.status,
        "project": c.project,
        "service": c.service,
        "created": iso_secs(c.created),
    })
}

fn line_text(t: i64, container: Option<&str>, s: StreamKind, m: &str) -> String {
    let m = crate::control::notify::shorten(m, MAX_LINE);
    let err = if s == StreamKind::Stderr {
        "[stderr] "
    } else {
        ""
    };
    match container {
        Some(c) => format!("{} {c} {err}{m}", iso(t)),
        None => format!("{} {err}{m}", iso(t)),
    }
}

// ---- tools ----

async fn list_machines(app: &App, p: &Permissions) -> ToolResult {
    let machines: Vec<Value> = app
        .registry
        .views()
        .await
        .iter()
        .filter(|m| p.machine(&m.id))
        .map(|m| {
            let s = &m.status;
            let containers: Vec<&ContainerInfo> = visible(p, m).collect();
            json!({
                "id": m.id,
                "name": m.name,
                "kind": m.kind,
                "online": s.online,
                "error": s.error,
                "lastSeen": s.last_seen.map(iso_secs),
                "latencyMs": s.latency_ms,
                "host": s.info.as_ref().map(|i| json!({
                    "hostname": i.hostname,
                    "os": i.os,
                    "arch": i.arch,
                    "cpus": i.cpus,
                    "cpuModel": i.cpu_model,
                    "memoryBytes": i.mem_total,
                    "dockerVersion": i.docker_version,
                    "driftwatchVersion": i.version,
                })),
                "containers": containers.len(),
                "running": containers.iter().filter(|c| c.state == "running").count(),
            })
        })
        .collect();
    let n = machines.len();
    Ok((json!({ "machines": machines }), format!("{n} machines")))
}

async fn list_containers(app: &App, p: &Permissions, args: &Map<String, Value>) -> ToolResult {
    let one = string(args, "machine")?;
    let views = match one {
        Some(id) => vec![machine_view(app, p, id).await?],
        None => app
            .registry
            .views()
            .await
            .into_iter()
            .filter(|m| p.machine(&m.id))
            .collect(),
    };
    let mut total = 0;
    let machines: Vec<Value> = views
        .iter()
        .map(|m| {
            let list: Vec<Value> = visible(p, m).map(container_json).collect();
            total += list.len();
            json!({
                "machine": m.id,
                "online": m.status.online,
                "note": (!m.status.online).then_some("Unreachable: this is the list from when it was last seen."),
                "containers": list,
            })
        })
        .collect();
    Ok((
        json!({ "machines": machines }),
        format!("machine={} → {total} containers", one.unwrap_or("*")),
    ))
}

async fn get_logs(app: &App, p: &Permissions, args: &Map<String, Value>) -> ToolResult {
    let id = required(args, "machine")?;
    let name = required(args, "container")?;
    let lines = count(args, "lines", DEFAULT_LINES, MAX_LINES)?;
    let (since, until) = range(p, args, None)?;
    let view = machine_view(app, p, id).await?;
    let c = find_container(p, &view, name)?;
    let machine = app
        .registry
        .get(&view.id)
        .await
        .ok_or_else(|| ToolError("That machine was just removed.".into()))?;
    let q = RangeQuery {
        container: c.id.clone(),
        since,
        until,
        limit: lines as u32,
        filter: FilterSpec {
            streams: streams(args)?,
            ..Default::default()
        },
    };
    let r = machine
        .logs_range(&q)
        .await
        .map_err(|e| ToolError(format!("Couldn't read the logs: {e:#}")))?;
    let text: Vec<String> = r
        .lines
        .iter()
        .map(|l| line_text(l.t, None, l.s, &l.m))
        .collect();
    let n = text.len();
    Ok((
        json!({
            "machine": view.id,
            "container": c.name,
            "state": c.state,
            "since": since.map(iso),
            "until": until.map(iso),
            "lines": text,
            "complete": r.complete,
        }),
        format!("machine={} container={} → {n} lines", view.id, c.name),
    ))
}

async fn search_logs(app: &App, p: &Permissions, args: &Map<String, Value>) -> ToolResult {
    let id = required(args, "machine")?;
    let pattern = required(args, "pattern")?;
    let limit = count(args, "limit", DEFAULT_MATCHES, MAX_MATCHES)?;
    let regex = flag(args, "regex")?;
    let case_sensitive = flag(args, "case_sensitive")?;
    let exclude: Vec<String> = match args.get("exclude") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<_>>()
            .ok_or_else(|| ToolError("exclude must be a text or a list of texts.".into()))?,
        Some(_) => return err("exclude must be a text or a list of texts."),
    };
    let mut filter = FilterSpec {
        pattern: pattern.to_string(),
        regex,
        case_sensitive,
        exclude: exclude
            .into_iter()
            .map(|text| Exclude {
                text,
                regex,
                case_sensitive,
            })
            .collect(),
        streams: streams(args)?,
    };
    filter.validate().map_err(|e| ToolError(format!("{e:#}")))?;
    let (since, until) = range(p, args, Some(now_micros() - 3600 * 1_000_000))?;
    let view = machine_view(app, p, id).await?;

    let wanted: Option<Vec<String>> = match args.get("containers") {
        None | Some(Value::Null) => None,
        Some(Value::Array(a)) => Some(
            a.iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .filter(|l| !l.is_empty() && l.iter().all(|g| valid_glob(g)))
                .ok_or_else(|| {
                    ToolError("containers must be a list of container names or patterns.".into())
                })?,
        ),
        Some(_) => return err("containers must be a list of container names or patterns."),
    };
    let targets: Vec<&ContainerInfo> = visible(p, &view)
        .filter(|c| {
            wanted
                .as_ref()
                .is_none_or(|w| w.iter().any(|g| glob_match(g, &c.name)))
        })
        .collect();
    if targets.is_empty() {
        return err(format!(
            "No container on {} matches. list_containers gives the names.",
            view.id
        ));
    }
    if targets.len() > MAX_SEARCH_CONTAINERS {
        return err(format!(
            "That is {} containers; search at most {MAX_SEARCH_CONTAINERS} at a time (give containers).",
            targets.len()
        ));
    }
    let machine = app
        .registry
        .get(&view.id)
        .await
        .ok_or_else(|| ToolError("That machine was just removed.".into()))?;
    let reads = targets.iter().map(|c| {
        let q = RangeQuery {
            container: c.id.clone(),
            since,
            until,
            limit: (limit as u32).min(MAX_RANGE_LINES),
            filter: filter.clone(),
        };
        let machine = machine.clone();
        async move { machine.logs_range(&q).await }
    });
    let results: Vec<anyhow::Result<LogRange>> = join_all(reads).await;

    let mut lines: Vec<(i64, String)> = Vec::new();
    let mut matched = BTreeMap::new();
    let mut incomplete = Vec::new();
    let mut failed = BTreeMap::new();
    for (c, r) in targets.iter().zip(results) {
        match r {
            Ok(r) => {
                if r.matched > 0 {
                    matched.insert(c.name.clone(), r.matched);
                }
                if !r.complete {
                    incomplete.push(
                        json!({ "container": c.name, "searchedUntil": r.scanned_until.map(iso) }),
                    );
                }
                lines.extend(
                    r.lines
                        .iter()
                        .map(|l| (l.t, line_text(l.t, Some(&c.name), l.s, &l.m))),
                );
            }
            Err(e) => {
                failed.insert(c.name.clone(), format!("{e:#}"));
            }
        }
    }
    if !failed.is_empty() && failed.len() == targets.len() {
        let first = failed.values().next().cloned().unwrap_or_default();
        return err(format!("Couldn't read the logs: {first}"));
    }
    lines.sort_by_key(|(t, _)| *t);
    let skip = lines.len().saturating_sub(limit as usize);
    let lines: Vec<String> = lines.into_iter().skip(skip).map(|(_, l)| l).collect();
    let total: u64 = matched.values().sum();
    let n = lines.len();
    Ok((
        json!({
            "machine": view.id,
            "since": since.map(iso),
            "until": until.map(iso),
            "searched": targets.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            "matchedPerContainer": matched,
            "lines": lines,
            "incomplete": incomplete,
            "failed": failed,
        }),
        format!(
            "machine={} containers={} pattern={:?} → {total} matches, {n} returned",
            view.id,
            targets.len(),
            crate::control::notify::shorten(pattern, 80)
        ),
    ))
}

async fn get_usage(app: &App, p: &Permissions, args: &Map<String, Value>) -> ToolResult {
    let id = required(args, "machine")?;
    let view = machine_view(app, p, id).await?;
    if !view.status.online {
        return err(format!(
            "{} is unreachable: {}",
            view.id,
            view.status.error.as_deref().unwrap_or("no answer")
        ));
    }
    let stats = match view.status.stats.clone() {
        Some(s) => s,
        None => {
            let machine = app
                .registry
                .get(&view.id)
                .await
                .ok_or_else(|| ToolError("That machine was just removed.".into()))?;
            machine
                .usage_now()
                .await
                .map_err(|e| ToolError(format!("Couldn't measure the usage: {e:#}")))?
        }
    };
    let names: BTreeMap<&str, &str> = view
        .status
        .containers
        .iter()
        .map(|c| (c.id.as_str(), c.name.as_str()))
        .collect();
    let mut containers = BTreeMap::new();
    for (cid, s) in &stats.containers {
        let Some(name) = names.get(cid.as_str()) else {
            continue;
        };
        if !p.container(name) {
            continue;
        }
        containers.insert(
            *name,
            json!({
                "cpuPercent": s.cpu.map(round1),
                "memory": s.mem,
                "network": s.net,
                "networkOf": s.net_from.as_deref().and_then(|n| names.get(n)),
                "startedAt": s.started_at.map(iso_secs),
            }),
        );
    }
    let n = containers.len();
    Ok((
        json!({
            "machine": view.id,
            "cpuPercent": stats.cpu.map(round1),
            "cpus": view.status.info.as_ref().map(|i| i.cpus),
            "memory": stats.mem,
            "disk": stats.disk,
            "network": stats.net,
            "bootedAt": stats.booted_at.map(iso_secs),
            "containers": containers,
            "containersError": stats.containers_error,
            "note": "Bytes; network rates in bytes per second; cpuPercent is of one core, so it can reach cpus × 100.",
        }),
        format!("machine={} → {n} containers", view.id),
    ))
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn list_notifications(app: &App, args: &Map<String, Value>) -> ToolResult {
    let limit = count(args, "limit", 30, 100)?;
    let cur = app.notify.current();
    let rules: Vec<Value> = cur
        .rules
        .iter()
        // Host alerts aren't for MCP, nor is what they watch for.
        .filter(|r| !r.spec.kind.is_host())
        .map(|r| json!({ "id": r.id, "rule": r.spec }))
        .collect();
    let sent: Vec<Value> = app
        .db
        .notify_log(limit as i64, false)
        .map_err(|e| ToolError(format!("{e:#}")))?
        .into_iter()
        .map(|l| {
            json!({
                "at": iso_secs(l.at),
                "ruleId": l.rule_id,
                "title": l.title,
                "body": l.body,
                "priority": l.priority,
                "status": l.status,
                "error": l.code,
            })
        })
        .collect();
    let n = sent.len();
    Ok((
        json!({
            "switchboardConnected": cur.active(),
            "rules": rules,
            "sent": sent,
            "now": iso_secs(now()),
        }),
        format!("{} rules, {n} notifications", rules.len()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        let now = 1_766_140_000_000_000;
        assert_eq!(parse_time("now", now).unwrap(), now);
        assert_eq!(parse_time("15m", now).unwrap(), now - 900 * 1_000_000);
        assert_eq!(parse_time(" 2h ", now).unwrap(), now - 7200 * 1_000_000);
        assert_eq!(parse_time("1d", now).unwrap(), now - 86_400 * 1_000_000);
        assert_eq!(
            parse_time("1700000000", now).unwrap(),
            1_700_000_000_000_000
        );
        assert_eq!(
            parse_time("2026-12-19T10:00:00Z", now).unwrap(),
            1_797_674_400_000_000
        );
        for bad in ["", "yesterday", "5x", "m", "1.5h", "ö"] {
            assert!(parse_time(bad, now).is_err(), "{bad}");
        }
        assert_eq!(iso(1_797_674_400_000_000), "2026-12-19T10:00:00.000000Z");
        assert_eq!(iso(1_797_674_400_879_720), "2026-12-19T10:00:00.879720Z");
        assert_eq!(iso_secs(1_797_674_400), "2026-12-19T10:00:00Z");
    }

    #[test]
    fn log_history_limit() {
        let mut p = Permissions::parse(r#"{"machines":null,"containers":null,"logs":true}"#);
        let args: Map<String, Value> = serde_json::from_str(r#"{"since":"30d"}"#).unwrap();
        let (since, until) = range(&p, &args, None).unwrap();
        assert!(since.unwrap() < now_micros() - 29 * 86_400 * 1_000_000);
        assert_eq!(until, None);
        p.log_hours = Some(24);
        let (since, _) = range(&p, &args, None).unwrap();
        assert!(since.unwrap() >= now_micros() - 24 * 3600 * 1_000_000 - 5_000_000);
        let (since, _) = range(&p, &Map::new(), None).unwrap();
        assert!(since.is_some(), "no since still keeps to the limit");
        let bad: Map<String, Value> =
            serde_json::from_str(r#"{"since":"1h","until":"2h"}"#).unwrap();
        assert!(range(&p, &bad, None).is_err());
    }

    #[test]
    fn tools_follow_permissions() {
        let none = Permissions::parse(r#"{"machines":null,"containers":null}"#);
        assert_eq!(names(&none), ["list_machines", "list_containers"]);
        assert_eq!(list(&none).len(), 2);
        let all = Permissions::parse(
            r#"{"machines":null,"containers":null,"logs":true,"usage":true,"notifications":true}"#,
        );
        assert_eq!(names(&all).len(), 6);
        let listed: Vec<String> = list(&all)
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(listed, names(&all));
    }
}
