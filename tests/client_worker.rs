//! Один C-владелец принимает данные, даже когда исходящее кольцо заполнено.
#[path = "common/bomb.rs"]
mod bomb;
mod common;
#[path = "common/segment.rs"]
mod segment;
use bomb::{Bomb, without_panic};
use common::Deadline;
use segment::Segment;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;
use xshm::{
    ChannelConfig, Client, ClientConnectOptions, ClientEvent, ClientSender, ClientWorker,
    ConnectBudget, DisconnectReason, DrainOutcome, Error, QueueLimits, Result, RingConfig, Sent,
    Server, Wait,
};

const fn finite() -> Wait {
    Wait::For(Duration::from_secs(5))
}
/// Место прежнего клиента сервер освобождает в `accept`, поэтому его ждут.
fn connect(name: &str) -> Result<Client> {
    let budget = ConnectBudget::For(Duration::from_secs(5));
    Client::connect_when_available(name, ClientConnectOptions::default(), budget, None)
}
fn listener(messages: u32) -> Result<(Server, JoinHandle<Result<Client>>)> {
    let (_, server, client) = named_listener(messages)?;
    Ok((server, client))
}
type NamedListener = (String, Server, JoinHandle<Result<Client>>);
fn named_listener(messages: u32) -> Result<NamedListener> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "xshm_client_worker_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let mut config = ChannelConfig::default();
    let ring = RingConfig {
        capacity: 4096,
        max_messages: messages,
        max_message_size: 1024,
    };
    config.layout.s2c = ring;
    config.layout.c2s = ring;
    let server = Server::bind(&name, config)?;
    let channel = name.clone();
    let client = std::thread::spawn(move || connect(&channel));
    Ok((name, server, client))
}

#[test]
fn client_worker_receives_while_lossless_head_waits_and_bounds_inflight_payload() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    let (received_tx, received_rx) = mpsc::channel();
    let mut worker = ClientWorker::spawn(
        client,
        QueueLimits {
            commands: 1,
            bytes: 4,
        },
        move |_, event| {
            if let ClientEvent::Message { data } = event {
                received_tx.send(data.to_vec()).unwrap();
            }
        },
    )
    .unwrap();
    let sender = worker.sender();
    let pending = sender.submit_lossless_owned(b"next".to_vec()).unwrap();
    session.try_send(b"ping").unwrap();
    assert_eq!(
        received_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        b"ping"
    );
    assert!(pending.try_result().unwrap().is_none());
    assert!(matches!(sender.submit_lossless(b"more"), Err(Error::Full)));
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"full");
    pending.wait(finite()).unwrap();
    session.wait_readable(finite(), None).unwrap();
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"next");
    sender
        .submit_lossless(b"done")
        .unwrap()
        .wait(finite())
        .unwrap();
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"done");
    worker.stop().unwrap();
    assert!(matches!(
        sender.submit_lossless(b"late"),
        Err(Error::WorkerStopped)
    ));
}

#[test]
fn client_callback_gets_sender_immediately_and_frames_precede_peer_disconnect() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let (completion_tx, completion_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let mut worker =
        ClientWorker::spawn(
            client,
            QueueLimits::default(),
            move |sender, event| match event {
                ClientEvent::Connected { .. } => {
                    completion_tx
                        .send(sender.submit_lossless(b"init").unwrap())
                        .unwrap();
                }
                ClientEvent::Message { data } => event_tx.send(data.to_vec()).unwrap(),
                ClientEvent::Disconnected { .. } => event_tx.send(b"closed".to_vec()).unwrap(),
                _ => {}
            },
        )
        .unwrap();
    completion_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .wait(finite())
        .unwrap();
    session.wait_readable(finite(), None).unwrap();
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"init");
    session.try_send(b"one!").unwrap();
    session.try_send(b"last").unwrap();
    drop(session);
    for expected in [b"one!".as_slice(), b"last", b"closed"] {
        assert_eq!(
            event_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            expected
        );
    }
    worker.stop().unwrap();
}

#[test]
fn client_stop_interrupts_full_tx_and_cancels_lossless_pending_command() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), |_, _| {}).unwrap();
    let pending = worker.sender().submit_lossless(b"next").unwrap();
    worker.stop().unwrap();
    worker.stop().unwrap();
    assert!(matches!(pending.wait(finite()), Err(Error::WorkerStopped)));
    let mut bytes = [0; 4];
    session.wait_readable(finite(), None).unwrap();
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"full");
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
}

#[test]
fn client_try_send_reports_full_then_one_writable_notification() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    let (writable_tx, writable_rx) = mpsc::channel();
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), move |_, event| {
        if let ClientEvent::Writable { payload_len, .. } = event {
            writable_tx.send(payload_len).unwrap();
        }
    })
    .unwrap();
    assert!(matches!(
        worker
            .sender()
            .submit_try_send(b"lost")
            .unwrap()
            .wait(finite()),
        Err(Error::Full)
    ));
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"full");
    assert_eq!(writable_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 4);
    worker
        .sender()
        .submit_try_send(b"next")
        .unwrap()
        .wait(finite())
        .unwrap();
    worker.stop().unwrap();
    assert!(matches!(
        writable_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn client_self_stop_does_not_invoke_further_callbacks_from_the_same_batch() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    for bytes in [b"one!", b"two!", b"last"] {
        session.try_send(bytes).unwrap();
    }
    let messages = Arc::new(AtomicU32::new(0));
    let observed = messages.clone();
    let disconnected = Arc::new(AtomicU32::new(0));
    let ends = disconnected.clone();
    let mut worker =
        ClientWorker::spawn(
            client,
            QueueLimits::default(),
            move |sender, event| match event {
                ClientEvent::Message { .. } => {
                    observed.fetch_add(1, Ordering::Relaxed);
                    sender.request_stop().unwrap();
                }
                ClientEvent::Disconnected { .. } => {
                    ends.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            },
        )
        .unwrap();
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    worker.stop().unwrap();
    assert_eq!(messages.load(Ordering::Relaxed), 1);
    assert_eq!(disconnected.load(Ordering::Relaxed), 0);
}

#[test]
fn client_lossless_queue_delivers_fifo_without_moving_into_a_new_session() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let mut worker = ClientWorker::spawn(
        client,
        QueueLimits {
            commands: 8,
            bytes: 32,
        },
        |_, _| {},
    )
    .unwrap();
    let sender = worker.sender();
    let completions: Vec<_> = (0_u32..8)
        .map(|n| sender.submit_lossless(&n.to_le_bytes()).unwrap())
        .collect();
    let mut bytes = [0; 4];
    for (n, completion) in (0_u32..8).zip(completions) {
        session.wait_readable(finite(), None).unwrap();
        assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
        assert_eq!(u32::from_le_bytes(bytes), n);
        completion.wait(finite()).unwrap();
    }
    worker.stop().unwrap();
    drop(session);
    assert!(matches!(
        sender.submit_lossless(b"old!"),
        Err(Error::WorkerStopped)
    ));
}

#[test]
#[cfg(panic = "unwind")]
fn client_callback_panic_is_joined_and_reported() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), |_, event| {
        if matches!(event, ClientEvent::Message { .. }) {
            panic!("ошибка обработчика клиента");
        }
    })
    .unwrap();
    session.try_send(b"test").unwrap();
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    assert!(
        matches!(worker.stop(), Err(Error::WorkerFailed(error)) if matches!(error.as_ref(), Error::WorkerPanicked))
    );
}

#[test]
fn client_owner_can_be_dropped_from_its_callback_without_self_join() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let owner = Arc::new(std::sync::Mutex::new(None::<ClientWorker>));
    let callback_owner = owner.clone();
    let (dropped_tx, dropped_rx) = mpsc::channel();
    let worker = ClientWorker::spawn(client, QueueLimits::default(), move |_, event| {
        if matches!(event, ClientEvent::Message { .. }) {
            let worker = callback_owner.lock().unwrap().take().unwrap();
            drop(worker);
            dropped_tx.send(()).unwrap();
        }
    })
    .unwrap();
    let sender = worker.sender();
    *owner.lock().unwrap() = Some(worker);
    session.try_send(b"drop").unwrap();
    dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    assert!(owner.lock().unwrap().is_none());
    assert!(matches!(
        sender.submit_lossless(b"late"),
        Err(Error::WorkerStopped)
    ));
}

/// Отказ отправки не закрывает очередь раньше callback последнего входящего
/// кадра. Иначе приложение могло потерять BYE, отреагировав на WorkerStopped.
#[test]
fn peer_close_during_send_drains_last_callback_before_publishing_queue_close() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let (completion_tx, completion_rx) = mpsc::channel();
    let (message_tx, message_rx) = mpsc::channel();
    let (end_tx, end_rx) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let mut worker =
        ClientWorker::spawn(
            client,
            QueueLimits::default(),
            move |sender, event| match event {
                ClientEvent::Connected { .. } => {
                    completion_tx
                        .send(sender.submit_try_send(b"late").unwrap())
                        .unwrap();
                    gate.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                ClientEvent::Message { data } => {
                    message_tx.send(data.to_vec()).unwrap();
                    gate.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                ClientEvent::Disconnected { .. } => end_tx.send(()).unwrap(),
                _ => {}
            },
        )
        .unwrap();
    let completion = completion_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    session.try_send(b"BYE!").unwrap();
    drop(session);
    release.send(()).unwrap();
    // BYE ещё не прочитан: это не конец, а закрытая отправка.
    assert!(matches!(completion.wait(finite()), Err(Error::SendClosed)));
    assert_eq!(
        message_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        b"BYE!"
    );
    let closed_before_callback_return = worker.sender().is_stopped();
    let pending = worker.sender().submit_lossless(b"queued");
    release.send(()).unwrap();
    end_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.stop().unwrap();
    assert!(
        !closed_before_callback_return,
        "очередь не опережает доставку BYE"
    );
    // Уход пира не выглядит как локальная остановка.
    assert!(matches!(
        pending.unwrap().wait(finite()),
        Err(Error::Disconnected(DisconnectReason::Graceful))
    ));
}

#[test]
fn owned_try_and_overwrite_keep_distinct_ring_policies() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), |_, _| {}).unwrap();
    let sender = worker.sender();
    sender
        .submit_try_send_owned(b"first".to_vec())
        .unwrap()
        .wait(finite())
        .unwrap();
    // Принятие очередью ещё не означает успех C: кольцо уже заполнено.
    let full = sender.submit_try_send_owned(b"second".to_vec()).unwrap();
    assert!(matches!(full.wait(finite()), Err(Error::Full)));
    sender
        .submit_overwriting_owned(b"latest".to_vec())
        .unwrap()
        .wait(finite())
        .unwrap();
    let mut buffer = [0; 16];
    session.wait_readable(finite(), None).unwrap();
    let len = session.receive_into(&mut buffer).unwrap();
    assert_eq!(&buffer[..len], b"latest");
    assert!(matches!(
        session.receive_into(&mut buffer),
        Err(Error::Empty)
    ));
    worker.stop().unwrap();
    let data = b"retry".to_vec();
    let pointer = data.as_ptr();
    let error = sender.submit_lossless_owned(data).unwrap_err();
    assert!(matches!(error.error, Error::WorkerStopped));
    assert_eq!(error.data.as_ptr(), pointer);
    assert_eq!(error.data, b"retry");
}

/// Клиент, чей обработчик задержан на Connected до сигнала; события пишутся
/// строками, чтобы сравнивать их порядок целиком.
fn gated_client(client: Client) -> (ClientWorker, mpsc::Receiver<String>, mpsc::Sender<()>) {
    let (event_tx, event_rx) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let worker = ClientWorker::spawn(client, QueueLimits::default(), move |_, event| {
        let text = match event {
            ClientEvent::Connected { .. } => "connected".to_owned(),
            ClientEvent::Message { .. } => "message".to_owned(),
            ClientEvent::QueueAvailable => "queue".to_owned(),
            ClientEvent::Writable { payload_len, .. } => format!("writable {payload_len}"),
            event => format!("{event:?}"),
        };
        let hold = text == "connected";
        event_tx.send(text).unwrap();
        if hold {
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    })
    .unwrap();
    assert_eq!(next(&event_rx), "connected");
    (worker, event_rx, release)
}
fn next(events: &mpsc::Receiver<String>) -> String {
    events.recv_timeout(Duration::from_secs(5)).unwrap()
}

#[test]
fn queued_client_commands_are_not_starved_by_waiting_frames() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(200).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let (worker, events, release) = gated_client(client);
    for _ in 0..160 {
        session.try_send(b"data").unwrap();
    }
    for _ in 0..64 {
        drop(worker.sender().submit_try_send(b"push").unwrap());
    }
    release.send(()).unwrap();
    let order: Vec<_> = (0..224).map(|_| next(&events)).collect();
    let last_command = order.iter().rposition(|e| e == "queue").unwrap();
    let frames_before = order[..last_command]
        .iter()
        .filter(|e| *e == "message")
        .count();
    assert!(
        frames_before <= 64,
        "отправка голодает: {frames_before} кадров"
    );
    // И наоборот: первый кадр не ждёт всех команд.
    let first_frame = order.iter().position(|e| e == "message").unwrap();
    assert!(first_frame <= 32, "приём голодает: {first_frame} команд");
}

#[test]
fn writable_waits_for_the_largest_refused_message() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    // Кадр — 8 байт заголовка и данные: кольцо 4096 заполнено целиком.
    client.try_send(&[1; 56]).unwrap();
    for _ in 0..4 {
        client.try_send(&[2; 1000]).unwrap();
    }
    let (mut worker, events, release) = gated_client(client);
    let sender = worker.sender();
    let large = sender.submit_try_send(&[3; 1000]).unwrap();
    let small = sender.submit_try_send(&[4; 9]).unwrap();
    release.send(()).unwrap();
    assert!(matches!(large.wait(finite()), Err(Error::Full)));
    assert!(matches!(small.wait(finite()), Err(Error::Full)));
    assert_eq!([next(&events), next(&events)], ["queue", "queue"]);
    // Освободилось место только для меньшего сообщения.
    let mut bytes = [0; 1024];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 56);
    session.try_send(b"mark").unwrap();
    assert_eq!(next(&events), "message");
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 1000);
    assert_eq!(next(&events), "writable 1000");
    worker.stop().unwrap();
    assert!(events.try_recv().is_err());
}

#[test]
fn a_smaller_successful_send_keeps_the_interest_in_the_larger_message() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(&[1; 56]).unwrap();
    for _ in 0..4 {
        client.try_send(&[2; 1000]).unwrap();
    }
    let (mut worker, events, release) = gated_client(client);
    let sender = worker.sender();
    let refused = sender.submit_try_send(&[3; 1000]).unwrap();
    release.send(()).unwrap();
    assert!(matches!(refused.wait(finite()), Err(Error::Full)));
    assert_eq!(next(&events), "queue");
    // Места хватает только на 9 байт: их успех ничего не говорит о 1000.
    let mut bytes = [0; 1024];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 56);
    sender
        .submit_try_send(&[4; 9])
        .unwrap()
        .wait(finite())
        .unwrap();
    assert_eq!(next(&events), "queue");
    session.try_send(b"mark").unwrap();
    assert_eq!(next(&events), "message");
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 1000);
    assert_eq!(next(&events), "writable 1000");
    worker.stop().unwrap();
    assert!(events.try_recv().is_err());
}

/// Отправитель A получил Full и ждёт Writable; B успевает занять место.
/// A обязан узнать, что место появлялось, а запоздалого события быть не должно.
#[test]
fn a_successful_send_of_another_sender_does_not_swallow_writable() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    let (event_tx, event_rx) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let mut refused = false;
    let mut worker = ClientWorker::spawn(
        client,
        QueueLimits::default(),
        move |_, event| match event {
            ClientEvent::QueueAvailable => {
                event_tx.send("queue".to_owned()).unwrap();
                if !std::mem::replace(&mut refused, true) {
                    gate.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }
            ClientEvent::Writable { payload_len, .. } => {
                event_tx.send(format!("writable {payload_len}")).unwrap();
            }
            ClientEvent::Message { .. } => event_tx.send("message".to_owned()).unwrap(),
            _ => {}
        },
    )
    .unwrap();
    let (a, b) = (worker.sender(), worker.sender());
    let refused = a.submit_try_send(b"aaaa").unwrap();
    assert!(matches!(refused.wait(finite()), Err(Error::Full)));
    assert_eq!(next(&event_rx), "queue");
    // Обработчик держит worker: место освобождается, но ожидания ещё не было.
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    let sent = b.submit_try_send(b"bbbb").unwrap();
    release.send(()).unwrap();
    sent.wait(finite()).unwrap();
    assert_eq!(next(&event_rx), "queue");
    assert_eq!(next(&event_rx), "writable 4");
    // Интерес снят: новое освобождение места уже никого не касается.
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    session.try_send(b"mark").unwrap();
    assert_eq!(next(&event_rx), "message");
    worker.stop().unwrap();
    assert!(event_rx.try_recv().is_err());
}

#[test]
fn overwriting_a_full_ring_keeps_the_writable_interest() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    let (mut worker, events, release) = gated_client(client);
    let sender = worker.sender();
    drop(sender.submit_try_send(b"lost").unwrap());
    let replaced = sender.submit_overwriting(b"over").unwrap();
    release.send(()).unwrap();
    let sent = replaced.wait(finite()).unwrap();
    assert_eq!(sent, Sent { overwritten: 1 });
    assert_eq!([next(&events), next(&events)], ["queue", "queue"]);
    session.try_send(b"mark").unwrap();
    assert_eq!(next(&events), "message");
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"over");
    assert_eq!(next(&events), "writable 4");
    worker.stop().unwrap();
}

/// Поле заголовка кольца: сколько байт ждёт отправитель.
const SPACE_WAITER: usize = 16;
/// Кадр с 4 байтами данных вместе с заголовком.
const FRAME: u32 = 16;

/// Ядро публикует ожидающего места, когда worker уже спит с командой.
fn wait_for_space_waiter(waiter: &AtomicU32) {
    let started = std::time::Instant::now();
    while waiter.load(Ordering::Acquire) == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "SPACE_WAITER не опубликован: неверное смещение или worker не ждёт места"
        );
        std::thread::yield_now();
    }
}

#[test]
fn stop_cancels_the_lossless_command_that_already_waits_for_space() {
    let _deadline = Deadline::start();
    let (name, mut server, connecting) = named_listener(1).unwrap();
    let segment = Segment::open(&name);
    let _session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    segment.verify(&client.layout().unwrap());
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), |_, _| {}).unwrap();
    let pending = worker.sender().submit_lossless(b"next").unwrap();
    wait_for_space_waiter(segment.ring(Segment::C2S, SPACE_WAITER));
    worker.stop().unwrap();
    assert!(matches!(pending.wait(finite()), Err(Error::WorkerStopped)));
}

/// Lossless-команда ждёт места, когда портится кольцо `descriptor`: она
/// получает ту же ошибку, что Failed и stop, а не WorkerStopped.
fn corruption_while_lossless_waits(descriptor: usize) {
    let (name, mut server, connecting) = named_listener(1).unwrap();
    let segment = Segment::open(&name);
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    segment.verify(&client.layout().unwrap());
    let waiter = segment.ring(Segment::C2S, SPACE_WAITER);
    assert_eq!(waiter.load(Ordering::Acquire), 0, "места ещё никто не ждёт");
    let mut held = false;
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let (failed_tx, failed_rx) = mpsc::channel();
    let mut worker = ClientWorker::spawn(
        client,
        QueueLimits::default(),
        move |_, event| match event {
            ClientEvent::Message { .. } => {
                if !std::mem::replace(&mut held, true) {
                    entered_tx.send(()).unwrap();
                    gate.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }
            ClientEvent::Failed { error } => {
                failed_tx.send(error).unwrap();
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            _ => {}
        },
    )
    .unwrap();
    let pending = worker.sender().submit_lossless(b"next").unwrap();
    let queued = worker.sender().submit_lossless(b"last").unwrap();
    wait_for_space_waiter(waiter);
    assert_eq!(waiter.load(Ordering::Acquire), FRAME, "нужное место");
    session.try_send(b"ping").unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Прочитан один кадр из двух: позиции записи и чтения различимы.
    session.try_send(b"more").unwrap();
    for (ring, written) in [(Segment::C2S, 1), (Segment::S2C, 2)] {
        assert_eq!(
            segment
                .ring(ring, Segment::WRITE_POS)
                .load(Ordering::Acquire),
            written * FRAME,
            "write_pos кольца {ring}"
        );
    }
    segment
        .ring(descriptor, Segment::WRITE_POS)
        .store(0x7FFF_FFF1, Ordering::Release);
    release.send(()).unwrap();
    let failed = failed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(failed.as_ref(), Error::Corrupted));
    let result = pending.wait(finite());
    assert!(
        matches!(&result, Err(Error::WorkerFailed(error)) if Arc::ptr_eq(error, &failed)),
        "{result:?}"
    );
    // До этой команды очередь не дошла: её судьба — обычная отмена, и она
    // известна уже обработчику Failed, который ещё не вернулся.
    assert!(matches!(
        queued.result_timeout(Wait::Immediate),
        Err(Error::WorkerStopped)
    ));
    release.send(()).unwrap();
    assert!(
        matches!(worker.stop(), Err(Error::WorkerFailed(error)) if Arc::ptr_eq(&error, &failed))
    );
}

#[test]
fn lossless_command_waiting_for_space_reports_a_corrupted_send_ring() {
    let _deadline = Deadline::start();
    corruption_while_lossless_waits(Segment::C2S);
}

#[test]
fn lossless_command_waiting_for_space_reports_a_corrupted_receive_ring() {
    let _deadline = Deadline::start();
    corruption_while_lossless_waits(Segment::S2C);
}

/// Обработчик задержан на первом QueueAvailable: к его возврату в очереди и в
/// кольце уже есть работа.
fn held_after_first_command(
    client: Client,
    stop: bool,
) -> (ClientWorker, mpsc::Receiver<String>, mpsc::Sender<()>) {
    let (event_tx, event_rx) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let mut held = false;
    let worker = ClientWorker::spawn(client, QueueLimits::default(), move |sender, event| {
        let text = match event {
            ClientEvent::QueueAvailable => "queue",
            ClientEvent::Writable { .. } => "writable",
            ClientEvent::Message { .. } => "message",
            _ => return,
        };
        event_tx.send(text.to_owned()).unwrap();
        if text == "queue" && !std::mem::replace(&mut held, true) {
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
            if stop {
                sender.request_stop().unwrap();
            }
        }
    })
    .unwrap();
    (worker, event_rx, release)
}

#[test]
fn writable_is_not_postponed_by_a_continuous_flow_of_frames() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(100).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    while client.try_send(&[1; 1000]).is_ok() {}
    let (mut worker, events, release) = held_after_first_command(client, false);
    let refused = worker.sender().submit_try_send(&[2; 1000]).unwrap();
    assert!(matches!(refused.wait(finite()), Err(Error::Full)));
    assert_eq!(next(&events), "queue");
    let mut bytes = [0; 1024];
    while session.receive_into(&mut bytes).is_ok() {}
    for _ in 0..100 {
        session.try_send(b"flow").unwrap();
    }
    release.send(()).unwrap();
    let order: Vec<_> = (0..101).map(|_| next(&events)).collect();
    let writable = order.iter().position(|e| e == "writable").unwrap();
    assert!(writable <= 32, "Writable пришёл после {writable} кадров");
    worker.stop().unwrap();
}

#[test]
fn stop_requested_in_a_callback_ends_the_batch_of_queued_commands() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let (mut worker, events, release) = held_after_first_command(client, true);
    let sender = worker.sender();
    let sent = sender.submit_try_send(b"sent").unwrap();
    assert_eq!(next(&events), "queue");
    let late: Vec<_> = (0..4)
        .map(|_| sender.submit_try_send(b"late").unwrap())
        .collect();
    release.send(()).unwrap();
    worker.stop().unwrap();
    sent.wait(finite()).unwrap();
    for completion in late {
        assert!(matches!(
            completion.wait(finite()),
            Err(Error::WorkerStopped)
        ));
    }
    assert!(events.try_recv().is_err());
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"sent");
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
}

#[test]
fn stop_cancels_commands_the_worker_has_already_taken() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let (release, gate) = mpsc::channel::<()>();
    let mut worker =
        ClientWorker::spawn(
            client,
            QueueLimits::default(),
            move |sender, event| match event {
                ClientEvent::Connected { .. } => {
                    gate.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                ClientEvent::QueueAvailable => sender.request_stop().unwrap(),
                _ => {}
            },
        )
        .unwrap();
    let sender = worker.sender();
    let mut completions: Vec<_> = (0..4)
        .map(|_| sender.submit_lossless(b"data").unwrap())
        .collect();
    release.send(()).unwrap();
    completions.remove(0).wait(finite()).unwrap();
    worker.stop().unwrap();
    for completion in completions {
        assert!(matches!(
            completion.wait(finite()),
            Err(Error::WorkerStopped)
        ));
    }
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert!(matches!(
        session.receive_into(&mut bytes),
        Err(Error::Empty | Error::Disconnected(_))
    ));
}

/// Очередь длиннее пачки, а кольцо молчит: worker не должен уснуть с
/// забранными, но не исполненными командами.
#[test]
fn a_queue_longer_than_the_batch_is_finished_without_other_events() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(200).unwrap();
    let _session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let (mut worker, _events, release) = gated_client(client);
    let completions: Vec<_> = (0..100)
        .map(|_| worker.sender().submit_try_send(b"data").unwrap())
        .collect();
    release.send(()).unwrap();
    for completion in completions {
        completion.wait(finite()).unwrap();
    }
    worker.stop().unwrap();
}

#[test]
#[cfg(panic = "unwind")]
fn a_panic_payload_that_panics_in_drop_does_not_escape_the_owner() {
    let _deadline = Deadline::start();
    let (name, mut server, connecting) = named_listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), |_, event| {
        if matches!(event, ClientEvent::Message { .. }) {
            std::panic::panic_any(Bomb(2));
        }
    })
    .unwrap();
    session.try_send(b"boom").unwrap();
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    for _ in 0..2 {
        assert!(
            matches!(without_panic(|| worker.stop()), Err(Error::WorkerFailed(error)) if matches!(error.as_ref(), Error::WorkerPanicked))
        );
    }
    drop(session);
    // Паника до старта worker: ту же нагрузку получает spawn.
    let connecting = std::thread::spawn(move || connect(&name));
    let _session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    xshm::set_thread_start_hook(Some(|| std::panic::panic_any(Bomb(2))));
    let result = without_panic(|| ClientWorker::spawn(client, QueueLimits::default(), |_, _| {}));
    xshm::set_thread_start_hook(None);
    assert!(matches!(result, Err(refused) if matches!(refused.error(), Error::WorkerPanicked)));
}

/// Соединение из отказа работает, а потом закрывается вместе с владельцем.
fn returned_alive(refused: xshm::SpawnError, session: &mut xshm::Session<'_>) -> Error {
    fn requires<T: std::error::Error + Send + Sync>(_: &T) {}
    requires(&refused);
    let (error, mut client) = refused.into_parts();
    client.try_send(b"ping").unwrap();
    session.try_send(b"pong").unwrap();
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"pong");
    drop(client);
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(DisconnectReason::Graceful))
    ));
    error
}

#[test]
fn invalid_limits_return_the_connection() {
    let _deadline = Deadline::start();
    let (name, mut server, connecting) = named_listener(8).unwrap();
    let mut connecting = Some(connecting);
    for (commands, bytes) in [(0, 1), (1, 0)] {
        let connecting = connecting.take().unwrap_or_else(|| {
            let name = name.clone();
            std::thread::spawn(move || connect(&name))
        });
        let mut session = server.accept(finite(), None).unwrap();
        let client = connecting.join().unwrap().unwrap();
        let result = ClientWorker::spawn(client, QueueLimits { commands, bytes }, |_, _| {});
        let error = returned_alive(result.unwrap_err(), &mut session);
        assert!(matches!(error, Error::InvalidConfig), "{error:?}");
    }
}

#[test]
#[cfg(panic = "unwind")]
fn a_thread_that_fails_to_start_returns_the_connection() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    xshm::set_thread_start_hook(Some(|| panic!("ошибка хука")));
    let result = ClientWorker::spawn(client, QueueLimits::default(), |_, _| {});
    // Отказ не снимает и чужой хук: его ставил вызывающий.
    assert!(xshm::thread_start_hook().is_some());
    xshm::set_thread_start_hook(None);
    let error = returned_alive(result.unwrap_err(), &mut session);
    assert!(matches!(error, Error::WorkerPanicked), "{error:?}");
}

/// `?` из 1.x собирается и теперь, но соединение при этом закрывает.
#[test]
fn a_refused_spawn_converts_into_its_error() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let spawn = || -> Result<ClientWorker> {
        let limits = QueueLimits {
            commands: 0,
            bytes: 1,
        };
        Ok(ClientWorker::spawn(client, limits, |_, _| {})?)
    };
    assert!(matches!(spawn(), Err(Error::InvalidConfig)));
    assert!(matches!(
        session.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
}

/// Каждый узнаёт о своём отказе, и малое сообщение не ждёт места для большого.
#[test]
fn writable_names_the_refused_sender_and_its_length() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(&[1; 56]).unwrap();
    for _ in 0..4 {
        client.try_send(&[2; 1000]).unwrap();
    }
    let (event_tx, events) = mpsc::channel();
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), move |_, event| {
        if let ClientEvent::Writable {
            sender,
            payload_len,
        } = event
        {
            event_tx.send((sender, payload_len)).unwrap();
        }
    })
    .unwrap();
    let (large, small, idle) = (worker.sender(), worker.sender(), worker.sender());
    let copy = small.clone();
    assert_ne!(small.id(), copy.id());
    assert_ne!(large.id(), idle.id());
    for (sender, len) in [(&large, 1000), (&small, 9)] {
        let refused = sender.submit_try_send(&vec![3; len]).unwrap();
        assert!(matches!(refused.wait(finite()), Err(Error::Full)));
    }
    let next = || events.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut bytes = [0; 1024];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 56);
    assert_eq!(next(), (small.id(), 9));
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 1000);
    assert_eq!(next(), (large.id(), 1000));
    worker.stop().unwrap();
    assert!(events.try_recv().is_err());
}

/// Канал с одним местом, уже занятым, и worker поверх него. Обработчик пишет
/// сообщения и причину конца строками.
fn full_client(connecting: JoinHandle<Result<Client>>) -> (ClientWorker, mpsc::Receiver<String>) {
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    let (event_tx, events) = mpsc::channel();
    let worker = ClientWorker::spawn(client, QueueLimits::default(), move |_, event| {
        let text = match event {
            ClientEvent::Message { data } => String::from_utf8_lossy(data).into_owned(),
            ClientEvent::Disconnected { reason } => format!("{reason:?}"),
            _ => return,
        };
        event_tx.send(text).unwrap();
    })
    .unwrap();
    (worker, events)
}
/// Дождаться, пока stop_after_drain закроет очередь для новых команд.
fn wait_for_drain(sender: &ClientSender) {
    while !sender.is_stopped() {
        std::thread::yield_now();
    }
}

#[test]
fn drain_sends_what_was_accepted_and_refuses_the_rest() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let (mut worker, events) = full_client(connecting);
    let sender = worker.sender();
    let accepted: Vec<_> = (0_u32..5)
        .map(|n| sender.submit_lossless(&n.to_le_bytes()).unwrap())
        .collect();
    std::thread::scope(|scope| {
        let draining = scope.spawn(|| worker.stop_after_drain(Wait::Infinite));
        wait_for_drain(&sender);
        // Досылка ещё идёт: пир не читал. Новая команда уже чужая.
        let data = b"late".to_vec();
        let pointer = data.as_ptr();
        let refused = sender.submit_lossless_owned(data).unwrap_err();
        assert!(matches!(refused.error, Error::WorkerStopped));
        assert_eq!(refused.data.as_ptr(), pointer);
        assert!(matches!(
            sender.submit_try_send(b"late"),
            Err(Error::WorkerStopped)
        ));
        assert_eq!(accepted[0].try_result().unwrap(), None);
        // Обработчик при этом работает.
        session.try_send(b"ping").unwrap();
        assert_eq!(next(&events), "ping");
        let mut bytes = [0; 4];
        assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
        assert_eq!(&bytes, b"full");
        for n in 0_u32..5 {
            session.wait_readable(finite(), None).unwrap();
            assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
            assert_eq!(u32::from_le_bytes(bytes), n);
        }
        let expected = DrainOutcome {
            sent: 5,
            cancelled: 0,
        };
        assert_eq!(draining.join().unwrap().unwrap(), expected);
    });
    for completion in accepted {
        completion.wait(Wait::Immediate).unwrap();
    }
    // Конец местный: события о нём нет. Второй вызов ничего не досылает.
    assert!(events.try_recv().is_err());
    assert_eq!(
        worker.stop_after_drain(Wait::Infinite).unwrap(),
        DrainOutcome::default()
    );
    worker.stop().unwrap();
}

#[test]
fn drain_waits_for_space_no_longer_than_it_was_told() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let _session = server.accept(finite(), None).unwrap();
    let (mut worker, _events) = full_client(connecting);
    let sender = worker.sender();
    // Непредставимый срок — ошибка аргумента: worker о ней не знает.
    assert!(matches!(
        worker.stop_after_drain(Wait::For(Duration::MAX)),
        Err(Error::TimeoutTooLarge)
    ));
    assert!(!sender.is_stopped());
    let accepted = [(); 3].map(|()| sender.submit_lossless(b"next").unwrap());
    let started = std::time::Instant::now();
    let limit = Duration::from_millis(200);
    let outcome = worker.stop_after_drain(Wait::For(limit)).unwrap();
    assert!(started.elapsed() >= limit, "срок не выждан");
    let expected = DrainOutcome {
        sent: 0,
        cancelled: 3,
    };
    assert_eq!(outcome, expected);
    for completion in accepted {
        assert!(matches!(
            completion.wait(Wait::Immediate),
            Err(Error::WorkerStopped)
        ));
    }
}

#[test]
fn request_stop_interrupts_an_endless_drain() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let _session = server.accept(finite(), None).unwrap();
    let (mut worker, _events) = full_client(connecting);
    let sender = worker.sender();
    let pending = sender.submit_lossless(b"next").unwrap();
    std::thread::scope(|scope| {
        let draining = scope.spawn(|| worker.stop_after_drain(Wait::Infinite));
        wait_for_drain(&sender);
        // Пир не читает: сам worker уже не проснётся.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(pending.try_result().unwrap(), None);
        sender.request_stop().unwrap();
        let expected = DrainOutcome {
            sent: 0,
            cancelled: 1,
        };
        assert_eq!(draining.join().unwrap().unwrap(), expected);
    });
    assert!(matches!(
        pending.wait(Wait::Immediate),
        Err(Error::WorkerStopped)
    ));
}

#[test]
fn a_peer_that_leaves_ends_the_drain_after_its_last_frame() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let (mut worker, events) = full_client(connecting);
    let sender = worker.sender();
    let accepted = [(); 3].map(|()| sender.submit_lossless(b"next").unwrap());
    std::thread::scope(|scope| {
        let draining = scope.spawn(|| worker.stop_after_drain(Wait::Infinite));
        wait_for_drain(&sender);
        session.try_send(b"BYE!").unwrap();
        drop(session);
        let expected = DrainOutcome {
            sent: 0,
            cancelled: 3,
        };
        assert_eq!(draining.join().unwrap().unwrap(), expected);
    });
    assert_eq!([next(&events), next(&events)], ["BYE!", "Graceful"]);
    for completion in accepted {
        assert!(matches!(
            completion.wait(Wait::Immediate),
            Err(Error::Disconnected(DisconnectReason::Graceful))
        ));
    }
}

/// Один проход: ушло всё, чему хватило места, и ни одного ожидания. Обработчик
/// держит worker, поэтому к началу досылки не исполнено ничего.
#[test]
fn an_immediate_drain_is_one_pass_over_the_queue() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(40).unwrap();
    let _session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let (mut worker, _events, release) = gated_client(client);
    let sender = worker.sender();
    // Больше одной пачки: проход не кончается вместе с ней.
    let accepted: Vec<_> = (0..40)
        .map(|_| sender.submit_lossless(b"next").unwrap())
        .collect();
    let refused = sender.submit_try_send(b"more").unwrap();
    let blocked = [(); 2].map(|()| sender.submit_lossless(b"last").unwrap());
    let outcome = std::thread::scope(|scope| {
        let draining = scope.spawn(|| worker.stop_after_drain(Wait::Immediate));
        wait_for_drain(&sender);
        release.send(()).unwrap();
        draining.join().unwrap().unwrap()
    });
    // Отказ try — собственный исход команды, а не отмена.
    let expected = DrainOutcome {
        sent: 40,
        cancelled: 2,
    };
    assert_eq!(outcome, expected);
    for completion in accepted {
        completion.wait(Wait::Immediate).unwrap();
    }
    assert!(matches!(refused.wait(Wait::Immediate), Err(Error::Full)));
    for completion in blocked {
        assert!(matches!(
            completion.wait(Wait::Immediate),
            Err(Error::WorkerStopped)
        ));
    }
}

#[test]
fn drain_from_a_callback_is_refused_like_stop() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(8).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let owner = Arc::new(std::sync::Mutex::new(None::<ClientWorker>));
    let callback_owner = owner.clone();
    let (result_tx, results) = mpsc::channel();
    let worker = ClientWorker::spawn(client, QueueLimits::default(), move |_, event| {
        if matches!(event, ClientEvent::Message { .. }) {
            let mut owner = callback_owner.lock().unwrap();
            let result = owner.as_mut().unwrap().stop_after_drain(Wait::Infinite);
            result_tx.send(result).unwrap();
        }
    })
    .unwrap();
    *owner.lock().unwrap() = Some(worker);
    session.try_send(b"stop").unwrap();
    let result = results.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(result, Err(Error::WouldDeadlock)), "{result:?}");
    // Досылка запрошена, а поток остался у владельца.
    let mut worker = owner.lock().unwrap().take().unwrap();
    worker.stop().unwrap();
}

#[test]
fn completion_survives_a_timed_out_wait() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    let (own_tx, own_rx) = mpsc::channel();
    let mut worker = ClientWorker::spawn(client, QueueLimits::default(), move |sender, event| {
        if let ClientEvent::Connected { .. } = event {
            let own = sender.submit_lossless(b"next").unwrap();
            assert!(matches!(
                own.result_timeout(Wait::Immediate),
                Err(Error::WouldDeadlock)
            ));
            own_tx.send(own).unwrap();
        }
    })
    .unwrap();
    let completion = own_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    for _ in 0..2 {
        assert_eq!(completion.result_timeout(Wait::Immediate).unwrap(), None);
    }
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(
        completion.result_timeout(finite()).unwrap(),
        Some(Sent { overwritten: 0 })
    );
    let refused = worker.sender().submit_try_send(b"lost").unwrap();
    assert!(matches!(refused.result_timeout(finite()), Err(Error::Full)));
    let cancelled = worker.sender().submit_lossless(b"late").unwrap();
    worker.stop().unwrap();
    assert!(matches!(
        cancelled.result_timeout(finite()),
        Err(Error::WorkerStopped)
    ));
}

/// Остановка, когда четыре отправителя не прекращают ставить команды, а пир —
/// присылать кадры. Подтверждённое доставлено, у каждой команды есть исход.
#[test]
fn stop_under_load_leaves_no_command_without_an_outcome() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(16).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let client = connecting.join().unwrap().unwrap();
    let (busy_tx, busy) = mpsc::channel();
    let mut frames = 0;
    let mut worker = ClientWorker::spawn(
        client,
        QueueLimits {
            commands: 64,
            bytes: 4096,
        },
        move |_, event| {
            if let ClientEvent::Message { .. } = event {
                frames += 1;
                if frames == 200 {
                    busy_tx.send(()).unwrap();
                }
            }
        },
    )
    .unwrap();
    let (served_tx, served) = mpsc::channel();
    std::thread::scope(|scope| {
        let peer = scope.spawn(move || {
            let mut bytes = [0; 1024];
            let mut received = 0;
            loop {
                match session.try_send(b"load") {
                    Ok(()) | Err(Error::Full | Error::SendClosed | Error::Disconnected(_)) => {}
                    Err(error) => panic!("{error:?}"),
                }
                match session.receive_into(&mut bytes) {
                    Ok(_) => {
                        received += 1;
                        if received == 50 {
                            served_tx.send(()).unwrap();
                        }
                    }
                    // Уход клиента Session замечает только в ожидании.
                    Err(Error::Empty) => match session.wait_readable(finite(), None) {
                        Ok(()) => {}
                        Err(Error::Disconnected(_)) => break received,
                        Err(error) => panic!("{error:?}"),
                    },
                    Err(Error::Disconnected(_)) => break received,
                    Err(error) => panic!("{error:?}"),
                }
            }
        });
        let senders: Vec<_> = (0..4)
            .map(|_| {
                let sender = worker.sender();
                scope.spawn(move || {
                    let mut accepted = Vec::new();
                    loop {
                        match sender.submit_lossless(b"data") {
                            Ok(completion) => accepted.push(completion),
                            Err(Error::Full) => std::thread::yield_now(),
                            Err(Error::WorkerStopped) => break accepted,
                            Err(error) => panic!("{error:?}"),
                        }
                    }
                })
            })
            .collect();
        for event in [&busy, &served] {
            event.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        worker.stop().unwrap();
        let mut delivered = 0;
        for sender in senders {
            for completion in sender.join().unwrap() {
                match completion.result_timeout(Wait::Immediate) {
                    Ok(Some(_)) => delivered += 1,
                    Err(Error::WorkerStopped) => {}
                    other => panic!("после stop исход известен: {other:?}"),
                }
            }
        }
        assert_eq!(peer.join().unwrap(), delivered);
    });
}

#[test]
fn taken_commands_are_cancelled_before_the_disconnect_is_reported() {
    let _deadline = Deadline::start();
    let (mut server, connecting) = listener(1).unwrap();
    let session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    let (start, started) = mpsc::channel::<()>();
    let (ended_tx, ended) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let mut worker = ClientWorker::spawn(
        client,
        QueueLimits::default(),
        move |_, event| match event {
            // Все команды окажутся в одной забранной пачке.
            ClientEvent::Connected { .. } => {
                started.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            ClientEvent::Disconnected { .. } => {
                ended_tx.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            _ => {}
        },
    )
    .unwrap();
    let completions = [(); 3].map(|()| worker.sender().submit_lossless(b"next").unwrap());
    start.send(()).unwrap();
    drop(session);
    ended.recv_timeout(Duration::from_secs(5)).unwrap();
    // Обработчик ещё не вернулся, а исход каждой команды уже известен.
    for completion in &completions {
        let outcome = completion.result_timeout(Wait::Immediate);
        assert!(
            matches!(
                outcome,
                Err(Error::Disconnected(DisconnectReason::Graceful))
            ),
            "{outcome:?}"
        );
    }
    release.send(()).unwrap();
    worker.stop().unwrap();
}
