//! Есть ли сервер, когда он появился и когда ушёл — без подключения к нему.
mod common;
use common::Deadline;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use xshm::{
    CancellationToken, ChannelConfig, Client, ClientConnectOptions, ConnectBudget,
    DispatchClientOptions, DispatchEvent, DispatchOptions, DispatchServer, Error, MultiEvent,
    MultiOptions, MultiServer, PrivateNamespace, Server, ServerInstance, ServerKind, ServerTrust,
    ServerWatch, Wait, WatchOptions,
};

fn name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "xshm_watch_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
const LIMIT: Duration = Duration::from_secs(5);
const fn finite() -> Wait {
    Wait::For(LIMIT)
}
fn watch(name: &str) -> ServerWatch {
    ServerWatch::open(name, WatchOptions::default()).unwrap()
}
const KINDS: [ServerKind; 3] = [ServerKind::Single, ServerKind::Multi, ServerKind::Dispatch];

enum Running {
    Single(Server),
    Multi(MultiServer),
    Dispatch(DispatchServer),
}
impl Running {
    fn start(kind: ServerKind, name: &str) -> Self {
        match kind {
            ServerKind::Single => {
                Self::Single(Server::bind(name, ChannelConfig::default()).unwrap())
            }
            ServerKind::Multi => {
                Self::Multi(MultiServer::bind(name, 1, MultiOptions::default()).unwrap())
            }
            ServerKind::Dispatch => {
                Self::Dispatch(DispatchServer::bind(name, DispatchOptions::default()).unwrap())
            }
        }
    }
    /// Впустить одного клиента. Сессия живёт до конца сервера.
    fn admit(&mut self, name: &str) -> Client {
        let budget = ConnectBudget::For(LIMIT);
        let mut buffer = vec![0; 65535];
        std::thread::scope(|scope| match self {
            Self::Single(server) => {
                let connecting =
                    scope.spawn(|| Client::connect(name, ServerTrust::SameUser, LIMIT, None));
                // Drop сессии отключил бы клиента.
                std::mem::forget(server.accept(finite(), None).unwrap());
                connecting.join().unwrap().unwrap()
            }
            Self::Multi(server) => {
                let options = ClientConnectOptions::default();
                let connecting = scope.spawn(|| Client::connect_multi(name, options, budget, None));
                let event = server.next_event(&mut buffer, finite()).unwrap();
                assert!(matches!(event, MultiEvent::Connected(_)), "{event:?}");
                connecting.join().unwrap().unwrap().0
            }
            Self::Dispatch(server) => {
                let options = DispatchClientOptions::default();
                let connecting =
                    scope.spawn(|| Client::connect_dispatch(name, 1, "", options, budget, None));
                let event = server.next_event(&mut buffer, finite()).unwrap();
                assert!(
                    matches!(event, DispatchEvent::Connected { .. }),
                    "{event:?}"
                );
                let (client, info) = connecting.join().unwrap().unwrap();
                assert_eq!(client.server_instance(), Some(info.server));
                client
            }
        })
    }
}

/// Номер у подключения — от того, кто принял, даже если наблюдатель видел
/// предыдущий запуск. Нужнее всего он после конца сессии, поэтому обязан пережить и
/// её, и приход следующего сервера.
#[test]
fn a_connection_names_the_run_that_has_accepted_it() {
    let _deadline = Deadline::start();
    for kind in KINDS {
        let name = name();
        let mut watch = watch(&name);
        assert_eq!(watch.current().unwrap(), None, "{kind:?}");
        let look = |watch: &mut ServerWatch| {
            let seen = watch.current().unwrap().unwrap();
            assert_eq!((seen.pid, seen.kind), (std::process::id(), kind));
            assert_eq!(watch.wait_present(Wait::Immediate, None).unwrap(), seen);
            seen.instance
        };
        let first = Running::start(kind, &name);
        let before = look(&mut watch);
        drop(first);
        let mut second = Running::start(kind, &name);
        let mut client = second.admit(&name);
        let accepted = client.server_instance().unwrap();
        assert_ne!(accepted, before, "{kind:?}");
        assert_eq!(accepted, look(&mut watch), "{kind:?}");
        // Прежнего запуска нет, хотя сервер под этим именем есть.
        watch.wait_gone(before, Wait::Infinite, None).unwrap();
        let gone = watch.wait_gone(accepted, Wait::Immediate, None);
        assert!(matches!(gone, Err(Error::Timeout)), "{kind:?}: {gone:?}");

        drop(second);
        let ended = client.wait_readable(finite(), None);
        assert!(matches!(ended, Err(Error::Disconnected(_))), "{ended:?}");
        assert_eq!(client.server_instance(), Some(accepted), "{kind:?}");
        let _third = Running::start(kind, &name);
        assert_ne!(look(&mut watch), accepted, "{kind:?}");
        assert_eq!(client.server_instance(), Some(accepted), "{kind:?}");
        watch.wait_gone(accepted, Wait::Infinite, None).unwrap();
    }
}

const CHANNEL: &str = "XSHM_WATCH_TEST_CHANNEL";

/// Сервер в своём процессе. Без переменной окружения — пустой тест.
#[test]
fn child_process() {
    let Ok(channel) = std::env::var(CHANNEL) else {
        return;
    };
    let server = Server::bind(&channel, ChannelConfig::default()).unwrap();
    let mut input = std::io::stdin();
    let stop = input.read(&mut [0]).unwrap();
    drop(server);
    if stop != 0 {
        // Сервер остановлен, а процесс жив, пока родитель не закроет stdin.
        let _eof = input.read(&mut [0]);
    }
}

/// Дочерний процесс не переживает тест, даже упавший.
struct Peer(Child);
impl Peer {
    fn start(channel: &str) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_process", "--test-threads=1"])
            .env(CHANNEL, channel)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW: тест без отдельного окна
            .spawn()
            .unwrap();
        Self(child)
    }
    fn stop_the_server(&mut self) {
        let input = self.0.stdin.as_mut().unwrap();
        input.write_all(b"-").unwrap();
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        let _exited = self.0.kill();
        let _reaped = self.0.wait();
    }
}

/// Остановку видно, пока процесс сервера жив, а смерть — без остановки. В обоих
/// случаях раньше, чем через 3 с спросил бы страхующий опрос.
#[test]
fn the_end_of_a_server_is_seen_both_when_it_stops_and_when_it_is_killed() {
    let _deadline = Deadline::start();
    for killed in [false, true] {
        let name = name();
        let mut watch = watch(&name);
        let mut child = Peer::start(&name);
        let server = watch.wait_present(finite(), None).unwrap();
        assert_eq!(
            (server.pid, server.kind),
            (child.0.id(), ServerKind::Single)
        );
        let gone = watch.wait_gone(server.instance, Wait::Immediate, None);
        assert!(matches!(gone, Err(Error::Timeout)), "{gone:?}");
        let took = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                watch
                    .wait_gone(server.instance, Wait::For(LIMIT), None)
                    .unwrap();
                Instant::now()
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(!waiting.is_finished(), "ушедшим назван живой сервер");
            let started = Instant::now();
            if killed {
                child.0.kill().unwrap();
            } else {
                child.stop_the_server();
            }
            waiting.join().unwrap().duration_since(started)
        });
        assert!(took < Duration::from_millis(2500), "{killed}: {took:?}");
        assert_eq!(child.0.try_wait().unwrap().is_some(), killed);
        assert_eq!(watch.current().unwrap(), None);
    }
}

/// Сервер, появившийся во время ожидания, будит наблюдателя сам: страхующая
/// проверка была бы только через 10 с.
#[test]
fn a_server_that_comes_wakes_the_watch() {
    let _deadline = Deadline::start();
    for kind in KINDS {
        let name = name();
        let mut watch = watch(&name);
        let (seen, server) = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| watch.wait_present(finite(), None));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!waiting.is_finished(), "найден сервер, которого нет");
            let server = Running::start(kind, &name);
            (waiting.join().unwrap().unwrap(), server)
        });
        assert_eq!(seen.kind, kind);
        assert_eq!(watch.current().unwrap(), Some(seen));
        drop(server);
    }
}

fn instance_of(watch: &mut ServerWatch) -> ServerInstance {
    watch.current().unwrap().unwrap().instance
}

/// Отмена из другого потока кончает оба ожидания, и наблюдатель после неё годен.
#[test]
fn a_cancelled_wait_ends_and_leaves_the_watch_usable() {
    let _deadline = Deadline::start();
    let name = name();
    let mut watch = watch(&name);
    let cancelled = |wait: &mut (dyn FnMut(&CancellationToken) -> Result<(), Error> + Send)| {
        let token = CancellationToken::new().unwrap();
        let result = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| wait(&token));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!waiting.is_finished());
            token.cancel().unwrap();
            waiting.join().unwrap()
        });
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    };
    cancelled(&mut |token| watch.wait_present(Wait::Infinite, Some(token)).map(drop));
    let server = Server::bind(&name, ChannelConfig::default()).unwrap();
    let instance = instance_of(&mut watch);
    cancelled(&mut |token| watch.wait_gone(instance, Wait::Infinite, Some(token)));
    assert_eq!(instance_of(&mut watch), instance);
    drop(server);
    // Случившийся конец важнее уже сработавшей отмены.
    let token = CancellationToken::new().unwrap();
    token.cancel().unwrap();
    watch
        .wait_gone(instance, Wait::Infinite, Some(&token))
        .unwrap();
}

/// Процессорное время этого потока.
fn thread_time() -> Duration {
    #[link(name = "kernel32")]
    // SAFETY: стандартные Windows ABI-сигнатуры, только для этого теста.
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut std::ffi::c_void;
        fn GetThreadTimes(
            thread: *mut std::ffi::c_void,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
    }
    let (mut creation, mut exit, mut kernel, mut user) = (0, 0, 0, 0);
    // SAFETY: предусловий нет, это псевдо-HANDLE.
    let thread = unsafe { GetCurrentThread() };
    // SAFETY: четыре FILETIME доступны для записи.
    let known = unsafe {
        GetThreadTimes(
            thread,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    assert_ne!(known, 0, "{}", std::io::Error::last_os_error());
    Duration::from_nanos((kernel + user) * 100)
}

/// Оба ожидания спят, а не опрашивают.
#[test]
fn a_waiting_watch_costs_no_processor_time() {
    let _deadline = Deadline::start();
    const LONG: Duration = Duration::from_secs(10);
    // Срок ядра считается по тактам системных часов и может выйти на такт раньше.
    const TICK: Duration = Duration::from_millis(17);
    let name = name();
    let _server = Server::bind(&name, ChannelConfig::default()).unwrap();
    let measure = |wait: &mut dyn FnMut() -> Result<(), Error>| {
        let (started, before) = (Instant::now(), thread_time());
        let result = wait();
        let spent = thread_time() - before;
        assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
        assert!(started.elapsed() >= LONG - TICK);
        assert!(spent < Duration::from_millis(50), "{spent:?}");
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut watch = watch(&name);
            let instance = instance_of(&mut watch);
            measure(&mut || watch.wait_gone(instance, Wait::For(LONG), None));
        });
        scope.spawn(|| {
            let mut watch = watch(&format!("{name}_missing"));
            measure(&mut || watch.wait_present(Wait::For(LONG), None).map(drop));
        });
    });
}

#[test]
fn a_private_namespace_is_watched_from_inside_only() {
    let _deadline = Deadline::start();
    let boundary = name();
    let inside = |namespace: PrivateNamespace| {
        let options = WatchOptions {
            namespace: Some(namespace),
            ..WatchOptions::default()
        };
        // Описание освобождается вместе с options, наблюдателю оно не нужно.
        ServerWatch::open("channel", options).unwrap()
    };
    let mut own = inside(PrivateNamespace::open(&boundary).unwrap());
    assert_eq!(own.current().unwrap(), None);
    let config = ChannelConfig {
        namespace: Some(PrivateNamespace::open(&boundary).unwrap()),
        ..ChannelConfig::default()
    };
    let server = Server::bind("channel", config).unwrap();
    let instance = instance_of(&mut own);
    assert_eq!(watch("channel").current().unwrap(), None);
    let mut other = inside(PrivateNamespace::open_allow_low(&boundary).unwrap());
    let result = other.current();
    assert!(matches!(result, Err(Error::SecurityMismatch)), "{result:?}");
    drop(server);
    own.wait_gone(instance, finite(), None).unwrap();
}

#[test]
fn a_watch_moves_between_threads_and_refuses_wrong_arguments() {
    let _deadline = Deadline::start();
    fn requires_send<T: Send>() {}
    requires_send::<ServerWatch>();
    let mut moved = watch(&name());
    let result = std::thread::spawn(move || moved.wait_present(Wait::Immediate, None)).join();
    assert!(matches!(result.unwrap(), Err(Error::Timeout)));

    let result = ServerWatch::open("has\0nul", WatchOptions::default());
    assert!(
        matches!(result, Err(Error::NameContainsNul(_))),
        "{result:?}"
    );
    let options = WatchOptions {
        discovery_fallback: Some(Duration::ZERO),
        ..WatchOptions::default()
    };
    let result = ServerWatch::open(&name(), options);
    assert!(matches!(result, Err(Error::InvalidArgument)), "{result:?}");
    let result = watch(&name()).wait_present(Wait::For(Duration::MAX), None);
    assert!(matches!(result, Err(Error::TimeoutTooLarge)), "{result:?}");
}
