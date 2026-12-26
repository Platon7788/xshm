//! Настоящий сервер Dispatch: сессии, регистрация, место в кольце и допуск.
#[path = "common/bomb.rs"]
mod bomb;
mod common;
use bomb::{Bomb, without_panic};
use common::Deadline;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use xshm::{
    Client, ConnectBudget, DisconnectReason, DispatchClientOptions, DispatchConnectionInfo,
    DispatchEvent, DispatchOptions, DispatchPeer, DispatchServer, DispatchWake, Error,
    PrivateNamespace, RingConfig, Wait, WhenFull,
};

fn name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "xshm_dispatch_{}_{}",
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
/// Кольцо от сервера к клиенту, в которое помещается одно сообщение.
fn one_message(mut options: DispatchOptions) -> DispatchOptions {
    options.channel.layout.s2c = RingConfig {
        capacity: 4096,
        max_messages: 1,
        max_message_size: 1024,
    };
    options
}
fn connect_with(
    lobby: &str,
    revision: u16,
    name: &str,
    options: DispatchClientOptions,
) -> xshm::Result<(Client, DispatchConnectionInfo)> {
    let budget = ConnectBudget::For(LIMIT);
    Client::connect_dispatch(lobby, revision, name, options, budget, None)
}
fn connect(lobby: &str, revision: u16) -> xshm::Result<Client> {
    // Место ушедшего клиента сервер отдаёт в следующем next_event.
    let options = DispatchClientOptions {
        when_full: WhenFull::Wait,
        ..DispatchClientOptions::default()
    };
    connect_with(lobby, revision, "", options).map(|(client, _)| client)
}
/// Впустить одного клиента.
fn admit(server: &mut DispatchServer, lobby: &str) -> (DispatchPeer, Client) {
    std::thread::scope(|scope| {
        let connecting = scope.spawn(|| connect(lobby, 1));
        let peer = match server.next_event(&mut vec![0; 65535], finite()).unwrap() {
            DispatchEvent::Connected { peer, .. } => peer,
            event => panic!("ожидался Connect: {event:?}"),
        };
        (peer, connecting.join().unwrap().unwrap())
    })
}

#[test]
fn dispatch_owns_registration_and_namespace_drains_last_frame_and_rejects_old_peers() {
    let _deadline = Deadline::start();
    let boundary = name();
    let mut opts = options();
    opts.channel.namespace = Some(PrivateNamespace::open(&boundary).unwrap());
    let mut server = DispatchServer::bind("lobby", opts).unwrap();
    let mut buffer = vec![0; 65535];
    let mut old = None;
    for round in 0..2 {
        let boundary = boundary.clone();
        let worker = std::thread::spawn(move || {
            let options = DispatchClientOptions {
                namespace: Some(PrivateNamespace::open(&boundary).unwrap()),
                when_full: WhenFull::Wait,
                ..DispatchClientOptions::default()
            };
            connect_with("lobby", 7, &"я".repeat(40), options).unwrap()
        });
        let (peer, registration) = match server.next_event(&mut buffer, finite()).unwrap() {
            DispatchEvent::Connected { peer, registration } => (peer, registration),
            event => panic!("ожидался Connect: {event:?}"),
        };
        assert_eq!(registration.pid, std::process::id());
        assert_eq!(registration.revision, 7);
        assert_eq!(registration.name, "я".repeat(32));
        let (mut client, info) = worker.join().unwrap();
        assert_eq!(info.client_id, peer.client_id());
        if let Some(old) = &old {
            assert_ne!(old, &peer);
            for result in [
                server.try_send(old, b"old"),
                server.send_overwriting(old, b"old").map(drop),
                server.request_writable(old, 3),
                server.disconnect(old),
            ] {
                assert!(matches!(result, Err(Error::Disconnected(_))), "{result:?}");
            }
        }
        let mut foreign = DispatchServer::bind(&name(), options()).unwrap();
        assert!(matches!(
            foreign.try_send(&peer, b"foreign"),
            Err(Error::Disconnected(_))
        ));
        assert!(matches!(
            server.next_event(&mut [], Wait::Immediate),
            Err(Error::InvalidArgument)
        ));
        client.try_send(&[round; 9]).unwrap();
        match server.next_event(&mut buffer, finite()).unwrap() {
            DispatchEvent::Message {
                peer: sender,
                data,
                registration: metadata,
            } => {
                assert_eq!(metadata, registration);
                assert!(Arc::ptr_eq(&metadata, &registration));
                assert_eq!(sender, peer);
                assert_eq!(data, &[round; 9]);
                server.try_send(&sender, data).unwrap();
            }
            event => panic!("ожидалось Message: {event:?}"),
        }
        client.wait_readable(finite(), None).unwrap();
        let mut reply = [0; 9];
        assert_eq!(client.receive_into(&mut reply).unwrap(), reply.len());
        assert_eq!(reply, [round; 9]);
        client.try_send(b"last").unwrap();
        drop(client);
        assert!(matches!(
            server.next_event(&mut buffer, finite()).unwrap(),
            DispatchEvent::Message { data: b"last", .. }
        ));
        match server.next_event(&mut buffer, finite()).unwrap() {
            DispatchEvent::Disconnected {
                peer: departed,
                registration: metadata,
                ..
            } => {
                assert_eq!(departed, peer);
                assert_eq!(metadata, registration);
                assert!(Arc::ptr_eq(&metadata, &registration));
            }
            event => panic!("ожидалось Disconnected: {event:?}"),
        }
        // Регистрация не заимствовала reg C-события, пережила следующие next.
        assert_eq!(registration.name, "я".repeat(32));
        old = Some(peer);
    }
}

#[test]
fn dispatch_admission_rejects_then_accepts_without_breaking_lobby() {
    let _deadline = Deadline::start();
    let lobby = name();
    let rejected = Arc::new(AtomicBool::new(false));
    let rejected_flag = rejected.clone();
    let mut server = DispatchServer::bind_with_admission(&lobby, options(), move |reg| {
        let allowed = reg.revision == 7;
        if !allowed {
            rejected_flag.store(true, Ordering::Release);
        }
        allowed
    })
    .unwrap();
    let worker = std::thread::spawn(move || {
        assert!(matches!(connect(&lobby, 6), Err(Error::Rejected)));
        connect(&lobby, 7).unwrap()
    });
    let mut buffer = vec![0; 65535];
    let peer = match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Connected { peer, .. } => peer,
        event => panic!("отказ повредил лобби: {event:?}"),
    };
    assert!(rejected.load(Ordering::Acquire));
    let mut client = worker.join().unwrap();
    server.disconnect(&peer).unwrap();
    assert!(matches!(
        client.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Disconnected { reason, .. } => assert_eq!(reason, DisconnectReason::Local),
        event => panic!("ожидался Disconnect: {event:?}"),
    }
    assert!(matches!(
        server.try_send(&peer, b"closed"),
        Err(Error::Disconnected(_))
    ));
}

/// Паника не выходит в C, даже если паникует и Drop её нагрузки; отказ получает один
/// клиент. Подключённые работают дальше, и обработчик спрашивают снова.
#[test]
#[cfg(panic = "unwind")]
fn a_panicking_admission_refuses_one_client_and_the_server_goes_on() {
    const PANIC: u16 = 2;
    const BOMB: u16 = 3;
    let _deadline = Deadline::start();
    let lobby = name();
    let asked = Arc::new(AtomicU32::new(0));
    let count = asked.clone();
    let options = DispatchOptions {
        max_clients: 2,
        ..DispatchOptions::default()
    };
    let mut server = DispatchServer::bind_with_admission(&lobby, options, move |client| {
        count.fetch_add(1, Ordering::Relaxed);
        match client.revision {
            PANIC => panic!("проверка границы C callback"),
            BOMB => std::panic::panic_any(Bomb(2)),
            _ => true,
        }
    })
    .unwrap();
    let mut buffer = vec![0; 65535];
    let (first, mut first_client) = admit(&mut server, &lobby);
    for revision in [PANIC, BOMB] {
        let connecting = {
            let lobby = lobby.clone();
            std::thread::spawn(move || connect(&lobby, revision).map(drop))
        };
        let event = without_panic(|| server.next_event(&mut buffer, Wait::Infinite));
        match event.unwrap() {
            DispatchEvent::Fault {
                client_id: None,
                error: Error::Rejected,
                registration: Some(client),
            } => assert_eq!(
                (client.revision, client.pid),
                (revision, std::process::id())
            ),
            event => panic!("ожидался Fault: {event:?}"),
        }
        let refused = connecting.join().unwrap();
        assert!(matches!(refused, Err(Error::Rejected)), "{refused:?}");
    }
    let (second, mut second_client) = admit(&mut server, &lobby);
    assert_eq!(asked.load(Ordering::Relaxed), 4);
    for (peer, client) in [(first, &mut first_client), (second, &mut second_client)] {
        client.try_send(b"ping").unwrap();
        match server.next_event(&mut buffer, finite()).unwrap() {
            DispatchEvent::Message {
                peer: sender, data, ..
            } => {
                assert_eq!(sender, peer);
                server.try_send(&sender, data).unwrap();
            }
            event => panic!("ожидалось Message: {event:?}"),
        }
        assert_eq!(client.receive_into(&mut [0; 4]).unwrap(), 4);
    }
}

/// Обработчик допуска работает внутри `next_event`: блокировка, которую держал бы
/// `next_event`, остановила бы его навсегда.
#[test]
fn the_admission_may_wake_its_own_server() {
    let _deadline = Deadline::start();
    let lobby = name();
    let handle = Arc::new(OnceLock::<DispatchWake>::new());
    let inner = handle.clone();
    let mut server = DispatchServer::bind_with_admission(&lobby, options(), move |_| {
        inner.get().unwrap().wake().unwrap();
        true
    })
    .unwrap();
    handle.set(server.wake_handle()).unwrap();
    let connecting = std::thread::spawn(move || connect(&lobby, 1));
    let mut buffer = vec![0; 65535];
    let (mut woken, mut connected) = (false, false);
    for _ in 0..2 {
        match server.next_event(&mut buffer, Wait::Infinite).unwrap() {
            DispatchEvent::Wake => woken = true,
            DispatchEvent::Connected { .. } => connected = true,
            event => panic!("{event:?}"),
        }
    }
    assert!(woken && connected);
    drop(connecting.join().unwrap().unwrap());
}

/// Место появилось — одно событие с той длиной, о которой просили последней.
#[test]
fn writable_comes_once_for_a_request_and_names_its_length() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, one_message(options())).unwrap();
    let (peer, mut client) = admit(&mut server, &lobby);
    let mut buffer = vec![0; 65535];
    let mut bytes = [0; 9];
    server.try_send(&peer, b"full").unwrap();
    assert!(matches!(server.try_send(&peer, b"more"), Err(Error::Full)));
    server.request_writable(&peer, 5).unwrap();
    server.request_writable(&peer, 7).unwrap();
    let mut quiet = |server: &mut DispatchServer| {
        let short = Wait::For(Duration::from_millis(50));
        let event = server.next_event(&mut buffer, short).unwrap();
        assert!(matches!(event, DispatchEvent::Timeout), "{event:?}");
    };
    quiet(&mut server);
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 4);
    match server.next_event(&mut vec![0; 65535], finite()).unwrap() {
        DispatchEvent::Writable {
            peer: about,
            payload_len,
        } => assert_eq!((about, payload_len), (peer.clone(), 7)),
        event => panic!("ожидалось Writable: {event:?}"),
    }
    server.try_send(&peer, &[1; 7]).unwrap();
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 7);
    quiet(&mut server);
    // Длина, которая не поместится никогда, — ошибка, а не вечное ожидание.
    assert!(matches!(
        server.request_writable(&peer, 0),
        Err(Error::MessageTooSmall)
    ));
    assert!(matches!(
        server.request_writable(&peer, 1025),
        Err(Error::MessageTooLarge)
    ));
}

#[test]
fn an_overwriting_send_tells_how_much_was_lost() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, one_message(options())).unwrap();
    let (peer, mut client) = admit(&mut server, &lobby);
    assert_eq!(server.send_overwriting(&peer, b"old!").unwrap(), 0);
    assert_eq!(server.send_overwriting(&peer, b"new").unwrap(), 1);
    let mut bytes = [0; 4];
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 3);
    assert_eq!(&bytes[..3], b"new");
}

/// Уход клиента с непрочитанным и конец сессии — разные ответы.
#[test]
fn a_gone_client_closes_sending_until_its_last_frame_is_read() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, options()).unwrap();
    let (peer, mut client) = admit(&mut server, &lobby);
    let mut buffer = vec![0; 65535];
    client.try_send(b"last").unwrap();
    drop(client);
    let send = |server: &mut DispatchServer| {
        [
            server.try_send(&peer, b"late"),
            server.send_overwriting(&peer, b"late").map(drop),
            server.request_writable(&peer, 4),
        ]
    };
    for result in send(&mut server) {
        assert!(matches!(result, Err(Error::SendClosed)), "{result:?}");
    }
    let event = server.next_event(&mut buffer, finite()).unwrap();
    assert!(
        matches!(event, DispatchEvent::Message { data: b"last", .. }),
        "{event:?}"
    );
    for result in send(&mut server) {
        assert!(matches!(result, Err(Error::Disconnected(_))), "{result:?}");
    }
    match server.next_event(&mut buffer, finite()).unwrap() {
        DispatchEvent::Disconnected { reason, error, .. } => {
            assert_eq!(reason, DisconnectReason::Graceful);
            assert!(error.is_none(), "{error:?}");
        }
        event => panic!("ожидался Disconnect: {event:?}"),
    }
}

/// Кто ушёл сам, не считается отключённым сервером.
#[test]
fn disconnecting_a_client_that_has_left_keeps_the_true_reason() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, options()).unwrap();
    let (peer, client) = admit(&mut server, &lobby);
    drop(client);
    server.disconnect(&peer).unwrap();
    match server.next_event(&mut vec![0; 65535], finite()).unwrap() {
        DispatchEvent::Disconnected { reason, .. } => {
            assert_eq!(reason, DisconnectReason::Graceful);
        }
        event => panic!("ожидался Disconnect: {event:?}"),
    }
}

/// События пишут в журнал, и сообщениям там не место.
#[test]
fn debug_of_a_message_shows_its_length_only() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, options()).unwrap();
    let (_peer, mut client) = admit(&mut server, &lobby);
    client.try_send(b"secret").unwrap();
    let mut buffer = vec![0; 65535];
    let event = server.next_event(&mut buffer, finite()).unwrap();
    assert!(
        matches!(
            event,
            DispatchEvent::Message {
                data: b"secret",
                ..
            }
        ),
        "{event:?}"
    );
    let text = format!("{event:?}");
    assert!(text.contains("6 байт"), "{text}");
    assert!(
        !text.contains("115, 101") && !text.contains("secret"),
        "{text}"
    );
}

#[test]
fn dispatch_wake_is_safe_after_owner_drop_and_failed_creation_keeps_first_lobby() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut server = DispatchServer::bind(&lobby, options()).unwrap();
    assert!(matches!(
        DispatchServer::bind(&lobby, options()),
        Err(Error::NameCollision)
    ));
    let wake = server.wake_handle();
    let sender = wake.clone();
    let worker = std::thread::spawn(move || sender.wake().unwrap());
    let mut buffer = vec![0; 65535];
    assert!(matches!(
        server.next_event(&mut buffer, finite()).unwrap(),
        DispatchEvent::Wake
    ));
    worker.join().unwrap();
    let sender = wake.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        sender.wake().unwrap();
        ready_tx.send(()).unwrap();
        loop {
            match sender.wake() {
                Ok(()) => std::thread::yield_now(),
                Err(Error::Disconnected(_)) => break,
                result => panic!("неожиданный wake: {result:?}"),
            }
        }
    });
    ready_rx.recv().unwrap();
    drop(server);
    worker.join().unwrap();
    assert!(matches!(wake.wake(), Err(Error::Disconnected(_))));
    drop(DispatchServer::bind(&lobby, options()).unwrap());
}

/// Значение вне предела — ошибка, а не ближайшее допустимое.
#[test]
fn dispatch_rejects_limits_out_of_range() {
    let _deadline = Deadline::start();
    let bind = |max_clients, registration_timeout| {
        let options = DispatchOptions {
            max_clients,
            registration_timeout,
            ..DispatchOptions::default()
        };
        DispatchServer::bind(&name(), options).map(drop)
    };
    const LONGEST: Duration = Duration::from_millis(600_000);
    for (clients, limit) in [
        (0, LIMIT),
        (257, LIMIT),
        (1, Duration::ZERO),
        (1, Duration::from_micros(1)),
        (1, LONGEST + Duration::from_millis(1)),
        (1, Duration::MAX),
    ] {
        let result = bind(clients, limit);
        assert!(
            matches!(result, Err(Error::InvalidArgument)),
            "{clients}, {limit:?}: {result:?}"
        );
    }
    bind(1, Duration::from_millis(1)).unwrap();
    bind(256, LONGEST).unwrap();
    let result = connect_with("lobby", 7, "a\0b", DispatchClientOptions::default());
    assert!(matches!(result, Err(Error::NameContainsNul(_))));
}

#[test]
fn peers_work_as_keys_of_a_map() {
    let _deadline = Deadline::start();
    use std::collections::HashSet;
    let lobby = name();
    let mut opts = options();
    opts.max_clients = 2;
    let mut server = DispatchServer::bind(&lobby, opts).unwrap();
    let mut peers = HashSet::new();
    let mut clients = Vec::new();
    for _ in 0..2 {
        let (peer, client) = admit(&mut server, &lobby);
        clients.push(client);
        assert!(peers.insert(peer.clone()));
        assert!(!peers.insert(peer.clone()), "равные ключи — один хэш");
        assert!(peers.contains(&peer));
    }
    assert_eq!(peers.len(), 2);
}

#[test]
fn a_peer_does_not_address_the_same_slot_of_another_server() {
    let _deadline = Deadline::start();
    let serve = || {
        let lobby = name();
        let mut server = DispatchServer::bind(&lobby, options()).unwrap();
        let (peer, client) = admit(&mut server, &lobby);
        (server, peer, client)
    };
    let (mut server, own, mut client) = serve();
    let (_other_server, foreign, _other_client) = serve();
    assert_eq!(own.client_id(), foreign.client_id());
    assert_ne!(own, foreign);
    for result in [
        server.try_send(&foreign, b"foreign"),
        server.send_overwriting(&foreign, b"foreign").map(drop),
        server.request_writable(&foreign, 7),
        server.disconnect(&foreign),
    ] {
        assert!(matches!(result, Err(Error::Disconnected(_))), "{result:?}");
    }
    server.try_send(&own, b"own").unwrap();
    let mut bytes = [0; 7];
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 3);
}
