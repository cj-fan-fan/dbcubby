//! The three sources (1.9.0), each as "prepare" (build exactly what will be sent — the preview
//! shows this) and "send" (send it and read the answer as it arrives):
//!
//! - 本机 Claude Code: `claude -p` in an empty temporary directory, no tools (`--tools ""`),
//!   no MCP servers (`--strict-mcp-config` with an empty config), no user / local settings
//!   (`--setting-sources project`, so none of the owner's hooks or plugins), no saved session
//!   (`--no-session-persistence`), structured output (`--json-schema`), streamed
//!   (`--output-format stream-json --include-partial-messages`). The prompt goes in on stdin.
//! - Claude API: `POST /v1/messages` (`anthropic-version: 2026-10-21`), streamed; the system
//!   text and the database context carry `cache_control`; `output_config.format` gives the
//!   JSON; `stop_reason: "refusal"` is reported as such.
//! - OpenAI 兼容接口: `POST <base>/chat/completions`, streamed, `response_format` json_schema
//!   (retried without it when the server does not take it).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value as Json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::http::{post_json, SseParser, Url};
use super::prefs::{AiPrefs, SourceKind};
use crate::error::{DbError, DbResult};

pub const ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";
pub const ANTHROPIC_VERSION: &str = "2026-10-21";
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Output cap. Requests stream, so a large cap is safe (the claude-api skill: stream and start
/// at 64,000; `max_tokens` is a backstop, not a tuning knob). Answers are short in practice.
const MAX_TOKENS: u32 = 64000;
/// Retries after 429 / 529 / 5xx (on top of the first try).
const RETRIES: u32 = 2;
/// Longest `retry-after` honoured; a longer wait is reported as the error instead.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest a whole request may take.
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(300);

/// What one request is made of.
pub struct Request<'a> {
    pub system: &'a str,
    /// The database context: the same for follow-ups on the same tables (cached).
    pub context: &'a str,
    pub task: &'a str,
    pub schema: Json,
    /// The schema in words, for servers without structured output.
    pub json_hint: &'a str,
}

#[derive(Debug, Clone)]
enum Plan {
    Http {
        url: Url,
        /// Headers besides the key.
        headers: Vec<(&'static str, String)>,
        /// `x-api-key` / `Authorization: Bearer`.
        key_header: Option<&'static str>,
        body: Json,
        /// The Claude API body has `fallbacks`; dropped and retried if the API refuses it.
        fallbacks: bool,
        openai: bool,
    },
    Cli {
        program: PathBuf,
        args: Vec<String>,
        stdin: String,
    },
}

/// A request ready to go: exactly what will be sent, and how to show it.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub source: SourceKind,
    pub model: String,
    plan: Plan,
}

#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
}

/// What came back.
#[derive(Debug, Clone, Default)]
pub struct Done {
    /// The answer's text (the JSON object).
    pub text: String,
    pub usage: Usage,
    pub first_ms: Option<u64>,
    /// The model declined (`stop_reason: "refusal"`), with its explanation when given.
    pub refused: Option<String>,
    /// The model that answered, when the source says.
    pub model: Option<String>,
}

fn clean_model(s: &str) -> String {
    s.trim().to_owned()
}

/// Builds the request for `source`. `claude` is the program found / chosen for Claude Code.
pub fn prepare(
    prefs: &AiPrefs,
    source: SourceKind,
    claude: Option<PathBuf>,
    r: &Request<'_>,
) -> DbResult<Prepared> {
    match source {
        SourceKind::None => {
            Err(DbError::config(trs!(AI_NO_AI_SOURCE_CHOSEN_YET)).with_code("AI_NO_SOURCE"))
        }
        SourceKind::Anthropic => {
            let model = prefs.anthropic_model.clone();
            // Refusal fallbacks exist for Opus and Sonnet, not Haiku.
            let fallbacks = prefs.fallbacks && !model.contains("haiku");
            let mut body = json!({
                "model": model,
                "max_tokens": MAX_TOKENS,
                "stream": true,
                "system": [{"type": "text", "text": r.system, "cache_control": {"type": "ephemeral"}}],
                "messages": [{"role": "user", "content": [
                    {"type": "text", "text": r.context, "cache_control": {"type": "ephemeral"}},
                    {"type": "text", "text": r.task}
                ]}],
                "output_config": {"effort": prefs.effort, "format": {"type": "json_schema", "schema": r.schema}}
            });
            let mut headers = vec![("anthropic-version", ANTHROPIC_VERSION.to_owned())];
            if fallbacks {
                body["fallbacks"] = json!("default");
                headers.push(("anthropic-beta", FALLBACK_BETA.to_owned()));
            }
            Ok(Prepared {
                source,
                model: model.clone(),
                plan: Plan::Http {
                    url: Url::parse(ANTHROPIC_URL)?,
                    headers,
                    key_header: Some("x-api-key"),
                    body,
                    fallbacks,
                    openai: false,
                },
            })
        }
        SourceKind::OpenAi => {
            let model = clean_model(&prefs.openai_model);
            if model.is_empty() || prefs.openai_base_url.trim().is_empty() {
                return Err(
                    DbError::config(trs!(AI_OPENAI_COMPATIBLE_ENDPOINTS_ADDRESS_MODEL))
                        .with_code("AI_NO_SOURCE"),
                );
            }
            let url = Url::join(&prefs.openai_base_url, "chat/completions")?;
            let body = json!({
                "model": model,
                "stream": true,
                "stream_options": {"include_usage": true},
                "messages": [
                    {"role": "system", "content": format!("{}\n{}", r.system, r.json_hint)},
                    {"role": "user", "content": format!("{}\n\n{}", r.context, r.task)}
                ],
                "response_format": {"type": "json_schema", "json_schema": {"name": "answer", "strict": true, "schema": r.schema}}
            });
            Ok(Prepared {
                source,
                model,
                plan: Plan::Http {
                    url,
                    headers: Vec::new(),
                    key_header: Some("Authorization"),
                    body,
                    fallbacks: false,
                    openai: true,
                },
            })
        }
        SourceKind::ClaudeCode => {
            let program = claude.ok_or_else(|| {
                DbError::config(trs!(AI_CLAUDE_COMMAND_WASNT_FOUND))
                    .with_code("AI_NO_CLAUDE")
                    .with_hint(trs!(AI_INSTALL_CLAUDE_CODE_FIRST_CHOOSE))
            })?;
            let mut args: Vec<String> = [
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--tools",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
                "--no-session-persistence",
                "--setting-sources",
                "project",
                "--disable-slash-commands",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            if !prefs.claude_model.trim().is_empty() {
                args.push("--model".into());
                args.push(prefs.claude_model.trim().into());
            }
            args.push("--effort".into());
            args.push(prefs.effort.clone());
            args.push("--system-prompt".into());
            args.push(r.system.to_owned());
            args.push("--json-schema".into());
            args.push(r.schema.to_string());
            Ok(Prepared {
                source,
                model: if prefs.claude_model.trim().is_empty() {
                    trs!(AI_CLAUDE_CODE_DEFAULT_MODEL).into()
                } else {
                    prefs.claude_model.trim().into()
                },
                plan: Plan::Cli {
                    program,
                    args,
                    stdin: format!("{}\n\n{}", r.context, r.task),
                },
            })
        }
    }
}

impl Prepared {
    /// Exactly what goes out, for the preview and the log. Keys are never part of it.
    pub fn preview(&self) -> String {
        match &self.plan {
            Plan::Http {
                url,
                headers,
                key_header,
                body,
                ..
            } => http_preview(url, headers, *key_header, body),
            Plan::Cli {
                program,
                args,
                stdin,
            } => {
                let mut s = tr!(
                    AI_RUNS_EMPTY_TEMPORARY_FOLDER_PROGRAM,
                    program = crate::agent::clients::shell_quote(&program.display().to_string())
                );
                for a in args {
                    s.push(' ');
                    s.push_str(&crate::agent::clients::shell_quote(a));
                }
                s.push_str(trs!(AI_STANDARD_INPUT));
                s.push_str(stdin);
                s
            }
        }
    }

    /// Sends the request; `on_text` gets the answer text so far (each time more arrives).
    pub async fn send(
        &self,
        key: Option<&str>,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> DbResult<Done> {
        let mut sent = None;
        self.send_with(key, on_text, &mut sent).await
    }

    /// [`send`](Self::send), and `sent` gets what really went out last (the preview of the final
    /// attempt: a part the server refused is gone from it). Keys are never part of it.
    pub async fn send_with(
        &self,
        key: Option<&str>,
        on_text: &mut (dyn FnMut(&str) + Send),
        sent: &mut Option<String>,
    ) -> DbResult<Done> {
        let started = Instant::now();
        *sent = Some(self.preview());
        match &self.plan {
            Plan::Http {
                url,
                headers,
                key_header,
                body,
                fallbacks,
                openai,
            } => {
                let mut body = body.clone();
                let mut headers = headers.clone();
                let mut auth = Vec::new();
                if let (Some(h), Some(k)) = (key_header, key) {
                    // A key over plain HTTP is readable by anyone on the way. Only to this
                    // computer (a local model server); anywhere else it has to be HTTPS.
                    if !url.tls && !url.is_loopback() {
                        return Err(DbError::config(tr!(
                            AI_WONT_SEND_API_KEY_PLAIN,
                            host = url.host
                        ))
                        .with_code("AI_KEY_PLAIN_HTTP")
                        .with_hint(trs!(AI_CHANGE_ADDRESS_HTTPS_REMOVE_OPENAI)));
                    }
                    auth.push((
                        *h,
                        if *openai {
                            format!("Bearer {k}")
                        } else {
                            k.to_owned()
                        },
                    ));
                } else if !*openai {
                    return Err(DbError::config(trs!(AI_CLAUDE_API_KEY_ISNT_FILLED))
                        .with_code("AI_NO_KEY")
                        .with_hint(trs!(AI_FILL_API_KEY_SETTINGS_AI)));
                }
                let mut dropped = false;
                let mut tries = 0;
                loop {
                    *sent = Some(http_preview(url, &headers, *key_header, &body));
                    let bytes = serde_json::to_vec(&body)?;
                    let all: Vec<(&str, String)> = headers
                        .iter()
                        .cloned()
                        .chain(auth.iter().cloned())
                        .collect();
                    let mut resp = post_json(url, &all, &bytes, CONNECT_TIMEOUT).await?;
                    if resp.status != 200 {
                        let wait = retry_wait(resp.status, resp.header("retry-after"), tries);
                        let text = String::from_utf8_lossy(
                            &resp.body(256 * 1024).await.unwrap_or_default(),
                        )
                        .into_owned();
                        let msg = error_message(&text);
                        // Busy or briefly down (429, 529 overloaded, 5xx): wait as told, then again.
                        if let Some(wait) = wait {
                            tries += 1;
                            tokio::time::sleep(wait).await;
                            continue;
                        }
                        // A server that does not take one of the optional parts: once more without it.
                        if !dropped && resp.status == 400 {
                            let lower = msg.to_lowercase();
                            if *fallbacks && lower.contains("fallback") {
                                body.as_object_mut().map(|o| o.remove("fallbacks"));
                                headers.retain(|(k, _)| *k != "anthropic-beta");
                                dropped = true;
                                continue;
                            }
                            if *openai
                                && (lower.contains("response_format")
                                    || lower.contains("json_schema"))
                            {
                                body.as_object_mut().map(|o| o.remove("response_format"));
                                dropped = true;
                                continue;
                            }
                        }
                        return Err(http_error(self.source, resp.status, &msg));
                    }
                    return if *openai {
                        read_openai(&mut resp, started, on_text).await
                    } else {
                        read_anthropic(&mut resp, started, on_text).await
                    };
                }
            }
            Plan::Cli {
                program,
                args,
                stdin,
            } => run_claude(program, args, stdin, started, on_text).await,
        }
    }
}

/// How long to wait before trying again after `status`, or `None` to give up. `retry-after` is
/// honoured (seconds); without it 1 s, then 2 s.
fn retry_wait(status: u16, retry_after: Option<&str>, tries: u32) -> Option<Duration> {
    if tries >= RETRIES || !(status == 429 || status == 529 || (500..=599).contains(&status)) {
        return None;
    }
    let wait = match retry_after.and_then(|v| v.trim().parse::<f64>().ok()) {
        Some(s) if s >= 0.0 => Duration::from_secs_f64(s),
        _ => Duration::from_secs(1 << tries),
    };
    (wait <= MAX_RETRY_WAIT).then_some(wait)
}

/// The preview of an HTTP request: the texts first, readable; then the body exactly as sent.
fn http_preview(
    url: &Url,
    headers: &[(&'static str, String)],
    key_header: Option<&'static str>,
    body: &Json,
) -> String {
    let mut s = format!(
        "POST {}://{}:{}{}\n",
        if url.tls { "https" } else { "http" },
        url.host,
        url.port,
        url.path
    );
    for (k, v) in headers {
        s.push_str(&format!("{k}: {v}\n"));
    }
    if let Some(k) = key_header {
        s.push_str(&tr!(AI_K_KEY_KEYCHAIN_NOT_SHOWN, k));
    }
    let text_of = |v: &Json| -> String {
        match v {
            Json::String(t) => t.clone(),
            Json::Array(blocks) => blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Json::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    };
    if let Some(sys) = body.get("system") {
        s.push_str(&format!("\n=== system ===\n{}\n", text_of(sys)));
    }
    for m in body
        .get("messages")
        .and_then(Json::as_array)
        .into_iter()
        .flatten()
    {
        let role = m.get("role").and_then(Json::as_str).unwrap_or("?");
        s.push_str(&format!(
            "\n=== {role} ===\n{}\n",
            m.get("content").map(text_of).unwrap_or_default()
        ));
    }
    s.push_str(trs!(AI_REQUEST_BODY_JSON_SENT));
    s.push_str(&serde_json::to_string_pretty(body).unwrap_or_default());
    s
}

fn error_message(body: &str) -> String {
    let v: Json = serde_json::from_str(body).unwrap_or(Json::Null);
    let m = v
        .pointer("/error/message")
        .or_else(|| v.get("message"))
        .or_else(|| v.get("error"))
        .and_then(Json::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| body.chars().take(400).collect());
    m.trim().to_owned()
}

fn http_error(source: SourceKind, status: u16, msg: &str) -> DbError {
    let (text, hint) = match status {
        401 | 403 => (
            trs!(AI_AUTHENTICATION_FAILED_API_KEY_WRONG),
            Some(trs!(AI_CHECK_API_KEY_SETTINGS_AI)),
        ),
        404 => (
            trs!(AI_ADDRESS_MODEL_NAME_WRONG),
            Some(trs!(AI_CHECK_ADDRESS_MODEL_NAME)),
        ),
        413 => (
            trs!(AI_CONTENT_SENT_TOO_LARGE),
            Some(trs!(AI_LOWER_NUMBER_TABLES_SENT_AI)),
        ),
        429 => (
            trs!(AI_TOO_MANY_REQUESTS_QUOTA_USED),
            Some(trs!(AI_TRY_AGAIN_LATER)),
        ),
        500..=599 => (
            trs!(AI_AI_SERVICE_TEMPORARILY_UNAVAILABLE),
            Some(trs!(AI_TRY_AGAIN_LATER)),
        ),
        _ => (trs!(AI_REQUEST_FAILED), None),
    };
    let mut e = DbError::connection(tr!(AI_TEXT_SOURCE_STATUS, text, source = source.label(), status))
        .with_detail(msg.to_owned())
        .with_code(format!("AI_HTTP_{status}"));
    if let Some(h) = hint {
        e = e.with_hint(h);
    }
    e
}

fn ms_since(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}

fn num(v: &Json, p: &str) -> Option<u64> {
    v.pointer(p).and_then(Json::as_u64)
}

async fn read_anthropic(
    resp: &mut super::http::Response,
    started: Instant,
    on_text: &mut (dyn FnMut(&str) + Send),
) -> DbResult<Done> {
    let mut sse = SseParser::default();
    let mut done = Done::default();
    let mut text_block = false;
    let mut stop_reason: Option<String> = None;
    let mut stop_details: Option<Json> = None;
    loop {
        let chunk = resp.chunk().await?;
        let events = match &chunk {
            Some(c) => sse.push(c),
            None => sse.finish().into_iter().collect(),
        };
        for (_, data) in events {
            let v: Json = match serde_json::from_str(&data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            match v.get("type").and_then(Json::as_str).unwrap_or("") {
                "message_start" => {
                    done.model = v
                        .pointer("/message/model")
                        .and_then(Json::as_str)
                        .map(str::to_owned);
                    done.usage.input_tokens = num(&v, "/message/usage/input_tokens");
                    done.usage.cache_read_tokens =
                        num(&v, "/message/usage/cache_read_input_tokens");
                    done.usage.cache_write_tokens =
                        num(&v, "/message/usage/cache_creation_input_tokens");
                }
                "content_block_start" => {
                    let t = v
                        .pointer("/content_block/type")
                        .and_then(Json::as_str)
                        .unwrap_or("");
                    text_block = t == "text";
                    if t == "fallback" {
                        // Another model takes over. Kept, not cleared: per the claude-api skill
                        // (shared/model-migration.md, refusal section, "Streaming"), streamed
                        // content is never invalidated — a mid-stream fallback "keeps the
                        // partial, marks the boundary with the block, and continues", the
                        // partial's text being the fallback model's continuation context. So the
                        // answer is the partial plus what follows (before any output, the
                        // partial is empty). A refusal without fallback still ends in
                        // stop_reason "refusal" and the partial is then dropped.
                        if let Some(m) = v.pointer("/content_block/to/model").and_then(Json::as_str)
                        {
                            done.model = Some(m.to_owned());
                        }
                    }
                }
                "content_block_delta" => {
                    if text_block
                        && v.pointer("/delta/type").and_then(Json::as_str) == Some("text_delta")
                    {
                        if let Some(t) = v.pointer("/delta/text").and_then(Json::as_str) {
                            if done.first_ms.is_none() {
                                done.first_ms = Some(ms_since(started));
                            }
                            done.text.push_str(t);
                            on_text(&done.text);
                        }
                    }
                }
                "message_delta" => {
                    if let Some(r) = v.pointer("/delta/stop_reason").and_then(Json::as_str) {
                        stop_reason = Some(r.to_owned());
                    }
                    if let Some(d) = v.pointer("/delta/stop_details").filter(|d| !d.is_null()) {
                        stop_details = Some(d.clone());
                    }
                    if let Some(n) = num(&v, "/usage/output_tokens") {
                        done.usage.output_tokens = Some(n);
                    }
                }
                "error" => {
                    let msg = v
                        .pointer("/error/message")
                        .and_then(Json::as_str)
                        .unwrap_or(trs!(AI_UNKNOWN_ERROR));
                    let kind = v
                        .pointer("/error/type")
                        .and_then(Json::as_str)
                        .unwrap_or("");
                    return Err(
                        DbError::connection(tr!(AI_CLAUDE_API_FAILED_MIDWAY_MSG, msg))
                            .with_code(format!("AI_STREAM_{kind}")),
                    );
                }
                _ => {}
            }
        }
        if chunk.is_none() {
            break;
        }
    }
    if stop_reason.as_deref() == Some("refusal") {
        let why = stop_details
            .as_ref()
            .and_then(|d| {
                d.get("explanation")
                    .and_then(Json::as_str)
                    .map(str::to_owned)
            })
            .or_else(|| {
                stop_details.as_ref().and_then(|d| {
                    d.get("category")
                        .and_then(Json::as_str)
                        .map(|c| tr!(AI_TYPE_C, c))
                })
            })
            .unwrap_or_default();
        done.refused = Some(why);
    } else if stop_reason.as_deref() == Some("max_tokens")
        && super::answer::parse_object(&done.text).is_none()
    {
        return Err(
            DbError::connection(trs!(AI_ANSWER_WAS_TOO_LONG_GOT)).with_code("AI_MAX_TOKENS")
        );
    } else if stop_reason.is_none() {
        return Err(DbError::connection(trs!(AI_CLAUDE_API_ANSWER_DIDNT_END)));
    }
    Ok(done)
}

async fn read_openai(
    resp: &mut super::http::Response,
    started: Instant,
    on_text: &mut (dyn FnMut(&str) + Send),
) -> DbResult<Done> {
    let mut sse = SseParser::default();
    let mut done = Done::default();
    let mut finished = false;
    let streaming = resp
        .header("content-type")
        .is_some_and(|c| c.contains("event-stream"));
    if !streaming {
        // A server that ignored `stream`: one JSON body.
        let body = resp.body(8 * 1024 * 1024).await?;
        let v: Json = serde_json::from_slice(&body)
            .map_err(|_| DbError::connection(trs!(AI_SERVER_DIDNT_RETURN_JSON)).with_code("AI_NOT_JSON"))?;
        done.text = v
            .pointer("/choices/0/message/content")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        done.first_ms = Some(ms_since(started));
        done.usage.input_tokens = num(&v, "/usage/prompt_tokens");
        done.usage.output_tokens = num(&v, "/usage/completion_tokens");
        done.model = v.get("model").and_then(Json::as_str).map(str::to_owned);
        on_text(&done.text);
        return Ok(done);
    }
    loop {
        let chunk = resp.chunk().await?;
        let events = match &chunk {
            Some(c) => sse.push(c),
            None => sse.finish().into_iter().collect(),
        };
        for (_, data) in events {
            if data.trim() == "[DONE]" {
                finished = true;
                continue;
            }
            let v: Json = match serde_json::from_str(&data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Some(e) = v.get("error") {
                return Err(DbError::connection(tr!(
                    AI_MODEL_SERVICE_FAILED_MESSAGE,
                    message = e
                        .get("message")
                        .and_then(Json::as_str)
                        .unwrap_or(&e.to_string())
                )));
            }
            if done.model.is_none() {
                done.model = v.get("model").and_then(Json::as_str).map(str::to_owned);
            }
            if let Some(t) = v.pointer("/choices/0/delta/content").and_then(Json::as_str) {
                if !t.is_empty() {
                    if done.first_ms.is_none() {
                        done.first_ms = Some(ms_since(started));
                    }
                    done.text.push_str(t);
                    on_text(&done.text);
                }
            }
            if v.pointer("/choices/0/finish_reason")
                .and_then(Json::as_str)
                .is_some()
            {
                finished = true;
            }
            if let Some(n) = num(&v, "/usage/prompt_tokens") {
                done.usage.input_tokens = Some(n);
            }
            if let Some(n) = num(&v, "/usage/completion_tokens") {
                done.usage.output_tokens = Some(n);
            }
        }
        if chunk.is_none() {
            break;
        }
    }
    if !finished && done.text.is_empty() {
        return Err(DbError::connection(trs!(
            AI_MODEL_SERVICES_ANSWER_DIDNT_END
        )));
    }
    Ok(done)
}

/// Environment for `claude`: only what it needs to find its login and write temporary files.
pub fn claude_env() -> Vec<(String, String)> {
    ["HOME", "USER", "LOGNAME", "TMPDIR", "LANG", "PATH"]
        .iter()
        .chain(crate::platform::CHILD_ENV)
        .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
        .collect()
}

async fn run_claude(
    program: &PathBuf,
    args: &[String],
    stdin: &str,
    started: Instant,
    on_text: &mut (dyn FnMut(&str) + Send),
) -> DbResult<Done> {
    // An empty directory of its own: no CLAUDE.md, no project settings, nothing to read.
    let dir = std::env::temp_dir().join(format!("dbc-ai-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir)?;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let mut cmd = tokio::process::Command::new(program);
    crate::platform::no_window(cmd.as_std_mut());
    cmd.current_dir(&dir)
        .env_clear()
        .envs(claude_env())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| DbError::config(tr!(AI_COULDNT_RUN_CLAUDE_E, e)).with_code("AI_NO_CLAUDE"))?;
    if let Some(mut w) = child.stdin.take() {
        w.write_all(stdin.as_bytes()).await?;
        drop(w);
    }
    let mut stderr = child.stderr.take();
    let err_task = crate::i18n::spawn(async move {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.take(64 * 1024).read_to_string(&mut s).await;
        }
        s
    });
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| DbError::internal(trs!(AI_CLAUDE_GAVE_NO_OUTPUT)))?;
    let mut lines = BufReader::new(stdout).lines();
    let mut done = Done::default();
    let mut partial = String::new();
    let mut result: Option<Json> = None;
    let mut stop_reason: Option<String> = None;
    while let Some(line) = lines.next_line().await? {
        let v: Json = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        match v.get("type").and_then(Json::as_str).unwrap_or("") {
            "stream_event" => {
                let e = &v["event"];
                match e.get("type").and_then(Json::as_str).unwrap_or("") {
                    "message_start" => {
                        done.model = e
                            .pointer("/message/model")
                            .and_then(Json::as_str)
                            .map(str::to_owned);
                    }
                    "content_block_delta" => {
                        let piece = match e.pointer("/delta/type").and_then(Json::as_str) {
                            // Structured output arrives as the input of its StructuredOutput tool.
                            Some("input_json_delta") => {
                                e.pointer("/delta/partial_json").and_then(Json::as_str)
                            }
                            Some("text_delta") => e.pointer("/delta/text").and_then(Json::as_str),
                            _ => None,
                        };
                        if let Some(p) = piece.filter(|p| !p.is_empty()) {
                            if done.first_ms.is_none() {
                                done.first_ms = Some(ms_since(started));
                            }
                            partial.push_str(p);
                            on_text(&partial);
                        }
                    }
                    "content_block_start" => {
                        // A new block: text written before the structured output is not the answer.
                        if e.pointer("/content_block/name").and_then(Json::as_str)
                            == Some("StructuredOutput")
                        {
                            partial.clear();
                        }
                    }
                    "message_delta" => {
                        if let Some(r) = e.pointer("/delta/stop_reason").and_then(Json::as_str) {
                            stop_reason = Some(r.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            "result" => result = Some(v),
            _ => {}
        }
    }
    let status = child.wait().await?;
    let err_text = err_task.await.unwrap_or_default();
    let Some(r) = result else {
        let tail: String = err_text
            .trim()
            .chars()
            .rev()
            .take(600)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(DbError::connection(tr!(
            AI_CLAUDE_GAVE_NO_RESULT_EXIT,
            status = status.code().unwrap_or(-1)
        ))
        .with_detail(tail)
        .with_code("AI_CLAUDE_FAILED"));
    };
    done.usage.input_tokens = num(&r, "/usage/input_tokens");
    done.usage.output_tokens = num(&r, "/usage/output_tokens");
    done.usage.cache_read_tokens = num(&r, "/usage/cache_read_input_tokens");
    done.usage.cache_write_tokens = num(&r, "/usage/cache_creation_input_tokens");
    if stop_reason.as_deref() == Some("refusal")
        || r.get("stop_reason").and_then(Json::as_str) == Some("refusal")
    {
        done.refused = Some(String::new());
        return Ok(done);
    }
    if r.get("is_error").and_then(Json::as_bool) == Some(true) {
        let msg = r
            .get("result")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_owned();
        let lower = msg.to_lowercase();
        let mut e = DbError::connection(tr!(
            AI_CLAUDE_CODE_FAILED_MSG,
            msg = msg.chars().take(300).collect::<String>()
        ))
        .with_code("AI_CLAUDE_FAILED");
        if lower.contains("log in")
            || lower.contains("login")
            || lower.contains("api key")
            || lower.contains("authenticat")
        {
            e = e.with_hint(trs!(AI_RUN_CLAUDE_ONCE_TERMINAL_LOG));
        }
        return Err(e);
    }
    done.text = match r.get("structured_output") {
        Some(o) if o.is_object() => o.to_string(),
        _ => r
            .get("result")
            .and_then(Json::as_str)
            .unwrap_or(&partial)
            .to_owned(),
    };
    on_text(&done.text);
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn req() -> Request<'static> {
        Request {
            system: "SYS",
            context: "CTX",
            task: "TASK",
            schema: super::super::answer::answer_schema(),
            json_hint: "JSON",
        }
    }

    #[test]
    fn anthropic_request_shape() {
        let prefs = AiPrefs::default();
        let p = prepare(&prefs, SourceKind::Anthropic, None, &req()).unwrap();
        let Plan::Http { body, headers, .. } = &p.plan else {
            panic!()
        };
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["stream"], true);
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["output_config"]["format"]["type"], "json_schema");
        assert!(
            body.get("thinking").is_none(),
            "Opus 5.5 cannot turn thinking off; effort only"
        );
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["messages"][0]["content"][0]["text"], "CTX");
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(body["messages"][0]["content"][1]
            .get("cache_control")
            .is_none());
        assert_eq!(body["fallbacks"], "default");
        assert!(headers
            .iter()
            .any(|(k, v)| *k == "anthropic-version" && v == ANTHROPIC_VERSION));
        assert!(headers
            .iter()
            .any(|(k, v)| *k == "anthropic-beta" && v == FALLBACK_BETA));
        let preview = p.preview();
        assert!(preview.contains(&tr!(AI_K_KEY_KEYCHAIN_NOT_SHOWN, k = "x-api-key")));
        let haiku = AiPrefs {
            anthropic_model: "claude-haiku-5-5".into(),
            ..Default::default()
        };
        let p = prepare(&haiku, SourceKind::Anthropic, None, &req()).unwrap();
        let Plan::Http { body, .. } = &p.plan else {
            panic!()
        };
        assert!(body.get("fallbacks").is_none());
    }

    #[test]
    fn claude_code_arguments() {
        let prefs = AiPrefs::default();
        let p = prepare(
            &prefs,
            SourceKind::ClaudeCode,
            Some("/x/claude".into()),
            &req(),
        )
        .unwrap();
        let Plan::Cli { args, stdin, .. } = &p.plan else {
            panic!()
        };
        for need in [
            "-p",
            "--strict-mcp-config",
            "--no-session-persistence",
            "--json-schema",
            "--disable-slash-commands",
        ] {
            assert!(args.iter().any(|a| a == need), "{need}");
        }
        let at = |k: &str| args[args.iter().position(|a| a == k).unwrap() + 1].clone();
        assert_eq!(at("--tools"), "");
        assert_eq!(at("--setting-sources"), "project");
        assert_eq!(at("--mcp-config"), r#"{"mcpServers":{}}"#);
        assert_eq!(at("--system-prompt"), "SYS");
        assert_eq!(stdin, "CTX\n\nTASK");
        assert!(prepare(&prefs, SourceKind::ClaudeCode, None, &req()).is_err());
    }

    /// A one-shot HTTP server answering with `reply`; returns its URL and the request it got.
    async fn fake(reply: String) -> (String, tokio::task::JoinHandle<String>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = crate::i18n::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut got = Vec::new();
            let mut buf = vec![0u8; 65536];
            loop {
                let n = s.read(&mut buf).await.unwrap();
                got.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&got).to_string();
                if let Some(i) = text.find("\r\n\r\n") {
                    let len: usize = text
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if got.len() >= i + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            s.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&got).to_string()
        });
        (format!("http://127.0.0.1:{port}"), h)
    }

    /// A server answering `replies` one connection at a time; gives back the requests.
    async fn fake_many(replies: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = crate::i18n::spawn(async move {
            let mut out = Vec::new();
            for reply in replies {
                let (mut s, _) = l.accept().await.unwrap();
                let mut got = Vec::new();
                let mut buf = vec![0u8; 65536];
                loop {
                    let n = s.read(&mut buf).await.unwrap();
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).to_string();
                    if let Some(i) = text.find("\r\n\r\n") {
                        let len: usize = text
                            .lines()
                            .find_map(|l| {
                                l.to_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        if got.len() >= i + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                s.write_all(reply.as_bytes()).await.unwrap();
                out.push(String::from_utf8_lossy(&got).to_string());
            }
            out
        });
        (format!("http://127.0.0.1:{port}"), h)
    }

    fn status(code: u16, extra: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {code} X\r\n{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn ok_answer() -> String {
        sse(&[
            json!({"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"{\"explanation\":\"x\",\"assumptions\":[],\"sql\":\"select 1\"}"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
        ])
    }

    #[tokio::test]
    async fn busy_or_down_is_retried_twice_as_told() {
        let over = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        let (url, server) = fake_many(vec![
            status(529, "retry-after: 0\r\n", over),
            status(429, "retry-after: 0\r\n", over),
            ok_answer(),
        ])
        .await;
        let done = anthropic_against(&url, &AiPrefs::default())
            .send(Some("k"), &mut |_: &str| {})
            .await
            .unwrap();
        assert!(done.text.contains("select 1"));
        assert_eq!(server.await.unwrap().len(), 3);

        // Three failures: the third is the error.
        let (url, server) = fake_many(vec![status(500, "retry-after: 0\r\n", over); 3]).await;
        let e = anthropic_against(&url, &AiPrefs::default())
            .send(Some("k"), &mut |_: &str| {})
            .await
            .unwrap_err();
        assert_eq!(e.code.as_deref(), Some("AI_HTTP_500"));
        assert_eq!(server.await.unwrap().len(), 3);

        // Not retried: other errors, and waits longer than we are willing to.
        assert_eq!(retry_wait(400, None, 0), None);
        assert_eq!(retry_wait(429, Some("3600"), 0), None);
        assert_eq!(retry_wait(503, None, 1), Some(Duration::from_secs(2)));
        assert_eq!(retry_wait(503, None, 2), None);
    }

    #[tokio::test]
    async fn fallback_mid_answer_continues_the_text() {
        let reply = sse(&[
            json!({"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"{\"explanation\":\"按"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"fallback","from":{"model":"claude-opus-5-5"},"to":{"model":"claude-opus-5"}}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"地区\",\"assumptions\":[],\"sql\":\"select 2\"}"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}),
        ]);
        let (url, _s) = fake(reply).await;
        let done = anthropic_against(&url, &AiPrefs::default())
            .send(Some("k"), &mut |_: &str| {})
            .await
            .unwrap();
        let a = super::super::answer::parse_answer(&done.text).unwrap();
        assert_eq!(a.explanation, "按地区");
        assert_eq!(a.sql, "select 2");
        assert_eq!(done.model.as_deref(), Some("claude-opus-5"));
    }

    #[tokio::test]
    async fn the_log_gets_the_request_as_finally_sent() {
        let no = r#"{"type":"error","error":{"type":"invalid_request_error","message":"fallbacks: Extra inputs are not permitted"}}"#;
        let (url, server) = fake_many(vec![status(400, "", no), ok_answer()]).await;
        let p = anthropic_against(&url, &AiPrefs::default());
        assert!(p.preview().contains("\"fallbacks\""));
        let mut sent = None;
        p.send_with(Some("sk-ant-SECRET"), &mut |_: &str| {}, &mut sent)
            .await
            .unwrap();
        let sent = sent.unwrap();
        assert!(!sent.contains("\"fallbacks\""), "{sent}");
        assert!(!sent.contains(FALLBACK_BETA));
        assert!(!sent.contains("sk-ant-SECRET"));
        let reqs = server.await.unwrap();
        assert!(reqs[1].contains("x-api-key: sk-ant-SECRET") && !reqs[1].contains("\"fallbacks\""));
    }

    fn sse(events: &[Json]) -> String {
        let body: String = events
            .iter()
            .map(|e| {
                format!(
                    "event: {}\ndata: {}\n\n",
                    e["type"].as_str().unwrap_or(""),
                    e
                )
            })
            .collect();
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}", body.len())
    }

    fn anthropic_against(url: &str, prefs: &AiPrefs) -> Prepared {
        let mut p = prepare(prefs, SourceKind::Anthropic, None, &req()).unwrap();
        if let Plan::Http { url: u, .. } = &mut p.plan {
            *u = Url::parse(&format!("{url}/v1/messages")).unwrap();
        }
        p
    }

    #[tokio::test]
    async fn anthropic_stream_against_fake_server() {
        let answer =
            r#"{"explanation":"按地区","assumptions":["上周按周一到周日"],"sql":"select 1"}"#;
        let (a, b) = answer.split_at(19);
        let reply = sse(&[
            json!({"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":12,"cache_read_input_tokens":900,"cache_creation_input_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":a}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":b}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_details":null},"usage":{"output_tokens":40}}),
            json!({"type":"message_stop"}),
        ]);
        let (url, server) = fake(reply).await;
        let p = anthropic_against(&url, &AiPrefs::default());
        let mut seen = Vec::new();
        let done = p
            .send(Some("sk-ant-test-KEY123456"), &mut |t: &str| {
                seen.push(t.to_owned())
            })
            .await
            .unwrap();
        let got = server.await.unwrap();
        assert!(got.starts_with("POST /v1/messages HTTP/1.1\r\n"));
        assert!(got.contains("x-api-key: sk-ant-test-KEY123456\r\n"));
        assert!(got.contains("anthropic-version: 2026-10-21\r\n"));
        assert!(got.contains("\"output_config\""));
        assert_eq!(done.text, answer);
        assert_eq!(seen.len(), 2, "two text deltas");
        assert_eq!(done.usage.input_tokens, Some(12));
        assert_eq!(done.usage.cache_read_tokens, Some(900));
        assert_eq!(done.usage.output_tokens, Some(40));
        assert!(done.first_ms.is_some());
        assert!(done.refused.is_none());
        assert_eq!(
            super::super::answer::parse_answer(&done.text).unwrap().sql,
            "select 1"
        );
    }

    #[tokio::test]
    async fn anthropic_refusal_and_errors() {
        let reply = sse(&[
            json!({"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":5}}}),
            json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"type":"refusal","category":"cyber","explanation":"不能帮这个忙"}},"usage":{"output_tokens":1}}),
        ]);
        let (url, _s) = fake(reply).await;
        let done = anthropic_against(&url, &AiPrefs::default())
            .send(Some("k"), &mut |_: &str| {})
            .await
            .unwrap();
        assert_eq!(done.refused.as_deref(), Some("不能帮这个忙"));

        let body = r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
        let (url, _s) = fake(format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ))
        .await;
        let e = anthropic_against(&url, &AiPrefs::default())
            .send(Some("k"), &mut |_: &str| {})
            .await
            .unwrap_err();
        assert_eq!(e.code.as_deref(), Some("AI_HTTP_401"));
        assert_eq!(e.detail.as_deref(), Some("invalid x-api-key"));

        // No key, no request.
        let e = anthropic_against("http://127.0.0.1:9", &AiPrefs::default())
            .send(None, &mut |_: &str| {})
            .await
            .unwrap_err();
        assert_eq!(e.code.as_deref(), Some("AI_NO_KEY"));

        // Cut off in the middle.
        let reply = sse(&[json!({"type":"message_start","message":{"usage":{}}})]);
        let (url, _s) = fake(reply).await;
        assert!(anthropic_against(&url, &AiPrefs::default())
            .send(Some("k"), &mut |_: &str| {})
            .await
            .is_err());
    }

    #[tokio::test]
    async fn openai_stream_against_fake_server() {
        let chunks = [
            json!({"model":"qwen3","choices":[{"delta":{"role":"assistant","content":""}}]}),
            json!({"choices":[{"delta":{"content":"{\"explanation\":\"x\","}}]}),
            json!({"choices":[{"delta":{"content":"\"assumptions\":[],\"sql\":\"select 2\"}"},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":20}}),
        ];
        let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
        body.push_str("data: [DONE]\n\n");
        let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
        let (url, server) = fake(reply).await;
        let prefs = AiPrefs {
            openai_base_url: format!("{url}/v1"),
            openai_model: "qwen3".into(),
            ..Default::default()
        };
        let p = prepare(&prefs, SourceKind::OpenAi, None, &req()).unwrap();
        let done = p.send(None, &mut |_: &str| {}).await.unwrap();
        let got = server.await.unwrap();
        assert!(got.starts_with("POST /v1/chat/completions HTTP/1.1"));
        assert!(
            !got.to_lowercase().contains("authorization"),
            "no key configured"
        );
        assert!(got.contains("\"response_format\""));
        assert_eq!(
            super::super::answer::parse_answer(&done.text).unwrap().sql,
            "select 2"
        );
        assert_eq!(done.usage.input_tokens, Some(100));
        assert_eq!(done.model.as_deref(), Some("qwen3"));
    }

    /// A key never goes out in clear text to a plain-http address that is not this computer
    /// (`http://127.1:<port>`, a LAN address, anything remote).
    #[tokio::test]
    async fn no_key_over_plain_http_except_to_this_computer() {
        // A listener that records anything that arrives.
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        let s2 = seen.clone();
        crate::i18n::spawn(async move {
            while let Ok((_s, _)) = l.accept().await {
                *s2.lock().unwrap() += 1;
            }
        });
        for base in [
            format!("http://127.1:{port}/v1"),
            "http://10.1.2.3:11434/v1".into(),
            "http://ollama.local:11434/v1".into(),
            "http://example.com/v1".into(),
        ] {
            let prefs = AiPrefs {
                openai_base_url: base.clone(),
                openai_model: "m".into(),
                ..Default::default()
            };
            let p = prepare(&prefs, SourceKind::OpenAi, None, &req()).unwrap();
            let e = p
                .send(Some("n19-secret-key"), &mut |_: &str| {})
                .await
                .unwrap_err();
            assert_eq!(
                e.code.as_deref(),
                Some("AI_KEY_PLAIN_HTTP"),
                "{base}: {}",
                e.message
            );
            assert!(!e.message.contains("n19-secret-key"));
        }
        assert_eq!(*seen.lock().unwrap(), 0, "nothing was sent");
        // Without a key, plain http to the LAN is fine (it gets as far as connecting).
        let prefs = AiPrefs {
            openai_base_url: format!("http://127.1:{port}/v1"),
            openai_model: "m".into(),
            ..Default::default()
        };
        let p = prepare(&prefs, SourceKind::OpenAi, None, &req()).unwrap();
        let e = p.send(None, &mut |_: &str| {}).await.err();
        assert!(e.is_none_or(|e| e.code.as_deref() != Some("AI_KEY_PLAIN_HTTP")));
        // To this computer, with a key: allowed.
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            let u = super::super::http::Url::parse(&format!("http://{host}:1/v1")).unwrap();
            assert!(u.is_loopback(), "{host}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_claude_program() {
        // A stand-in for `claude` that prints the stream-json lines Claude Code 2.1 prints and
        // records its arguments and environment.
        let dir =
            std::env::temp_dir().join(format!("dbc-fakeclaude-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("claude");
        let log = dir.join("args.txt");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{log}'\npwd >> '{log}'\nenv >> '{log}'\ncat > /dev/null\n\
                 echo '{{\"type\":\"system\",\"subtype\":\"init\"}}'\n\
                 echo '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"name\":\"StructuredOutput\"}}}}}}'\n\
                 echo '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_delta\",\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{{\\\\\"explanation\\\\\": \\\\\"hi\"}}}}}}'\n\
                 echo '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"usage\":{{\"input_tokens\":3,\"output_tokens\":7}},\"structured_output\":{{\"explanation\":\"hi\",\"assumptions\":[],\"sql\":\"select 3\"}}}}'\n",
                log = log.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("DBC_FAKE_SECRET_ENV", "should-not-pass");
        let p = prepare(
            &AiPrefs::default(),
            SourceKind::ClaudeCode,
            Some(script.clone()),
            &req(),
        )
        .unwrap();
        let mut partials = Vec::new();
        let done = p
            .send(None, &mut |t: &str| partials.push(t.to_owned()))
            .await
            .unwrap();
        assert_eq!(
            super::super::answer::parse_answer(&done.text).unwrap().sql,
            "select 3"
        );
        assert_eq!(done.usage.output_tokens, Some(7));
        assert!(partials.iter().any(|p| p.contains("hi")));
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.contains("--no-session-persistence"));
        assert!(
            !args.contains("DBC_FAKE_SECRET_ENV"),
            "environment is cleared"
        );
        assert!(
            args.contains("dbc-ai-"),
            "runs in its own temporary directory"
        );
        let cwd = args
            .lines()
            .find(|l| l.contains("dbc-ai-"))
            .unwrap()
            .to_owned();
        assert!(
            !std::path::Path::new(&cwd).exists(),
            "temporary directory removed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
