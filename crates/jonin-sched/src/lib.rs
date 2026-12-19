use jonin_graph::EdgeId;

/// Live OS memory pressure zone driving work-conserving bucketing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryPressure {
    /// Plentiful RAM: schedule strictly by critical-path weight.
    #[default]
    Green,
    /// Moderate RAM pressure: cap heavy bucket, fill remaining cores with light/medium work.
    Yellow,
    /// Critical RAM pressure: hard throttle via jobserver and optional freeze/thaw backstop.
    Red,
}

/// Coarse memory-weight class for pressure-driven bucketing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Bucket {
    Light,
    #[default]
    Medium,
    Heavy,
}

/// Ready-queue scheduler state.
#[derive(Debug, Default)]
pub struct Scheduler {
    pub pressure: MemoryPressure,
    ready: Vec<EdgeId>,
}

impl Scheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_ready(&mut self, edge: EdgeId) {
        self.ready.push(edge);
    }

    pub fn pop_next(&mut self) -> Option<EdgeId> {
        if self.pressure == MemoryPressure::Red {
            return None;
        }
        self.ready.pop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_pressure_pauses_dispatch() {
        let mut sched = Scheduler::new();
        sched.push_ready(EdgeId(1));
        sched.pressure = MemoryPressure::Red;
        assert_eq!(sched.pop_next(), None);
        sched.pressure = MemoryPressure::Green;
        assert_eq!(sched.pop_next(), Some(EdgeId(1)));
    }
}
