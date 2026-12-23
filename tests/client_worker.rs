//! Один C-владелец принимает данные, даже когда исходящее кольцо заполнено.
mod common;
use common::Deadline;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;
use xshm::{
    ChannelConfig, Client, ClientEvent, ClientWorker, Error, QueueLimits, Result, RingConfig,
    Server, Wait,
};

const fn finite() -> Wait {
    Wait::For(Duration::from_secs(5))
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
    let client = std::thread::spawn(move || Client::connect(&channel, finite(), None));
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
    pending.wait().unwrap();
    session.wait_readable(finite(), None).unwrap();
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"next");
    sender.submit_lossless(b"done").unwrap().wait().unwrap();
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
        .wait()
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
    assert!(matches!(pending.wait(), Err(Error::WorkerStopped)));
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
        if let ClientEvent::Writable { payload_len } = event {
            writable_tx.send(payload_len).unwrap();
        }
    })
    .unwrap();
    assert!(matches!(
        worker.sender().submit_try_send(b"lost").unwrap().wait(),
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
        .wait()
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
        completion.wait().unwrap();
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
    assert!(matches!(completion.wait(), Err(Error::Disconnected(_))));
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
    assert!(matches!(pending.unwrap().wait(), Err(Error::WorkerStopped)));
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
        .wait()
        .unwrap();
    // Принятие очередью ещё не означает успех C: кольцо уже заполнено.
    let full = sender.submit_try_send_owned(b"second".to_vec()).unwrap();
    assert!(matches!(full.wait(), Err(Error::Full)));
    sender
        .submit_overwriting_owned(b"latest".to_vec())
        .unwrap()
        .wait()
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
            ClientEvent::Writable { payload_len } => format!("writable {payload_len}"),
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
        worker.sender().submit_try_send(b"push").unwrap();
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
    assert!(matches!(large.wait(), Err(Error::Full)));
    assert!(matches!(small.wait(), Err(Error::Full)));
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
    assert!(matches!(refused.wait(), Err(Error::Full)));
    assert_eq!(next(&events), "queue");
    // Места хватает только на 9 байт: их успех ничего не говорит о 1000.
    let mut bytes = [0; 1024];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 56);
    sender.submit_try_send(&[4; 9]).unwrap().wait().unwrap();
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
            ClientEvent::Writable { payload_len } => {
                event_tx.send(format!("writable {payload_len}")).unwrap();
            }
            ClientEvent::Message { .. } => event_tx.send("message".to_owned()).unwrap(),
            _ => {}
        },
    )
    .unwrap();
    let (a, b) = (worker.sender(), worker.sender());
    let refused = a.submit_try_send(b"aaaa").unwrap();
    assert!(matches!(refused.wait(), Err(Error::Full)));
    assert_eq!(next(&event_rx), "queue");
    // Обработчик держит worker: место освобождается, но ожидания ещё не было.
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    let sent = b.submit_try_send(b"bbbb").unwrap();
    release.send(()).unwrap();
    sent.wait().unwrap();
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
    sender.submit_try_send(b"lost").unwrap();
    let replaced = sender.submit_overwriting(b"over").unwrap();
    release.send(()).unwrap();
    replaced.wait().unwrap();
    assert_eq!([next(&events), next(&events)], ["queue", "queue"]);
    session.try_send(b"mark").unwrap();
    assert_eq!(next(&events), "message");
    let mut bytes = [0; 4];
    assert_eq!(session.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"over");
    assert_eq!(next(&events), "writable 4");
    worker.stop().unwrap();
}

/// Отображение секции канала: порча кольца пиром воспроизводится по-настоящему.
struct Segment(*mut std::ffi::c_void);
#[link(name = "kernel32")]
// SAFETY: стандартные Windows ABI-сигнатуры, только для этого теста.
unsafe extern "system" {
    fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> *mut std::ffi::c_void;
    fn MapViewOfFile(
        section: *mut std::ffi::c_void,
        access: u32,
        high: u32,
        low: u32,
        len: usize,
    ) -> *mut std::ffi::c_void;
    fn UnmapViewOfFile(view: *const std::ffi::c_void) -> i32;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
}
impl Segment {
    // Смещения из docs/xipc.md. Каждое сверяется с известным значением до
    // порчи: ошибка в смещении — явный провал теста, а не чужая запись.
    const MAGIC: usize = 0;
    const VERSION: usize = 4;
    /// Описатели колец: смещение, ёмкость, пределы числа и длины сообщений.
    const S2C: usize = 72;
    const C2S: usize = 88;
    /// Поля заголовка кольца; данные начинаются через 64 байта от него.
    const WRITE_POS: usize = 0;
    const SPACE_WAITER: usize = 28;
    /// Кадр с 4 байтами данных вместе с заголовком.
    const FRAME: u32 = 16;
    fn open(name: &str) -> Self {
        const READ_WRITE: u32 = 6;
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: имя завершено нулём и живёт до возврата.
        let section = unsafe { OpenFileMappingW(READ_WRITE, 0, name.as_ptr()) };
        assert!(!section.is_null());
        // SAFETY: section только что открыт с этими правами.
        let view = unsafe { MapViewOfFile(section, READ_WRITE, 0, 0, 0) };
        // SAFETY: дескриптор больше не нужен, отображение держит секцию само.
        unsafe { CloseHandle(section) };
        assert!(!view.is_null());
        Self(view)
    }
    fn word(&self, offset: usize) -> &AtomicU32 {
        // SAFETY: смещения заголовков лежат внутри отображённой секции.
        let word = unsafe { self.0.byte_add(offset) };
        // SAFETY: слово выровнено на 4 и доступно, пока жив self; доступ атомарный.
        unsafe { &*word.cast::<AtomicU32>() }
    }
    fn load(&self, offset: usize) -> u32 {
        self.word(offset).load(Ordering::Acquire)
    }
    fn ring(&self, descriptor: usize, field: usize) -> &AtomicU32 {
        self.word(self.load(descriptor) as usize + field)
    }
    /// Сегмент устроен так, как считает тест: до этого ring вызывать нельзя.
    fn verify(&self, layout: &xshm::Layout) {
        assert_eq!(self.load(Self::MAGIC), 0x5853_484D, "magic");
        assert_eq!(self.load(Self::VERSION), 0x0002_0000, "version");
        let c2s_offset = 128 + 64 + layout.s2c.capacity;
        for (name, descriptor, offset, ring) in [
            ("s2c", Self::S2C, 128, layout.s2c),
            ("c2s", Self::C2S, c2s_offset, layout.c2s),
        ] {
            let actual = [0, 4, 8, 12].map(|field| self.load(descriptor + field));
            let expected = [
                offset,
                ring.capacity,
                ring.max_messages,
                ring.max_message_size,
            ];
            assert_eq!(actual, expected, "описатель {name}");
        }
    }
}
impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: адрес получен от MapViewOfFile, ссылок на него уже нет.
        unsafe { UnmapViewOfFile(self.0) };
    }
}

/// Lossless-команда ждёт места, когда портится кольцо `descriptor`: она
/// получает ту же ошибку, что Failed и stop, а не WorkerStopped.
fn corruption_while_lossless_waits(descriptor: usize) {
    let (name, mut server, connecting) = named_listener(1).unwrap();
    let mut session = server.accept(finite(), None).unwrap();
    let mut client = connecting.join().unwrap().unwrap();
    client.try_send(b"full").unwrap();
    let segment = Segment::open(&name);
    segment.verify(&client.layout().unwrap());
    let waiter = segment.ring(Segment::C2S, Segment::SPACE_WAITER);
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
            ClientEvent::Failed { error } => failed_tx.send(error).unwrap(),
            _ => {}
        },
    )
    .unwrap();
    let pending = worker.sender().submit_lossless(b"next").unwrap();
    let queued = worker.sender().submit_lossless(b"last").unwrap();
    // Ядро публикует ожидающего места, когда worker уже спит с командой.
    let started = std::time::Instant::now();
    while waiter.load(Ordering::Acquire) == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "SPACE_WAITER не опубликован: неверное смещение или worker не ждёт места"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        waiter.load(Ordering::Acquire),
        Segment::FRAME,
        "нужное место"
    );
    session.try_send(b"ping").unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Прочитан один кадр из двух: позиции записи и чтения различимы.
    session.try_send(b"more").unwrap();
    for (ring, written) in [(Segment::C2S, 1), (Segment::S2C, 2)] {
        assert_eq!(
            segment
                .ring(ring, Segment::WRITE_POS)
                .load(Ordering::Acquire),
            written * Segment::FRAME,
            "write_pos кольца {ring}"
        );
    }
    segment
        .ring(descriptor, Segment::WRITE_POS)
        .store(0x7FFF_FFF1, Ordering::Release);
    release.send(()).unwrap();
    let failed = failed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(failed.as_ref(), Error::Corrupted));
    let result = pending.wait();
    assert!(
        matches!(&result, Err(Error::WorkerFailed(error)) if Arc::ptr_eq(error, &failed)),
        "{result:?}"
    );
    // До этой команды очередь не дошла: её судьба — обычная отмена.
    assert!(matches!(queued.wait(), Err(Error::WorkerStopped)));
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
    assert!(matches!(refused.wait(), Err(Error::Full)));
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
    sent.wait().unwrap();
    for completion in late {
        assert!(matches!(completion.wait(), Err(Error::WorkerStopped)));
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
