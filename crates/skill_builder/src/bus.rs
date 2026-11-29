//! Best-effort registration with the local agent message bus (Rusty Bus contract).
//!
//! Registration sends:
//! `POST {bus_url}/agents/register`
//! with JSON body `{"member_id":"skill_builder","display_name":"Skill Builder","kind":"agent"}`.
//!
//! If the bus is not running or responds non-2xx, `skill_builder` prints one
//! plain-English `[INFO]` line and continues standalone. It never starts a bus.

use std::time::Duration;

use serde::Serialize;

use crate::diagnostics::to_ascii_safe;
use crate::routes::format_endpoint_host_port;

/// Default local address for the optional agent message bus.
pub const DEFAULT_BUS_URL: &str = "http://127.0.0.1:8090";

/// Participant identifier registered on the message bus.
pub const BUS_MEMBER_ID: &str = "skill_builder";

/// Human-readable display name registered on the message bus.
pub const BUS_DISPLAY_NAME: &str = "Skill Builder";

/// Participant kind required by the bus contract (`"agent"` or `"human"`).
pub const BUS_MEMBER_KIND: &str = "agent";

/// Short timeout for best-effort bus registration so an unavailable bus never stalls startup.
const BUS_REGISTER_TIMEOUT_MS: u64 = 3_000;

#[derive(Debug, Serialize)]
struct RegisterAgentPayload<'a> {
    member_id: &'a str,
    display_name: &'a str,
    kind: &'a str,
}

/// Result of attempting best-effort registration with the local message bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusRegistrationOutcome {
    /// `--no-bus` was passed; no network call was attempted.
    Skipped,
    /// The bus accepted registration with an HTTP 2xx response (typically 201 Created).
    Registered { endpoint: String },
    /// The bus was unreachable or returned a non-2xx status; run continues standalone.
    Unavailable { endpoint: String, reason: String },
}

/// Attempt best-effort registration with the local message bus.
///
/// Never returns an error and never attempts to launch a bus process.
pub async fn register_with_bus(
    client: &reqwest::Client,
    bus_url: &str,
    no_bus: bool,
) -> BusRegistrationOutcome {
    if no_bus {
        return BusRegistrationOutcome::Skipped;
    }

    let endpoint = format_endpoint_host_port(bus_url);
    let register_url = build_register_url(bus_url);
    let payload = RegisterAgentPayload {
        member_id: BUS_MEMBER_ID,
        display_name: BUS_DISPLAY_NAME,
        kind: BUS_MEMBER_KIND,
    };

    let timeout = Duration::from_millis(BUS_REGISTER_TIMEOUT_MS);
    let req_fut = client
        .post(&register_url)
        .json(&payload)
        .timeout(timeout)
        .send();

    match tokio::time::timeout(timeout, req_fut).await {
        Ok(Ok(response)) => {
            if response.status().is_success() {
                BusRegistrationOutcome::Registered { endpoint }
            } else {
                BusRegistrationOutcome::Unavailable {
                    endpoint,
                    reason: format!("returned HTTP {}", response.status().as_u16()),
                }
            }
        }
        Ok(Err(_)) => BusRegistrationOutcome::Unavailable {
            endpoint,
            reason: "bus not running".to_string(),
        },
        Err(_) => BusRegistrationOutcome::Unavailable {
            endpoint,
            reason: "timed out connecting to bus".to_string(),
        },
    }
}

/// Format the optional single plain-English `[INFO]` line for stdout.
///
/// Returns `None` when `--no-bus` skipped registration silently.
pub fn format_bus_info_line(outcome: &BusRegistrationOutcome) -> Option<String> {
    match outcome {
        BusRegistrationOutcome::Skipped => None,
        BusRegistrationOutcome::Registered { endpoint } => Some(to_ascii_safe(&format!(
            "[INFO] Registered with message bus at {} as {}.",
            endpoint, BUS_MEMBER_ID
        ))),
        BusRegistrationOutcome::Unavailable { endpoint, reason } => Some(to_ascii_safe(&format!(
            "[INFO] Message bus at {} is unavailable ({}), continuing standalone.",
            endpoint, reason
        ))),
    }
}

fn build_register_url(bus_url: &str) -> String {
    format!("{}/agents/register", bus_url.trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_register_url_handles_optional_trailing_slash() {
        assert_eq!(
            build_register_url("http://127.0.0.1:8090"),
            "http://127.0.0.1:8090/agents/register"
        );
        assert_eq!(
            build_register_url("http://127.0.0.1:8090/"),
            "http://127.0.0.1:8090/agents/register"
        );
    }

    #[test]
    fn format_bus_info_line_is_silent_when_skipped_and_ascii_otherwise() {
        assert_eq!(format_bus_info_line(&BusRegistrationOutcome::Skipped), None);

        let unavail = format_bus_info_line(&BusRegistrationOutcome::Unavailable {
            endpoint: "127.0.0.1:8090".to_string(),
            reason: "bus not running".to_string(),
        })
        .expect("unavailable should emit one [INFO] line");
        assert!(unavail.starts_with("[INFO] "));
        assert!(unavail.contains("continuing standalone"));
        assert!(unavail.is_ascii());
    }
}
