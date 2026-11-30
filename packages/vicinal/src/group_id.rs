use std::fmt;

use many_cpus::{MemoryRegionId, Processor, ProcessorId};

/// Identifies a built-in worker group by the processor, memory region or system it serves.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GroupId {
    Processor(ProcessorId),
    MemoryRegion(MemoryRegionId),
    System,
}

impl GroupId {
    // Excluding the sampled processor prevents worker startup and can strand tests waiting
    // for a worker to initialize.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn contains(self, processor: &Processor) -> bool {
        match self {
            Self::Processor(id) => processor.id() == id,
            Self::MemoryRegion(id) => processor.memory_region_id() == id,
            Self::System => true,
        }
    }
}

impl fmt::Display for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Processor(id) => write!(f, "p{id}"),
            Self::MemoryRegion(id) => write!(f, "r{id}"),
            Self::System => f.write_str("s"),
        }
    }
}

/// The submitting processor and the group selected from the same topology observation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SubmissionTarget {
    pub(crate) group: GroupId,
    pub(crate) processor: ProcessorId,
}
