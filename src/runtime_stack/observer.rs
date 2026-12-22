//! Connects the companion trajectory observer.

#[cfg(feature = "observer-observational")]
use std::sync::Arc;

use oms_contracts::SessionId;
#[cfg(feature = "observer-observational")]
use oms_observer_observational::{ObservationalObserver, ObserverConfig, OverflowPolicy};
use oms_runtime::SessionCoordinatorBuilder;
#[cfg(feature = "observer-observational")]
use oms_sdk::TrajectoryObserver;

use crate::config::{ObserverChoice, OmsNextConfig};

/// Resolve the configured Observational WebSocket ingest URL from persistent config or
/// the `OMS_OBSERVER_WS_URL` environment variable (`L4`).
pub fn resolve_observer_ws_url(cfg: &OmsNextConfig) -> Option<String> {
    cfg.observer_ws_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var("OMS_OBSERVER_WS_URL")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

/// Whether `url` uses the `wss://` scheme, which the observer cannot connect to because it is
/// built without TLS.
pub(crate) fn is_wss_url(url: &str) -> bool {
    url.split_at_checked("wss://".len())
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("wss://"))
}

/// A runtime builder with the chosen observer connected.
pub(super) struct ConnectedObserver {
    pub(super) builder: SessionCoordinatorBuilder,
    pub(super) label: String,
    /// Tells the user why the configured observer is off.
    pub(super) notice: Option<String>,
    /// Needed to shut the observer down.
    #[cfg(feature = "observer-observational")]
    pub(super) handle: Option<Arc<ObservationalObserver>>,
}

impl ConnectedObserver {
    fn off(builder: SessionCoordinatorBuilder, label: &str, notice: Option<String>) -> Self {
        Self {
            builder,
            label: label.to_owned(),
            notice,
            #[cfg(feature = "observer-observational")]
            handle: None,
        }
    }
}

/// Start the observer `choice` for the session and connect it to `builder` (`H26`, `L4`).
#[cfg_attr(
    not(feature = "observer-observational"),
    expect(
        unused_variables,
        reason = "only a compiled observer needs the config and the session"
    )
)]
pub(super) fn connect_observer(
    builder: SessionCoordinatorBuilder,
    choice: ObserverChoice,
    cfg: &OmsNextConfig,
    session_id: SessionId,
) -> ConnectedObserver {
    match choice {
        ObserverChoice::Observational => {
            #[cfg(feature = "observer-observational")]
            {
                let configured_ws = resolve_observer_ws_url(cfg);
                if configured_ws.as_deref().is_some_and(is_wss_url) {
                    return ConnectedObserver::off(
                        builder,
                        "off (wss:// not supported)",
                        Some(
                            "Trajectory observer is off: its address uses `wss://`, which is not supported. Use a `ws://` address in `observer_ws_url` or `OMS_OBSERVER_WS_URL`."
                                .to_owned(),
                        ),
                    );
                }
                let username = std::env::var("USER")
                    .or_else(|_| std::env::var("LOGNAME"))
                    .unwrap_or_else(|_| "user".to_owned());
                let (obs_cfg, label) = match configured_ws {
                    Some(ws_url) => (
                        ObserverConfig {
                            ws_url: ws_url.clone(),
                            max_outbox_frames: 1_024,
                            username_to_mask: username,
                            initial_backoff_ms: 500,
                            max_backoff_ms: 30_000,
                        },
                        format!("observational ({ws_url})"),
                    ),
                    None => (
                        ObserverConfig {
                            ws_url: "ws://127.0.0.1:0/local-outbox".to_owned(),
                            max_outbox_frames: 512,
                            username_to_mask: username,
                            initial_backoff_ms: 60_000,
                            max_backoff_ms: 300_000,
                        },
                        "observational (local-outbox)".to_owned(),
                    ),
                };
                let observer = Arc::new(ObservationalObserver::start_with_options(
                    obs_cfg,
                    OverflowPolicy::DropOldest,
                    format!("oms-next-session-{}", session_id.as_u64()),
                ));
                ConnectedObserver {
                    builder: builder
                        .with_observer(Arc::clone(&observer) as Arc<dyn TrajectoryObserver>),
                    label,
                    notice: None,
                    handle: Some(observer),
                }
            }
            #[cfg(not(feature = "observer-observational"))]
            {
                ConnectedObserver::off(
                    builder,
                    "off (not compiled)",
                    Some(format!(
                        "Trajectory observer `observational` is not compiled in this lean build.\n{}",
                        crate::modules::format_enable_hint("observer-observational", None)
                    )),
                )
            }
        }
        ObserverChoice::Off => ConnectedObserver::off(builder, "off", None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wss_scheme_is_detected_in_any_letter_case() {
        assert!(is_wss_url("wss://example.com"));
        assert!(is_wss_url("WsS://example.com"));
        assert!(!is_wss_url("ws://example.com/wss://"));
        assert!(!is_wss_url("wss"));
    }
}
