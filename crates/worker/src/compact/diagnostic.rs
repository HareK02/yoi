use std::sync::{Arc, Mutex};

use agen::llm_client::ClientError;
use session_metrics::Metric;

// Only local labels and typed numbers cross into the parent Session. Truncating
// Display/Debug strings would still leak provider bodies, URLs or prompt input.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CompactDiagnostic {
    cause: &'static str,
    status: Option<u16>,
    phase: Option<&'static str>,
    timeout_ms: Option<u64>,
    occupancy: Option<(u64, u64)>,
}

impl CompactDiagnostic {
    pub(crate) fn new(cause: &'static str) -> Self {
        Self {
            cause,
            status: None,
            phase: None,
            timeout_ms: None,
            occupancy: None,
        }
    }

    pub(crate) fn budget(cause: &'static str, tokens: u64, limit: u64) -> Self {
        Self {
            occupancy: Some((tokens, limit)),
            ..Self::new(cause)
        }
    }

    pub(crate) fn client(error: &ClientError) -> Self {
        match error {
            ClientError::Api { status, .. } => Self {
                status: *status,
                ..Self::new("provider_api")
            },
            ClientError::Http(error) => Self {
                status: error.status().map(|status| status.as_u16()),
                ..Self::new(if error.is_timeout() {
                    "http_timeout"
                } else if error.is_connect() {
                    "http_connect"
                } else if error.is_decode() {
                    "http_decode"
                } else if error.is_builder() {
                    "http_builder"
                } else {
                    "http"
                })
            },
            ClientError::Timeout { phase, timeout } => Self {
                phase: Some(match *phase {
                    "stream_open" => "stream_open",
                    "stream_first_event" => "stream_first_event",
                    _ => "unknown",
                }),
                timeout_ms: Some(timeout.as_millis().min(u64::MAX as u128) as u64),
                ..Self::new("provider_timeout")
            },
            ClientError::Json(_) => Self::new("provider_json"),
            ClientError::Sse(_) => Self::new("provider_sse"),
            ClientError::Config(_) => Self::new("provider_config"),
            ClientError::ContextWindowExceeded => Self::new("provider_context_window"),
        }
    }

    pub(crate) fn annotate(self, mut metric: Metric) -> Metric {
        metric = metric.with_dimension("failure_cause", self.cause);
        if let Some(status) = self.status {
            metric = metric.with_dimension("http_status", status.to_string());
        }
        if let Some(phase) = self.phase {
            metric = metric.with_dimension("timeout_phase", phase);
        }
        if let Some(timeout) = self.timeout_ms {
            metric = metric.with_dimension("timeout_ms", timeout.to_string());
        }
        if let Some((tokens, limit)) = self.occupancy {
            metric = metric
                .with_dimension("input_tokens", tokens.to_string())
                .with_dimension("input_limit", limit.to_string());
        }
        metric
    }
}

impl std::fmt::Display for CompactDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cause={}", self.cause)?;
        if let Some(status) = self.status {
            write!(f, " http_status={status}")?;
        }
        if let Some(phase) = self.phase {
            write!(f, " timeout_phase={phase}")?;
        }
        if let Some(timeout) = self.timeout_ms {
            write!(f, " timeout_ms={timeout}")?;
        }
        if let Some((tokens, limit)) = self.occupancy {
            write!(f, " input_tokens={tokens} input_limit={limit}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_diagnostics_exclude_untrusted_text_in_display_and_metrics() {
        const SECRET: &str = "private-secret";
        let http = reqwest::Client::new()
            .get("http://private-secret.invalid/")
            .header("x-test", "private-secret\n")
            .build()
            .unwrap_err();
        let errors = [
            ClientError::Api {
                status: Some(403),
                code: Some(SECRET.into()),
                message: SECRET.into(),
                retry_after: None,
            },
            ClientError::Sse(SECRET.into()),
            ClientError::Config(SECRET.into()),
            ClientError::Http(http),
            ClientError::Json(serde_json::from_str::<serde_json::Value>(SECRET).unwrap_err()),
            ClientError::Timeout {
                phase: SECRET,
                timeout: std::time::Duration::from_secs(9),
            },
        ];
        for error in errors {
            let diagnostic = CompactDiagnostic::client(&error);
            assert!(!diagnostic.to_string().contains(SECRET));
            let metric = diagnostic.annotate(Metric::now("compact.finish"));
            assert!(!serde_json::to_string(&metric).unwrap().contains(SECRET));
            assert!(metric.dimensions.values().all(|value| value.len() <= 64));
        }
    }
}

// Owned by one compaction attempt, not the ephemeral internal Session. Reset at
// each request so a recovered client error cannot diagnose a later failure.
#[derive(Clone, Default)]
pub(crate) struct CompactFailureCapture(Arc<Mutex<Option<CompactDiagnostic>>>);

impl CompactFailureCapture {
    pub(crate) fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }
    pub(crate) fn record(&self, diagnostic: CompactDiagnostic) {
        *self.0.lock().unwrap() = Some(diagnostic);
    }
    pub(crate) fn record_fallback(&self, cause: &'static str) {
        self.0
            .lock()
            .unwrap()
            .get_or_insert(CompactDiagnostic::new(cause));
    }
    pub(crate) fn get(&self) -> Option<CompactDiagnostic> {
        *self.0.lock().unwrap()
    }
}
