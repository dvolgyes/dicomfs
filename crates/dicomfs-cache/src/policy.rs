use std::time::Duration;

const MIB: u64 = 1 << 20;

/// Validity periods and memory bounds of the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// Validity of listings not scoped to one patient, study or series.
    pub global_ttl: Duration,
    /// Validity of scoped listings while their scope is active.
    pub active_ttl: Duration,
    /// Time without activity after which a scope is quiet.
    pub quiet_window: Duration,
    /// Validity of scoped listings while their scope is quiet.
    pub quiet_ttl: Duration,
    /// Most bytes kept in memory.
    pub memory_max: u64,
    /// Largest single answer kept in memory; larger ones pass through.
    pub memory_max_item: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            global_ttl: Duration::from_mins(2),
            active_ttl: Duration::from_mins(1),
            quiet_window: Duration::from_hours(1),
            quiet_ttl: Duration::from_hours(1),
            memory_max: 512 * MIB,
            memory_max_item: 64 * MIB,
        }
    }
}
