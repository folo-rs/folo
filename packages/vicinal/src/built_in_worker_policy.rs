//! Private implementation shared by the public built-in worker policies.

use std::any::type_name;
use std::collections::BTreeSet;
use std::fmt::{Debug, Display, Formatter, Result as FmtResult, Write as FmtWrite};
use std::io;
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::thread::Builder;

use many_cpus::{MemoryRegionId, Processor, ProcessorId, ProcessorSet, SystemHardware};

use crate::worker_policy::{
    BindContext, BindError, BoundPolicy, WorkerGroup, WorkerGroupId, WorkerGroups, WorkerPolicy,
};
use crate::{EagerProcessorHardwareMismatch, GroupId, NEVER_POISONED, SubmissionTarget};

/// Owns the policy-owned topology and worker-count configuration for every built-in facade.
///
/// Binding consumes this configuration and installs a pool-specific routing value. The runtime
/// sees only groups and worker reservations, so built-ins have the same capabilities as custom
/// policies using [`vicinal::worker_policy`].
#[derive(Debug)]
pub(crate) struct BuiltInWorkerPolicy {
    kind: PolicyKind,
    count: NonZero<u32>,
}

impl BuiltInWorkerPolicy {
    #[must_use]
    pub(crate) fn per_processor(count: NonZero<u32>) -> Self {
        Self::new(PolicyKind::Processor, count)
    }

    #[must_use]
    pub(crate) fn per_memory_region(count: NonZero<u32>) -> Self {
        Self::new(PolicyKind::MemoryRegion, count)
    }

    #[must_use]
    pub(crate) fn per_system(count: NonZero<u32>) -> Self {
        Self::new(PolicyKind::System, count)
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn worker_count(&self) -> NonZero<u32> {
        self.count
    }

    #[cfg(test)]
    pub(crate) fn submission_target(&self, hardware: &SystemHardware) -> SubmissionTarget {
        match self.kind {
            PolicyKind::Processor => {
                let processor = hardware.current_processor_id();
                SubmissionTarget {
                    group: GroupId::Processor(processor),
                    processor,
                }
            }
            PolicyKind::MemoryRegion => {
                hardware.with_current_processor(|processor| SubmissionTarget {
                    group: GroupId::MemoryRegion(processor.memory_region_id()),
                    processor: processor.id(),
                })
            }
            PolicyKind::System => SubmissionTarget {
                group: GroupId::System,
                processor: hardware.current_processor_id(),
            },
        }
    }

    fn new(kind: PolicyKind, count: NonZero<u32>) -> Self {
        Self { kind, count }
    }

    pub(crate) fn bind_built_in(
        self,
        context: BindContext<'_>,
    ) -> Result<BoundBuiltInPolicy, BindError> {
        self.bind_built_in_with(context, spawn_entry)
    }

    fn bind_built_in_with(
        self,
        context: BindContext<'_>,
        mut spawn: impl FnMut(Builder, PolicyWorkerEntry) -> io::Result<()>,
    ) -> Result<BoundBuiltInPolicy, BindError> {
        let bound = BoundBuiltInPolicy::new(
            context.hardware(),
            self.kind,
            self.count,
            context.pool_name(),
        );
        if let Some(processors) = context.eager() {
            bound.bind_eager(context.groups(), processors, &mut spawn)?;
        }
        Ok(bound)
    }
}

impl Clone for BuiltInWorkerPolicy {
    fn clone(&self) -> Self {
        Self::new(self.kind, self.count)
    }
}

impl WorkerPolicy for BuiltInWorkerPolicy {
    fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
        self.bind_built_in(context)
    }
}

/// Caches policy-owned routes while retaining no special runtime routing state.
pub(crate) struct BoundBuiltInPolicy {
    hardware: SystemHardware,
    count: NonZero<u32>,
    pool_name: Arc<str>,
    routes: PolicyRoutes,
}

impl BoundBuiltInPolicy {
    fn new(
        hardware: &SystemHardware,
        kind: PolicyKind,
        count: NonZero<u32>,
        pool_name: &str,
    ) -> Self {
        let routes = match kind {
            PolicyKind::Processor => PolicyRoutes::Processor {
                groups: std::iter::repeat_with(OnceLock::new)
                    .take(hardware.max_processor_count())
                    .collect(),
            },
            PolicyKind::MemoryRegion => {
                let ids = hardware
                    .all_processors()
                    .iter()
                    .map(Processor::memory_region_id)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Box<[_]>>();
                PolicyRoutes::MemoryRegion {
                    groups: std::iter::repeat_with(OnceLock::new)
                        .take(ids.len())
                        .collect(),
                    ids,
                    members: member_processors(hardware),
                }
            }
            PolicyKind::System => PolicyRoutes::System {
                group: OnceLock::new(),
                members: member_processors(hardware),
            },
        };
        Self {
            hardware: hardware.clone(),
            count,
            pool_name: Arc::from(pool_name),
            routes,
        }
    }

    fn bind_eager(
        &self,
        registry: &WorkerGroups,
        processors: &ProcessorSet,
        spawn: &mut impl FnMut(Builder, PolicyWorkerEntry) -> io::Result<()>,
    ) -> Result<(), BindError> {
        let mut groups = Vec::new();
        for_each_eager_group(self.routes.kind(), processors, |locality, affinity| {
            groups.push(Self::prepare_group(registry, locality, affinity));
        });

        for prepared in groups {
            self.install_prepared(&prepared);
            start_workers(
                &prepared.group,
                prepared.locality,
                &prepared.affinity,
                self.count,
                &self.pool_name,
                spawn,
            )
            .map_err(|error| {
                BindError::new(EagerWorkerSpawnRefused::caused_by(prepared.locality, error))
            })?;
        }
        Ok(())
    }

    fn select_group(&self, registry: &WorkerGroups) -> WorkerGroupId {
        match &self.routes {
            PolicyRoutes::Processor { groups } => {
                let processor = self.hardware.current_processor_id();
                let slot = groups
                    .get(processor as usize)
                    .expect("the topology supplies a slot for every processor ID");
                *slot.get_or_init(|| {
                    let locality = GroupId::Processor(processor);
                    let prepared = self.prepare_singleton(registry, locality, processor);
                    start_workers_or_panic(
                        &prepared.group,
                        locality,
                        &prepared.affinity,
                        self.count,
                        &self.pool_name,
                    );
                    prepared.group.id()
                })
            }
            PolicyRoutes::MemoryRegion {
                ids,
                groups,
                members,
            } => {
                let (region, processor) = self.hardware.with_current_processor(|processor| {
                    (processor.memory_region_id(), processor.id())
                });
                let index = ids
                    .binary_search(&region)
                    .expect("every eligible memory region has a policy slot");
                let slot = groups
                    .get(index)
                    .expect("the region index came from the matching group table");
                self.select_shared_group(
                    registry,
                    slot,
                    members,
                    SubmissionTarget {
                        group: GroupId::MemoryRegion(region),
                        processor,
                    },
                )
            }
            PolicyRoutes::System { group, members } => self.select_shared_group(
                registry,
                group,
                members,
                SubmissionTarget {
                    group: GroupId::System,
                    processor: self.hardware.current_processor_id(),
                },
            ),
        }
    }

    fn select_shared_group(
        &self,
        registry: &WorkerGroups,
        slot: &OnceLock<SharedRoute>,
        members: &[(ProcessorId, AtomicBool)],
        target: SubmissionTarget,
    ) -> WorkerGroupId {
        let route = slot.get_or_init(|| {
            let route = self.prepare_singleton(registry, target.group, target.processor);
            membership(members, target.processor).store(true, Ordering::Release);
            start_workers_or_panic(
                &route.group,
                target.group,
                &route.affinity,
                self.count,
                &self.pool_name,
            );
            SharedRoute {
                group: route.group,
                affinity: route.affinity,
            }
        });
        self.expand_if_needed(route, members, target);
        route.group.id()
    }

    fn prepare_singleton(
        &self,
        registry: &WorkerGroups,
        locality: GroupId,
        processor: ProcessorId,
    ) -> PreparedGroup {
        let affinity = self
            .hardware
            .all_processors()
            .to_builder()
            .filter(|candidate| candidate.id() == processor && locality.contains(candidate))
            .take_all()
            .expect("the policy selected the group's locality from the sampled processor");
        Self::prepare_group(registry, locality, affinity)
    }

    fn prepare_group(
        registry: &WorkerGroups,
        locality: GroupId,
        affinity: ProcessorSet,
    ) -> PreparedGroup {
        let affinity = Arc::new(RwLock::new(affinity));
        let group = registry.add(BuiltInGroupDescription {
            locality,
            affinity: Arc::clone(&affinity),
        });
        PreparedGroup {
            group,
            locality,
            affinity,
        }
    }

    fn install_prepared(&self, prepared: &PreparedGroup) {
        match (&self.routes, prepared.locality) {
            (PolicyRoutes::Processor { groups }, GroupId::Processor(processor)) => {
                groups
                    .get(processor as usize)
                    .expect("the eager processor came from this hardware")
                    .set(prepared.group.id())
                    .expect("eager preparation visits each processor once");
            }
            (
                PolicyRoutes::MemoryRegion {
                    ids,
                    groups,
                    members,
                },
                GroupId::MemoryRegion(region),
            ) => {
                Self::mark_initial_members(
                    members,
                    &prepared.affinity.read().expect(NEVER_POISONED),
                );
                let route = SharedRoute {
                    group: prepared.group.clone(),
                    affinity: Arc::clone(&prepared.affinity),
                };
                groups
                    .get(
                        ids.binary_search(&region)
                            .expect("the eager region came from this hardware"),
                    )
                    .expect("the matching region group slot exists")
                    .set(route)
                    .expect("eager preparation visits each region once");
            }
            (PolicyRoutes::System { group, members }, GroupId::System) => {
                Self::mark_initial_members(
                    members,
                    &prepared.affinity.read().expect(NEVER_POISONED),
                );
                group
                    .set(SharedRoute {
                        group: prepared.group.clone(),
                        affinity: Arc::clone(&prepared.affinity),
                    })
                    .expect("eager preparation visits the system once");
            }
            _ => panic!("the prepared worker group's locality does not match the built-in policy"),
        }
    }

    fn expand_if_needed(
        &self,
        route: &SharedRoute,
        members: &[(ProcessorId, AtomicBool)],
        target: SubmissionTarget,
    ) {
        let member = membership(members, target.processor);
        if member.load(Ordering::Acquire) {
            return;
        }

        let mut current = route.affinity.write().expect(NEVER_POISONED);
        if member.load(Ordering::Acquire) {
            return;
        }

        let existing = current.iter().map(Processor::id).collect::<BTreeSet<_>>();
        *current = self
            .hardware
            .all_processors()
            .to_builder()
            .filter(|processor| {
                target.group.contains(processor)
                    && (processor.id() == target.processor || existing.contains(&processor.id()))
            })
            .take_all()
            .expect("the filter includes the policy's sampled processor");

        // Keep the snapshot, update revision and membership bit in one serialized publication.
        // A competing submitter either observes the member as ready or rebuilds from this
        // snapshot after acquiring the write lock, so it cannot erase an earlier processor.
        route.group.enqueue_update();
        member.store(true, Ordering::Release);
        drop(current);
    }

    fn mark_initial_members(members: &[(ProcessorId, AtomicBool)], affinity: &ProcessorSet) {
        for processor in affinity {
            membership(members, processor.id()).store(true, Ordering::Release);
        }
    }
}

impl BoundPolicy for BoundBuiltInPolicy {
    fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
        Self::select_group(self, groups)
    }
}

#[cfg(test)]
impl BoundPolicy for Arc<BoundBuiltInPolicy> {
    fn select_group(&self, groups: &WorkerGroups) -> WorkerGroupId {
        BoundBuiltInPolicy::select_group(self.as_ref(), groups)
    }
}

impl Debug for BoundBuiltInPolicy {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(type_name::<Self>())
    }
}

/// Keeps a shared worker group's handle and the affinity its workers apply on update.
#[derive(Debug)]
struct SharedRoute {
    group: WorkerGroup,
    affinity: Arc<RwLock<ProcessorSet>>,
}

/// Formats a built-in group's current policy-owned permitted processor set.
struct BuiltInGroupDescription {
    locality: GroupId,
    affinity: Arc<RwLock<ProcessorSet>>,
}

impl BuiltInGroupDescription {
    fn snapshot(&self) -> ProcessorSet {
        self.affinity.read().expect(NEVER_POISONED).clone()
    }
}

impl Display for BuiltInGroupDescription {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let affinity = self.snapshot();
        write_description(f, self.locality, &affinity)
    }
}

/// Writes one immutable affinity snapshot without holding policy state locks.
fn write_description(
    f: &mut impl FmtWrite,
    locality: GroupId,
    affinity: &ProcessorSet,
) -> FmtResult {
    write!(f, "{locality} [")?;
    let mut processors = affinity.iter();
    if let Some(first) = processors.next() {
        write!(f, "{}", first.id())?;
        for processor in processors {
            write!(f, ",{}", processor.id())?;
        }
    }
    f.write_str("]")
}

/// Collects the state needed to publish one group and start its workers.
struct PreparedGroup {
    group: WorkerGroup,
    locality: GroupId,
    affinity: Arc<RwLock<ProcessorSet>>,
}

enum PolicyRoutes {
    Processor {
        groups: Box<[OnceLock<WorkerGroupId>]>,
    },
    MemoryRegion {
        ids: Box<[MemoryRegionId]>,
        groups: Box<[OnceLock<SharedRoute>]>,
        members: Box<[(ProcessorId, AtomicBool)]>,
    },
    System {
        group: OnceLock<SharedRoute>,
        members: Box<[(ProcessorId, AtomicBool)]>,
    },
}

impl PolicyRoutes {
    fn kind(&self) -> PolicyKind {
        match self {
            Self::Processor { .. } => PolicyKind::Processor,
            Self::MemoryRegion { .. } => PolicyKind::MemoryRegion,
            Self::System { .. } => PolicyKind::System,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PolicyKind {
    Processor,
    MemoryRegion,
    System,
}

/// Identifies the locality of the worker group whose thread could not start during binding.
#[ohno::error]
#[display("failed to start an eager worker in {locality:?}")]
struct EagerWorkerSpawnRefused {
    locality: GroupId,
}

/// Starts the configured public worker reservations without a worker-readiness handshake.
fn start_workers(
    group: &WorkerGroup,
    locality: GroupId,
    affinity: &Arc<RwLock<ProcessorSet>>,
    count: NonZero<u32>,
    pool_name: &str,
    spawn: &mut impl FnMut(Builder, PolicyWorkerEntry) -> io::Result<()>,
) -> io::Result<()> {
    for worker_index in 0..count.get() {
        let worker = group.add_worker().on_update({
            let affinity = Arc::clone(affinity);
            move || {
                // Copy the immutable snapshot before pinning, outside the policy lock. Expansion
                // may continue without waiting for the operating system affinity call.
                let snapshot = affinity.read().expect(NEVER_POISONED).clone();
                snapshot.pin_current_thread_to();
            }
        });
        let builder = Builder::new().name(format!("{pool_name}-{locality}-{worker_index}"));
        spawn(builder, Box::new(move || worker.run()))?;
    }
    Ok(())
}

fn start_workers_or_panic(
    group: &WorkerGroup,
    locality: GroupId,
    affinity: &Arc<RwLock<ProcessorSet>>,
    count: NonZero<u32>,
    pool_name: &str,
) {
    start_workers(
        group,
        locality,
        affinity,
        count,
        pool_name,
        &mut spawn_entry,
    )
    .unwrap_or_else(|error| panic!("failed to start worker in {locality:?}: {error}"));
}

fn spawn_entry(builder: Builder, entry: PolicyWorkerEntry) -> io::Result<()> {
    _ = builder.spawn(entry)?;
    Ok(())
}

pub(crate) type PolicyWorkerEntry = Box<dyn FnOnce() + Send>;

pub(crate) fn validate_eager_processors(
    hardware: &SystemHardware,
    processors: &ProcessorSet,
) -> Result<(), EagerProcessorHardwareMismatch> {
    let eligible: BTreeSet<_> = hardware.all_processors().into_iter().collect();
    let Some(backing_processors) = processors.to_builder().take_all() else {
        return Err(EagerProcessorHardwareMismatch::new());
    };
    let belongs_to_pool_hardware = processors
        .iter()
        .chain(backing_processors.iter())
        .all(|processor| eligible.contains(processor));
    if !belongs_to_pool_hardware {
        return Err(EagerProcessorHardwareMismatch::new());
    }

    Ok(())
}

fn member_processors(hardware: &SystemHardware) -> Box<[(ProcessorId, AtomicBool)]> {
    let mut processors = hardware
        .all_processors()
        .iter()
        .map(|processor| (processor.id(), AtomicBool::new(false)))
        .collect::<Vec<_>>();
    processors.sort_unstable_by_key(|(id, _)| *id);
    processors.into_boxed_slice()
}

fn membership(members: &[(ProcessorId, AtomicBool)], processor: ProcessorId) -> &AtomicBool {
    let index = members
        .binary_search_by_key(&processor, |(id, _)| *id)
        .expect("membership copied every eligible processor identity");
    &members
        .get(index)
        .expect("binary search returned an index from the membership table")
        .1
}

fn for_each_eager_group(
    policy: PolicyKind,
    processors: &ProcessorSet,
    mut visit: impl FnMut(GroupId, ProcessorSet),
) {
    match policy {
        PolicyKind::Processor => {
            let mut seen_processors = BTreeSet::new();
            for affinity in processors.decompose() {
                let id = affinity.processors().first().id();
                if seen_processors.insert(id) {
                    visit(GroupId::Processor(id), affinity);
                }
            }
        }
        PolicyKind::MemoryRegion => {
            let regions = processors
                .iter()
                .map(Processor::memory_region_id)
                .collect::<BTreeSet<_>>();
            for region in regions {
                let affinity = processors
                    .filter(|processor| processor.memory_region_id() == region)
                    .expect("eager regions came from the selected processor set");
                visit(GroupId::MemoryRegion(region), affinity);
            }
        }
        PolicyKind::System => visit(GroupId::System, processors.clone()),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::fmt::Write as FmtWrite;
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Arc, OnceLock};

    use many_cpus::SystemHardware;
    use many_cpus::fake::HardwareBuilder;
    use new_zealand::nz;
    use ohno::ErrorExt;

    use super::*;
    use crate::Pool;

    /// Records formatted text while asserting that description output may take the policy lock.
    struct ReentrantWriter {
        affinity: Arc<RwLock<ProcessorSet>>,
        output: String,
    }

    impl FmtWrite for ReentrantWriter {
        fn write_str(&mut self, s: &str) -> FmtResult {
            assert!(
                self.affinity.try_write().is_ok(),
                "formatting must not run while holding the affinity lock"
            );
            self.output.push_str(s);
            Ok(())
        }
    }

    #[test]
    fn eager_spawn_refusal_preserves_error_and_cleans_reservation() {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(2), nz!(2)));
        let (refused, refusal) = channel();
        let refused = OnceLock::from(refused);
        let error = Pool::builder()
            .hardware(hardware.clone())
            .eager(hardware.all_processors())
            .worker_policy(RefusingPolicy { refused })
            .build()
            .unwrap_err();

        assert!(error.find_source::<EagerWorkerSpawnRefused>().is_some());
        _ = refusal.recv().unwrap();
    }

    #[test]
    fn description_writes_after_releasing_affinity_lock() {
        let hardware = SystemHardware::fake(HardwareBuilder::from_counts(nz!(2), nz!(1)));
        let affinity = Arc::new(RwLock::new(hardware.all_processors()));
        let description = BuiltInGroupDescription {
            locality: GroupId::System,
            affinity: Arc::clone(&affinity),
        };
        let snapshot = description.snapshot();
        let mut writer = ReentrantWriter {
            affinity,
            output: String::new(),
        };

        write_description(&mut writer, description.locality, &snapshot).unwrap();

        assert!(!writer.output.is_empty());
    }

    #[derive(Debug)]
    struct RefusingPolicy {
        refused: OnceLock<Sender<GroupId>>,
    }

    impl WorkerPolicy for RefusingPolicy {
        fn bind(self, context: BindContext<'_>) -> Result<impl BoundPolicy, BindError> {
            let mut attempts = 0_u32;
            BuiltInWorkerPolicy::per_memory_region(nz!(1)).bind_built_in_with(
                context,
                |builder, entry| {
                    attempts = attempts
                        .checked_add(1)
                        .expect("the eager test performs fewer attempts than addressable workers");
                    if attempts == 2 {
                        _ = self.refused.get().unwrap().send(GroupId::MemoryRegion(1));
                        Err(io::Error::other("injected eager refusal"))
                    } else {
                        _ = builder.spawn(entry)?;
                        Ok(())
                    }
                },
            )
        }
    }
}
