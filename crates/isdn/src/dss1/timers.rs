use std::time::Duration;

/// Network-side layer 3 timers (Q.931 table 9-1, EN 300 403).
///
/// Defaults follow Q.931 table 9-1 as modified by EN 300 403-1 V1.3.2:
/// T309 is 6 to 12 s and T310 30 to 40 s in DSS1. SPEC-CHECK: the
/// unmodified values come from Q.931 from memory, not the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timers {
    /// ALERTING received, waiting for CONNECT. Q.931 minimum 3 minutes.
    pub t301: Duration,
    /// Overlap receiving: time between digits. Q.931 gives 10-15 s; the
    /// gateway's dial plan usually decides sooner through
    /// [`super::Config::number_complete`].
    pub t302: Duration,
    /// SETUP sent, waiting for the first answer. Sent twice.
    pub t303: Duration,
    /// DISCONNECT sent, waiting for RELEASE.
    pub t305: Duration,
    /// RELEASE sent, waiting for RELEASE COMPLETE. Sent twice.
    pub t308: Duration,
    /// Data link lost during an active call. DSS1: (N200 + 1) x T200 +
    /// 2 s, which is 6 s with layer 2 defaults.
    pub t309: Duration,
    /// CALL PROCEEDING received, waiting for ALERTING or CONNECT.
    pub t310: Duration,
}

impl Default for Timers {
    fn default() -> Self {
        Timers {
            t301: Duration::from_secs(180),
            t302: Duration::from_secs(15),
            t303: Duration::from_secs(4),
            t305: Duration::from_secs(30),
            t308: Duration::from_secs(4),
            t309: Duration::from_secs(6),
            t310: Duration::from_secs(35),
        }
    }
}
