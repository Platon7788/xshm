//! Поведенческие проверки безопасной границы над реальным C-ядром.
mod common;
use common::Deadline;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use xshm::{
    Beacon, CancellationToken, ChannelConfig, Client, ClientConnectOptions, ConnectBudget,
    DisconnectReason, DispatchClientOptions, DispatchEvent, DispatchOptions, DispatchServer, Error,
    MultiEvent, MultiOptions, MultiPeer, MultiServer, MultiWake, PrivateNamespace, RingConfig,
    Security, Server, ServerTrust, Wait, WhenFull,
};

fn name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "xshm_c_core_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
const LIMIT: Duration = Duration::from_secs(5);
const fn finite() -> Wait {
    Wait::For(LIMIT)
}
/// Одна попытка: сервер уже есть, и место свободно.
fn connect(name: &str) -> xshm::Result<Client> {
    Client::connect(name, ServerTrust::SameUser, LIMIT, None)
}
fn connect_single(name: &str, budget: ConnectBudget) -> xshm::Result<Client> {
    Client::connect_when_available(name, ClientConnectOptions::default(), budget, None)
}
fn connect_multi(name: &str, budget: ConnectBudget) -> xshm::Result<Client> {
    let options = ClientConnectOptions::default();
    Client::connect_multi(name, options, budget, None).map(|(client, _)| client)
}
fn connect_dispatch(
    name: &str,
    when_full: WhenFull,
    budget: ConnectBudget,
) -> xshm::Result<Client> {
    let options = DispatchClientOptions {
        when_full,
        ..DispatchClientOptions::default()
    };
    Client::connect_dispatch(name, 1, "", options, budget, None).map(|(client, _)| client)
}

#[test]
fn exact_buffers_session_drop_and_listener_reuse() {
    let _deadline = Deadline::start();
    fn requires_send<T: Send>() {}
    requires_send::<Client>();
    requires_send::<Server>();
    let name = name();
    let mut server = Server::bind(&name, ChannelConfig::default()).unwrap();
    let worker = std::thread::spawn(move || {
        for _ in 0..2 {
            let mut session = server.accept(finite(), None).unwrap();
            for size in [1, 7, 8, 9, 65535] {
                session.wait_readable(finite(), None).unwrap();
                let mut empty = [];
                assert!(
                    matches!(session.receive_into(&mut empty), Err(Error::BufferTooSmall { required }) if required == size)
                );
                let mut data = vec![0; size];
                assert_eq!(session.receive_into(&mut data).unwrap(), size);
                session.try_send(&data).unwrap();
            }
            // Session отпускает слушатель для следующего клиента.
        }
    });
    for round in 0..2 {
        // Место прежнего клиента сервер освобождает в accept.
        let mut client = connect_single(&name, ConnectBudget::For(LIMIT)).unwrap();
        assert!(matches!(client.try_send(&[]), Err(Error::MessageTooSmall)));
        for size in [1, 7, 8, 9, 65535] {
            let data = vec![round; size];
            client.try_send(&data).unwrap();
            client.wait_readable(finite(), None).unwrap();
            let mut reply = vec![0; size];
            assert_eq!(client.receive_into(&mut reply).unwrap(), size);
            assert_eq!(reply, data);
        }
    }
    worker.join().unwrap();
}

#[test]
fn cancellation_clone_keeps_handle_alive_and_interrupts_infinite_accept() {
    let _deadline = Deadline::start();
    let mut server = Server::bind(&name(), ChannelConfig::default()).unwrap();
    let token = CancellationToken::new().unwrap();
    let other = token.clone();
    drop(token);
    let cancel = other.clone();
    let worker = std::thread::spawn(move || {
        assert!(matches!(
            server.accept(Wait::Infinite, Some(&other)),
            Err(Error::Cancelled)
        ));
    });
    cancel.cancel().unwrap();
    cancel.cancel().unwrap();
    worker.join().unwrap();
}

#[test]
fn last_frame_is_drained_after_client_drop() {
    let _deadline = Deadline::start();
    let name = name();
    let mut server = Server::bind(&name, ChannelConfig::default()).unwrap();
    let worker = std::thread::spawn(move || {
        let mut client = connect(&name).unwrap();
        client.try_send(b"last frame").unwrap();
    });
    let mut session = server.accept(finite(), None).unwrap();
    worker.join().unwrap();
    session.wait_readable(finite(), None).unwrap();
    let mut bytes = [0; 10];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), bytes.len());
    assert_eq!(&bytes, b"last frame");
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
}

/// Уход пира с непрочитанным сообщением и конец сессии — разные ответы, и
/// отвечают так все вызовы, сколько бы раз ни спросили.
#[test]
fn a_gone_peer_closes_sending_and_the_end_comes_after_the_last_frame() {
    let _deadline = Deadline::start();
    let name = name();
    let mut server = Server::bind(&name, ChannelConfig::default()).unwrap();
    let connecting = std::thread::spawn(move || connect(&name).unwrap());
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap();
    client.check_peer().unwrap();
    session.try_send(b"BYE!").unwrap();
    drop(session);
    assert!(!client.is_connected());
    for _ in 0..2 {
        for result in [
            client.try_send(b"late"),
            client.send_overwriting(b"late").map(drop),
            client.wait_for_space(4, finite(), None),
            client.check_peer(),
        ] {
            assert!(matches!(result, Err(Error::SendClosed)), "{result:?}");
        }
        client.wait_readable(finite(), None).unwrap();
        let ready = client.wait_activity(Some(4), finite(), None).unwrap();
        assert!(ready.readable() && !ready.writable());
    }
    let mut bytes = [0; 4];
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"BYE!");
    for result in [
        client.receive_into(&mut bytes).map(drop),
        client.try_send(b"late"),
        client.send_overwriting(b"late").map(drop),
        client.wait_for_space(4, finite(), None),
        client.check_peer(),
        client.wait_readable(finite(), None),
        client.wait_activity(Some(4), finite(), None).map(drop),
    ] {
        assert!(
            matches!(result, Err(Error::Disconnected(DisconnectReason::Graceful))),
            "{result:?}"
        );
    }
}

#[test]
fn invalid_rust_inputs_are_rejected_without_panics() {
    let _deadline = Deadline::start();
    assert!(matches!(
        connect("has\0nul"),
        Err(Error::NameContainsNul(_))
    ));
    let mut config = ChannelConfig::default();
    config.layout.s2c.capacity = 3;
    assert!(matches!(
        Server::bind(&name(), config),
        Err(Error::InvalidConfig)
    ));
}

/// Срок рукопожатия вне предела — ошибка, а не ближайшее допустимое значение.
/// Сервера здесь нет, поэтому принятый срок дал бы `NotFound`.
#[test]
fn every_kind_of_connection_rejects_a_handshake_limit_out_of_range() {
    let _deadline = Deadline::start();
    let connect_all = |limit: Duration| {
        let name = name();
        let attempt = ConnectBudget::Attempt;
        let namespace = PrivateNamespace::open(&name).unwrap();
        let single = ClientConnectOptions {
            handshake_timeout: limit,
            ..ClientConnectOptions::default()
        };
        let dispatch = DispatchClientOptions {
            handshake_timeout: limit,
            ..DispatchClientOptions::default()
        };
        let trust = ServerTrust::SameUser;
        [
            Client::connect(&name, trust, limit, None),
            Client::connect_in(&name, &namespace, trust, limit, None),
            Client::connect_when_available(&name, single.clone(), attempt, None),
            Client::connect_multi(&name, single, attempt, None).map(|(client, _)| client),
            Client::connect_dispatch(&name, 1, "", dispatch, attempt, None)
                .map(|(client, _)| client),
        ]
    };
    const LONGEST: Duration = Duration::from_millis(600_000);
    for limit in [
        Duration::ZERO,
        Duration::from_micros(1),
        LONGEST + Duration::from_millis(1),
        Duration::MAX,
    ] {
        for (kind, result) in connect_all(limit).into_iter().enumerate() {
            assert!(
                matches!(result, Err(Error::InvalidArgument)),
                "{kind}, {limit:?}: {result:?}"
            );
        }
    }
    for limit in [Duration::from_millis(1), LONGEST] {
        for (kind, result) in connect_all(limit).into_iter().enumerate() {
            assert!(
                matches!(result, Err(Error::NotFound)),
                "{kind}, {limit:?}: {result:?}"
            );
        }
    }
}

/// У Single одно место, и «мест нет» — это `Busy`; у остальных — `NoFreeSlot`.
/// Одна попытка отвечает сразу, вызов со сроком места ждёт.
#[test]
fn a_full_single_or_multi_is_told_at_once_or_waited_for() {
    let _deadline = Deadline::start();
    const SHORT: ConnectBudget = ConnectBudget::For(Duration::from_millis(100));
    let name = name();
    let mut server = Server::bind(&name, ChannelConfig::default()).unwrap();
    std::thread::scope(|scope| {
        let connecting = scope.spawn(|| connect(&name).unwrap());
        let session = server.accept(finite(), None).unwrap();
        let first = connecting.join().unwrap();
        for result in [
            connect(&name),
            connect_single(&name, ConnectBudget::Attempt),
        ] {
            assert!(matches!(result, Err(Error::Busy)), "{result:?}");
        }
        let result = connect_single(&name, SHORT);
        assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
        let waiting = scope.spawn(|| connect_single(&name, ConnectBudget::Infinite));
        drop((first, session));
        let session = server.accept(finite(), None).unwrap();
        waiting.join().unwrap().unwrap();
        drop(session);
    });

    let base = format!("{name}_multi");
    let mut server = MultiServer::bind(&base, 1, MultiOptions::default()).unwrap();
    let mut buffer = vec![0; 65535];
    std::thread::scope(|scope| {
        let connecting = scope.spawn(|| connect_multi(&base, ConnectBudget::Attempt).unwrap());
        let event = server.next_event(&mut buffer, finite()).unwrap();
        assert!(matches!(event, MultiEvent::Connected(_)), "{event:?}");
        let first = connecting.join().unwrap();
        let result = connect_multi(&base, ConnectBudget::Attempt);
        assert!(matches!(result, Err(Error::NoFreeSlot)), "{result:?}");
        let result = connect_multi(&base, SHORT);
        assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
        let waiting = scope.spawn(|| connect_multi(&base, ConnectBudget::Infinite));
        drop(first);
        let event = server.next_event(&mut buffer, finite()).unwrap();
        assert!(
            matches!(event, MultiEvent::Disconnected { .. }),
            "{event:?}"
        );
        let event = server.next_event(&mut buffer, finite()).unwrap();
        assert!(matches!(event, MultiEvent::Connected(_)), "{event:?}");
        waiting.join().unwrap().unwrap();
    });
}

/// У Dispatch ждать ли места, решает ещё и `when_full`: со сроком `Fail`
/// отвечает так же быстро, как одна попытка.
#[test]
fn a_full_dispatch_is_waited_for_only_when_asked() {
    let _deadline = Deadline::start();
    let lobby = name();
    let options = DispatchOptions {
        max_clients: 1,
        ..DispatchOptions::default()
    };
    let mut server = DispatchServer::bind(&lobby, options).unwrap();
    let mut buffer = vec![0; 65535];
    std::thread::scope(|scope| {
        let connecting = scope
            .spawn(|| connect_dispatch(&lobby, WhenFull::Fail, ConnectBudget::Attempt).unwrap());
        let event = server.next_event(&mut buffer, finite()).unwrap();
        assert!(
            matches!(event, DispatchEvent::Connected { .. }),
            "{event:?}"
        );
        let first = connecting.join().unwrap();
        for (when_full, budget) in [
            (WhenFull::Fail, ConnectBudget::Attempt),
            (WhenFull::Fail, ConnectBudget::For(LIMIT)),
            (WhenFull::Fail, ConnectBudget::Infinite),
            (WhenFull::Wait, ConnectBudget::Attempt),
        ] {
            let result = connect_dispatch(&lobby, when_full, budget);
            assert!(
                matches!(result, Err(Error::NoFreeSlot)),
                "{when_full:?}, {budget:?}: {result:?}"
            );
        }
        let short = ConnectBudget::For(Duration::from_millis(100));
        let result = connect_dispatch(&lobby, WhenFull::Wait, short);
        assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
        let waiting =
            scope.spawn(|| connect_dispatch(&lobby, WhenFull::Wait, ConnectBudget::Infinite));
        drop(first);
        let event = server.next_event(&mut buffer, finite()).unwrap();
        assert!(
            matches!(event, DispatchEvent::Disconnected { .. }),
            "{event:?}"
        );
        let event = server.next_event(&mut buffer, finite()).unwrap();
        assert!(
            matches!(event, DispatchEvent::Connected { .. }),
            "{event:?}"
        );
        waiting.join().unwrap().unwrap();
    });
}

#[test]
fn failed_creation_does_not_destroy_existing_server() {
    let _deadline = Deadline::start();
    let name = name();
    let mut server = Server::bind(&name, ChannelConfig::default()).unwrap();
    assert!(matches!(
        Server::bind(&name, ChannelConfig::default()),
        Err(Error::NameCollision)
    ));
    let worker = std::thread::spawn(move || connect(&name).unwrap());
    let session = server.accept(finite(), None).unwrap();
    let client = worker.join().unwrap();
    drop(session);
    drop(client);
}

/// Пространство держат сервер и клиент, а описание — никто: его можно освободить
/// сразу после вызова, и живое описание ничего не занимает.
#[test]
fn private_namespace_is_a_description_needed_only_during_the_call() {
    let _deadline = Deadline::start();
    let boundary = name();
    let serve = |namespace: PrivateNamespace| {
        let config = ChannelConfig {
            namespace: Some(namespace),
            ..ChannelConfig::default()
        };
        Server::bind("channel", config)
    };
    let mut server = serve(PrivateNamespace::open(&boundary).unwrap()).unwrap();
    // Снаружи пространства этого сервера нет.
    assert!(matches!(connect("channel"), Err(Error::NotFound)));
    let connecting = std::thread::spawn({
        let boundary = boundary.clone();
        move || {
            let namespace = PrivateNamespace::open(&boundary).unwrap();
            let trust = ServerTrust::SameUser;
            Client::connect_in("channel", &namespace, trust, LIMIT, None).unwrap()
        }
    });
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap();
    client.try_send(b"ns").unwrap();
    session.wait_readable(finite(), None).unwrap();
    let mut bytes = [0; 2];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 2);
    assert_eq!(&bytes, b"ns");
    // Уйти должны все, кто открыл пространство, а описания остаются.
    let kept = PrivateNamespace::open(&boundary).unwrap();
    drop((session, client));
    drop(server);
    drop(serve(PrivateNamespace::open_allow_low(&boundary).unwrap()).unwrap());
    drop(kept);
}

/// Одна граница, описанная по-разному, — ошибка, а не чужое пространство.
#[test]
fn one_boundary_with_another_admission_is_a_mismatch() {
    let _deadline = Deadline::start();
    let boundary = name();
    let strict = PrivateNamespace::open(&boundary).unwrap();
    let low = PrivateNamespace::open_allow_low(&boundary).unwrap();
    for (first, second) in [(&strict, &low), (&low, &strict)] {
        let config = |name: &PrivateNamespace| ChannelConfig {
            namespace: Some(name.clone()),
            ..ChannelConfig::default()
        };
        let server = Server::bind("channel", config(first)).unwrap();
        let trust = ServerTrust::SameUser;
        let result = Client::connect_in("channel", second, trust, LIMIT, None).map(drop);
        assert!(matches!(result, Err(Error::SecurityMismatch)), "{result:?}");
        let result = Server::bind("other", config(second)).map(drop);
        assert!(matches!(result, Err(Error::SecurityMismatch)), "{result:?}");
        drop(server);
    }
    for refused in ["", "a\\b"] {
        let result = PrivateNamespace::open(refused).map(drop);
        assert!(matches!(result, Err(Error::InvalidConfig)), "{result:?}");
    }
}

#[test]
fn beacon_clone_keeps_the_event_open() {
    let _deadline = Deadline::start();
    let namespace = PrivateNamespace::open(&name()).unwrap();
    let beacon = Beacon::open_with("presence", Security::CurrentUser, Some(namespace)).unwrap();
    let publisher = beacon.clone();
    let worker = std::thread::spawn(move || {
        publisher.raise().unwrap();
    });
    worker.join().unwrap();
    beacon.wait(finite(), None).unwrap();
    assert!(beacon.is_raised().unwrap());
    beacon.lower().unwrap();
    assert!(!beacon.is_raised().unwrap());
}

#[test]
fn beacon_cancellation_is_one_shot_and_independent_of_beacon_reset() {
    let _deadline = Deadline::start();
    let beacon = Beacon::unnamed().unwrap();
    let token = CancellationToken::new().unwrap();
    token.cancel().unwrap();
    assert!(matches!(
        beacon.wait(Wait::Infinite, Some(&token)),
        Err(Error::Cancelled)
    ));
    beacon.raise().unwrap();
    beacon.wait(Wait::Immediate, Some(&token)).unwrap(); // поднятый маяк выигрывает
    beacon.lower().unwrap();
    assert!(matches!(
        beacon.wait(Wait::Immediate, Some(&token)),
        Err(Error::Cancelled)
    ));
}

#[test]
fn multi_copies_messages_reuses_slot_and_rejects_stale_or_foreign_peer() {
    let _deadline = Deadline::start();
    let base = name();
    let mut server = MultiServer::bind(&base, 1, MultiOptions::default()).unwrap();
    let mut buffer = vec![0; 65535];
    let mut stale = None;
    for round in 0..2 {
        let client_name = base.clone();
        let worker = std::thread::spawn(move || {
            Client::connect_multi(
                &client_name,
                ClientConnectOptions::default(),
                ConnectBudget::For(Duration::from_secs(5)),
                None,
            )
            .unwrap()
        });
        let peer = match server.next_event(&mut buffer, finite()).unwrap() {
            MultiEvent::Connected(peer) => peer,
            event => panic!("ожидался Connect, получен {event:?}"),
        };
        let (mut client, slot) = worker.join().unwrap();
        assert_eq!(slot, 0);
        assert_eq!(peer.slot(), 0);
        if let Some(old) = &stale {
            assert_ne!(old, &peer);
            for result in [
                server.try_send(old, b"stale"),
                server.send_overwriting(old, b"stale").map(drop),
                server.request_writable(old, 5),
                server.disconnect(old),
            ] {
                assert!(matches!(result, Err(Error::Disconnected(_))), "{result:?}");
            }
        }
        let mut foreign = MultiServer::bind(&name(), 1, MultiOptions::default()).unwrap();
        assert!(matches!(
            foreign.try_send(&peer, b"foreign"),
            Err(Error::Disconnected(_))
        ));
        assert!(matches!(
            server.next_event(&mut [], Wait::Immediate),
            Err(Error::InvalidArgument)
        ));
        client.try_send(&[round; 17]).unwrap();
        match server.next_event(&mut buffer, finite()).unwrap() {
            MultiEvent::Message { peer: sender, data } => {
                assert_eq!(sender, peer);
                assert_eq!(data, &[round; 17]);
                // Буфер заимствован отдельно от сервера: отвечаем без копии.
                server.try_send(&sender, data).unwrap();
            }
            event => panic!("ожидалось Message, получено {event:?}"),
        }
        client.wait_readable(finite(), None).unwrap();
        let mut reply = [0; 17];
        assert_eq!(client.receive_into(&mut reply).unwrap(), 17);
        assert_eq!(reply, [round; 17]);
        client.try_send(b"last").unwrap();
        drop(client);
        match server.next_event(&mut buffer, finite()).unwrap() {
            MultiEvent::Message { peer: sender, data } => {
                assert_eq!(sender, peer);
                assert_eq!(data, b"last");
            }
            event => panic!("последний кадр потерян: {event:?}"),
        }
        match server.next_event(&mut buffer, finite()).unwrap() {
            MultiEvent::Disconnected { peer: departed, .. } => assert_eq!(departed, peer),
            event => panic!("ожидалось Disconnected, получено {event:?}"),
        }
        stale = Some(peer);
    }
}

#[test]
fn multi_wake_is_safe_during_and_after_owner_drop() {
    let _deadline = Deadline::start();
    let mut server = MultiServer::bind(&name(), 1, MultiOptions::default()).unwrap();
    let wake = server.wake_handle();
    let sender = wake.clone();
    let worker = std::thread::spawn(move || sender.wake().unwrap());
    let mut buffer = vec![0; 65535];
    assert!(matches!(
        server.next_event(&mut buffer, finite()).unwrap(),
        MultiEvent::Wake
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
                result => panic!("неожиданный результат wake: {result:?}"),
            }
        }
    });
    ready_rx.recv().unwrap();
    drop(server);
    worker.join().unwrap();
    assert!(matches!(wake.wake(), Err(Error::Disconnected(_))));
}

#[test]
fn multi_wake_races_with_the_end_of_the_server() {
    let _deadline = Deadline::start();
    // Каждый круг — своя гонка: канал без буфера отпускает оба потока разом.
    let (handle, handles) = std::sync::mpsc::sync_channel::<MultiWake>(0);
    let worker = std::thread::spawn(move || {
        for wake in handles {
            let end = loop {
                if let Err(error) = wake.wake() {
                    break error;
                }
            };
            assert!(matches!(end, Error::Disconnected(_)), "{end:?}");
        }
    });
    for _ in 0..10_000 {
        let server = MultiServer::bind(&name(), 1, one_message()).unwrap();
        handle.send(server.wake_handle()).unwrap();
        drop(server);
    }
    drop(handle);
    worker.join().unwrap();
}

/// Кольцо от сервера к клиенту, в которое помещается одно сообщение.
fn one_message() -> MultiOptions {
    let mut options = MultiOptions::default();
    let ring = RingConfig {
        capacity: 4096,
        max_messages: 1,
        max_message_size: 1024,
    };
    options.channel.layout.s2c = ring;
    options.channel.layout.c2s = ring;
    options
}
/// Впустить одного клиента.
fn admit_multi(server: &mut MultiServer, base: &str) -> (MultiPeer, Client) {
    std::thread::scope(|scope| {
        let connecting = scope.spawn(|| connect_multi(base, ConnectBudget::For(LIMIT)));
        let peer = match server.next_event(&mut vec![0; 65535], finite()).unwrap() {
            MultiEvent::Connected(peer) => peer,
            event => panic!("ожидался Connect: {event:?}"),
        };
        (peer, connecting.join().unwrap().unwrap())
    })
}

/// Место появилось — одно событие тому, о ком просили, с той длиной, о которой
/// просили последней. Слот и длина разные, чтобы их перестановка была видна.
#[test]
fn multi_writable_comes_once_for_a_request_and_names_its_slot_and_length() {
    let _deadline = Deadline::start();
    let base = name();
    let mut server = MultiServer::bind(&base, 4, one_message()).unwrap();
    let mut sessions: Vec<_> = (0..4).map(|_| admit_multi(&mut server, &base)).collect();
    let (peer, mut client) = sessions.pop().unwrap();
    assert_eq!(peer.slot(), 3);
    let mut buffer = vec![0; 65535];
    let mut bytes = [0; 9];
    server.try_send(&peer, b"full").unwrap();
    assert!(matches!(server.try_send(&peer, b"more"), Err(Error::Full)));
    server.request_writable(&peer, 5).unwrap();
    server.request_writable(&peer, 7).unwrap();
    let mut quiet = |server: &mut MultiServer| {
        let short = Wait::For(Duration::from_millis(50));
        let event = server.next_event(&mut buffer, short).unwrap();
        assert!(matches!(event, MultiEvent::Timeout), "{event:?}");
    };
    quiet(&mut server);
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 4);
    match server.next_event(&mut vec![0; 65535], finite()).unwrap() {
        MultiEvent::Writable {
            peer: about,
            payload_len,
        } => assert_eq!((about, payload_len), (peer.clone(), 7)),
        event => panic!("ожидалось Writable: {event:?}"),
    }
    server.try_send(&peer, &[1; 7]).unwrap();
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 7);
    quiet(&mut server);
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
fn a_multi_overwriting_send_tells_how_much_was_lost() {
    let _deadline = Deadline::start();
    let base = name();
    let mut server = MultiServer::bind(&base, 1, one_message()).unwrap();
    let (peer, mut client) = admit_multi(&mut server, &base);
    assert_eq!(server.send_overwriting(&peer, b"old!").unwrap(), 0);
    assert_eq!(server.send_overwriting(&peer, b"new").unwrap(), 1);
    let mut bytes = [0; 4];
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 3);
    assert_eq!(&bytes[..3], b"new");
}

/// Уход клиента с непрочитанным и конец сессии — разные ответы; в журнал при этом
/// попадает длина сообщения, а не оно само.
#[test]
fn a_gone_multi_client_closes_sending_until_its_last_frame_is_read() {
    let _deadline = Deadline::start();
    let base = name();
    let mut server = MultiServer::bind(&base, 1, MultiOptions::default()).unwrap();
    let (peer, mut client) = admit_multi(&mut server, &base);
    let mut buffer = vec![0; 65535];
    client.try_send(b"secret").unwrap();
    drop(client);
    let send = |server: &mut MultiServer| {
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
    let text = format!("{event:?}");
    assert!(
        matches!(
            event,
            MultiEvent::Message {
                data: b"secret",
                ..
            }
        ),
        "{text}"
    );
    assert!(text.contains("6 байт"), "{text}");
    assert!(
        !text.contains("115, 101") && !text.contains("secret"),
        "{text}"
    );
    for result in send(&mut server) {
        assert!(matches!(result, Err(Error::Disconnected(_))), "{result:?}");
    }
    match server.next_event(&mut buffer, finite()).unwrap() {
        MultiEvent::Disconnected { reason, error, .. } => {
            assert_eq!(reason, DisconnectReason::Graceful);
            assert!(error.is_none(), "{error:?}");
        }
        event => panic!("ожидался Disconnect: {event:?}"),
    }
}

/// `Local` — только о живом клиенте; кто ушёл сам, уходит со своей причиной.
#[test]
fn disconnecting_a_multi_client_tells_who_has_ended_the_session() {
    let _deadline = Deadline::start();
    let base = name();
    let mut server = MultiServer::bind(&base, 1, MultiOptions::default()).unwrap();
    for (leaves, expected) in [
        (false, DisconnectReason::Local),
        (true, DisconnectReason::Graceful),
    ] {
        let (peer, client) = admit_multi(&mut server, &base);
        let client = (!leaves).then_some(client);
        server.disconnect(&peer).unwrap();
        match server.next_event(&mut vec![0; 65535], finite()).unwrap() {
            MultiEvent::Disconnected { reason, .. } => assert_eq!(reason, expected),
            event => panic!("ожидался Disconnect: {event:?}"),
        }
        drop(client);
    }
}

#[test]
fn multi_rejects_invalid_budgets_and_can_cancel_discovery() {
    let _deadline = Deadline::start();
    for count in [0, 257] {
        let result = MultiServer::bind(&name(), count, MultiOptions::default()).map(drop);
        assert!(
            matches!(result, Err(Error::InvalidArgument)),
            "{count}: {result:?}"
        );
    }
    assert!(matches!(
        Client::connect_multi(
            &name(),
            ClientConnectOptions::default(),
            ConnectBudget::For(Duration::ZERO),
            None
        ),
        Err(Error::Timeout)
    ));
    let options = ClientConnectOptions {
        discovery_fallback: Some(Duration::ZERO),
        ..ClientConnectOptions::default()
    };
    assert!(matches!(
        Client::connect_multi(&name(), options, ConnectBudget::Attempt, None),
        Err(Error::InvalidArgument)
    ));
    let cancel = CancellationToken::new().unwrap();
    cancel.cancel().unwrap();
    assert!(matches!(
        Client::connect_multi(
            &name(),
            ClientConnectOptions::default(),
            ConnectBudget::Infinite,
            Some(&cancel)
        ),
        Err(Error::Cancelled)
    ));
}

#[test]
fn accept_replaces_a_session_leaked_with_mem_forget() {
    let _deadline = Deadline::start();
    let name = name();
    let mut server = Server::bind(&name, ChannelConfig::default()).unwrap();
    let connect = || {
        let name = name.clone();
        std::thread::spawn(move || connect(&name).unwrap())
    };
    let connecting = connect();
    std::mem::forget(server.accept(finite(), None).unwrap());
    let mut leaked = connecting.join().unwrap();
    // Прежнюю сессию accept завершает, даже если нового клиента нет.
    assert!(matches!(
        server.accept(Wait::Immediate, None),
        Err(Error::Timeout)
    ));
    assert!(matches!(
        leaked.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    drop(leaked);
    let connecting = connect();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap();
    client.try_send(b"next").unwrap();
    let mut bytes = [0; 4];
    session.wait_readable(finite(), None).unwrap();
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
}

/// Одна попытка сообщает, что сервера нет, а вызов со сроком его ждёт.
#[test]
fn every_kind_of_connection_reports_a_missing_server_the_same_way() {
    let _deadline = Deadline::start();
    let result = connect(&name());
    assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
    let short = ConnectBudget::For(Duration::from_millis(30));
    for budget in [ConnectBudget::Attempt, short] {
        for (kind, result) in [
            ("single", connect_single(&name(), budget)),
            ("multi", connect_multi(&name(), budget)),
            (
                "dispatch",
                connect_dispatch(&name(), WhenFull::Fail, budget),
            ),
        ] {
            let expected = match budget {
                ConnectBudget::Attempt => matches!(result, Err(Error::NotFound)),
                _ => matches!(result, Err(Error::Timeout)),
            };
            assert!(expected, "{kind}, {budget:?}: {result:?}");
        }
    }
}

#[test]
fn multi_peers_work_as_keys_of_a_map() {
    let _deadline = Deadline::start();
    use std::collections::HashSet;
    let base = name();
    let mut server = MultiServer::bind(&base, 2, MultiOptions::default()).unwrap();
    let mut buffer = vec![0; 65535];
    let mut peers = HashSet::new();
    let mut clients = Vec::new();
    for _ in 0..2 {
        let base = base.clone();
        let budget = ConnectBudget::For(Duration::from_secs(5));
        let connecting = std::thread::spawn(move || {
            Client::connect_multi(&base, ClientConnectOptions::default(), budget, None).unwrap()
        });
        let peer = match server.next_event(&mut buffer, finite()).unwrap() {
            MultiEvent::Connected(peer) => peer,
            event => panic!("ожидался Connect: {event:?}"),
        };
        clients.push(connecting.join().unwrap());
        assert!(peers.insert(peer.clone()));
        assert!(!peers.insert(peer.clone()), "равные ключи — один хэш");
        assert!(peers.contains(&peer));
    }
    assert_eq!(peers.len(), 2);
}

#[test]
fn a_multi_peer_does_not_address_the_same_slot_of_another_server() {
    let _deadline = Deadline::start();
    let serve = || {
        let base = name();
        let mut server = MultiServer::bind(&base, 1, MultiOptions::default()).unwrap();
        let budget = ConnectBudget::For(Duration::from_secs(5));
        let connecting = std::thread::spawn(move || {
            Client::connect_multi(&base, ClientConnectOptions::default(), budget, None).unwrap()
        });
        let mut buffer = vec![0; 65535];
        let peer = match server.next_event(&mut buffer, finite()).unwrap() {
            MultiEvent::Connected(peer) => peer,
            event => panic!("ожидался Connect: {event:?}"),
        };
        (server, peer, connecting.join().unwrap().0)
    };
    let (mut server, own, mut client) = serve();
    let (_other_server, foreign, _other_client) = serve();
    assert_eq!(own.slot(), foreign.slot());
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
