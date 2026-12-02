//! Multi-instance hardware isolation and Erlang-style restart-intensity supervisor.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::backend::{CancelHandle, GuestAddr, HypervisorBackend, VmSlot};
use crate::error::{Error, Result};
use crate::loader::ElfImage;
use crate::{ExitStatus, MAX_CAPTURE_BYTES, run_vm_loop};

/// Default per-slot guest RAM allocation (4 MiB).
pub const DEFAULT_SLOT_RAM_BYTES: usize = 4 * 1024 * 1024;

/// Opaque handle identifying a supervised bare-metal guest instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InstanceId(pub usize);

/// Erlang-style restart-intensity budget: trip quarantine if `max_restarts` occur within `max_window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    pub max_restarts: u32,
    pub max_window: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 3,
            max_window: Duration::from_secs(5),
        }
    }
}

/// Resource limits for a [`Supervisor`] partition pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Maximum number of concurrently running instances (vCPU slots).
    pub max_instances: usize,
    /// Guest RAM size in bytes per slot (2 MiB multiple in `4 MiB..=1 GiB`).
    pub slot_ram_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_instances: 4,
            slot_ram_bytes: DEFAULT_SLOT_RAM_BYTES,
        }
    }
}

/// Specification for spawning a supervised guest instance.
#[derive(Debug, Clone)]
pub struct InstanceSpec {
    pub elf: ElfImage,
    pub input: Vec<u8>,
    pub timeout: Option<Duration>,
    pub policy: RestartPolicy,
    /// When `true`, a clean `hlt` restarts the guest; when `false`, `hlt` finishes as `Stopped`.
    pub restart_on_halt: bool,
}

impl InstanceSpec {
    /// One-shot guest that runs to `hlt` and stops cleanly.
    pub fn one_shot(elf: ElfImage) -> Self {
        Self {
            elf,
            input: Vec::new(),
            timeout: None,
            policy: RestartPolicy::default(),
            restart_on_halt: false,
        }
    }

    /// Persistent guest that restarts after clean `hlt` as well as faults (within `policy`).
    pub fn persistent(elf: ElfImage) -> Self {
        Self {
            elf,
            input: Vec::new(),
            timeout: None,
            policy: RestartPolicy::default(),
            restart_on_halt: true,
        }
    }
}

/// Lifecycle state of a supervised instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Healthy,
    Restarting,
    Quarantined,
    Stopped,
}

/// Point-in-time status, restart counters, and captured output of a supervised instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub status: Status,
    pub restarts: u32,
    pub runs_completed: u32,
    pub stdout: Vec<u8>,
    pub last_exit: Option<ExitStatus>,
}

impl Snapshot {
    /// Decodes captured stdout as UTF-8, replacing invalid sequences.
    pub fn stdout_str(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.stdout)
    }
}

struct ManagedInstance {
    shared: Arc<Mutex<Snapshot>>,
    stop_requested: Arc<AtomicBool>,
    cancel: Arc<dyn CancelHandle>,
    worker: Option<JoinHandle<()>>,
}

/// Hardware-isolated multi-instance supervisor backed by a multi-vCPU partition pool.
pub struct Supervisor {
    max_instances: usize,
    slot_ram_bytes: usize,
    free_slots: Arc<Mutex<Vec<crate::ActiveSlot>>>,
    instances: HashMap<InstanceId, ManagedInstance>,
    next_id: usize,
}

impl Supervisor {
    /// Allocates a multi-vCPU WHP partition with `config.max_instances` isolated RAM slots.
    pub fn new(config: Config) -> Result<Self> {
        let free_slots = Arc::new(Mutex::new(crate::create_slot_pool(
            config.max_instances,
            config.slot_ram_bytes,
        )?));
        Ok(Self {
            max_instances: config.max_instances,
            slot_ram_bytes: config.slot_ram_bytes,
            free_slots,
            instances: HashMap::new(),
            next_id: 0,
        })
    }

    /// Spawns a new isolated guest instance in a free slot and returns its [`InstanceId`].
    pub fn spawn(&mut self, spec: InstanceSpec) -> Result<InstanceId> {
        spec.elf
            .validate_for_ram(self.slot_ram_bytes, crate::reserved_low_end())?;
        let slot = self
            .free_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .ok_or(Error::CapacityExhausted {
                max_instances: self.max_instances,
            })?;

        let id = InstanceId(self.next_id);
        self.next_id += 1;

        let shared = Arc::new(Mutex::new(Snapshot {
            status: Status::Healthy,
            restarts: 0,
            runs_completed: 0,
            stdout: Vec::new(),
            last_exit: None,
        }));
        let stop_requested = Arc::new(AtomicBool::new(false));
        let cancel = slot.cancel_handle();

        let worker_shared = Arc::clone(&shared);
        let worker_stop = Arc::clone(&stop_requested);
        let worker_pool = Arc::clone(&self.free_slots);
        let worker = thread::spawn(move || {
            run_supervised_worker(slot, spec, worker_shared, worker_stop, worker_pool);
        });

        self.instances.insert(
            id,
            ManagedInstance {
                shared,
                stop_requested,
                cancel,
                worker: Some(worker),
            },
        );
        Ok(id)
    }

    /// Returns the current lifecycle status of `id`.
    pub fn status(&self, id: InstanceId) -> Option<Status> {
        self.instances.get(&id).map(|inst| {
            inst.shared
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .status
        })
    }

    /// Returns a cloned [`Snapshot`] of `id` including live stdout and restart counts.
    pub fn snapshot(&self, id: InstanceId) -> Option<Snapshot> {
        self.instances.get(&id).map(|inst| {
            inst.shared
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        })
    }

    /// Signals `id` to stop cleanly and cancels any running vCPU execution.
    pub fn stop(&self, id: InstanceId) {
        if let Some(inst) = self.instances.get(&id) {
            inst.stop_requested.store(true, Ordering::SeqCst);
            inst.cancel.cancel();
        }
    }

    /// Blocks until `id` finishes (stopped or quarantined) and returns its final [`Snapshot`].
    pub fn wait(&mut self, id: InstanceId) -> Option<Snapshot> {
        let inst = self.instances.get_mut(&id)?;
        if let Some(handle) = inst.worker.take() {
            let _ = handle.join();
        }
        Some(
            inst.shared
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    }

    /// Stops all running instances and waits for every worker thread to exit.
    pub fn shutdown(&mut self) {
        for inst in self.instances.values() {
            inst.stop_requested.store(true, Ordering::SeqCst);
            inst.cancel.cancel();
        }
        for inst in self.instances.values_mut() {
            if let Some(handle) = inst.worker.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_supervised_worker(
    mut slot: crate::ActiveSlot,
    spec: InstanceSpec,
    shared: Arc<Mutex<Snapshot>>,
    stop_requested: Arc<AtomicBool>,
    free_slots: Arc<Mutex<Vec<crate::ActiveSlot>>>,
) {
    let slot_base = slot.slot_base();
    let slot_bytes = slot.slot_bytes();
    let mut restart_times: VecDeque<Instant> = VecDeque::new();

    loop {
        if stop_requested.load(Ordering::SeqCst) {
            shared.lock().unwrap_or_else(PoisonError::into_inner).status = Status::Stopped;
            break;
        }

        if let Err(_err) = reset_and_load_slot(&mut slot, &spec.elf, slot_base, slot_bytes) {
            shared.lock().unwrap_or_else(PoisonError::into_inner).status = Status::Quarantined;
            break;
        }

        shared.lock().unwrap_or_else(PoisonError::into_inner).status = Status::Healthy;

        let mut streamed_len = 0usize;
        let run_result = run_vm_loop(
            &mut slot,
            spec.elf.bytes(),
            &spec.input,
            spec.timeout,
            Some(&stop_requested),
            |live_stdout| {
                if live_stdout.len() > streamed_len {
                    let delta = &live_stdout[streamed_len..];
                    streamed_len = live_stdout.len();
                    let mut snap = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    let room = MAX_CAPTURE_BYTES.saturating_sub(snap.stdout.len());
                    let take = delta.len().min(room);
                    if take > 0 {
                        snap.stdout.extend_from_slice(&delta[..take]);
                    }
                }
            },
        );

        let Ok(output) = run_result else {
            shared.lock().unwrap_or_else(PoisonError::into_inner).status = Status::Quarantined;
            break;
        };

        {
            let mut snap = shared.lock().unwrap_or_else(PoisonError::into_inner);
            if output.stdout.len() > streamed_len {
                let delta = &output.stdout[streamed_len..];
                let room = MAX_CAPTURE_BYTES.saturating_sub(snap.stdout.len());
                let take = delta.len().min(room);
                if take > 0 {
                    snap.stdout.extend_from_slice(&delta[..take]);
                }
            }
            snap.last_exit = Some(output.exit.clone());
        }

        if stop_requested.load(Ordering::SeqCst) {
            shared.lock().unwrap_or_else(PoisonError::into_inner).status = Status::Stopped;
            break;
        }

        match output.exit {
            ExitStatus::Halted => {
                let mut snap = shared.lock().unwrap_or_else(PoisonError::into_inner);
                snap.runs_completed += 1;
                if !spec.restart_on_halt {
                    snap.status = Status::Stopped;
                    break;
                }
            }
            ExitStatus::Faulted(_) | ExitStatus::TimedOut { .. } | ExitStatus::Unhandled { .. } => {
                let now = Instant::now();
                while let Some(&oldest) = restart_times.front() {
                    if now.duration_since(oldest) > spec.policy.max_window {
                        restart_times.pop_front();
                    } else {
                        break;
                    }
                }
                if restart_times.len() >= spec.policy.max_restarts as usize {
                    shared.lock().unwrap_or_else(PoisonError::into_inner).status =
                        Status::Quarantined;
                    break;
                }
                restart_times.push_back(now);
                let mut snap = shared.lock().unwrap_or_else(PoisonError::into_inner);
                snap.restarts += 1;
                snap.status = Status::Restarting;
            }
        }
    }

    free_slots
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(slot);
}

fn reset_and_load_slot(
    slot: &mut crate::ActiveSlot,
    elf: &ElfImage,
    slot_base: u64,
    slot_bytes: usize,
) -> Result<()> {
    slot.zero(GuestAddr(0), slot_bytes)?;
    crate::boot_vm_at(slot, elf, slot_base, slot_bytes)
}
