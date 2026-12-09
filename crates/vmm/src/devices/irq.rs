//! Interrupt lines from devices to the interrupt controller.

use std::sync::Arc;

/// Something that takes interrupt inputs: the GIC, or a recorder in tests.
pub trait IrqSink: Send + Sync {
    /// Drive interrupt `intid`'s input high or low.
    fn set_irq_level(&self, intid: u32, level: bool);
}

/// A device's interrupt output, wired to one interrupt of the controller. All of the
/// machine's device interrupts are level-triggered: a device holds its line high while it
/// wants attention.
#[derive(Clone)]
pub struct IrqLine {
    sink: Arc<dyn IrqSink>,
    intid: u32,
}

impl IrqLine {
    /// A line driving interrupt `intid` of `sink`.
    pub fn new(sink: Arc<dyn IrqSink>, intid: u32) -> IrqLine {
        IrqLine { sink, intid }
    }

    /// The interrupt ID this line drives.
    pub fn intid(&self) -> u32 {
        self.intid
    }

    /// Drive the line.
    pub fn set(&self, level: bool) {
        self.sink.set_irq_level(self.intid, level);
    }
}

impl std::fmt::Debug for IrqLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "IrqLine({})", self.intid)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    /// Records the level of every interrupt, for device tests.
    #[derive(Default)]
    pub(crate) struct RecordingSink(Mutex<HashMap<u32, bool>>);

    impl RecordingSink {
        pub(crate) fn level(&self, intid: u32) -> bool {
            self.0.lock().unwrap().get(&intid).copied().unwrap_or(false)
        }
    }

    impl IrqSink for RecordingSink {
        fn set_irq_level(&self, intid: u32, level: bool) {
            self.0.lock().unwrap().insert(intid, level);
        }
    }

    /// A line to a fresh recorder.
    pub(crate) fn line(intid: u32) -> (IrqLine, Arc<RecordingSink>) {
        let sink = Arc::new(RecordingSink::default());
        (IrqLine::new(sink.clone(), intid), sink)
    }

    #[test]
    fn drives_its_interrupt() {
        let (line, sink) = line(42);
        line.set(true);
        assert!(sink.level(42) && !sink.level(41));
        line.set(false);
        assert!(!sink.level(42));
        assert_eq!(line.intid(), 42);
    }
}
