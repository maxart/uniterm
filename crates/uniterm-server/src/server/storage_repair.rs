//! Ordered storage fences keep the emergency descriptor reserve available
//! until the writer acknowledges both outstanding work and any retry.
use super::*;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StorageRepair {
    PriorWrites,
    QueuePriorCheckpoint,
    QueueRetryCheckpoint,
    RetryWrites,
}

impl Server {
    pub(super) fn release_storage_capacity(&mut self) {
        // Leave half a full bootstrap reserve protected from other runtime
        // activity. The catalog and atomic checkpoint open only a few files.
        if self.storage_repair.is_none() {
            self.upgrade_reserve
                .truncate(self.upgrade_reserve.len().saturating_sub(6));
        }
    }

    pub(super) fn begin_storage_repair(&mut self) {
        self.storage_repair_timeout = false;
        self.storage_repair_deadline
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
        // A checkpoint may still be queued on the core behind an earlier
        // snapshot. Place the fence after the actual write reaches the outbox.
        if self.checkpoint_pending && self.event_writes_enabled && !self.journal_failed {
            self.storage_repair = Some(StorageRepair::QueuePriorCheckpoint);
        } else {
            self.fence_storage(StorageRepair::PriorWrites);
        }
    }

    pub(super) fn storage_checkpoint_submitted(&mut self) {
        match self.storage_repair {
            Some(StorageRepair::QueuePriorCheckpoint) => {
                self.fence_storage(StorageRepair::PriorWrites)
            }
            Some(StorageRepair::QueueRetryCheckpoint) => {
                self.fence_storage(StorageRepair::RetryWrites)
            }
            _ => {}
        }
    }

    fn fence_storage(&mut self, phase: StorageRepair) {
        self.storage_repair = Some(phase);
        self.storage_fence = self.storage_fence.wrapping_add(1);
        self.agents
            .send(uniterm_proto::CoreToAgent::StorageRepairFence {
                request: self.storage_fence,
            });
    }

    pub(super) fn storage_fenced(&mut self, request: u64) {
        if request != self.storage_fence
            || !matches!(
                self.storage_repair,
                Some(StorageRepair::PriorWrites | StorageRepair::RetryWrites)
            )
        {
            return;
        }
        if self.storage_repair == Some(StorageRepair::PriorWrites) {
            // All earlier errors, including any racing the doctor's request,
            // are now known. Allow at most one retry per operator request.
            if self.checkpoint_error.is_some() && !self.journal_failed && self.event_writes_enabled
            {
                self.storage_repair = Some(StorageRepair::QueueRetryCheckpoint);
                self.persist();
                return;
            }
            if self.catalog_error.is_some() {
                self.persist_workspace_definition();
                self.fence_storage(StorageRepair::RetryWrites);
                return;
            }
        }
        self.finish_storage_repair();
    }

    fn finish_storage_repair(&mut self) {
        self.storage_repair = None;
        self.storage_repair_deadline = None;
        self.reserve_upgrade_capacity();
    }

    pub(super) fn expire_storage_repair(&mut self) {
        if self
            .storage_repair_deadline
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            // A stopped or stuck worker cannot retain the admission fence.
            // Its eventual replies still update the authoritative disk errors.
            self.storage_repair_timeout = true;
            self.finish_storage_repair();
        }
    }
}
