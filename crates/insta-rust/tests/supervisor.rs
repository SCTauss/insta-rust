use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use insta_rust::fault::Reason;
use insta_rust::supervisor::{
    Config as SupervisorConfig, InstanceSpec, RestartPolicy, Status, Supervisor,
};
use insta_rust::{ElfImage, Error, ExitStatus};

/// Windows `vid.sys` permits only one mapped WHP partition per host process at a time.
static SUPERVISOR_LOCK: Mutex<()> = Mutex::new(());

fn lock_supervisor() -> MutexGuard<'static, ()> {
    SUPERVISOR_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crates/insta-rust has workspace root two levels up")
        .to_path_buf()
}

fn load_guest_basic() -> ElfImage {
    let root = workspace_root();
    let manifest = root.join("examples").join("guest-basic").join("Cargo.toml");
    let status = Command::new(env!("CARGO"))
        .args([
            "build",
            "--manifest-path",
            manifest.to_str().expect("UTF-8 manifest path"),
            "--target",
            "x86_64-unknown-none",
        ])
        .status()
        .expect("invoke cargo build for guest-basic");
    assert!(status.success(), "building examples/guest-basic failed");

    let elf_path = root
        .join("examples")
        .join("guest-basic")
        .join("target")
        .join("x86_64-unknown-none")
        .join("debug")
        .join("guest-basic");
    ElfImage::from_file(&elf_path).expect("load guest-basic ELF")
}

#[test]
fn runs_multiple_instances_concurrently() {
    let _guard = lock_supervisor();
    let elf = load_guest_basic();
    let mut sup = Supervisor::new(SupervisorConfig {
        max_instances: 3,
        ..SupervisorConfig::default()
    })
    .expect("create supervisor");

    let ids: Vec<_> = (0..3)
        .map(|_| {
            sup.spawn(InstanceSpec::one_shot(elf.clone()))
                .expect("spawn concurrent instance")
        })
        .collect();

    for id in ids {
        let snap = sup.wait(id).expect("wait instance");
        assert_eq!(snap.status, Status::Stopped);
        assert_eq!(snap.restarts, 0);
        assert_eq!(snap.runs_completed, 1);
        assert_eq!(snap.last_exit, Some(ExitStatus::Halted));
        assert_eq!(
            snap.stdout_str(),
            "hello from bare-metal rust! sum(1..=100)=5050 bss_prev=0\n"
        );
    }
}

#[test]
fn isolates_crash_and_hang_from_healthy_peers() {
    let _guard = lock_supervisor();
    let elf = load_guest_basic();
    let mut sup = Supervisor::new(SupervisorConfig {
        max_instances: 3,
        ..SupervisorConfig::default()
    })
    .expect("create supervisor");

    let mut tick_spec = InstanceSpec::persistent(elf.clone());
    tick_spec.input = b"tick".to_vec();
    let peer_a = sup.spawn(tick_spec).expect("spawn healthy tick peer");

    let mut crash_spec = InstanceSpec::one_shot(elf.clone());
    crash_spec.input = b"ud2".to_vec();
    crash_spec.policy = RestartPolicy {
        max_restarts: 1,
        max_window: Duration::from_secs(5),
    };
    let peer_b = sup.spawn(crash_spec).expect("spawn crashing peer");

    let mut hang_spec = InstanceSpec::one_shot(elf);
    hang_spec.input = b"hang".to_vec();
    hang_spec.timeout = Some(Duration::from_millis(80));
    hang_spec.policy = RestartPolicy {
        max_restarts: 1,
        max_window: Duration::from_secs(5),
    };
    let peer_c = sup.spawn(hang_spec).expect("spawn hanging peer");

    let snap_b = sup.wait(peer_b).expect("wait crashing peer");
    assert_eq!(snap_b.status, Status::Quarantined);
    assert_eq!(snap_b.restarts, 1);

    let snap_c = sup.wait(peer_c).expect("wait hanging peer");
    assert_eq!(snap_c.status, Status::Quarantined);
    assert_eq!(snap_c.restarts, 1);
    assert!(matches!(
        snap_c.last_exit,
        Some(ExitStatus::TimedOut { .. })
    ));

    // Healthy peer A must still be running and producing new ticks after B & C failed.
    assert_eq!(sup.status(peer_a), Some(Status::Healthy));
    let before = sup.snapshot(peer_a).expect("snapshot A").stdout.len();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut grew = false;
    while Instant::now() < deadline {
        if sup.snapshot(peer_a).expect("snapshot A").stdout.len() > before {
            grew = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(grew, "healthy peer A stopped making progress");

    sup.stop(peer_a);
    let snap_a = sup.wait(peer_a).expect("wait A");
    assert_eq!(snap_a.status, Status::Stopped);
    assert_eq!(snap_a.restarts, 0);
    assert!(snap_a.stdout_str().contains("tick 0\n"));
}

#[test]
fn recovers_automatically_and_quarantines_crash_loop() {
    let _guard = lock_supervisor();
    let elf = load_guest_basic();
    let mut sup = Supervisor::new(SupervisorConfig {
        max_instances: 2,
        ..SupervisorConfig::default()
    })
    .expect("create supervisor");

    let mut spec = InstanceSpec::one_shot(elf);
    spec.input = b"panic".to_vec();
    spec.policy = RestartPolicy {
        max_restarts: 3,
        max_window: Duration::from_secs(5),
    };

    let id = sup.spawn(spec).expect("spawn crash-loop instance");
    let snap = sup.wait(id).expect("wait crash-loop instance");
    assert_eq!(snap.status, Status::Quarantined);
    assert_eq!(snap.restarts, 3);
    assert_eq!(snap.runs_completed, 0);
    assert!(matches!(
        snap.last_exit,
        Some(ExitStatus::Faulted(ref report)) if matches!(report.reason, Reason::GuestPanic { .. })
    ));
}

#[test]
fn enforces_capacity_limit() {
    let _guard = lock_supervisor();
    let elf = load_guest_basic();
    let mut sup = Supervisor::new(SupervisorConfig {
        max_instances: 1,
        ..SupervisorConfig::default()
    })
    .expect("create supervisor");

    let mut spec = InstanceSpec::persistent(elf.clone());
    spec.input = b"tick".to_vec();
    let _first = sup.spawn(spec).expect("first slot succeeds");

    let second = sup.spawn(InstanceSpec::one_shot(elf));
    assert!(matches!(
        second,
        Err(Error::CapacityExhausted { max_instances: 1 })
    ));

    sup.shutdown();
}

#[test]
fn reclaims_slots_after_completion() {
    let _guard = lock_supervisor();
    let elf = load_guest_basic();
    let mut sup = Supervisor::new(SupervisorConfig {
        max_instances: 1,
        ..SupervisorConfig::default()
    })
    .expect("create supervisor");

    for _ in 0..4 {
        let id = sup
            .spawn(InstanceSpec::one_shot(elf.clone()))
            .expect("reclaimed slot must allow new spawn");
        let snap = sup.wait(id).expect("wait instance");
        assert_eq!(snap.status, Status::Stopped);
        assert_eq!(snap.runs_completed, 1);
    }
}

#[test]
fn stops_immediately_after_spawn_without_hanging() {
    let _guard = lock_supervisor();
    let elf = load_guest_basic();
    let mut sup = Supervisor::new(SupervisorConfig {
        max_instances: 1,
        ..SupervisorConfig::default()
    })
    .expect("create supervisor");

    let started = Instant::now();
    for _ in 0..15 {
        let mut spec = InstanceSpec::persistent(elf.clone());
        spec.input = b"hang".to_vec();
        let id = sup.spawn(spec).expect("spawn hang guest");
        sup.stop(id);
        let snap = sup.wait(id).expect("wait stopped guest");
        assert_eq!(snap.status, Status::Stopped);
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "stop race caused hang: {:?}",
        started.elapsed()
    );
}
