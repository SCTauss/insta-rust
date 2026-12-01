//! Windows Hypervisor Platform backend; the only module permitted to use `unsafe`.

mod memory;
pub(crate) mod paging;
mod partition;
#[cfg(test)]
mod tests;
mod vcpu;

use std::sync::Arc;

use crate::backend::{
    CancelHandle, GuestAddr, HypervisorBackend, Regs, SpecialRegs, VmExit, VmSlot,
};
use crate::error::{Error, Result};
use memory::Memory;
use partition::Partition;
use vcpu::Vcpu;

/// Single-vCPU WHP virtual machine with host-owned guest RAM at GPA 0.
pub struct Vm {
    // Field order is drop order: the vCPU goes before its partition, and the
    // partition (which holds the GPA mapping) goes before the RAM backing it.
    vcpu: Vcpu,
    _partition: Partition,
    memory: Memory,
}

impl HypervisorBackend for Vm {
    fn is_available() -> bool {
        partition::is_hypervisor_present()
    }

    fn create(ram_bytes: usize) -> Result<Self> {
        if !Self::is_available() {
            return Err(Error::Unavailable);
        }
        let memory = Memory::new(ram_bytes)?;
        let partition = Partition::new()?;
        // SAFETY: `memory` is moved into the returned `Vm` after `partition`, so it is
        // released only after the partition (and its mapping) is deleted. On early
        // return, locals drop in reverse order with the same guarantee.
        unsafe { partition.map(&memory, GuestAddr(0))? };
        // SAFETY: `partition` is set up and is stored after `vcpu` in `Vm`, so it
        // outlives the vCPU.
        let vcpu = unsafe { Vcpu::new(partition.handle(), 0)? };
        Ok(Self {
            vcpu,
            _partition: partition,
            memory,
        })
    }

    fn write(&mut self, addr: GuestAddr, bytes: &[u8]) -> Result<()> {
        self.memory.write(addr, bytes)
    }

    fn zero(&mut self, addr: GuestAddr, len: usize) -> Result<()> {
        self.memory.zero(addr, len)
    }

    fn set_regs(&mut self, regs: &Regs) -> Result<()> {
        self.vcpu.set_regs(regs)
    }

    fn regs(&self) -> Result<Regs> {
        self.vcpu.regs()
    }

    fn set_special_regs(&mut self, sregs: &SpecialRegs) -> Result<()> {
        self.vcpu.set_special_regs(sregs)
    }

    fn complete_io_in(&mut self, size_bytes: u8, value: u32) -> Result<()> {
        self.vcpu.complete_io_in(size_bytes, value)
    }

    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        self.vcpu.cancel_handle()
    }

    fn clear_cancel(&mut self) {
        self.vcpu.clear_cancel();
    }

    fn run(&mut self) -> Result<VmExit> {
        self.vcpu.run()
    }
}

struct PartitionBacking {
    // Field order is drop order: partition (holding GPA mapping) drops before backing RAM.
    partition: Partition,
    memory: Memory,
}

// SAFETY: WHP partition handles are thread-safe across distinct vCPU indices; `memory` is
// accessed only through disjoint `[slot_base..slot_base + slot_bytes]` slices owned by each `SlotVm`.
unsafe impl Send for PartitionBacking {}
// SAFETY: same as `Send` — each `SlotVm` operates solely on its own vCPU index and RAM slice.
unsafe impl Sync for PartitionBacking {}

/// Dedicated vCPU + disjoint RAM slice inside a shared multi-instance WHP partition.
pub struct SlotVm {
    // Drop vCPU before `backing` so all vCPUs are deleted before the partition/RAM.
    vcpu: Vcpu,
    backing: Arc<PartitionBacking>,
    slot_base: u64,
    slot_bytes: usize,
}

/// Creates a multi-vCPU WHP partition with `max_instances` isolated `slot_ram_bytes` slots.
pub(crate) fn create_slot_pool(max_instances: usize, slot_ram_bytes: usize) -> Result<Vec<SlotVm>> {
    if !Vm::is_available() {
        return Err(Error::Unavailable);
    }
    paging::validate_ram_bytes(slot_ram_bytes)?;
    let count_u32 = u32::try_from(max_instances).map_err(|_| Error::BadSize {
        size_bytes: max_instances,
    })?;
    if max_instances == 0 {
        return Err(Error::BadSize { size_bytes: 0 });
    }
    let total_bytes = max_instances
        .checked_mul(slot_ram_bytes)
        .ok_or(Error::BadSize {
            size_bytes: usize::MAX,
        })?;

    let memory = Memory::new(total_bytes)?;
    let partition = Partition::with_processors(count_u32)?;
    // SAFETY: `memory` is stored after `partition` in `PartitionBacking`, outliving the mapping.
    unsafe { partition.map(&memory, GuestAddr(0))? };
    let backing = Arc::new(PartitionBacking { partition, memory });

    let mut slots = Vec::with_capacity(max_instances);
    for idx in 0..max_instances {
        // SAFETY: `backing` is stored after `vcpu` in `SlotVm` and outlives it.
        let vcpu = unsafe { Vcpu::new(backing.partition.handle(), idx as u32)? };
        slots.push(SlotVm {
            vcpu,
            backing: Arc::clone(&backing),
            slot_base: (idx * slot_ram_bytes) as u64,
            slot_bytes: slot_ram_bytes,
        });
    }
    Ok(slots)
}

impl HypervisorBackend for SlotVm {
    fn is_available() -> bool {
        Vm::is_available()
    }

    fn create(_ram_bytes: usize) -> Result<Self> {
        Err(Error::Unavailable)
    }

    fn write(&mut self, addr: GuestAddr, bytes: &[u8]) -> Result<()> {
        // SAFETY: `SlotVm` has exclusive ownership of `[slot_base..slot_base + slot_bytes]`.
        unsafe {
            self.backing
                .memory
                .write_disjoint(self.slot_base, self.slot_bytes, addr, bytes)
        }
    }

    fn zero(&mut self, addr: GuestAddr, len: usize) -> Result<()> {
        // SAFETY: `SlotVm` has exclusive ownership of `[slot_base..slot_base + slot_bytes]`.
        unsafe {
            self.backing
                .memory
                .zero_disjoint(self.slot_base, self.slot_bytes, addr, len)
        }
    }

    fn set_regs(&mut self, regs: &Regs) -> Result<()> {
        self.vcpu.set_regs(regs)
    }

    fn regs(&self) -> Result<Regs> {
        self.vcpu.regs()
    }

    fn set_special_regs(&mut self, sregs: &SpecialRegs) -> Result<()> {
        self.vcpu.set_special_regs(sregs)
    }

    fn complete_io_in(&mut self, size_bytes: u8, value: u32) -> Result<()> {
        self.vcpu.complete_io_in(size_bytes, value)
    }

    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        self.vcpu.cancel_handle()
    }

    fn clear_cancel(&mut self) {
        self.vcpu.clear_cancel();
    }

    fn run(&mut self) -> Result<VmExit> {
        self.vcpu.run()
    }
}

impl VmSlot for SlotVm {
    fn slot_base(&self) -> u64 {
        self.slot_base
    }

    fn slot_bytes(&self) -> usize {
        self.slot_bytes
    }
}

/// Maps a failed WHP call to a typed [`Error`] tagged with the API name.
fn failed(call: &'static str) -> impl FnOnce(windows::core::Error) -> Error {
    move |err| Error::Hypervisor {
        call,
        code: err.code().0,
    }
}
