//! Structured broker errors. Every variant carries a stable
//! [`BrokerError::kind`] tag (house discipline, mirrors `LabError`,
//! `PluginError`, and `FsError`): degradation and driver absence are
//! structured errors, never panics, never string-only.

/// Why the broker cannot serve. The kinds are the capability layer's
/// vocabulary — `driver.absent` is the typed trigger for the app's
/// fallback-source selection (D4's acceptance criterion).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrokerError {
    /// The minifilter's server port could not be opened — normally
    /// "the driver is not loaded", which is not a failure of the
    /// product: the app degrades to the fallback source with this
    /// reason surfaced.
    #[error("filter port '{port}' connect failed: {message}")]
    DriverAbsent { port: String, message: String },

    /// The driver answered the hello with a protocol major this broker
    /// does not speak — a re-baselined protocol, never negotiated.
    #[error("driver protocol mismatch: {message}")]
    ProtocolMismatch { message: String },

    /// The filter-port conversation died (driver unloaded, port closed).
    #[error("filter port connection lost: {message}")]
    PortLost { message: String },

    /// The broker could not reach the app's serving endpoint within the
    /// connect budget (the CONNECT_BUDGET rule).
    #[error("connect to '{endpoint}' did not succeed within {budget_secs}s: {message}")]
    ConnectTimeout {
        endpoint: String,
        budget_secs: u64,
        message: String,
    },
}

impl BrokerError {
    /// Stable machine-readable kind for host APIs, traces, and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            BrokerError::DriverAbsent { .. } => "driver.absent",
            BrokerError::ProtocolMismatch { .. } => "protocol.mismatch",
            BrokerError::PortLost { .. } => "port.lost",
            BrokerError::ConnectTimeout { .. } => "connect.timeout",
        }
    }
}

/// Every port-message decode refusal is protocol-level: the driver sent
/// something this broker cannot decode (the contract treats all
/// driver-originated bytes as untrusted). One conversion, one kind.
impl From<crate::port_protocol::PortMessageError> for BrokerError {
    fn from(error: crate::port_protocol::PortMessageError) -> Self {
        BrokerError::ProtocolMismatch {
            message: error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_variant_has_a_distinct_kind() {
        let errors = vec![
            BrokerError::DriverAbsent {
                port: r"\soryn-fs".into(),
                message: "access denied".into(),
            },
            BrokerError::ProtocolMismatch {
                message: "major 2".into(),
            },
            BrokerError::PortLost {
                message: "closed".into(),
            },
            BrokerError::ConnectTimeout {
                endpoint: "tcp:127.0.0.1:1".into(),
                budget_secs: 10,
                message: "refused".into(),
            },
        ];
        let kinds: Vec<_> = errors.iter().map(|e| e.kind()).collect();
        assert_eq!(
            kinds.len(),
            kinds.iter().collect::<std::collections::HashSet<_>>().len()
        );
    }

    #[test]
    fn driver_absence_carries_the_fallback_trigger_kind() {
        let error = BrokerError::DriverAbsent {
            port: r"\soryn-fs".into(),
            message: "the system cannot find the file specified".into(),
        };
        assert_eq!(error.kind(), "driver.absent");
    }
}
