//! Pre-warmed blue-green live reload, versioned state handoff, and automatic rollback.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::{Event, RecursiveMode, Watcher as NotifyWatcher};

use crate::backend::{CancelHandle, GuestAddr, HypervisorBackend, VmSlot};
use crate::error::{Error, Result};
use crate::io::{MAX_CAPTURE_BYTES, StateBlob};
use crate::loader::ElfImage;
use crate::{ExitStatus, boot_vm_at, fast_reset_and_boot, fault, run_vm_loop_with_handoff};

/// Current phase of a [`Swapper`] blue-green reload cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Active,
    Warming,
    HandingOff,
}

/// Configuration for a blue-green [`Swapper`].
#[derive(Debug, Clone)]
pub struct Config {
    pub slot_ram_bytes: usize,
    pub input: Vec<u8>,
    pub health_window: Duration,
    pub handoff_timeout: Duration,
    pub expect_halt: bool,
    pub require_output_on_probe: bool,
    pub enable_state_handoff: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            slot_ram_bytes: crate::supervisor::DEFAULT_SLOT_RAM_BYTES,
            input: Vec::new(),
            health_window: Duration::from_millis(80),
            handoff_timeout: Duration::from_millis(200),
            expect_halt: false,
            require_output_on_probe: true,
            enable_state_handoff: false,
        }
    }
}

/// Why a candidate reload binary was rejected and rolled back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollbackReason {
    InvalidElf(String),
    Faulted(Box<fault::Report>),
    TimedOut,
    Unhandled { code: i32 },
}

/// Result of attempting to hot-swap a new guest ELF into a [`Swapper`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Swapped {
        boot_latency: Duration,
        state_version: Option<u32>,
    },
    RolledBack {
        reason: RollbackReason,
    },
}

/// Cumulative reload statistics tracked by [`Swapper`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Metrics {
    pub swaps: u32,
    pub rollbacks: u32,
    pub last_boot_latency: Option<Duration>,
}

struct ActiveWorker {
    stop_requested: Arc<AtomicBool>,
    handoff_requested: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    cancel: Arc<dyn CancelHandle>,
    handle: Option<JoinHandle<(crate::ActiveSlot, Option<StateBlob>)>>,
}

impl ActiveWorker {
    fn spawn(
        mut slot: crate::ActiveSlot,
        elf: ElfImage,
        input: Vec<u8>,
        state_in: Option<StateBlob>,
        shared_stdout: Arc<Mutex<Vec<u8>>>,
    ) -> Self {
        let stop_requested = Arc::new(AtomicBool::new(false));
        let handoff_requested = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let cancel = slot.cancel_handle();

        let w_stop = Arc::clone(&stop_requested);
        let w_handoff = Arc::clone(&handoff_requested);
        let w_finished = Arc::clone(&finished);

        let handle = thread::spawn(move || {
            let mut streamed_len = 0usize;
            let res = run_vm_loop_with_handoff(
                &mut slot,
                elf.bytes(),
                &input,
                None,
                Some(&w_stop),
                state_in.as_ref(),
                Some(w_handoff),
                |live_stdout| {
                    if live_stdout.len() > streamed_len {
                        let delta = &live_stdout[streamed_len..];
                        streamed_len = live_stdout.len();
                        append_capped(&shared_stdout, delta);
                    }
                },
            );
            let exported = match res {
                Ok((output, state_out)) => {
                    if output.stdout.len() > streamed_len {
                        append_capped(&shared_stdout, &output.stdout[streamed_len..]);
                    }
                    state_out
                }
                Err(_) => None,
            };
            w_finished.store(true, Ordering::SeqCst);
            (slot, exported)
        });

        Self {
            stop_requested,
            handoff_requested,
            finished,
            cancel,
            handle: Some(handle),
        }
    }

    fn stop_and_reclaim(
        mut self,
        request_handoff: bool,
        handoff_timeout: Duration,
    ) -> (crate::ActiveSlot, Option<StateBlob>) {
        if request_handoff && !self.finished.load(Ordering::SeqCst) {
            self.handoff_requested.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + handoff_timeout;
            while !self.finished.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
        }
        if !self.finished.load(Ordering::SeqCst) {
            self.stop_requested.store(true, Ordering::SeqCst);
            self.cancel.cancel();
        }
        self.handle
            .take()
            .expect("worker handle present")
            .join()
            .expect("active worker thread panicked")
    }
}

/// Pre-warmed 2-slot blue-green live reloader with health probe, state handoff, and rollback.
pub struct Swapper {
    config: Config,
    standby: Option<crate::ActiveSlot>,
    active: Option<ActiveWorker>,
    last_good_elf: ElfImage,
    phase: Phase,
    metrics: Metrics,
    shared_stdout: Arc<Mutex<Vec<u8>>>,
}

impl Swapper {
    /// Allocates a pre-warmed 2-slot WHP partition and boots `initial_elf` in the active slot.
    pub fn new(initial_elf: ElfImage, config: Config) -> Result<Self> {
        initial_elf.validate_for_ram(config.slot_ram_bytes, crate::reserved_low_end())?;
        let mut slots = crate::create_slot_pool(2, config.slot_ram_bytes)?;
        let mut slot_a = slots.remove(0);
        let slot_b = slots.remove(0);

        let slot_base = slot_a.slot_base();
        let slot_bytes = slot_a.slot_bytes();
        let boot_start = Instant::now();
        slot_a.zero(GuestAddr(0), slot_bytes)?;
        boot_vm_at(&mut slot_a, &initial_elf, slot_base, slot_bytes)?;
        let initial_boot = boot_start.elapsed();

        let shared_stdout = Arc::new(Mutex::new(Vec::new()));
        let active = ActiveWorker::spawn(
            slot_a,
            initial_elf.clone(),
            config.input.clone(),
            None,
            Arc::clone(&shared_stdout),
        );

        Ok(Self {
            config,
            standby: Some(slot_b),
            active: Some(active),
            last_good_elf: initial_elf,
            phase: Phase::Active,
            metrics: Metrics {
                swaps: 0,
                rollbacks: 0,
                last_boot_latency: Some(initial_boot),
            },
            shared_stdout,
        })
    }

    /// Probes `new_elf` on the standby slot and swaps it live if healthy, rolling back on fault/hang.
    pub fn reload(&mut self, new_elf: ElfImage) -> Result<Outcome> {
        let input = self.config.input.clone();
        self.reload_with_input(new_elf, &input)
    }

    /// Probes `new_elf` with `probe_input` on the standby slot and swaps live if healthy.
    pub fn reload_with_input(&mut self, new_elf: ElfImage, probe_input: &[u8]) -> Result<Outcome> {
        if let Err(err) =
            new_elf.validate_for_ram(self.config.slot_ram_bytes, crate::reserved_low_end())
        {
            self.metrics.rollbacks += 1;
            return Ok(Outcome::RolledBack {
                reason: RollbackReason::InvalidElf(err.to_string()),
            });
        }

        let mut standby = self.standby.take().expect("standby slot must be present");
        let slot_base = standby.slot_base();
        let slot_bytes = standby.slot_bytes();

        self.phase = Phase::Warming;
        let boot_start = Instant::now();
        fast_reset_and_boot(&mut standby, &new_elf, slot_base, slot_bytes)?;
        let boot_latency = boot_start.elapsed();

        let (probe_out, _) = run_vm_loop_with_handoff(
            &mut standby,
            new_elf.bytes(),
            probe_input,
            Some(self.config.health_window),
            None,
            None,
            None,
            |_| {},
        )?;

        let unhealthy = match probe_out.exit {
            ExitStatus::Halted => None,
            ExitStatus::Faulted(report) => Some(RollbackReason::Faulted(Box::new(report))),
            ExitStatus::Unhandled { code } => Some(RollbackReason::Unhandled { code }),
            ExitStatus::TimedOut { .. } => {
                if self.config.expect_halt
                    || (self.config.require_output_on_probe && probe_out.stdout.is_empty())
                {
                    Some(RollbackReason::TimedOut)
                } else {
                    None
                }
            }
        };

        if let Some(reason) = unhealthy {
            self.standby = Some(standby);
            self.phase = Phase::Active;
            self.metrics.rollbacks += 1;
            return Ok(Outcome::RolledBack { reason });
        }

        self.phase = Phase::HandingOff;
        let (old_slot, exported_state) = self
            .active
            .take()
            .expect("active worker present")
            .stop_and_reclaim(
                self.config.enable_state_handoff,
                self.config.handoff_timeout,
            );

        let state_version = exported_state.as_ref().map(|s| s.version);

        // Re-boot cleanly into `standby` with the exported state so the live instance starts fresh.
        let swap_start = Instant::now();
        fast_reset_and_boot(&mut standby, &new_elf, slot_base, slot_bytes)?;
        let swap_boot_latency = swap_start.elapsed();

        let new_active = ActiveWorker::spawn(
            standby,
            new_elf.clone(),
            probe_input.to_vec(),
            exported_state,
            Arc::clone(&self.shared_stdout),
        );

        self.active = Some(new_active);
        self.standby = Some(old_slot);
        self.last_good_elf = new_elf;
        self.metrics.swaps += 1;
        self.metrics.last_boot_latency = Some(boot_latency.min(swap_boot_latency));
        self.phase = Phase::Active;

        Ok(Outcome::Swapped {
            boot_latency: swap_boot_latency,
            state_version,
        })
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn metrics(&self) -> Metrics {
        self.metrics
    }

    pub fn stdout(&self) -> Vec<u8> {
        self.shared_stdout
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout()).into_owned()
    }

    pub fn shutdown(&mut self) {
        if let Some(active) = self.active.take() {
            let (slot, _) = active.stop_and_reclaim(false, Duration::ZERO);
            if self.standby.is_none() {
                self.standby = Some(slot);
            }
        }
    }
}

impl Drop for Swapper {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Configuration for [`Watcher`] debounced background rebuilds.
#[derive(Debug, Clone)]
pub struct WatchConfig {
    pub manifest_path: PathBuf,
    pub watch_dir: PathBuf,
    pub elf_path: PathBuf,
    pub target: String,
    pub debounce: Duration,
    pub cargo_bin: PathBuf,
}

impl WatchConfig {
    /// Creates a watch configuration targeting `x86_64-unknown-none` for `manifest_path`.
    pub fn for_manifest(manifest_path: impl AsRef<Path>, elf_path: impl AsRef<Path>) -> Self {
        let manifest_path = manifest_path.as_ref().to_path_buf();
        let watch_dir = manifest_path
            .parent()
            .map(|p| p.join("src"))
            .unwrap_or_else(|| PathBuf::from("src"));
        Self {
            manifest_path,
            watch_dir,
            elf_path: elf_path.as_ref().to_path_buf(),
            target: "x86_64-unknown-none".to_string(),
            debounce: Duration::from_millis(120),
            cargo_bin: PathBuf::from("cargo"),
        }
    }
}

/// Event emitted by [`Watcher`] after a debounced rebuild attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    Swapped {
        boot_latency: Duration,
        state_version: Option<u32>,
    },
    BuildFailed {
        stderr: String,
    },
    RolledBack {
        reason: RollbackReason,
    },
}

/// Debounced filesystem watcher that rebuilds in the background while keeping the guest live.
pub struct Watcher {
    stop_flag: Arc<AtomicBool>,
    _notify_watcher: notify::RecommendedWatcher,
    worker: Option<JoinHandle<Swapper>>,
}

impl Watcher {
    /// Starts watching `config.watch_dir` and drives `swapper` on every debounced change.
    pub fn start<F>(config: WatchConfig, mut swapper: Swapper, mut on_event: F) -> Result<Self>
    where
        F: FnMut(WatchEvent) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<()>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mut notify_watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res
                && is_relevant_change(&event)
            {
                let _ = tx.send(());
            }
        })
        .map_err(|err| Error::Watch {
            reason: err.to_string(),
        })?;

        notify_watcher
            .watch(&config.watch_dir, RecursiveMode::Recursive)
            .map_err(|err| Error::Watch {
                reason: err.to_string(),
            })?;

        let worker_stop = Arc::clone(&stop_flag);
        let worker = thread::spawn(move || {
            while !worker_stop.load(Ordering::SeqCst) {
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(()) => {
                        // Coalesce burst saves within the debounce window.
                        thread::sleep(config.debounce);
                        while rx.try_recv().is_ok() {}
                        if worker_stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let event = rebuild_and_swap(&config, &mut swapper);
                        on_event(event);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            swapper
        });

        Ok(Self {
            stop_flag,
            _notify_watcher: notify_watcher,
            worker: Some(worker),
        })
    }

    /// Stops watching and returns the underlying [`Swapper`].
    pub fn stop(mut self) -> Swapper {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.worker
            .take()
            .expect("watcher worker present")
            .join()
            .expect("watcher thread panicked")
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn rebuild_and_swap(config: &WatchConfig, swapper: &mut Swapper) -> WatchEvent {
    let output = Command::new(&config.cargo_bin)
        .args([
            "build",
            "--manifest-path",
            config.manifest_path.to_str().unwrap_or("Cargo.toml"),
            "--target",
            &config.target,
        ])
        .output();

    let output = match output {
        Ok(out) => out,
        Err(err) => {
            return WatchEvent::BuildFailed {
                stderr: format!("failed to invoke cargo: {err}"),
            };
        }
    };

    if !output.status.success() {
        return WatchEvent::BuildFailed {
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        };
    }

    let elf = match ElfImage::from_file(&config.elf_path) {
        Ok(elf) => elf,
        Err(err) => {
            return WatchEvent::RolledBack {
                reason: RollbackReason::InvalidElf(err.to_string()),
            };
        }
    };

    match swapper.reload(elf) {
        Ok(Outcome::Swapped {
            boot_latency,
            state_version,
        }) => WatchEvent::Swapped {
            boot_latency,
            state_version,
        },
        Ok(Outcome::RolledBack { reason }) => WatchEvent::RolledBack { reason },
        Err(err) => WatchEvent::RolledBack {
            reason: RollbackReason::InvalidElf(err.to_string()),
        },
    }
}

fn is_relevant_change(event: &Event) -> bool {
    event.paths.iter().any(|path| {
        if path.components().any(|c| c.as_os_str() == "target") {
            return false;
        }
        matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rs" | "toml" | "ld")
        )
    })
}

fn append_capped(shared: &Arc<Mutex<Vec<u8>>>, delta: &[u8]) {
    let mut buf = shared.lock().unwrap_or_else(PoisonError::into_inner);
    let room = MAX_CAPTURE_BYTES.saturating_sub(buf.len());
    let take = delta.len().min(room);
    if take > 0 {
        buf.extend_from_slice(&delta[..take]);
    }
}
