// Copyright 2020 Chaos Mesh Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// See the License for the specific language governing permissions and
// limitations under the License.

#![allow(clippy::or_fun_call)]
#![allow(clippy::too_many_arguments)]

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{io, thread};

use anyhow::Result;
use clap::Parser;
use nix::sys::signal::{signal, SigHandler, Signal};
use nix::unistd::{pipe, read, write};
use toda::fuse_device;
use toda::hookfs::HookFs;
use toda::injector::InjectorConfig;
use toda::jsonrpc::{self, start_server};
use toda::mount_injector::{MountInjectionGuard, MountInjector};
use toda::replacer::{Replacer, UnionReplacer};
use toda::utils::encode_path;
use tokio::runtime::Runtime;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

const RECOVERY_MAX_ATTEMPTS: usize = 3;
const RECOVERY_RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Parser, Debug, Clone)]
#[command(name = "toda", version)]
struct Options {
    #[arg(long)]
    path: PathBuf,

    #[arg(long = "mount-only")]
    mount_only: bool,

    #[arg(short = 'v', long = "verbose", default_value = "trace")]
    verbose: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    SetupRollback,
    Active,
    RecoveryRollback,
    RecoveryCommit,
    RecoveryMount,
    ReleaseToActive,
    ReleaseToDone,
    Done,
}

trait LifecycleBackend {
    fn prepare_setup(&mut self) -> Result<()>;
    fn mount(&mut self) -> Result<()>;
    fn run_references(&mut self) -> Result<()>;
    fn commit_references(&mut self) -> Result<()>;
    fn release_references(&mut self) -> Result<()>;
    fn rollback_references(&mut self) -> Result<()>;
    fn enable_injection(&mut self);
    fn disable_injection(&mut self);
    fn prepare_recovery(&mut self) -> Result<()>;
    fn try_recover_mount(&mut self) -> Result<()>;
    fn clear_references(&mut self);
    fn clear_mount(&mut self);
    fn has_retained_resources(&self) -> bool;
}

struct SystemBackend {
    option: Options,
    mount_path: PathBuf,
    mount: Option<MountInjectionGuard>,
    references: Option<UnionReplacer>,
}

impl SystemBackend {
    fn new(option: Options) -> Self {
        Self {
            mount_path: option.path.clone(),
            option,
            mount: None,
            references: None,
        }
    }

    fn hookfs(&self) -> Option<Arc<HookFs>> {
        self.mount.as_ref().map(|mount| mount.hookfs.clone())
    }
}

impl LifecycleBackend for SystemBackend {
    fn prepare_setup(&mut self) -> Result<()> {
        self.mount_path = self.option.path.canonicalize()?;
        if !self.option.mount_only {
            let references = self.references.insert(UnionReplacer::default());
            references.prepare(&self.mount_path, &self.mount_path)?;
        }
        Ok(())
    }

    fn mount(&mut self) -> Result<()> {
        if let Err(error) = fuse_device::mkfuse_node() {
            info!(%error, "could not create /dev/fuse node");
        }
        let mut injection =
            MountInjector::create_injection(&self.mount_path, Vec::<InjectorConfig>::new())?;
        match injection.mount_with_filter_path(&self.option.path) {
            Ok(guard) => {
                self.mount = Some(guard);
                Ok(())
            }
            Err(error) => {
                self.mount = injection.take_pending_recovery();
                Err(error)
            }
        }
    }

    fn run_references(&mut self) -> Result<()> {
        if let Some(references) = &mut self.references {
            references.run()?;
        }
        Ok(())
    }

    fn commit_references(&mut self) -> Result<()> {
        if let Some(references) = &mut self.references {
            references.commit()?;
        }
        Ok(())
    }

    fn release_references(&mut self) -> Result<()> {
        if let Some(references) = &mut self.references {
            references.release()?;
        }
        Ok(())
    }

    fn rollback_references(&mut self) -> Result<()> {
        if let Some(references) = &mut self.references {
            references.rollback()?;
        }
        Ok(())
    }

    fn enable_injection(&mut self) {
        if let Some(mount) = &self.mount {
            mount.enable_injection();
        }
    }

    fn disable_injection(&mut self) {
        if let Some(mount) = &self.mount {
            mount.disable_injection();
        }
    }

    fn prepare_recovery(&mut self) -> Result<()> {
        if !self.option.mount_only {
            let (_, backing) = encode_path(&self.mount_path)?;
            let references = self.references.insert(UnionReplacer::default());
            references.prepare(&self.mount_path, backing)?;
        }
        Ok(())
    }

    fn try_recover_mount(&mut self) -> Result<()> {
        if let Some(mount) = &mut self.mount {
            mount.try_recover_mount()?;
        }
        Ok(())
    }

    fn clear_references(&mut self) {
        self.references = None;
    }

    fn clear_mount(&mut self) {
        self.mount = None;
    }

    fn has_retained_resources(&self) -> bool {
        self.mount.is_some() || self.references.is_some()
    }
}

struct Injection<B = SystemBackend> {
    backend: B,
    phase: Phase,
    recovery_attempts: usize,
    retry_delay: Duration,
}

impl Injection<SystemBackend> {
    fn new(option: Options) -> Self {
        Self::with_backend(
            SystemBackend::new(option),
            RECOVERY_MAX_ATTEMPTS,
            RECOVERY_RETRY_DELAY,
        )
    }
}

impl<B: LifecycleBackend> Injection<B> {
    fn with_backend(backend: B, recovery_attempts: usize, retry_delay: Duration) -> Self {
        Self {
            backend,
            phase: Phase::SetupRollback,
            recovery_attempts: recovery_attempts.max(1),
            retry_delay,
        }
    }

    fn start(&mut self) -> Result<()> {
        if let Err(error) = self.start_inner() {
            if self.phase == Phase::SetupRollback {
                if let Err(rollback_error) = self.rollback_setup() {
                    return Err(error.context(format!(
                        "automatic setup rollback failed; recovery resources retained: {rollback_error:#}"
                    )));
                }
            }
            return Err(error);
        }
        Ok(())
    }

    fn start_inner(&mut self) -> Result<()> {
        self.backend.prepare_setup()?;
        self.backend.mount()?;
        self.backend.run_references()?;
        self.phase = Phase::ReleaseToActive;
        self.finish_references()?;
        self.backend.enable_injection();
        self.phase = Phase::Active;
        info!("injection enabled");
        Ok(())
    }

    fn finish_references(&mut self) -> Result<()> {
        self.backend.commit_references()?;
        self.backend.release_references()?;
        self.backend.clear_references();
        Ok(())
    }

    fn rollback_setup(&mut self) -> Result<()> {
        self.backend.rollback_references()?;
        self.backend.try_recover_mount()?;
        self.backend.release_references()?;
        self.backend.clear_references();
        self.backend.clear_mount();
        self.phase = Phase::Done;
        Ok(())
    }

    fn rollback_recovery(&mut self) -> Result<()> {
        self.backend.rollback_references()?;
        self.backend.release_references()?;
        self.backend.clear_references();
        self.phase = Phase::Active;
        Ok(())
    }

    fn recover(&mut self) -> Result<()> {
        loop {
            match self.phase {
                Phase::SetupRollback => {
                    self.rollback_setup()?;
                }
                Phase::ReleaseToActive => {
                    self.finish_references()?;
                    self.phase = Phase::Active;
                }
                Phase::Active => {
                    self.backend.disable_injection();
                    let mut last_error = None;
                    for attempt in 1..=self.recovery_attempts {
                        self.phase = Phase::RecoveryRollback;
                        let attempt_result = self
                            .backend
                            .prepare_recovery()
                            .and_then(|()| self.backend.run_references());
                        match attempt_result {
                            Ok(()) => {
                                self.phase = Phase::RecoveryCommit;
                                last_error = None;
                                break;
                            }
                            Err(error) => {
                                if let Err(rollback_error) = self.rollback_recovery() {
                                    return Err(error.context(format!(
                                        "recovery rollback failed; resources retained: {rollback_error:#}"
                                    )));
                                }
                                if attempt < self.recovery_attempts {
                                    info!(
                                        attempt,
                                        max_attempts = self.recovery_attempts,
                                        error = %format!("{error:#}"),
                                        "recovery attempt failed and rolled back; retrying"
                                    );
                                    if !self.retry_delay.is_zero() {
                                        thread::sleep(self.retry_delay);
                                    }
                                }
                                last_error = Some(error);
                            }
                        }
                    }
                    if let Some(error) = last_error {
                        return Err(error);
                    }
                }
                Phase::RecoveryRollback => {
                    self.rollback_recovery()?;
                }
                Phase::RecoveryCommit => {
                    self.backend.commit_references()?;
                    self.phase = Phase::RecoveryMount;
                }
                Phase::RecoveryMount => {
                    self.backend.try_recover_mount()?;
                    self.phase = Phase::ReleaseToDone;
                }
                Phase::ReleaseToDone => {
                    self.finish_references()?;
                    self.backend.clear_mount();
                    self.phase = Phase::Done;
                }
                Phase::Done => return Ok(()),
            }
        }
    }
}

static mut SIGNAL_PIPE_WRITER: RawFd = 0;

const SIGNAL_MSG: [u8; 6] = *b"SIGNAL";

extern "C" fn signal_handler(_: libc::c_int) {
    unsafe {
        let _ = write(BorrowedFd::borrow_raw(SIGNAL_PIPE_WRITER), &SIGNAL_MSG);
    }
}

fn wait_for_signal(chan: &impl AsFd) -> Result<()> {
    let mut buf = vec![0u8; 6];
    read(chan, buf.as_mut_slice())?;
    Ok(())
}

fn nofile_limit_to_raise(limits: &libc::rlimit) -> Option<libc::rlimit> {
    if limits.rlim_cur < limits.rlim_max {
        Some(libc::rlimit {
            rlim_cur: limits.rlim_max,
            rlim_max: limits.rlim_max,
        })
    } else {
        None
    }
}

fn raise_nofile_limit() -> io::Result<()> {
    let mut limits = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limits` is a valid pointer for `getrlimit` to write the current limit into.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limits) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let Some(target) = nofile_limit_to_raise(&limits) else {
        return Ok(());
    };
    // SAFETY: `target` is valid and only raises the soft limit up to the existing hard limit.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &target) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn main() -> Result<()> {
    let (reader, writer) = pipe()?;
    unsafe {
        SIGNAL_PIPE_WRITER = writer.as_raw_fd();
    }

    unsafe { signal(Signal::SIGINT, SigHandler::Handler(signal_handler))? };
    unsafe { signal(Signal::SIGTERM, SigHandler::Handler(signal_handler))? };

    let option = Options::parse();
    let env_filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(&option.verbose))
        .or_else(|_| EnvFilter::try_new("trace"))
        .unwrap();
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(env_filter)
        .init();
    info!("start with option: {:?}", option);
    if let Err(error) = raise_nofile_limit() {
        warn!(%error, "failed to raise RLIMIT_NOFILE to hard limit");
    }
    let mut injection = Injection::new(option);
    let setup = injection.start();
    if let Err(error) = &setup {
        if injection.backend.has_retained_resources() {
            error!(
                error = %format!("{error:#}"),
                "injection setup failed; recovery resources retained"
            );
        } else {
            error!(
                error = %format!("{error:#}"),
                "injection setup failed; rolled back cleanly"
            );
        }
    }
    let hookfs = if setup.is_ok() {
        injection.backend.hookfs()
    } else {
        None
    };
    let status = setup.map_err(|error| anyhow::Error::msg(error.to_string()));
    thread::spawn(|| {
        Runtime::new()
            .expect("Failed to create Tokio runtime")
            .block_on(start_server(jsonrpc::RpcImpl::new(
                Mutex::new(status),
                hookfs,
            )));
    });
    loop {
        info!("waiting for SIGINT or SIGTERM to recover");
        if let Err(error) = wait_for_signal(&reader) {
            error!(%error, "signal wait failed; retaining recovery resources");
            continue;
        }
        match injection.recover() {
            Ok(()) => {
                info!("recovery completed");
                return Ok(());
            }
            Err(error) => {
                error!(
                    error = %format!("{error:#}"),
                    "recovery incomplete; resources retained for another signal"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use anyhow::anyhow;

    use super::*;

    #[derive(Default)]
    struct MockBackend {
        prepare_setup_results: VecDeque<Result<()>>,
        mount_results: VecDeque<Result<()>>,
        run_results: VecDeque<Result<()>>,
        commit_results: VecDeque<Result<()>>,
        release_results: VecDeque<Result<()>>,
        rollback_results: VecDeque<Result<()>>,
        prepare_recovery_results: VecDeque<Result<()>>,
        recover_mount_results: VecDeque<Result<()>>,
        has_references: bool,
        has_mount: bool,
        enabled: bool,
        events: Vec<&'static str>,
    }

    impl MockBackend {
        fn next(queue: &mut VecDeque<Result<()>>) -> Result<()> {
            queue.pop_front().unwrap_or(Ok(()))
        }
    }

    impl LifecycleBackend for MockBackend {
        fn prepare_setup(&mut self) -> Result<()> {
            self.events.push("prepare_setup");
            self.has_references = true;
            Self::next(&mut self.prepare_setup_results)
        }

        fn mount(&mut self) -> Result<()> {
            self.events.push("mount");
            self.has_mount = true;
            Self::next(&mut self.mount_results)
        }

        fn run_references(&mut self) -> Result<()> {
            self.events.push("run_references");
            Self::next(&mut self.run_results)
        }

        fn commit_references(&mut self) -> Result<()> {
            self.events.push("commit_references");
            Self::next(&mut self.commit_results)
        }

        fn release_references(&mut self) -> Result<()> {
            self.events.push("release_references");
            Self::next(&mut self.release_results)
        }

        fn rollback_references(&mut self) -> Result<()> {
            self.events.push("rollback_references");
            Self::next(&mut self.rollback_results)
        }

        fn enable_injection(&mut self) {
            self.events.push("enable_injection");
            self.enabled = true;
        }

        fn disable_injection(&mut self) {
            self.events.push("disable_injection");
            self.enabled = false;
        }

        fn prepare_recovery(&mut self) -> Result<()> {
            self.events.push("prepare_recovery");
            self.has_references = true;
            Self::next(&mut self.prepare_recovery_results)
        }

        fn try_recover_mount(&mut self) -> Result<()> {
            self.events.push("try_recover_mount");
            Self::next(&mut self.recover_mount_results)
        }

        fn clear_references(&mut self) {
            self.has_references = false;
        }

        fn clear_mount(&mut self) {
            self.has_mount = false;
        }

        fn has_retained_resources(&self) -> bool {
            self.has_references || self.has_mount
        }
    }

    #[test]
    fn start_failure_automatically_rolls_back_and_releases_targets() {
        let mut backend = MockBackend::default();
        backend.run_results.push_back(Err(anyhow!("stage failed")));
        let mut injection = Injection::with_backend(backend, 3, Duration::ZERO);

        let err = injection.start().unwrap_err();
        assert!(err.to_string().contains("stage failed"));
        assert_eq!(injection.phase, Phase::Done);
        assert!(!injection.backend.has_retained_resources());
        assert_eq!(
            injection.backend.events,
            vec![
                "prepare_setup",
                "mount",
                "run_references",
                "rollback_references",
                "try_recover_mount",
                "release_references",
            ]
        );
        // Subsequent signal exits cleanly without touching anything else.
        injection.recover().unwrap();
    }

    #[test]
    fn start_failure_retains_resources_only_when_rollback_fails() {
        let mut backend = MockBackend::default();
        backend.run_results.push_back(Err(anyhow!("stage failed")));
        backend
            .recover_mount_results
            .push_back(Err(anyhow!("umount busy")));
        let mut injection = Injection::with_backend(backend, 3, Duration::ZERO);

        assert!(injection.start().is_err());
        assert_eq!(injection.phase, Phase::SetupRollback);
        assert!(injection.backend.has_retained_resources());

        injection.recover().unwrap();
        assert_eq!(injection.phase, Phase::Done);
        assert!(!injection.backend.has_retained_resources());
    }

    #[test]
    fn recover_retries_transient_failure_and_completes_on_single_signal() {
        let mut backend = MockBackend::default();
        backend
            .prepare_recovery_results
            .push_back(Err(anyhow!("transient signal")));
        backend.prepare_recovery_results.push_back(Ok(()));
        let mut injection = Injection::with_backend(backend, 3, Duration::ZERO);

        injection.start().unwrap();
        assert_eq!(injection.phase, Phase::Active);

        injection.recover().unwrap();
        assert_eq!(injection.phase, Phase::Done);
        assert!(!injection.backend.has_retained_resources());
        assert_eq!(
            injection.backend.events,
            vec![
                "prepare_setup",
                "mount",
                "run_references",
                "commit_references",
                "release_references",
                "enable_injection",
                "disable_injection",
                "prepare_recovery",
                "rollback_references",
                "release_references",
                "prepare_recovery",
                "run_references",
                "commit_references",
                "try_recover_mount",
                "commit_references",
                "release_references",
            ]
        );
    }

    #[test]
    fn recover_releases_targets_when_retries_exhausted_and_next_signal_retries_immediately() {
        let mut backend = MockBackend::default();
        backend
            .prepare_recovery_results
            .push_back(Err(anyhow!("deleted file")));
        backend
            .prepare_recovery_results
            .push_back(Err(anyhow!("deleted file")));
        backend
            .prepare_recovery_results
            .push_back(Err(anyhow!("deleted file")));
        backend.prepare_recovery_results.push_back(Ok(()));
        let mut injection = Injection::with_backend(backend, 3, Duration::ZERO);

        injection.start().unwrap();
        let err = injection.recover().unwrap_err();
        assert!(err.to_string().contains("deleted file"));
        assert_eq!(injection.phase, Phase::Active);
        assert!(
            !injection.backend.has_references,
            "targets must not stay frozen between recovery signals"
        );

        // Next single signal retries directly and succeeds.
        injection.recover().unwrap();
        assert_eq!(injection.phase, Phase::Done);
        assert!(!injection.backend.has_retained_resources());
    }

    #[test]
    fn recover_retains_state_when_rollback_fails_and_completes_on_next_signal() {
        let mut backend = MockBackend::default();
        backend
            .prepare_recovery_results
            .push_back(Err(anyhow!("prepare failed")));
        backend
            .rollback_results
            .push_back(Err(anyhow!("rollback busy")));
        backend.rollback_results.push_back(Ok(()));
        backend.prepare_recovery_results.push_back(Ok(()));
        let mut injection = Injection::with_backend(backend, 3, Duration::ZERO);

        injection.start().unwrap();
        assert!(injection.recover().is_err());
        assert_eq!(injection.phase, Phase::RecoveryRollback);
        assert!(injection.backend.has_references);

        // Next single signal finishes rollback and immediately retries recovery to completion.
        injection.recover().unwrap();
        assert_eq!(injection.phase, Phase::Done);
        assert!(!injection.backend.has_retained_resources());
    }

    #[test]
    fn nofile_limit_raises_soft_limit_to_hard_limit() {
        let limits = libc::rlimit {
            rlim_cur: 1024,
            rlim_max: 524_288,
        };

        let target = nofile_limit_to_raise(&limits).expect("soft limit should be raised");
        assert_eq!(target.rlim_cur, 524_288);
        assert_eq!(target.rlim_max, 524_288);
    }

    #[test]
    fn nofile_limit_does_not_lower_an_already_equal_limit() {
        let limits = libc::rlimit {
            rlim_cur: 524_288,
            rlim_max: 524_288,
        };

        assert!(nofile_limit_to_raise(&limits).is_none());
    }
}
