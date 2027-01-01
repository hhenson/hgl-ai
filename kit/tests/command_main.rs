//! Each command starts single-threaded with its own arguments, environment and streams.

use std::io::{self, Write as _};
use std::process::{Command, ExitCode};

use hgl_ai_kit::command::{self, Ctx, Done};
use serde_json::json;

struct Probe;

impl command::Command for Probe {
    fn unit(&self) -> &str {
        "probe"
    }
    fn version(&self) -> &str {
        "v1"
    }
    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        if ctx.args[0] == "serve" {
            assert!(std::env::var_os("NOTIFY_SOCKET").is_none());
            assert!(!ctx.env.contains_key(std::ffi::OsStr::new("NOTIFY_SOCKET")));
            std::thread::spawn(|| {
                let _input = io::stdin().lock();
                tracing::warn!("worker log");
                writeln!(io::stderr(), "worker error").unwrap();
                writeln!(command::stdout(), "worker output").unwrap();
            })
            .join()
            .unwrap();
            return Ok(Done::new(json!({}), ""));
        }
        anyhow::bail!("failed")
    }
    fn run_with_io(
        &self,
        ctx: &Ctx,
        _: &mut dyn io::BufRead,
        out: &mut dyn io::Write,
    ) -> anyhow::Result<Done> {
        if ctx.args[0] == "progress" {
            command::write_line(out, &json!({"progress":1}))?;
        }
        self.run(ctx)
    }
}

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("serve" | "fail" | "progress") => return command::main(&Probe),
        Some("parse") => {
            let ctx = command::parse_process(&[], &mut io::empty()).unwrap();
            assert!(!ctx.env.contains_key(std::ffi::OsStr::new("NOTIFY_SOCKET")));
            assert_eq!(std::env::var("NOTIFY_SOCKET").unwrap(), "manager");
            // SAFETY: still in single-threaded startup.
            unsafe { hgl_ai_kit::service::take_socket() };
            assert!(std::env::var_os("NOTIFY_SOCKET").is_none());
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                raising_the_soft_limit_preserves_the_hard_limit_and_is_idempotent();
                a_service_raises_its_soft_limit_as_it_starts();
            }
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let child = |mode: &str, closed: bool| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([mode, "--json"])
            .env("NOTIFY_SOCKET", "manager")
            .env("HGL_AI_LOG", "warn");
        if closed {
            let (reader, writer) = io::pipe().unwrap();
            drop(reader);
            cmd.stdout(writer);
        }
        cmd.output().unwrap()
    };
    let parsed = child("parse", false);
    assert!(parsed.status.success(), "{parsed:?}");
    let served = child("serve", false);
    assert!(served.status.success(), "{served:?}");
    assert!(served.stdout.starts_with(b"worker output\n"));
    let error = String::from_utf8_lossy(&served.stderr);
    assert!(
        error.contains("worker log") && error.contains("worker error"),
        "{served:?}"
    );
    for closed in [false, true] {
        let failure = child("fail", closed);
        assert_eq!(
            failure.status.code(),
            Some(command::EXIT_FAIL),
            "{failure:?}"
        );
        assert_eq!(failure.stderr, b"probe: failed\n");
        if !closed {
            assert_eq!(failure.stdout, b"{\"error\":\"failed\"}\n");
        }
    }
    let interrupted = child("progress", true);
    assert!(interrupted.status.success(), "{interrupted:?}");
    assert!(interrupted.stderr.is_empty());
    ExitCode::SUCCESS
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn raising_the_soft_limit_preserves_the_hard_limit_and_is_idempotent() {
    use hgl_ai_kit::nofile::{Limits, in_force, limits, raise, set};

    let initial = limits().unwrap();
    let given = Limits {
        soft: (initial.soft / 2).min(256),
        ..initial
    };
    set(given).unwrap();
    assert_eq!(limits().unwrap(), given);

    let raised = raise(given).unwrap().unwrap();
    let after = limits().unwrap();
    assert!(raised > given.soft);
    assert_eq!(after.soft, raised);
    assert_eq!(after.hard, given.hard);
    let effective = in_force().unwrap();
    assert!(effective > given.soft && effective <= raised);
    assert_eq!(raise(after).unwrap(), None);

    set(given).unwrap();
    assert_eq!(limits().unwrap(), given);
}

/// As launchd starts a service: a soft limit of 256, or less where the host allows no more.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn a_service_raises_its_soft_limit_as_it_starts() {
    use hgl_ai_kit::hub::memory::MemoryHub;
    use hgl_ai_kit::nofile::{Limits, SERVICE, limits, raise_to, set};

    struct Idle;
    impl hgl_ai_kit::Unit for Idle {}

    let initial = limits().unwrap();
    let given = Limits {
        soft: (initial.hard / 2).min(256),
        ..initial
    };
    set(given).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (bus, _clock) = MemoryHub::scripted();
            let hub = std::sync::Arc::new(bus.connect("sample"));
            let running = hgl_ai_kit::Service::new("sample", "v1", hub)
                .boot(chrono::DateTime::UNIX_EPOCH, None)
                .start(Idle)
                .await
                .unwrap();
            running.stop().await.unwrap();
        });
    let after = limits().unwrap();
    assert_eq!(after.hard, given.hard);
    assert!(after.soft > given.soft && after.soft <= SERVICE);
    // macOS may allow a process fewer.
    #[cfg(target_os = "linux")]
    assert_eq!(after.soft, SERVICE.min(given.hard));
    assert_eq!(raise_to(after, given.soft).unwrap(), None);
    assert_eq!(limits().unwrap(), after);
}
