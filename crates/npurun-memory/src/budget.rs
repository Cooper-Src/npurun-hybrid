//! Shared physical-memory accounting across CPU, Adreno, and Hexagon consumers.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use thiserror::Error;

/// A runtime consumer that may access an allocation in shared system memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryTarget {
    /// CPU-accessible memory and host-side staging.
    Cpu,
    /// Qualcomm Adreno GPU.
    Adreno,
    /// Qualcomm Hexagon NPU / HTP.
    Hexagon,
}

impl MemoryTarget {
    fn index(self) -> usize {
        match self {
            Self::Cpu => 0,
            Self::Adreno => 1,
            Self::Hexagon => 2,
        }
    }
}

/// The intended use of a shared-memory allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryKind {
    /// Model weights or weight chunks.
    Weights,
    /// Persistent token history.
    KvCache,
    /// Intermediate tensors and operator scratch.
    Activations,
    /// Temporary upload, import, or DMA staging.
    Staging,
    /// Runtime, driver, and backend-owned allocations tracked by the host.
    Runtime,
}

/// Physical and per-consumer memory limits.
///
/// The physical limit represents the shared LPDDR pool visible to the
/// application. The safety reserve is subtracted before any allocation is
/// admitted. Per-target limits are accounting quotas, not separate RAM pools:
/// the same physical allocation can be attached to more than one target and
/// is counted only once against the physical limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLimits {
    /// Total shared physical memory available to this process and its devices.
    pub physical_bytes: u64,
    /// Bytes that must remain free for the OS, desktop, and unrelated processes.
    pub safety_reserve_bytes: u64,
    /// Maximum bytes attached to the CPU target.
    pub cpu_limit_bytes: u64,
    /// Maximum bytes attached to the Adreno target.
    pub adreno_limit_bytes: u64,
    /// Maximum bytes attached to the Hexagon target.
    pub hexagon_limit_bytes: u64,
}

impl MemoryLimits {
    fn target_limit(self, target: MemoryTarget) -> u64 {
        match target {
            MemoryTarget::Cpu => self.cpu_limit_bytes,
            MemoryTarget::Adreno => self.adreno_limit_bytes,
            MemoryTarget::Hexagon => self.hexagon_limit_bytes,
        }
    }
}

/// Errors returned by the shared-memory budget.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BudgetError {
    /// The safety reserve cannot exceed physical memory.
    #[error("safety reserve ({reserve_bytes}) exceeds physical memory ({physical_bytes})")]
    InvalidLimits {
        /// Configured safety reserve.
        reserve_bytes: u64,
        /// Configured physical capacity.
        physical_bytes: u64,
    },
    /// Zero-byte reservations are not useful and often indicate a planner bug.
    #[error("zero-byte allocations are not permitted")]
    ZeroByteAllocation,
    /// The shared physical pool cannot fit the requested allocation.
    #[error(
        "physical budget: {requested_bytes} requested, {used_bytes} used, {available_bytes} free"
    )]
    PhysicalLimitExceeded {
        /// Size of the attempted allocation.
        requested_bytes: u64,
        /// Physical bytes already reserved.
        used_bytes: u64,
        /// Remaining allocatable physical bytes at the time of failure.
        available_bytes: u64,
    },
    /// The selected target's quota cannot fit the requested allocation.
    #[error(
        "{target:?} quota: {requested_bytes} requested, {used_bytes} used, {limit_bytes} limit"
    )]
    TargetLimitExceeded {
        /// Target whose quota was exceeded.
        target: MemoryTarget,
        /// Size of the attempted allocation or attachment.
        requested_bytes: u64,
        /// Bytes already attached to this target.
        used_bytes: u64,
        /// Maximum bytes for this target.
        limit_bytes: u64,
    },
    /// The internal allocation identifier space is exhausted.
    #[error("memory allocation identifier space is exhausted")]
    IdentifierExhausted,
    /// An allocation handle no longer has a corresponding ledger record.
    #[error("memory allocation ledger entry no longer exists")]
    AllocationReleased,
    /// The ledger mutex was poisoned by a panic.
    #[error("shared-memory ledger lock was poisoned")]
    LockPoisoned,
}

/// Current shared-memory usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryStats {
    /// Total physical memory configured for the runtime.
    pub physical_bytes: u64,
    /// Memory withheld for the OS and unrelated processes.
    pub safety_reserve_bytes: u64,
    /// Physical bytes held by all live allocations, counted once each.
    pub physical_used_bytes: u64,
    /// Remaining allocatable physical bytes after usage and safety reserve.
    pub physical_available_bytes: u64,
    /// Bytes attached to the CPU target.
    pub cpu_used_bytes: u64,
    /// Bytes attached to the Adreno target.
    pub adreno_used_bytes: u64,
    /// Bytes attached to the Hexagon target.
    pub hexagon_used_bytes: u64,
    /// Number of live physical allocations.
    pub allocation_count: usize,
}

#[derive(Debug)]
struct AllocationRecord {
    bytes: u64,
    targets: [bool; 3],
}

#[derive(Debug)]
struct BudgetState {
    next_id: u64,
    physical_used: u64,
    target_used: [u64; 3],
    allocations: HashMap<u64, AllocationRecord>,
}

impl Default for BudgetState {
    fn default() -> Self {
        Self {
            next_id: 1,
            physical_used: 0,
            target_used: [0; 3],
            allocations: HashMap::new(),
        }
    }
}

/// A thread-safe ledger for allocations in the shared LPDDR pool.
#[derive(Clone)]
pub struct MemoryBudget {
    limits: Arc<MemoryLimits>,
    state: Arc<Mutex<BudgetState>>,
}

impl MemoryBudget {
    /// Create an empty budget with fixed physical and per-target limits.
    pub fn new(limits: MemoryLimits) -> Result<Self, BudgetError> {
        if limits.safety_reserve_bytes > limits.physical_bytes {
            return Err(BudgetError::InvalidLimits {
                reserve_bytes: limits.safety_reserve_bytes,
                physical_bytes: limits.physical_bytes,
            });
        }

        Ok(Self {
            limits: Arc::new(limits),
            state: Arc::new(Mutex::new(BudgetState::default())),
        })
    }

    /// Reserve physical bytes and attach the allocation to one initial target.
    ///
    /// The physical allocation is counted once. If another accelerator later
    /// imports or shares it, call MemoryAllocation::attach rather than making
    /// a second physical reservation for the same bytes.
    pub fn reserve(
        &self,
        target: MemoryTarget,
        bytes: u64,
        kind: MemoryKind,
    ) -> Result<MemoryAllocation, BudgetError> {
        if bytes == 0 {
            return Err(BudgetError::ZeroByteAllocation);
        }

        let mut state = self.state.lock().map_err(|_| BudgetError::LockPoisoned)?;
        let allocatable = self.limits.physical_bytes - self.limits.safety_reserve_bytes;
        if bytes > allocatable.saturating_sub(state.physical_used) {
            return Err(BudgetError::PhysicalLimitExceeded {
                requested_bytes: bytes,
                used_bytes: state.physical_used,
                available_bytes: allocatable.saturating_sub(state.physical_used),
            });
        }

        let index = target.index();
        let target_limit = self.limits.target_limit(target);
        if bytes > target_limit.saturating_sub(state.target_used[index]) {
            return Err(BudgetError::TargetLimitExceeded {
                target,
                requested_bytes: bytes,
                used_bytes: state.target_used[index],
                limit_bytes: target_limit,
            });
        }

        let id = state.next_id;
        state.next_id = state
            .next_id
            .checked_add(1)
            .ok_or(BudgetError::IdentifierExhausted)?;

        let mut targets = [false; 3];
        targets[index] = true;
        state.physical_used += bytes;
        state.target_used[index] += bytes;
        state.allocations.insert(
            id,
            AllocationRecord {
                bytes,
                targets,
            },
        );

        Ok(MemoryAllocation {
            lease: Arc::new(AllocationLease {
                id,
                bytes,
                kind,
                state: Arc::clone(&self.state),
                limits: Arc::clone(&self.limits),
            }),
        })
    }

    /// Return a consistent snapshot of physical and per-target usage.
    pub fn stats(&self) -> Result<MemoryStats, BudgetError> {
        let state = self.state.lock().map_err(|_| BudgetError::LockPoisoned)?;
        let allocatable = self.limits.physical_bytes - self.limits.safety_reserve_bytes;

        Ok(MemoryStats {
            physical_bytes: self.limits.physical_bytes,
            safety_reserve_bytes: self.limits.safety_reserve_bytes,
            physical_used_bytes: state.physical_used,
            physical_available_bytes: allocatable.saturating_sub(state.physical_used),
            cpu_used_bytes: state.target_used[MemoryTarget::Cpu.index()],
            adreno_used_bytes: state.target_used[MemoryTarget::Adreno.index()],
            hexagon_used_bytes: state.target_used[MemoryTarget::Hexagon.index()],
            allocation_count: state.allocations.len(),
        })
    }

    /// Return the immutable limits used by this budget.
    pub fn limits(&self) -> MemoryLimits {
        *self.limits
    }
}

#[derive(Debug)]
struct AllocationLease {
    id: u64,
    bytes: u64,
    kind: MemoryKind,
    state: Arc<Mutex<BudgetState>>,
    limits: Arc<MemoryLimits>,
}

impl Drop for AllocationLease {
    fn drop(&mut self) {
        // Drop cannot report a poisoned mutex. Recover the inner state so that
        // ordinary handle destruction still attempts to release its entry.
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(record) = state.allocations.remove(&self.id) {
            state.physical_used = state.physical_used.saturating_sub(record.bytes);
            for (index, attached) in record.targets.iter().enumerate() {
                if *attached {
                    state.target_used[index] =
                        state.target_used[index].saturating_sub(record.bytes);
                }
            }
        }
    }
}

/// A live shared-memory allocation.
///
/// Cloning this handle shares the same reservation; the physical allocation
/// is released when the final clone is dropped. The allocation can be attached
/// to several targets without counting its bytes more than once physically.
#[derive(Clone, Debug)]
pub struct MemoryAllocation {
    lease: Arc<AllocationLease>,
}

impl MemoryAllocation {
    /// Return the number of physical bytes held by this allocation.
    pub fn bytes(&self) -> u64 {
        self.lease.bytes
    }

    /// Return the allocation's intended use.
    pub fn kind(&self) -> MemoryKind {
        self.lease.kind
    }

    /// Attach another device target to this existing physical allocation.
    ///
    /// Returns true when a new target attachment was added, or false when the
    /// target was already attached. The target quota is checked independently
    /// from the physical pool; physical usage is not incremented.
    pub fn attach(&self, target: MemoryTarget) -> Result<bool, BudgetError> {
        let mut state = self
            .lease
            .state
            .lock()
            .map_err(|_| BudgetError::LockPoisoned)?;
        let record = state
            .allocations
            .get(&self.lease.id)
            .ok_or(BudgetError::AllocationReleased)?;
        let index = target.index();
        if record.targets[index] {
            return Ok(false);
        }

        let bytes = record.bytes;
        let used = state.target_used[index];
        let limit = self.lease.limits.target_limit(target);
        if bytes > limit.saturating_sub(used) {
            return Err(BudgetError::TargetLimitExceeded {
                target,
                requested_bytes: bytes,
                used_bytes: used,
                limit_bytes: limit,
            });
        }

        state.target_used[index] += bytes;
        if let Some(record) = state.allocations.get_mut(&self.lease.id) {
            record.targets[index] = true;
        }
        Ok(true)
    }

    /// Detach a target from this allocation without freeing the physical bytes.
    ///
    /// Returns true when an attachment was removed. The allocation itself is
    /// released only when its last handle is dropped.
    pub fn detach(&self, target: MemoryTarget) -> Result<bool, BudgetError> {
        let mut state = self
            .lease
            .state
            .lock()
            .map_err(|_| BudgetError::LockPoisoned)?;
        let index = target.index();
        let Some(record) = state.allocations.get(&self.lease.id) else {
            return Err(BudgetError::AllocationReleased);
        };
        if !record.targets[index] {
            return Ok(false);
        }

        let bytes = record.bytes;
        state.target_used[index] = state.target_used[index].saturating_sub(bytes);
        if let Some(record) = state.allocations.get_mut(&self.lease.id) {
            record.targets[index] = false;
        }
        Ok(true)
    }

    /// Return every target currently attached to this allocation.
    pub fn targets(&self) -> Result<Vec<MemoryTarget>, BudgetError> {
        let state = self
            .lease
            .state
            .lock()
            .map_err(|_| BudgetError::LockPoisoned)?;
        let record = state
            .allocations
            .get(&self.lease.id)
            .ok_or(BudgetError::AllocationReleased)?;

        let all = [
            MemoryTarget::Cpu,
            MemoryTarget::Adreno,
            MemoryTarget::Hexagon,
        ];
        Ok(all
            .into_iter()
            .enumerate()
            .filter_map(|(index, target)| record.targets[index].then_some(target))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BudgetError, MemoryBudget, MemoryKind, MemoryLimits, MemoryTarget,
    };

    fn limits() -> MemoryLimits {
        MemoryLimits {
            physical_bytes: 100,
            safety_reserve_bytes: 10,
            cpu_limit_bytes: 80,
            adreno_limit_bytes: 80,
            hexagon_limit_bytes: 80,
        }
    }

    #[test]
    fn shared_allocation_counts_once_physically() {
        let budget = MemoryBudget::new(limits()).unwrap();
        let allocation = budget
            .reserve(MemoryTarget::Adreno, 40, MemoryKind::Weights)
            .unwrap();

        assert!(allocation.attach(MemoryTarget::Hexagon).unwrap());
        assert!(!allocation.attach(MemoryTarget::Hexagon).unwrap());

        let stats = budget.stats().unwrap();
        assert_eq!(stats.physical_used_bytes, 40);
        assert_eq!(stats.adreno_used_bytes, 40);
        assert_eq!(stats.hexagon_used_bytes, 40);
        assert_eq!(stats.allocation_count, 1);
    }

    #[test]
    fn safety_reserve_is_never_allocated() {
        let budget = MemoryBudget::new(limits()).unwrap();
        budget
            .reserve(MemoryTarget::Cpu, 80, MemoryKind::Runtime)
            .unwrap();

        assert!(matches!(
            budget.reserve(MemoryTarget::Adreno, 11, MemoryKind::Weights),
            Err(BudgetError::PhysicalLimitExceeded { .. })
        ));
        assert_eq!(budget.stats().unwrap().physical_available_bytes, 10);
    }

    #[test]
    fn per_target_quotas_are_independent_of_shared_capacity() {
        let mut configured = limits();
        configured.adreno_limit_bytes = 32;
        let budget = MemoryBudget::new(configured).unwrap();

        budget
            .reserve(MemoryTarget::Adreno, 24, MemoryKind::Weights)
            .unwrap();
        assert!(matches!(
            budget.reserve(MemoryTarget::Adreno, 9, MemoryKind::Staging),
            Err(BudgetError::TargetLimitExceeded {
                target: MemoryTarget::Adreno,
                ..
            })
        ));
        assert_eq!(budget.stats().unwrap().physical_used_bytes, 24);
    }

    #[test]
    fn allocation_is_released_after_last_clone() {
        let budget = MemoryBudget::new(limits()).unwrap();
        let allocation = budget
            .reserve(MemoryTarget::Cpu, 20, MemoryKind::KvCache)
            .unwrap();
        let clone = allocation.clone();
        drop(allocation);
        assert_eq!(budget.stats().unwrap().physical_used_bytes, 20);
        drop(clone);
        assert_eq!(budget.stats().unwrap().physical_used_bytes, 0);
    }

    #[test]
    fn attaching_shared_memory_respects_the_second_target_quota() {
        let mut configured = limits();
        configured.hexagon_limit_bytes = 20;
        let budget = MemoryBudget::new(configured).unwrap();
        let allocation = budget
            .reserve(MemoryTarget::Adreno, 30, MemoryKind::Weights)
            .unwrap();

        assert!(matches!(
            allocation.attach(MemoryTarget::Hexagon),
            Err(BudgetError::TargetLimitExceeded {
                target: MemoryTarget::Hexagon,
                ..
            })
        ));
        let stats = budget.stats().unwrap();
        assert_eq!(stats.physical_used_bytes, 30);
        assert_eq!(stats.hexagon_used_bytes, 0);
    }

    #[test]
    fn detached_target_stops_counting_the_allocation_in_its_quota() {
        let budget = MemoryBudget::new(limits()).unwrap();
        let allocation = budget
            .reserve(MemoryTarget::Adreno, 30, MemoryKind::Weights)
            .unwrap();
        allocation.attach(MemoryTarget::Hexagon).unwrap();

        assert!(allocation.detach(MemoryTarget::Hexagon).unwrap());
        let stats = budget.stats().unwrap();
        assert_eq!(stats.physical_used_bytes, 30);
        assert_eq!(stats.hexagon_used_bytes, 0);
        assert_eq!(stats.adreno_used_bytes, 30);
    }

    #[test]
    fn rejects_invalid_reserve_and_zero_sized_allocations() {
        let mut invalid = limits();
        invalid.safety_reserve_bytes = 101;
        assert!(matches!(
            MemoryBudget::new(invalid),
            Err(BudgetError::InvalidLimits { .. })
        ));

        let budget = MemoryBudget::new(limits()).unwrap();
        assert_eq!(
            budget
                .reserve(MemoryTarget::Cpu, 0, MemoryKind::Runtime)
                .unwrap_err(),
            BudgetError::ZeroByteAllocation
        );
    }
}
