//! Message routing: hub takes a message addressed to a named participant
//! and sends it to a local model endpoint.
//!
//! Routes are defined in a simple JSON config file:
//!
//! ```json
//! {
//!   "routes": [
//!     {
//!       "topic_pattern": "models/local",
//!       "endpoints": [
//!         {"url": "http://127.0.0.1:8080/v1/chat/completions", "type": "openai", "timeout_ms": 600000}
//!       ],
//!       "fallback": false
//!     }
//!   ]
//! }
//! ```

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

/// A route configuration entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteConfig {
    pub topic_pattern: String,
    pub endpoints: Vec<RouteEndpoint>,
    pub fallback: bool,
}

/// An individual endpoint within a route.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteEndpoint {
    pub url: String,
    #[serde(default = "default_openai_type")]
    pub r#type: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

fn default_openai_type() -> String {
    "openai".to_string()
}

fn default_timeout_ms() -> u64 {
    600_000
}

/// The result of a routing attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteResult {
    pub success: bool,
    pub endpoint_used: String,
    pub status_code: u16,
    pub body: String,
    pub error: Option<String>,
}

/// The router: matches topics to routes and dispatches to endpoints.
pub struct Router {
    routes: Vec<RouteConfig>,
}

impl Router {
    /// Create a new router with the given route configurations.
    pub fn new(routes: Vec<RouteConfig>) -> Self {
        Self { routes }
    }

    /// Create a router from a JSON config file.
    pub fn from_file(path: &str) -> std::io::Result<Self> {
        let config: RouteFile = serde_json::from_str(&std::fs::read_to_string(path)?)?;
        Ok(Self::new(config.routes))
    }

    /// Find the matching route for a topic.
    pub fn find_route(&self, topic: &str) -> Option<&RouteConfig> {
        self.routes.iter().find(|r| r.topic_pattern == topic)
    }

    /// Route a message through the first matching route's endpoints.
    /// Tries endpoints in order; if fallback is true and the first fails,
    /// tries the next endpoint.
    pub async fn route(
        &self,
        topic: &str,
        payload: &str,
        participant_id: &str,
    ) -> RouteResult {
        let route = match self.find_route(topic) {
            Some(r) => r,
            None => {
                return RouteResult {
                    success: false,
                    endpoint_used: String::new(),
                    status_code: 0,
                    body: String::new(),
                    error: Some(format!("No route found for topic: {}", topic)),
                }
            }
        };

        let mut last_error = None;

        for (i, endpoint) in route.endpoints.iter().enumerate() {
            match self.try_endpoint(endpoint, topic, payload, participant_id).await {
                Ok(result) => {
                    if result.success {
                        return result;
                    }
                    // Endpoint returned an error response, not a network failure.
                    // If this is the last endpoint or fallback is disabled, return it.
                    if i == route.endpoints.len() - 1 || !route.fallback {
                        return result;
                    }
                    last_error = result.error.clone();
                }
                Err(e) => {
                    // Network error - try next endpoint if fallback is enabled
                    last_error = Some(e.to_string());
                    if !route.fallback || i == route.endpoints.len() - 1 {
                        return RouteResult {
                            success: false,
                            endpoint_used: endpoint.url.clone(),
                            status_code: 0,
                            body: String::new(),
                            error: Some(format!("All endpoints failed: {}", e)),
                        };
                    }
                }
            }
        }

        RouteResult {
            success: false,
            endpoint_used: String::new(),
            status_code: 0,
            body: String::new(),
            error: last_error.or(Some("No endpoints succeeded".to_string())),
        }
    }

    /// Try a single endpoint. Returns Ok(RouteResult) with success status,
    /// or Err for network-level failures.
    async fn try_endpoint(
        &self,
        endpoint: &RouteEndpoint,
        _topic: &str,
        payload: &str,
        participant_id: &str,
    ) -> Result<RouteResult, reqwest::Error> {
        let timeout = Duration::from_millis(endpoint.timeout_ms);
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()?;

        let request_body = self.build_request_body(&endpoint.r#type, payload, participant_id);

        let mut builder = client.post(&endpoint.url).json(&request_body);
        for (key, value) in &endpoint.headers {
            builder = builder.header(key, value);
        }

        let response = builder.send().await?;
        let status = response.status().as_u16();
        let body = response.text().await?;

        Ok(RouteResult {
            success: (200..300).contains(&status),
            endpoint_used: endpoint.url.clone(),
            status_code: status,
            body,
            error: if status >= 500 {
                Some(format!("Server error: {}", status))
            } else {
                None
            },
        })
    }

    /// Build the HTTP request body for an endpoint.
    fn build_request_body(&self, endpoint_type: &str, payload: &str, participant_id: &str) -> serde_json::Value {
        if endpoint_type == "openai" {
            serde_json::json!({
                "model": "local",
                "messages": [
                    {"role": "user", "content": payload}
                ]
            })
        } else {
            serde_json::json!({
                "participant": participant_id,
                "payload": payload
            })
        }
    }
}

/// Route file format for JSON config.
#[derive(Debug, Deserialize)]
struct RouteFile {
    routes: Vec<RouteConfig>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener as StdTcpListener;
    use tokio::runtime::Runtime;
    use tokio::sync::oneshot;

    /// Helper: build a minimal HTTP/1.1 200 OK response.
    fn http_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    /// Starts a TCP listener on a free port and handles one connection,
    /// returning the given response body. Blocks until the client closes
    /// the connection (reqwest reads the full response then drops).
    fn start_test_server(response: String) -> (u16, oneshot::Receiver<()>) {
        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = oneshot::channel();
        std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap().0;
            // Read (and discard) the request - reqwest sends headers + body.
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).unwrap_or(0);
            // Send the canned response.
            stream.write_all(response.as_bytes()).unwrap();
            // Let the connection close when the stream drops.
            let _ = done_tx.send(());
        });
        // Give the server a moment to accept connections.
        std::thread::sleep(std::time::Duration::from_millis(100));
        (port, done_rx)
    }

    #[test]
    fn test_find_route() {
        let routes = vec![
            RouteConfig {
                topic_pattern: "models/local".to_string(),
                endpoints: vec![
                    RouteEndpoint {
                        url: "http://127.0.0.1:8080/v1/chat/completions".to_string(),
                        r#type: "openai".to_string(),
                        timeout_ms: 600_000,
                        headers: HashMap::new(),
                    },
                ],
                fallback: false,
            },
        ];
        let router = Router::new(routes);
        assert!(router.find_route("models/local").is_some());
        assert!(router.find_route("models/unknown").is_none());
    }

    #[test]
    fn test_no_route_for_unknown_topic() {
        let router = Router::new(vec![]);
        let rt = Runtime::new().unwrap();
        let result = rt.block_on(router.route("unknown", "payload", "agent-1"));
        assert!(!result.success);
        assert!(result.error.is_some());
        assert!(result.error.unwrap().contains("No route found"));
    }

    #[test]
    fn test_build_openai_request_body() {
        let router = Router::new(vec![]);
        let body = router.build_request_body("openai", "Hello", "test-agent");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "Hello");
    }

    #[test]
    fn test_build_generic_request_body() {
        let router = Router::new(vec![]);
        let body = router.build_request_body("generic", "Hello", "test-agent");
        assert_eq!(body["participant"], "test-agent");
        assert_eq!(body["payload"], "Hello");
    }

    /// Integration test: real Router -> live endpoint.
    ///
    /// Starts a TCP listener inside the test, constructs a Router with a
    /// RouteConfig pointing at that listener, calls router.route(...), and
    /// asserts on the returned RouteResult.
    #[test]
    fn test_route_to_live_endpoint() {
        let marker = "marker_live_endpoint_4f8a2b";
        let body = serde_json::json!({
            "choices": [{"message": {"content": marker}}]
        });
        let resp = http_response(&body.to_string());

        let (port, _done) = start_test_server(resp);
        let url = format!("http://127.0.0.1:{port}/v1/chat/completions");

        let routes = vec![RouteConfig {
            topic_pattern: "models/test".to_string(),
            endpoints: vec![RouteEndpoint {
                url: url.clone(),
                r#type: "openai".to_string(),
                timeout_ms: 3000,
                headers: HashMap::new(),
            }],
            fallback: false,
        }];
        let router = Router::new(routes);

        let rt = Runtime::new().unwrap();
        let result = rt.block_on(router.route("models/test", "Hello", "test-agent"));

        assert!(result.success, "route() should succeed");
        assert_eq!(result.status_code, 200);
        assert_eq!(result.endpoint_used, url);
        assert!(result.body.contains(marker), "body should contain the marker; got: {}", result.body);
    }

    /// Integration test: fallback to second endpoint.
    ///
    /// First endpoint points at a port with nothing listening (will fail).
    /// Second endpoint is a live listener returning a unique marker.
    /// fallback is true. Asserts success came from the **second** URL.
    #[test]
    fn test_route_fallback_to_second_endpoint() {
        // Port 0 - nothing is listening here.
        let dead_url = "http://127.0.0.1:0/v1/chat/completions";

        let marker = "marker_fallback_7c3d9e";
        let body = serde_json::json!({
            "choices": [{"message": {"content": marker}}]
        });
        let resp = http_response(&body.to_string());

        let (port, _done) = start_test_server(resp);
        let alive_url = format!("http://127.0.0.1:{port}/v1/chat/completions");

        let routes = vec![RouteConfig {
            topic_pattern: "models/test".to_string(),
            endpoints: vec![
                RouteEndpoint {
                    url: dead_url.to_string(),
                    r#type: "openai".to_string(),
                    timeout_ms: 2000,
                    headers: HashMap::new(),
                },
                RouteEndpoint {
                    url: alive_url.clone(),
                    r#type: "openai".to_string(),
                    timeout_ms: 3000,
                    headers: HashMap::new(),
                },
            ],
            fallback: true,
        }];
        let router = Router::new(routes);

        let rt = Runtime::new().unwrap();
        let result = rt.block_on(router.route("models/test", "Hello", "test-agent"));

        assert!(result.success, "fallback route() should succeed");
        assert_eq!(result.status_code, 200);
        assert_eq!(result.endpoint_used, alive_url, "should have used the second (alive) endpoint");
        assert!(result.body.contains(marker), "body should contain the second endpoint's marker; got: {}", result.body);
    }
}
