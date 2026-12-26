//! Отказы, которые создаёт чужой процесс: смерть, порча памяти, молчание.
mod common;
#[path = "common/foreign.rs"]
mod foreign;
#[path = "common/low.rs"]
mod low;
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
    DispatchServer, Error, MultiEvent, MultiOptions, MultiServer, PrivateNamespace, QueueLimits,
    Security, Server, ServerTrust, ServerWatch, Wait, WatchOptions, WhenFull,
};

fn name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "xshm_failures_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
const LIMIT: Duration = Duration::from_secs(5);
const fn finite() -> Wait {
    Wait::For(LIMIT)
}
fn options() -> DispatchOptions {
    DispatchOptions {
        max_clients: 1,
        ..DispatchOptions::default()
    }
}
fn connect_dispatch(lobby: &str) -> xshm::Result<Client> {
    // Место ушедшего клиента сервер отдаёт в следующем next_event.
    let options = DispatchClientOptions {
        when_full: WhenFull::Wait,
        ..DispatchClientOptions::default()
    };
    let budget = ConnectBudget::For(LIMIT);
    Client::connect_dispatch(lobby, 1, "", options, budget, None).map(|connected| connected.0)
}
fn connect(name: &str) -> xshm::Result<Client> {
    Client::connect(name, ServerTrust::SameUser, LIMIT, None)
}

/// Ждут только сервера и места. Под именем чужой версии или другого вида
/// бесконечное ожидание было бы молчаливым опросом.
#[test]
fn a_final_answer_is_not_waited_out() {
    let _deadline = Deadline::start();
    let connect_all = |name: &str| {
        let single = ClientConnectOptions::default();
        let dispatch = DispatchClientOptions {
            when_full: WhenFull::Wait,
            ..DispatchClientOptions::default()
        };
        let forever = ConnectBudget::Infinite;
        let started = std::time::Instant::now();
        let results = [
            Client::connect_when_available(name, single.clone(), forever, None).map(drop),
            Client::connect_multi(name, single, forever, None).map(drop),
            Client::connect_dispatch(name, 1, "", dispatch, forever, None).map(drop),
        ];
        assert!(started.elapsed() < Duration::from_secs(2), "{results:?}");
        results
    };
    let channel = name();
    let old = foreign::version_2_server(&channel);
    for result in connect_all(&channel) {
        assert!(matches!(result, Err(Error::VersionMismatch)), "{result:?}");
    }
    let mut watch = ServerWatch::open(&channel, WatchOptions::default()).unwrap();
    let results = [
        watch.current().map(drop),
        watch.wait_present(Wait::Infinite, None).map(drop),
    ];
    for result in results {
        assert!(matches!(result, Err(Error::VersionMismatch)), "{result:?}");
    }
    drop(old);
    assert_eq!(watch.current().unwrap(), None);

    let multi = name();
    let _server = MultiServer::bind(&multi, 1, MultiOptions::default()).unwrap();
    for result in [
        connect(&multi).map(drop),
        Client::connect_when_available(
            &multi,
            ClientConnectOptions::default(),
            ConnectBudget::Infinite,
            None,
        )
        .map(drop),
    ] {
        assert!(
            matches!(result, Err(Error::ObjectTypeMismatch)),
            "{result:?}"
        );
    }
}

/// Имя, которое держат с прежней политикой, с новой не занять: права сервера были
/// бы не теми, что он просил. Уходит держатель — уходит и ошибка.
#[test]
fn a_name_held_with_another_policy_is_refused_until_it_is_released() {
    let _deadline = Deadline::start();
    let channel = name();
    let bind = |security| {
        let config = ChannelConfig {
            security,
            ..ChannelConfig::default()
        };
        Server::bind(&channel, config)
    };
    let first = bind(Security::CurrentUser).unwrap();
    let held = foreign::hold_root(&channel);
    drop(first);
    let result = bind(Security::Everyone).map(drop);
    assert!(matches!(result, Err(Error::SecurityMismatch)), "{result:?}");
    // Той же политике держатель не помеха.
    drop(bind(Security::CurrentUser).unwrap());
    drop(held);
    drop(bind(Security::Everyone).unwrap());
}

/// К маске, которой хватало 1.x, добавился READ_CONTROL. `OW` в записи отменяет
/// права, которые владелец имеет всегда, иначе их прибавка скрыла бы нехватку.
#[test]
fn a_descriptor_of_1_x_lacks_the_right_to_read_the_owner() {
    let _deadline = Deadline::start();
    let bind = |channel: &str, mask: &str| {
        let sddl = format!("D:(A;;{mask};;;OW)(A;;{mask};;;WD)");
        let config = ChannelConfig {
            security: Security::Descriptor(sddl::descriptor(&sddl)),
            ..ChannelConfig::default()
        };
        Server::bind(channel, config)
    };
    let channel = name();
    let result = bind(&channel, "0x100007").map(drop);
    assert!(matches!(result, Err(Error::InvalidConfig)), "{result:?}");
    let mut server = bind(&channel, "0x120007").unwrap();
    let connecting = std::thread::spawn(move || connect(&channel).map(drop));
    drop(server.accept(finite(), None).unwrap());
    connecting.join().unwrap().unwrap();
}

/// Ответ дочернего процесса, который остался на уровне родителя.
const NOT_LOW: &str = "дочерний процесс не Low";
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
    if role.starts_with("low-") {
        let level = low::become_low();
        if level != low::LOW {
            let answer = format!("{NOT_LOW}: {level:#x}");
            std::io::stderr().write_all(answer.as_bytes()).unwrap();
            return;
        }
    }
    match role.as_str() {
        "client" | "multi-client" => {
            let mut client = if role == "client" {
                connect_dispatch(&channel).unwrap()
            } else {
                let options = ClientConnectOptions::default();
                let budget = ConnectBudget::For(LIMIT);
                Client::connect_multi(&channel, options, budget, None)
                    .unwrap()
                    .0
            };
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
        // Клиент с меткой Low; ответ читает родитель.
        "low-allowed" | "low-refused" => {
            let namespace = if role == "low-allowed" {
                PrivateNamespace::open_allow_low(&channel)
            } else {
                PrivateNamespace::open(&channel)
            };
            let trust = ServerTrust::SameUser;
            let result = Client::connect_in("channel", &namespace.unwrap(), trust, LIMIT, None);
            let answer = match result {
                Ok(_) => "connected".to_owned(),
                Err(error) => format!("refused: {error:?}"),
            };
            std::io::stderr().write_all(answer.as_bytes()).unwrap();
        }
        // Сервер с меткой Low: под общедоступным именем и в двух пространствах.
        "low-server" | "low-server-plain" | "low-server-allowed" => {
            let namespace = match role.as_str() {
                "low-server-plain" => Some(PrivateNamespace::open(&channel).unwrap()),
                "low-server-allowed" => Some(PrivateNamespace::open_allow_low(&channel).unwrap()),
                _ => None,
            };
            let config = ChannelConfig {
                namespace,
                ..ChannelConfig::default()
            };
            let answer = match Server::bind(&channel, config) {
                Ok(server) => {
                    std::io::stderr().write_all(b"+").unwrap();
                    wait_for_kill();
                    drop(server);
                    return;
                }
                Err(error) => format!("{error:?}"),
            };
            std::io::stderr().write_all(answer.as_bytes()).unwrap();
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
    /// Всё, что процесс сказал до своего конца.
    fn answer(mut self) -> std::io::Result<String> {
        let mut answer = String::new();
        self.0.stderr.take().unwrap().read_to_string(&mut answer)?;
        Ok(answer)
    }
    /// Убить клиента, когда его сообщение уже в кольце.
    fn kill_after_its_frame(mut self) {
        let mut sent = [0];
        let mut output = self.0.stderr.take().unwrap();
        output.read_exact(&mut sent).unwrap();
        assert_eq!(&sent, b"+", "дочерний процесс не отправил кадр");
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        let _exited = self.0.kill();
        let _reaped = self.0.wait();
    }
}

/// Процесс Low входит, только если его пускают оба: и пространство, и политика
/// сервера. Сервер всё это время принимает: иначе впущенный по ошибке клиент
/// выглядел бы отвергнутым.
#[test]
fn a_low_process_enters_only_where_both_the_namespace_and_the_channel_let_it_in() {
    let _deadline = Deadline::start();
    for (space, channel) in [(false, false), (false, true), (true, false), (true, true)] {
        let boundary = name();
        let namespace = if space {
            PrivateNamespace::open_allow_low(&boundary)
        } else {
            PrivateNamespace::open(&boundary)
        };
        let config = ChannelConfig {
            security: if channel {
                Security::CurrentUserAllowLow
            } else {
                Security::CurrentUser
            },
            namespace: Some(namespace.unwrap()),
            ..ChannelConfig::default()
        };
        let mut server = Server::bind("channel", config).unwrap();
        let cancel = CancellationToken::new().unwrap();
        std::thread::scope(|scope| {
            let accepting = scope.spawn(|| server.accept(Wait::Infinite, Some(&cancel)).map(drop));
            let role = if space { "low-allowed" } else { "low-refused" };
            let answer = Peer::start(role, &boundary).answer();
            cancel.cancel().unwrap();
            let accepted = accepting.join().unwrap();
            let answer = answer.unwrap();
            let expected = if space && channel {
                "connected"
            } else {
                "refused: AccessDenied"
            };
            assert_eq!(answer, expected, "{space} {channel}");
            assert_eq!(accepted.is_ok(), space && channel, "{space} {channel}");
        });
    }
}

/// Имя пространства процесс Low не занимает, даже если пришёл первым: его сервер
/// не запускается ни с допуском Low, ни без него, а сервер Medium — запускается.
#[test]
fn a_low_process_never_takes_the_name_of_a_namespace() {
    let _deadline = Deadline::start();
    for (role, space) in [("low-server-plain", false), ("low-server-allowed", true)] {
        let boundary = name();
        let answer = Peer::start(role, &boundary).answer().unwrap();
        assert_eq!(answer, "AccessDenied", "{role}");
        let namespace = if space {
            PrivateNamespace::open_allow_low(&boundary)
        } else {
            PrivateNamespace::open(&boundary)
        };
        let config = ChannelConfig {
            namespace: Some(namespace.unwrap()),
            ..ChannelConfig::default()
        };
        drop(Server::bind("channel", config).unwrap());
    }
}

/// Клиент Medium серверу Low не верит ни при каком доверии: иначе любая
/// песочница того же пользователя выдала бы себя за сервер.
#[test]
fn a_server_of_low_integrity_is_never_trusted() {
    let _deadline = Deadline::start();
    let channel = name();
    let mut child = Peer::start("low-server", &channel);
    let mut output = child.0.stderr.take().unwrap();
    let mut started = vec![0];
    output.read_exact(&mut started).unwrap();
    if started != b"+" {
        output.read_to_end(&mut started).unwrap();
        let answer = String::from_utf8_lossy(&started);
        panic!("сервер Low не запустился: {answer}");
    }
    for trust in [ServerTrust::SameUser, ServerTrust::AnyUser] {
        let result = Client::connect(&channel, trust, LIMIT, None).map(drop);
        assert!(
            matches!(result, Err(Error::Untrusted)),
            "{trust:?}: {result:?}"
        );
        // И наблюдатель не выдаёт его ни за сервер, ни за отсутствие сервера.
        let options = WatchOptions {
            trust,
            ..WatchOptions::default()
        };
        let mut watch = ServerWatch::open(&channel, options).unwrap();
        let results = [
            watch.current().map(drop),
            watch.wait_present(Wait::Infinite, None).map(drop),
        ];
        for result in results {
            assert!(
                matches!(result, Err(Error::Untrusted)),
                "{trust:?}: {result:?}"
            );
        }
    }
}

/// Кто только отправляет, о смерти пира узнаёт от `check_peer`, и последнее
/// сообщение умершего при этом цело.
#[test]
fn a_sender_learns_of_a_killed_peer_by_asking() {
    let _deadline = Deadline::start();
    let channel = name();
    let child = Peer::start("server", &channel);
    let budget = ConnectBudget::For(Duration::from_secs(10));
    let options = ClientConnectOptions::default();
    let mut client = Client::connect_when_available(&channel, options, budget, None).unwrap();
    client.wait_readable(finite(), None).unwrap();
    client.check_peer().unwrap();
    drop(child);
    client.try_send(b"nobody").unwrap();
    assert!(client.is_connected());
    let result = client.check_peer();
    assert!(matches!(result, Err(Error::SendClosed)), "{result:?}");
    assert!(!client.is_connected());
    let mut bytes = [0; 4];
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"last");
    let result = client.check_peer();
    assert!(
        matches!(result, Err(Error::Disconnected(DisconnectReason::PeerDied))),
        "{result:?}"
    );
}

#[test]
fn a_killed_client_is_reported_after_its_last_frame_and_frees_its_place() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, options()).unwrap();
    let mut buffer = vec![0; 65535];
    let child = Peer::start("client", &lobby);
    let pid = child.0.id();
    match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Connected { registration, .. } => assert_eq!(registration.pid, pid),
        event => panic!("ожидался Connect: {event:?}"),
    }
    child.kill_after_its_frame();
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

/// Сервер отключает клиента, ещё не заметив его смерти: причина — смерть, а не
/// `Local`, иначе приложение сочло бы сбой клиента собственным решением.
#[test]
fn disconnecting_a_killed_client_tells_that_it_died() {
    let _deadline = Deadline::start();
    let mut buffer = vec![0; 65535];
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, options()).unwrap();
    let child = Peer::start("client", &lobby);
    let peer = match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Connected { peer, .. } => peer,
        event => panic!("ожидался Connect: {event:?}"),
    };
    child.kill_after_its_frame();
    server.disconnect(&peer).unwrap();
    match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Disconnected {
            peer: gone, reason, ..
        } => assert_eq!((gone, reason), (peer, DisconnectReason::PeerDied)),
        event => panic!("ожидался Disconnect: {event:?}"),
    }

    let base = name();
    let mut server = MultiServer::bind(&base, 1, MultiOptions::default()).unwrap();
    let child = Peer::start("multi-client", &base);
    let peer = match server.next_event(&mut buffer, finite()).unwrap() {
        MultiEvent::Connected(peer) => peer,
        event => panic!("ожидался Connect: {event:?}"),
    };
    child.kill_after_its_frame();
    server.disconnect(&peer).unwrap();
    match server.next_event(&mut buffer, finite()).unwrap() {
        MultiEvent::Disconnected {
            peer: gone, reason, ..
        } => assert_eq!((gone, reason), (peer, DisconnectReason::PeerDied)),
        event => panic!("ожидался Disconnect: {event:?}"),
    }
}

/// Незаконченный и испорченный вход — забота клиента: сервер молча закрывает дверь
/// и обслуживает следующего.
#[test]
fn an_unfinished_or_spoilt_registration_is_no_event_and_the_next_client_is_served() {
    const DROPPED: u32 = 2;
    const BAD_REGISTRATION: u32 = 6;
    let _deadline = Deadline::start();
    let lobby = name();
    let mut options = options();
    options.registration_timeout = Duration::from_millis(200);
    let mut server = DispatchServer::bind(&lobby, options).unwrap();
    let mut buffer = vec![0; 65535];
    for (claim, refusal) in [
        (Segment::CLAIMED, DROPPED),
        (Segment::HELLO, BAD_REGISTRATION),
    ] {
        let door = Segment::open(&lobby);
        door.claim(claim);
        let event = server.next_event(&mut buffer, Wait::Immediate).unwrap();
        assert!(matches!(event, DispatchEvent::Timeout), "{event:?}");
        if claim == Segment::CLAIMED {
            // Срок ещё идёт: отказ сразу означал бы, что проверялось не он.
            assert_eq!(door.phase(), Segment::CLAIMED);
            let past = Wait::For(Duration::from_secs(1));
            let event = server.next_event(&mut buffer, past).unwrap();
            assert!(matches!(event, DispatchEvent::Timeout), "{event:?}");
        }
        assert_eq!(door.refusal(), refusal);

        let connecting = {
            let lobby = lobby.clone();
            std::thread::spawn(move || connect_dispatch(&lobby))
        };
        let event = server.next_event(&mut buffer, finite()).unwrap();
        assert!(
            matches!(event, DispatchEvent::Connected { .. }),
            "{event:?}"
        );
        drop(connecting.join().unwrap().unwrap());
        let event = server.next_event(&mut buffer, finite()).unwrap();
        assert!(
            matches!(event, DispatchEvent::Disconnected { .. }),
            "{event:?}"
        );
    }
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

/// Под непрерывной отправкой worker не засыпает, а сама отправка смерти процесса
/// не замечает: спросить обязан он.
#[test]
fn a_killed_server_ends_a_worker_that_never_stops_sending() {
    let _deadline = Deadline::start();
    let channel = name();
    let child = Peer::start("server", &channel);
    let budget = ConnectBudget::For(Duration::from_secs(10));
    let options = ClientConnectOptions::default();
    let client = Client::connect_when_available(&channel, options, budget, None).unwrap();
    let (events_tx, events) = mpsc::channel();
    let mut sent = 0_u32;
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), move |sender, event| {
        match event {
            // Следующая команда стоит в очереди раньше, чем кончается эта.
            ClientEvent::Connected { .. } | ClientEvent::QueueAvailable => {
                sent += 1;
                if sent == 1000 {
                    events_tx.send(None).unwrap();
                }
                drop(sender.submit_overwriting(b"flow").unwrap());
            }
            ClientEvent::Disconnected { reason } => events_tx.send(Some(reason)).unwrap(),
            _ => {}
        }
    })
    .unwrap();
    assert_eq!(events.recv_timeout(LIMIT).unwrap(), None);
    drop(child);
    let ended = events.recv_timeout(Duration::from_secs(4)).unwrap();
    assert_eq!(ended, Some(DisconnectReason::PeerDied));
    worker.stop().unwrap();
}

/// Позиция записи, которой в кольце быть не может.
const IMPOSSIBLE: u32 = 0x7FFF_FFF1;

#[test]
fn a_corrupted_ring_ends_the_session_of_both_sides() {
    let _deadline = Deadline::start();
    let channel = name();
    let mut server = Server::bind(&channel, ChannelConfig::default()).unwrap();
    for ring in [Segment::C2S, Segment::S2C] {
        // Место прежнего клиента снова предлагает только accept.
        assert!(matches!(
            server.accept(Wait::Immediate, None),
            Err(Error::Timeout)
        ));
        let segment = Segment::open(&channel);
        let connecting = {
            let channel = channel.clone();
            std::thread::spawn(move || connect(&channel).unwrap())
        };
        let mut session = server.accept(finite(), None).unwrap();
        let mut client = connecting.join().unwrap();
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
    let segment = Segment::open(&lobby);
    let mut buffer = vec![0; 65535];
    let connecting = {
        let lobby = lobby.clone();
        std::thread::spawn(move || connect_dispatch(&lobby).unwrap())
    };
    let connected = match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Connected { peer, .. } => peer,
        event => panic!("ожидался Connect: {event:?}"),
    };
    let mut client = connecting.join().unwrap();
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

/// Сервер есть, но приложение не зовёт `next_event`: заявка остаётся без ответа.
#[test]
fn connect_dispatch_can_be_cancelled_while_it_waits_for_the_response() {
    let _deadline = Deadline::start();
    let lobby = name();
    let _server = DispatchServer::bind(&lobby, options()).unwrap();
    let door = Segment::open(&lobby);
    assert_eq!(door.phase(), Segment::OFFERED);
    let cancel = CancellationToken::new().unwrap();
    let options = DispatchClientOptions {
        handshake_timeout: Duration::from_secs(300),
        ..DispatchClientOptions::default()
    };
    let connect = || {
        let budget = ConnectBudget::Infinite;
        Client::connect_dispatch(&lobby, 1, "", options.clone(), budget, Some(&cancel)).map(drop)
    };
    std::thread::scope(|scope| {
        let connecting = scope.spawn(connect);
        let started = std::time::Instant::now();
        while door.phase() != Segment::HELLO {
            assert!(
                started.elapsed() < LIMIT,
                "заявка не подана: {}",
                door.phase()
            );
            std::thread::yield_now();
        }
        cancel.cancel().unwrap();
        let result = connecting.join().unwrap();
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    });
    // Уже поднятая отмена прерывает и ожидание места.
    let result = connect();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
}

#[test]
fn every_security_policy_reaches_the_objects_and_lets_the_owner_connect() {
    let _deadline = Deadline::start();
    let check = |security: &Security, name: &str| {
        let door = Segment::door_name(name);
        for (section, is_door) in [(format!("{name}.r3"), false), (door, true)] {
            let sddl = section_security(&section);
            // Low пишет только в дверь: корень ему доступен лишь для чтения.
            let low = is_door && matches!(security, Security::CurrentUserAllowLow);
            let everyone = matches!(security, Security::Everyone);
            for (part, expected) in [
                (";;;LW)", low),
                (";;;ME)", !low),
                (";;;WD)", everyone),
                (";;;SY)", true),
            ] {
                assert_eq!(
                    sddl.contains(part),
                    expected,
                    "{security:?}, {section}, {part}: {sddl}"
                );
            }
        }
    };
    for security in [
        Security::CurrentUser,
        Security::CurrentUserAllowLow,
        Security::Everyone,
    ] {
        let channel = name();
        let config = ChannelConfig {
            security: security.clone(),
            ..ChannelConfig::default()
        };
        let mut server = Server::bind(&channel, config).unwrap();
        check(&security, &channel);
        let connecting = std::thread::spawn(move || connect(&channel));
        let mut session = server.accept(finite(), None).unwrap();
        let mut client = connecting.join().unwrap().unwrap();
        client.try_send(b"ping").unwrap();
        session.wait_readable(finite(), None).unwrap();
        assert_eq!(session.receive_into(&mut [0; 4]).unwrap(), 4);

        let lobby = name();
        let mut options = options();
        options.channel.security = security.clone();
        let mut server = DispatchServer::bind(&lobby, options).unwrap();
        check(&security, &lobby);
        let connecting = std::thread::spawn(move || connect_dispatch(&lobby));
        let connected = server.next_event(&mut vec![0; 65535], finite()).map(drop);
        connected.unwrap();
        drop(connecting.join().unwrap().unwrap());
    }
}
