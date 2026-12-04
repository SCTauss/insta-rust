//! Thin native Cargo `runner` hook for `insta-rust` bare-metal WHP guests.
#![forbid(unsafe_code)]

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use insta_rust::reload::{Config as ReloadConfig, Swapper, WatchConfig, WatchEvent, Watcher};
use insta_rust::{Config, ElfImage, ExitStatus, Instance};

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("insta-runner: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let mut args = env::args_os().skip(1);
    let elf_path = args
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| "usage: insta-runner <guest-elf> [guest-args...]".to_string())?;

    let guest_input = args
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");

    let timeout = match env::var("INSTA_TIMEOUT_MS") {
        Ok(raw) if !raw.trim().is_empty() => {
            let ms: u64 = raw
                .trim()
                .parse()
                .map_err(|err| format!("invalid INSTA_TIMEOUT_MS '{raw}': {err}"))?;
            Some(Duration::from_millis(ms))
        }
        _ => None,
    };

    let watch_enabled =
        env::var("INSTA_WATCH").is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));

    let elf = ElfImage::from_file(&elf_path).map_err(|err| err.to_string())?;
    if watch_enabled {
        return run_watch(elf_path, elf, guest_input);
    }

    let config = Config {
        timeout,
        ..Config::default()
    };
    let mut instance = Instance::boot(&elf, config).map_err(|err| err.to_string())?;
    let output = instance
        .run_with_input(guest_input.as_bytes())
        .map_err(|err| err.to_string())?;

    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&output.stdout)
        .and_then(|()| stdout.flush())
        .map_err(|err| format!("failed to write guest stdout: {err}"))?;

    match output.exit {
        ExitStatus::Halted => Ok(ExitCode::SUCCESS),
        ExitStatus::Faulted(report) => {
            eprintln!("{report}");
            Ok(ExitCode::FAILURE)
        }
        ExitStatus::TimedOut {
            elapsed,
            regs,
            location,
        } => {
            eprintln!("guest timed out after {}ms", elapsed.as_millis());
            if let Some(loc) = location {
                eprintln!("  at {loc}");
            }
            eprintln!("  rip={:#x} rsp={:#x}", regs.rip, regs.rsp);
            Ok(ExitCode::FAILURE)
        }
        ExitStatus::Unhandled { code } => Err(format!("guest exited with unhandled code {code}")),
    }
}

fn run_watch(elf_path: PathBuf, elf: ElfImage, guest_input: String) -> Result<ExitCode, String> {
    let manifest_path = find_manifest(&elf_path)
        .ok_or_else(|| format!("could not locate Cargo.toml above {}", elf_path.display()))?;
    let watch_cfg = WatchConfig::for_manifest(&manifest_path, &elf_path);
    let reload_cfg = ReloadConfig {
        input: guest_input.into_bytes(),
        enable_state_handoff: true,
        expect_halt: true,
        ..ReloadConfig::default()
    };

    let swapper = Swapper::new(elf, reload_cfg).map_err(|err| err.to_string())?;
    eprintln!(
        "insta-runner: watching {} (live reload active; Ctrl+C to stop)",
        watch_cfg.watch_dir.display()
    );
    let _watcher = Watcher::start(watch_cfg, swapper, |event| match event {
        WatchEvent::Swapped {
            boot_latency,
            state_version,
        } => {
            eprintln!(
                "insta-runner: swapped in {}us (state_version={state_version:?})",
                boot_latency.as_micros()
            );
        }
        WatchEvent::BuildFailed { stderr } => {
            eprintln!("insta-runner: build failed, keeping active guest:\n{stderr}");
        }
        WatchEvent::RolledBack { reason } => {
            eprintln!("insta-runner: rolled back unhealthy reload: {reason:?}");
        }
    })
    .map_err(|err| err.to_string())?;

    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn find_manifest(start: &Path) -> Option<PathBuf> {
    for ancestor in start.ancestors() {
        let candidate = ancestor.join("Cargo.toml");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
