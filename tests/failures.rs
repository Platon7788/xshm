//! Отказы, которые создаёт чужой процесс: смерть, порча памяти, молчание.
mod common;
#[path = "common/sddl.rs"]
mod sddl;
#[path = "common/segment.rs"]
mod segment;
use common::Deadline;
use sddl::section_security;
use segment::Segment;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use xshm::{
    CancellationToken, ChannelConfig, Client, ClientConnectOptions, ClientEvent, ClientWorker,
    ConnectBudget, DisconnectReason, DispatchClientOptions, DispatchEvent, DispatchOptions,
    DispatchServer, Error, MultiClientOptions, QueueLimits, Security, Server, Wait,
};

fn name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "xshm_failures_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
const fn finite() -> Wait {
    Wait::For(Duration::from_secs(5))
}
fn options() -> DispatchOptions {
    DispatchOptions {
        max_clients: 1,
        ..DispatchOptions::default()
    }
}
fn connect_dispatch(lobby: &str) -> xshm::Result<Client> {
    Client::connect_dispatch(lobby, 1, "", DispatchClientOptions::default(), None)
        .map(|connected| connected.0)
}

/// Слот чужой версии: причина видна как есть, а исправный слот за ним доступен.
#[test]
fn multi_client_passes_over_an_unusable_slot() {
    let _deadline = Deadline::start();
    let base = name();
    let connect = || {
        let options = MultiClientOptions::default();
        Client::connect_multi(&base, options, ConnectBudget::Attempt, None)
    };
    let _first = Server::bind(&format!("{base}_0"), ChannelConfig::default()).unwrap();
    let segment = Segment::open(&format!("{base}_0"));
    segment.verify(&ChannelConfig::default().layout);
    segment
        .word(Segment::VERSION)
        .store(0x0003_0000, Ordering::Release);
    let refused = connect().map(drop);
    assert!(
        matches!(refused, Err(Error::VersionMismatch)),
        "{refused:?}"
    );

    let mut second = Server::bind(&format!("{base}_1"), ChannelConfig::default()).unwrap();
    std::thread::scope(|scope| {
        // Сессия живёт до ухода клиента: иначе конец мог бы опередить подключение.
        let served = scope.spawn(move || {
            let mut session = second.accept(finite(), None).unwrap();
            session.wait_readable(finite(), None)
        });
        let (client, slot) = connect().unwrap();
        assert_eq!(slot, 1);
        drop(client);
        let ended = served.join().unwrap();
        assert!(matches!(ended, Err(Error::Disconnected(_))), "{ended:?}");
    });
}

const ROLE: &str = "XSHM_FAILURES_TEST_ROLE";
const CHANNEL: &str = "XSHM_FAILURES_TEST_CHANNEL";

/// Роль дочернего процесса. Без переменной окружения — пустой тест.
#[test]
fn child_process() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let channel = std::env::var(CHANNEL).unwrap();
    let wait_for_kill = || {
        // Родитель убивает процесс; EOF означает, что умер сам родитель.
        let _eof = std::io::stdin().read(&mut [0]);
    };
    match role.as_str() {
        "client" => {
            let mut client = connect_dispatch(&channel).unwrap();
            client.try_send(b"last").unwrap();
            // stderr, потому что stdout занят самим libtest.
            std::io::stderr().write_all(b"+").unwrap();
            wait_for_kill();
        }
        "server" => {
            let mut server = Server::bind(&channel, ChannelConfig::default()).unwrap();
            let mut session = server.accept(finite(), None).unwrap();
            session.try_send(b"last").unwrap();
            wait_for_kill();
        }
        role => panic!("неизвестная роль {role}"),
    }
}

/// Дочерний процесс не переживает тест, даже упавший.
struct Peer(Child);
impl Peer {
    fn start(role: &str, channel: &str) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_process", "--test-threads=1"])
            .env(ROLE, role)
            .env(CHANNEL, channel)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW: тест без отдельного окна
            .spawn()
            .unwrap();
        Self(child)
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        let _exited = self.0.kill();
        let _reaped = self.0.wait();
    }
}

#[test]
fn a_killed_client_is_reported_after_its_last_frame_and_frees_its_place() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, options()).unwrap();
    let mut buffer = vec![0; 65535];
    let mut child = Peer::start("client", &lobby);
    let pid = child.0.id();
    match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Connected { registration, .. } => assert_eq!(registration.pid, pid),
        event => panic!("ожидался Connect: {event:?}"),
    }
    let mut sent = [0];
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_exact(&mut sent)
        .unwrap();
    assert_eq!(&sent, b"+", "дочерний процесс не отправил кадр");
    drop(child);
    // Кадр прочитан уже после смерти отправителя.
    match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Message { data, .. } => assert_eq!(data, b"last"),
        event => panic!("ожидалось сообщение: {event:?}"),
    }
    match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Disconnected { reason, error, .. } => {
            assert_eq!(reason, DisconnectReason::PeerDied);
            assert!(error.is_none(), "{error:?}");
        }
        event => panic!("ожидался Disconnect: {event:?}"),
    }
    // Единственное место свободно для следующего клиента.
    let connecting = std::thread::spawn(move || connect_dispatch(&lobby));
    assert!(matches!(
        server.next_event(&mut buffer, finite()).unwrap(),
        DispatchEvent::Connected { .. }
    ));
    drop(connecting.join().unwrap().unwrap());
}

#[test]
fn a_killed_server_ends_the_worker_after_the_last_frame() {
    let _deadline = Deadline::start();
    let channel = name();
    let child = Peer::start("server", &channel);
    let budget = ConnectBudget::For(Duration::from_secs(10));
    let client =
        Client::connect_when_available(&channel, ClientConnectOptions::default(), budget, None)
            .unwrap();
    let (events_tx, events) = mpsc::channel();
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), move |_, event| {
        match event {
            ClientEvent::Message { data } => events_tx.send(String::from_utf8_lossy(data).into()),
            ClientEvent::Disconnected { reason } => events_tx.send(format!("{reason:?}")),
            ClientEvent::Failed { error } => events_tx.send(format!("{error:?}")),
            _ => Ok(()),
        }
        .unwrap();
    })
    .unwrap();
    let next = || events.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(next(), "last");
    drop(child);
    assert_eq!(next(), "PeerDied");
    assert!(matches!(
        worker.sender().submit_try_send(b"late"),
        Err(Error::WorkerStopped)
    ));
    worker.stop().unwrap();
    // Имя не осталось занятым: сервер можно запустить снова.
    drop(Server::bind(&channel, ChannelConfig::default()).unwrap());
}

/// Обычный клиент Single на имени лобби проходит рукопожатие, но не присылает
/// запрос Dispatch.
#[test]
fn lobby_faults_are_reported_and_the_next_client_is_served() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut options = options();
    options.lobby_timeout = Duration::from_millis(100);
    let mut server = DispatchServer::bind(&lobby, options).unwrap();
    let mut buffer = vec![0; 65535];
    let mut fault = |request: Option<&'static [u8]>| {
        let lobby = lobby.clone();
        let (done, released) = mpsc::channel::<()>();
        let intruder = std::thread::spawn(move || {
            let mut client = Client::connect(&lobby, finite(), None).unwrap();
            if let Some(request) = request {
                client.try_send(request).unwrap();
            }
            // Соединение живёт, пока сервер не сообщил о сбое.
            let _finished = released.recv();
        });
        let error = match server.next_event(&mut buffer, finite()).unwrap() {
            DispatchEvent::Fault {
                client_id: None,
                error,
            } => error,
            event => panic!("ожидался Fault: {event:?}"),
        };
        drop(done);
        intruder.join().unwrap();
        error
    };
    let silent = fault(None);
    assert!(matches!(silent, Error::Timeout), "{silent:?}");
    let short = fault(Some(b"?"));
    assert!(matches!(short, Error::MessageTooSmall), "{short:?}");

    let connect = || {
        let lobby = lobby.clone();
        std::thread::spawn(move || connect_dispatch(&lobby))
    };
    let first = connect();
    assert!(matches!(
        server.next_event(&mut buffer, finite()).unwrap(),
        DispatchEvent::Connected { .. }
    ));
    let first = first.join().unwrap().unwrap();
    let second = connect();
    match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Fault {
            client_id: None,
            error: Error::NoFreeSlot,
        } => {}
        event => panic!("ожидался NoFreeSlot: {event:?}"),
    }
    assert!(second.join().unwrap().is_err());
    drop(first);
}

/// Позиция записи, которой в кольце быть не может.
const IMPOSSIBLE: u32 = 0x7FFF_FFF1;

#[test]
fn a_corrupted_ring_ends_the_session_of_both_sides() {
    let _deadline = Deadline::start();
    let channel = name();
    let mut server = Server::bind(&channel, ChannelConfig::default()).unwrap();
    for ring in [Segment::C2S, Segment::S2C] {
        let connecting = {
            let channel = channel.clone();
            std::thread::spawn(move || Client::connect(&channel, finite(), None).unwrap())
        };
        let mut session = server.accept(finite(), None).unwrap();
        let mut client = connecting.join().unwrap();
        let segment = Segment::open(&channel);
        segment.verify(&client.layout().unwrap());
        segment
            .ring(ring, Segment::WRITE_POS)
            .store(IMPOSSIBLE, Ordering::Release);
        let mut bytes = [0; 8];
        let mut receive = || {
            if ring == Segment::C2S {
                session.receive_into(&mut bytes)
            } else {
                client.receive_into(&mut bytes)
            }
        };
        assert!(matches!(receive(), Err(Error::Corrupted)));
        assert!(matches!(receive(), Err(Error::Disconnected(_))));
    }
}

#[test]
fn a_corrupted_channel_ends_only_its_dispatch_client() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, options()).unwrap();
    let mut buffer = vec![0; 65535];
    let connecting = {
        let lobby = lobby.clone();
        std::thread::spawn(move || {
            Client::connect_dispatch(&lobby, 1, "", DispatchClientOptions::default(), None).unwrap()
        })
    };
    let connected = match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Connected { peer, .. } => peer,
        event => panic!("ожидался Connect: {event:?}"),
    };
    let (mut client, info) = connecting.join().unwrap();
    let segment = Segment::open(&info.channel_name);
    segment.verify(&client.layout().unwrap());
    // Кадр будит сервер, но прочитать его уже нельзя.
    client.try_send(b"wake").unwrap();
    segment
        .ring(Segment::C2S, Segment::WRITE_POS)
        .store(IMPOSSIBLE, Ordering::Release);
    match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Disconnected {
            peer,
            reason: DisconnectReason::Error,
            error: Some(Error::Corrupted),
            ..
        } => assert_eq!(peer, connected),
        event => panic!("ожидался Corrupted: {event:?}"),
    }
    let connecting = std::thread::spawn(move || connect_dispatch(&lobby));
    assert!(matches!(
        server.next_event(&mut buffer, finite()).unwrap(),
        DispatchEvent::Connected { .. }
    ));
    drop(connecting.join().unwrap().unwrap());
}

#[test]
fn connect_dispatch_can_be_cancelled_while_it_waits_for_the_response() {
    let _deadline = Deadline::start();
    let lobby = name();
    // Лобби, которое принимает запрос, но никогда не отвечает.
    let mut server = Server::bind(&lobby, ChannelConfig::default()).unwrap();
    let cancel = CancellationToken::new().unwrap();
    let options = DispatchClientOptions {
        response_timeout: Wait::For(Duration::from_secs(20)),
        ..DispatchClientOptions::default()
    };
    let connecting = {
        let (cancel, options) = (cancel.clone(), options.clone());
        let lobby = lobby.clone();
        std::thread::spawn(move || {
            Client::connect_dispatch(&lobby, 1, "", options, Some(&cancel)).map(drop)
        })
    };
    let mut session = server.accept(finite(), None).unwrap();
    // Запрос пришёл — клиент ждёт ответа.
    session.wait_readable(finite(), None).unwrap();
    cancel.cancel().unwrap();
    let result = connecting.join().unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    let mut request = [0; 1024];
    assert!(session.receive_into(&mut request).unwrap() > 0);
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    // Уже поднятая отмена прерывает и ожидание рукопожатия.
    let result = Client::connect_dispatch(&lobby, 1, "", options, Some(&cancel)).map(drop);
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
}

#[test]
fn every_security_policy_reaches_the_objects_and_lets_the_owner_connect() {
    let _deadline = Deadline::start();
    let low = ";;;LW)";
    let open = "NO_ACCESS_CONTROL";
    for (security, allows_low, is_open) in [
        (Security::CurrentUser, false, false),
        (Security::CurrentUserAllowLow, true, false),
        (Security::Everyone, false, true),
    ] {
        let channel = name();
        let config = ChannelConfig {
            security: security.clone(),
            ..ChannelConfig::default()
        };
        let mut server = Server::bind(&channel, config).unwrap();
        let sddl = section_security(&channel);
        assert_eq!(sddl.contains(low), allows_low, "{security:?}: {sddl}");
        assert_eq!(sddl.contains(open), is_open, "{security:?}: {sddl}");
        assert_eq!(sddl.contains(";;;SY)"), !is_open, "{security:?}: {sddl}");
        let connecting = std::thread::spawn(move || Client::connect(&channel, finite(), None));
        let mut session = server.accept(finite(), None).unwrap();
        let mut client = connecting.join().unwrap().unwrap();
        client.try_send(b"ping").unwrap();
        session.wait_readable(finite(), None).unwrap();
        assert_eq!(session.receive_into(&mut [0; 4]).unwrap(), 4);

        // Политика доходит и до каналов, создаваемых позже.
        let lobby = name();
        let mut options = options();
        options.channel.security = security.clone();
        let mut server = DispatchServer::bind(&lobby, options).unwrap();
        let connecting = std::thread::spawn(move || {
            Client::connect_dispatch(&lobby, 1, "", DispatchClientOptions::default(), None)
        });
        let connected = server.next_event(&mut vec![0; 65535], finite()).map(drop);
        connected.unwrap();
        let (_client, info) = connecting.join().unwrap().unwrap();
        let sddl = section_security(&info.channel_name);
        assert_eq!(sddl.contains(low), allows_low, "{security:?}: {sddl}");
        assert_eq!(sddl.contains(open), is_open, "{security:?}: {sddl}");
    }
}
