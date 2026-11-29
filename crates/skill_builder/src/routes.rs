//! Local model routing configuration (`routes.json`) for `skill_builder`.
//!
//! Uses the same schema as `agent_message_bus::router` (`topic_pattern`,
//! `endpoints[{url, type, timeout_ms, headers}]`, `fallback`), plus optional
//! OpenAI-compatible request fields (`model`, `max_tokens`, `temperature`,
//! `response_format`) with serde defaults so existing route files keep parsing.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::diagnostics::{to_ascii_safe, Diagnostic, Result};

/// Default relative path to the local model routing file.
pub const DEFAULT_ROUTES_PATH: &str = "./routes.json";

/// Default route topic used when `--topic` is not passed.
pub const DEFAULT_TOPIC: &str = "models/local";

/// Default per-request timeout in milliseconds (600 seconds).
pub const DEFAULT_TIMEOUT_MS: u64 = 600_000;

/// Default model name sent in OpenAI-compatible chat completion requests.
pub const DEFAULT_MODEL_NAME: &str = "local";

/// Optional structured-output hint for OpenAI-compatible chat completion endpoints.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormatMode {
    JsonObject,
    JsonSchema,
}

/// Top-level JSON structure of `routes.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutesFile {
    pub routes: Vec<RouteConfig>,
}

/// One named topic route and its ordered list of local model endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteConfig {
    pub topic_pattern: String,
    pub endpoints: Vec<RouteEndpoint>,
    #[serde(default)]
    pub fallback: bool,
}

/// One OpenAI-compatible local model endpoint inside a route.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteEndpoint {
    pub url: String,
    #[serde(default = "default_openai_type")]
    pub r#type: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default = "default_model_name")]
    pub model: String,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub response_format: Option<ResponseFormatMode>,
}

fn default_openai_type() -> String {
    "openai".to_string()
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

fn default_model_name() -> String {
    DEFAULT_MODEL_NAME.to_string()
}

impl RoutesFile {
    /// Load and validate a `routes.json` file from disk without following symlinks.
    pub fn load(path: &Path) -> Result<Self> {
        let meta = fs::symlink_metadata(path)
            .map_err(|err| Diagnostic::io("read routes config file", Some(path), &err))?;

        if meta.file_type().is_symlink() {
            return Err(Diagnostic::invalid_input(
                format!(
                    "'{}' is a symbolic link, which skill_builder does not follow.",
                    path.display()
                ),
                "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
                "Pass the real path to your routes.json file with --routes.",
            ));
        }

        if !meta.is_file() {
            return Err(Diagnostic::invalid_input(
                format!("'{}' is not a regular routes.json file.", path.display()),
                "skill_builder needs a readable JSON file listing your local model endpoints.",
                "Copy routes.example.json to routes.json or pass a valid file path with --routes.",
            ));
        }

        let raw = fs::read_to_string(path)
            .map_err(|err| Diagnostic::io("read routes config file", Some(path), &err))?;

        let parsed: RoutesFile = serde_json::from_str(&raw).map_err(|err| {
            Diagnostic::invalid_input(
                format!("Could not parse routes config '{}'.", path.display()),
                "skill_builder reads local model endpoint settings from routes.json before starting a build.",
                "Check the JSON syntax and optional fields (model, max_tokens, temperature, response_format: \"json_object\" or \"json_schema\") against routes.example.json.",
            )
            .with_detail(err.to_string())
        })?;

        for route in &parsed.routes {
            for (idx, ep) in route.endpoints.iter().enumerate() {
                if ep.url.trim().is_empty() {
                    return Err(Diagnostic::invalid_input(
                        format!(
                            "Endpoint {} in route '{}' has an empty URL.",
                            idx + 1,
                            to_ascii_safe(&route.topic_pattern)
                        ),
                        "Every configured endpoint needs a valid local HTTP URL.",
                        "Set url to your local server (for example http://127.0.0.1:8080/v1/chat/completions) in routes.json.",
                    ));
                }
                if ep.timeout_ms == 0 {
                    return Err(Diagnostic::invalid_input(
                        format!(
                            "Endpoint {} in route '{}' has timeout_ms set to 0.",
                            idx + 1,
                            to_ascii_safe(&route.topic_pattern)
                        ),
                        "timeout_ms is measured in milliseconds and must be greater than zero.",
                        "Set timeout_ms to a positive value such as 600000 (600 seconds) in routes.json.",
                    ));
                }
                if ep.model.trim().is_empty() {
                    return Err(Diagnostic::invalid_input(
                        format!(
                            "Endpoint {} in route '{}' has an empty model name.",
                            idx + 1,
                            to_ascii_safe(&route.topic_pattern)
                        ),
                        "OpenAI-compatible chat endpoints require a model name in the request body.",
                        "Set model to \"local\" (or your loaded local model name), or omit the field to use the default \"local\".",
                    ));
                }
            }
        }

        Ok(parsed)
    }

    /// Find the route matching `topic_pattern` and verify it has at least one endpoint.
    pub fn find_route(&self, topic: &str) -> Result<&RouteConfig> {
        let route = self
            .routes
            .iter()
            .find(|r| r.topic_pattern == topic)
            .ok_or_else(|| {
                let available = if self.routes.is_empty() {
                    "none".to_string()
                } else {
                    self.routes
                        .iter()
                        .map(|r| to_ascii_safe(&r.topic_pattern))
                        .collect::<Vec<String>>()
                        .join(", ")
                };
                Diagnostic::invalid_input(
                    format!("No route matched topic '{}' in routes.json.", to_ascii_safe(topic)),
                    "skill_builder sends chapter synthesis requests only to an explicitly configured local route.",
                    format!(
                        "Add a route with topic_pattern \"{}\" in routes.json or pass --topic with one of the available topics ({}).",
                        to_ascii_safe(topic),
                        available
                    ),
                )
            })?;

        if route.endpoints.is_empty() {
            return Err(Diagnostic::invalid_input(
                format!(
                    "Route '{}' in routes.json has no endpoints configured.",
                    to_ascii_safe(topic)
                ),
                "At least one local model endpoint is required to synthesize chapters.",
                "Add a local endpoint (for example http://127.0.0.1:8080/v1/chat/completions) under endpoints in routes.json.",
            ));
        }

        Ok(route)
    }
}

/// Extract a safe `host:port` display string from a URL without path, query, or headers.
pub fn format_endpoint_host_port(url: &str) -> String {
    let trimmed = url.trim();
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => (String::new(), trimmed),
    };

    let authority_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];

    // Strip any userinfo component before '@' so nothing sensitive can appear in logs.
    let host_port = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };

    if host_port.is_empty() {
        return "unknown-endpoint".to_string();
    }

    let has_port = if host_port.starts_with('[') {
        host_port.contains("]:")
    } else {
        host_port.contains(':')
    };

    if has_port {
        to_ascii_safe(host_port)
    } else if scheme == "https" {
        format!("{}:443", to_ascii_safe(host_port))
    } else if scheme == "http" {
        format!("{}:80", to_ascii_safe(host_port))
    } else {
        to_ascii_safe(host_port)
    }
}

/// Format a millisecond timeout as a compact ASCII label (for example `600s` or `200ms`).
pub fn format_timeout_label(timeout_ms: u64) -> String {
    if timeout_ms >= 1_000 {
        if timeout_ms.is_multiple_of(1_000) {
            format!("{}s", timeout_ms / 1_000)
        } else {
            format!("{:.1}s", timeout_ms as f64 / 1_000.0)
        }
    } else {
        format!("{}ms", timeout_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_routes_schema_parses_with_expected_defaults() {
        let json = r#"{
          "routes": [
            {
              "topic_pattern": "models/local",
              "endpoints": [
                {
                  "url": "http://127.0.0.1:8080/v1/chat/completions",
                  "type": "openai",
                  "timeout_ms": 600000
                }
              ],
              "fallback": false
            }
          ]
        }"#;

        let parsed: RoutesFile = serde_json::from_str(json).expect("old routes file should parse");
        let route = parsed.find_route("models/local").expect("route should exist");
        assert!(!route.fallback);
        assert_eq!(route.endpoints.len(), 1);
        let ep = &route.endpoints[0];
        assert_eq!(ep.r#type, "openai");
        assert_eq!(ep.timeout_ms, 600_000);
        assert_eq!(ep.model, "local");
        assert!(ep.headers.is_empty());
        assert_eq!(ep.max_tokens, None);
        assert_eq!(ep.temperature, None);
        assert_eq!(ep.response_format, None);
    }

    #[test]
    fn extended_routes_schema_parses_optional_fields() {
        let json = r#"{
          "routes": [
            {
              "topic_pattern": "models/local",
              "endpoints": [
                {
                  "url": "http://127.0.0.1:8080/v1/chat/completions",
                  "type": "openai",
                  "timeout_ms": 120000,
                  "headers": { "X-Custom-Client": "skill-builder" },
                  "model": "qwen-local",
                  "max_tokens": 2048,
                  "temperature": 0.15,
                  "response_format": "json_schema"
                }
              ],
              "fallback": true
            }
          ]
        }"#;

        let parsed: RoutesFile = serde_json::from_str(json).expect("extended routes file should parse");
        let route = parsed.find_route("models/local").expect("route should exist");
        assert!(route.fallback);
        let ep = &route.endpoints[0];
        assert_eq!(ep.timeout_ms, 120_000);
        assert_eq!(ep.model, "qwen-local");
        assert_eq!(ep.max_tokens, Some(2048));
        assert_eq!(ep.temperature, Some(0.15));
        assert_eq!(ep.response_format, Some(ResponseFormatMode::JsonSchema));
        assert_eq!(
            ep.headers.get("X-Custom-Client").map(String::as_str),
            Some("skill-builder")
        );
    }

    #[test]
    fn endpoint_host_port_strips_paths_and_query_strings() {
        assert_eq!(
            format_endpoint_host_port("http://127.0.0.1:8080/v1/chat/completions?foo=bar"),
            "127.0.0.1:8080"
        );
        assert_eq!(
            format_endpoint_host_port("http://localhost/v1/chat/completions"),
            "localhost:80"
        );
        assert_eq!(
            format_endpoint_host_port("http://[::1]:11434/v1/chat/completions"),
            "[::1]:11434"
        );
    }

    #[test]
    fn format_timeout_label_handles_seconds_and_milliseconds() {
        assert_eq!(format_timeout_label(600_000), "600s");
        assert_eq!(format_timeout_label(5_000), "5s");
        assert_eq!(format_timeout_label(1_500), "1.5s");
        assert_eq!(format_timeout_label(250), "250ms");
    }
}
