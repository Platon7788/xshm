//! Межъязыковые проверки нового Rust API и нативных C-пиров xhook/ipc.
//! Стабильные имена CLI-сценариев принадлежат тестовому оркестратору,
//! а не API библиотеки. Никакого протокола разделяемой памяти здесь нет.
use std::{
    io::Write,
    process::ExitCode,
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::{Duration, Instant},
};
use xshm::*;
#[path = "interop/data.rs"]
mod data;
#[path = "interop/groups.rs"]
mod groups;
#[path = "interop/single.rs"]
mod single;
use data::*;
type TestResult<T = ()> = std::result::Result<T, String>;
fn checked<T>(result: Result<T>) -> TestResult<T> {
    result.map_err(|e| format!("{}: {e}", err_name(&e)))
}
/// Растёт с каждой строкой протокола и каждым кадром: по нему сторож отличает
/// долгий сценарий от зависшего.
static PROGRESS: AtomicU32 = AtomicU32::new(0);
fn progress() {
    PROGRESS.fetch_add(1, Ordering::Relaxed);
}
/// 60 с без движения либо 600 с всего — отказ.
fn watchdog() {
    let started = Instant::now();
    let mut moved = started;
    let mut last = PROGRESS.load(Ordering::Relaxed);
    while moved.elapsed() < Duration::from_secs(60) && started.elapsed() < Duration::from_secs(600)
    {
        thread::sleep(Duration::from_secs(1));
        let now = PROGRESS.load(Ordering::Relaxed);
        if now != last {
            last = now;
            moved = Instant::now();
        }
    }
    out("FAIL timeout");
    std::process::exit(1);
}
fn out(line: &str) {
    progress();
    let mut stdout = std::io::stdout().lock();
    let _written = writeln!(stdout, "{line}");
    let _flushed = stdout.flush();
}
const fn finite() -> Wait {
    Wait::For(Duration::from_secs(20))
}
const fn err_name(error: &Error) -> &str {
    match error {
        Error::Disconnected(_) => "NotConnected",
        Error::SendClosed => "SendClosed",
        // У C код один, Busy для занятого Single — имя Rust.
        Error::Busy | Error::NoFreeSlot => "NoFreeSlot",
        Error::NotReady => "NotReady",
        Error::Timeout => "Timeout",
        Error::Cancelled => "Cancelled",
        Error::Empty => "QueueEmpty",
        Error::Full => "QueueFull",
        Error::Corrupted => "Corrupted",
        Error::Rejected => "Rejected",
        Error::NotFound => "NotFound",
        Error::NameCollision => "NameCollision",
        Error::VersionMismatch => "VersionMismatch",
        Error::SecurityMismatch => "SecurityMismatch",
        Error::Untrusted => "Untrusted",
        Error::AccessDenied => "AccessDenied",
        Error::ObjectTypeMismatch => "ObjectTypeMismatch",
        Error::KernelCall { .. } => "KernelCall",
        Error::InvalidConfig => "InvalidConfig",
        Error::InvalidArgument => "InvalidArgument",
        _ => "Other",
    }
}
const fn reason_name(reason: DisconnectReason) -> &'static str {
    match reason {
        DisconnectReason::Graceful => "Graceful",
        DisconnectReason::PeerDied => "PeerDied",
        DisconnectReason::Local => "Local",
        DisconnectReason::Error => "Error",
        _ => "Unknown",
    }
}
fn namespace(args: &Args) -> TestResult<Option<PrivateNamespace>> {
    if args.boundary.is_empty() {
        return Ok(None);
    }
    checked(if args.low {
        PrivateNamespace::open_allow_low(&args.boundary)
    } else {
        PrivateNamespace::open(&args.boundary)
    })
    .map(Some)
}
/// Дождаться маяка, которым оркестратор разрешает идти дальше.
fn wait_for_release(args: &Args) -> TestResult {
    if args.release.is_empty() {
        return Ok(());
    }
    checked(checked(Beacon::open(&args.release))?.wait(finite(), None))
}
/// Начать подключение и умереть, не дождавшись ответа.
fn die_in_handshake<T>(connect: impl FnOnce() -> Result<T> + Send + 'static) -> ! {
    thread::spawn(move || {
        if let Err(error) = connect() {
            out(&format!("FAIL {}", err_name(&error)));
        }
    });
    thread::sleep(Duration::from_secs(1));
    out("INFO hello=1");
    std::process::exit(9);
}
fn xor(data: &[u8], max: usize) -> Vec<u8> {
    data.iter().take(max).map(|b| b ^ 0x5A).collect()
}
fn main() -> ExitCode {
    thread::spawn(watchdog);
    let argv: Vec<_> = std::env::args().skip(1).collect();
    out(concat!("INFO xshm=", env!("CARGO_PKG_VERSION")));
    out(&format!("INFO xipc={}", xipc_sys::CORE_VERSION));
    if argv == ["version"] {
        out("PASS");
        return ExitCode::SUCCESS;
    }
    let [scenario, name, rest @ ..] = argv.as_slice() else {
        out("FAIL usage");
        return ExitCode::from(2);
    };
    let result = parse_args(rest).and_then(|args| {
        if scenario.contains("multi")
            || scenario.contains("dispatch")
            || scenario.starts_with("beacon-")
            || scenario == "watch-client"
        {
            groups::run(scenario, name, &args)
        } else {
            single::run(scenario, name, &args)
        }
    });
    match result {
        Ok(()) => {
            out("PASS");
            ExitCode::SUCCESS
        }
        Err(error) => {
            out(&format!("FAIL {error}"));
            ExitCode::FAILURE
        }
    }
}
