use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use insta_rust::ElfImage;
use insta_rust::reload::{
    Config as ReloadConfig, Outcome, RollbackReason, Swapper, WatchConfig, WatchEvent, Watcher,
};

/// Windows `vid.sys` permits only one mapped WHP partition per host process at a time.
static RELOAD_LOCK: Mutex<()> = Mutex::new(());

fn lock_reload() -> MutexGuard<'static, ()> {
    RELOAD_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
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

fn max_state_counter(stdout: &str) -> Option<u64> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("state v1 counter="))
        .filter_map(|n| n.trim().parse::<u64>().ok())
        .max()
}

fn wait_for_stdout_match(
    swapper: &Swapper,
    timeout: Duration,
    pred: impl Fn(&str) -> bool,
) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let s = swapper.stdout_str();
        if pred(&s) {
            return s;
        }
        thread::sleep(Duration::from_millis(10));
    }
    swapper.stdout_str()
}

#[test]
fn hot_swaps_with_state_handoff() {
    let _guard = lock_reload();
    let elf = load_guest_basic();
    let mut swapper = Swapper::new(
        elf.clone(),
        ReloadConfig {
            input: b"stateful".to_vec(),
            enable_state_handoff: true,
            health_window: Duration::from_millis(80),
            handoff_timeout: Duration::from_millis(500),
            ..ReloadConfig::default()
        },
    )
    .expect("create swapper");

    let pre_stdout = wait_for_stdout_match(&swapper, Duration::from_secs(2), |s| {
        max_state_counter(s).is_some_and(|c| c >= 3)
    });
    let pre_max = max_state_counter(&pre_stdout).expect("pre-swap counter");

    let outcome = swapper.reload(elf).expect("reload stateful guest");
    assert!(
        matches!(
            outcome,
            Outcome::Swapped {
                state_version: Some(1),
                ..
            }
        ),
        "expected Swapped with state_version=Some(1), got {outcome:?}"
    );

    let post_stdout = wait_for_stdout_match(&swapper, Duration::from_secs(2), |s| {
        max_state_counter(s).is_some_and(|c| c > pre_max + 1)
    });
    let post_max = max_state_counter(&post_stdout).expect("post-swap counter");
    assert!(
        post_max > pre_max,
        "counter did not preserve state across swap: pre={pre_max}, post={post_max}"
    );
    assert_eq!(swapper.metrics().swaps, 1);
    assert_eq!(swapper.metrics().rollbacks, 0);
}

#[test]
fn rolls_back_on_crash_and_hang() {
    let _guard = lock_reload();
    let elf = load_guest_basic();
    let mut swapper = Swapper::new(
        elf.clone(),
        ReloadConfig {
            input: b"tick".to_vec(),
            health_window: Duration::from_millis(60),
            ..ReloadConfig::default()
        },
    )
    .expect("create swapper");

    wait_for_stdout_match(&swapper, Duration::from_secs(2), |s| s.contains("tick 0\n"));

    let crash_outcome = swapper
        .reload_with_input(elf.clone(), b"ud2")
        .expect("probe ud2 reload");
    assert!(matches!(
        crash_outcome,
        Outcome::RolledBack {
            reason: RollbackReason::Faulted(_)
        }
    ));

    let hang_outcome = swapper
        .reload_with_input(elf, b"hang")
        .expect("probe hang reload");
    assert!(matches!(
        hang_outcome,
        Outcome::RolledBack {
            reason: RollbackReason::TimedOut
        }
    ));

    assert_eq!(swapper.metrics().swaps, 0);
    assert_eq!(swapper.metrics().rollbacks, 2);

    // Original active "tick" guest must still be running and emitting ticks.
    let before = swapper.stdout().len();
    let after = wait_for_stdout_match(&swapper, Duration::from_secs(2), |s| s.len() > before);
    assert!(
        after.len() > before,
        "original active guest stopped after rollback"
    );
}

#[test]
fn watcher_rebuilds_on_edit_and_rolls_back_on_compile_error() {
    let _guard = lock_reload();
    let src_dir = workspace_root().join("examples").join("guest-basic");
    let temp_root = std::env::temp_dir().join(format!("insta-rust-watch-{}", std::process::id()));
    if temp_root.exists() {
        fs::remove_dir_all(&temp_root).expect("clean stale temp dir");
    }
    fs::create_dir_all(temp_root.join("src")).expect("create temp src dir");
    fs::create_dir_all(temp_root.join(".cargo")).expect("create temp .cargo dir");

    for file in ["Cargo.toml", "Cargo.lock", "build.rs", "link.ld"] {
        fs::copy(src_dir.join(file), temp_root.join(file)).expect("copy guest manifest/linker");
    }
    fs::copy(
        src_dir.join("src").join("main.rs"),
        temp_root.join("src").join("main.rs"),
    )
    .expect("copy guest main.rs");

    let manifest = temp_root.join("Cargo.toml");
    let status = Command::new(env!("CARGO"))
        .args([
            "build",
            "--manifest-path",
            manifest.to_str().expect("UTF-8 manifest"),
            "--target",
            "x86_64-unknown-none",
        ])
        .status()
        .expect("initial build of temp guest");
    assert!(status.success(), "initial temp guest build failed");

    let elf_path = temp_root
        .join("target")
        .join("x86_64-unknown-none")
        .join("debug")
        .join("guest-basic");
    let initial_elf = ElfImage::from_file(&elf_path).expect("load initial temp ELF");

    let swapper = Swapper::new(
        initial_elf,
        ReloadConfig {
            expect_halt: true,
            ..ReloadConfig::default()
        },
    )
    .expect("create swapper for watcher");

    let mut watch_cfg = WatchConfig::for_manifest(&manifest, &elf_path);
    watch_cfg.cargo_bin = PathBuf::from(env!("CARGO"));
    watch_cfg.debounce = Duration::from_millis(80);

    let (ev_tx, ev_rx) = mpsc::channel();
    let watcher = Watcher::start(watch_cfg, swapper, move |ev| {
        let _ = ev_tx.send(ev);
    })
    .expect("start watcher");

    // 1. Valid edit -> debounced rebuild -> hot swap.
    let main_rs = temp_root.join("src").join("main.rs");
    let orig = fs::read_to_string(&main_rs).expect("read temp main.rs");
    let edited = orig.replace("hello from bare-metal rust!", "reloaded v2!");
    assert_ne!(orig, edited);
    fs::write(&main_rs, edited).expect("write valid edit");

    let ev1 = ev_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("receive swap event");
    assert!(
        matches!(ev1, WatchEvent::Swapped { .. }),
        "expected WatchEvent::Swapped, got {ev1:?}"
    );

    // 2. Deliberate compile error -> BuildFailed without crashing active guest.
    fs::write(&main_rs, "this is invalid rust syntax @@@;").expect("write broken edit");
    let ev2 = ev_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("receive build failed event");
    assert!(
        matches!(ev2, WatchEvent::BuildFailed { .. }),
        "expected WatchEvent::BuildFailed, got {ev2:?}"
    );

    let swapper = watcher.stop();
    let out = swapper.stdout_str();
    assert!(
        out.contains("reloaded v2!"),
        "expected swapped guest output in stdout, got: {out:?}"
    );
    drop(swapper);
    let _ = fs::remove_dir_all(&temp_root);
}
