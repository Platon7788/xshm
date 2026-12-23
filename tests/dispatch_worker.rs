//! Очередь команд и stop/join проверяются с настоящим C-диспетчером.
#[path = "common/bomb.rs"]
mod bomb;
mod common;
use bomb::{Bomb, without_panic};
use common::Deadline;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use xshm::{
    Client, DispatchClientOptions, DispatchEvent, DispatchOptions, DispatchServer, DispatchWorker,
    Error, QueueLimits, Wait,
};

fn name() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "xshm_worker_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
fn options() -> DispatchOptions {
    DispatchOptions {
        max_clients: 1,
        ..DispatchOptions::default()
    }
}
const fn finite() -> Wait {
    Wait::For(Duration::from_secs(5))
}
fn connect(lobby: &str) -> xshm::Result<Client> {
    Client::connect_dispatch(lobby, 7, "worker", DispatchClientOptions::default(), None)
        .map(|(client, _)| client)
}

#[test]
fn worker_confirms_delivery_and_callback_can_submit_without_self_deadlock() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (connected_tx, connected_rx) = mpsc::channel();
    let (callback_tx, callback_rx) = mpsc::channel();
    let mut worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits::default(),
        move |sender, event| match event {
            DispatchEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchEvent::Message { peer, data, .. } => {
                let completion = sender.submit_try_send(&peer, data).unwrap();
                assert!(matches!(completion.wait(), Err(Error::WouldDeadlock)));
                callback_tx.send(()).unwrap();
            }
            _ => {}
        },
    )
    .unwrap();
    let sender = worker.sender();
    let mut client = connect(&lobby).unwrap();
    let peer = connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    sender
        .submit_try_send_owned(&peer, b"push".to_vec())
        .unwrap()
        .wait()
        .unwrap();
    client.wait_readable(finite(), None).unwrap();
    let mut buffer = [0; 4];
    assert_eq!(client.receive_into(&mut buffer).unwrap(), 4);
    assert_eq!(&buffer, b"push");
    client.try_send(b"echo").unwrap();
    callback_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    client.wait_readable(finite(), None).unwrap();
    assert_eq!(client.receive_into(&mut buffer).unwrap(), 4);
    assert_eq!(&buffer, b"echo");
    sender.submit_disconnect(&peer).unwrap().wait().unwrap();
    assert!(matches!(
        client.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    worker.stop().unwrap();
    worker.stop().unwrap();
    assert!(worker.is_stopped());
    assert!(matches!(
        sender.submit_try_send(&peer, b"late"),
        Err(Error::WorkerStopped)
    ));
}

#[test]
fn worker_queue_is_bounded_and_stop_cancels_pending_sends_without_overwriting() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (connected_tx, connected_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let mut worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits {
            commands: 2,
            bytes: 4,
        },
        move |_sender, event| match event {
            DispatchEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchEvent::Message { .. } => {
                entered_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            _ => {}
        },
    )
    .unwrap();
    let mut client = connect(&lobby).unwrap();
    let peer = connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    client.try_send(b"block").unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let sender = worker.sender();
    assert!(matches!(
        sender.submit_try_send(&peer, b"large"),
        Err(Error::Full)
    ));
    let first = sender.submit_try_send(&peer, b"aa").unwrap();
    let second = sender.submit_try_send(&peer, b"bb").unwrap();
    assert!(first.try_result().unwrap().is_none());
    assert!(matches!(
        sender.submit_try_send(&peer, b"c"),
        Err(Error::Full)
    ));
    assert!(matches!(sender.submit_disconnect(&peer), Err(Error::Full)));
    // Stop не требует свободной позиции в очереди и не блокируется callback.
    sender.request_stop().unwrap();
    resume_tx.send(()).unwrap();
    worker.stop().unwrap();
    assert!(matches!(first.wait(), Err(Error::WorkerStopped)));
    assert!(matches!(second.wait(), Err(Error::WorkerStopped)));
    // Ни одна отложенная отправка не попала в канал после запроса stop.
    assert!(matches!(
        client.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
}

#[test]
fn worker_drop_waits_for_running_callback_and_closes_external_sender() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (connected_tx, connected_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let returned = Arc::new(AtomicBool::new(false));
    let at_return = returned.clone();
    let worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits::default(),
        move |_sender, event| match event {
            DispatchEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchEvent::Message { .. } => {
                entered_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                at_return.store(true, Ordering::Release);
            }
            _ => {}
        },
    )
    .unwrap();
    let mut client = connect(&lobby).unwrap();
    let peer = connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let sender = worker.sender();
    client.try_send(b"block").unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let dropping = std::thread::spawn(move || {
        drop(worker);
        returned.load(Ordering::Acquire)
    });
    // Drop уже запросил остановку, а callback ещё не отпущен.
    while !matches!(
        sender.submit_try_send(&peer, b"probe"),
        Err(Error::WorkerStopped)
    ) {
        std::thread::yield_now();
    }
    resume_tx.send(()).unwrap();
    assert!(dropping.join().unwrap(), "Drop вернулся раньше callback");
    assert!(matches!(
        sender.submit_try_send(&peer, b"late"),
        Err(Error::WorkerStopped)
    ));
    assert!(matches!(
        client.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
}

#[test]
#[cfg(panic = "unwind")]
fn worker_panic_closes_queue_and_is_reported_on_every_stop() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (connected_tx, connected_rx) = mpsc::channel();
    let mut worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits::default(),
        move |_sender, event| {
            if let DispatchEvent::Connected { peer, .. } = event {
                connected_tx.send(peer).unwrap();
                panic!("ошибка обработчика worker");
            }
        },
    )
    .unwrap();
    let mut client = connect(&lobby).unwrap();
    let peer = connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let sender = worker.sender();
    assert!(matches!(
        client.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    for _ in 0..2 {
        assert!(
            matches!(worker.stop(), Err(Error::WorkerFailed(error)) if matches!(error.as_ref(), Error::WorkerPanicked))
        );
    }
    assert!(matches!(
        sender.submit_try_send(&peer, b"late"),
        Err(Error::WorkerStopped)
    ));
}

#[test]
fn worker_start_reports_bind_failure_synchronously_and_validates_limits() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut first =
        DispatchWorker::start(&lobby, options(), QueueLimits::default(), |_, _| {}).unwrap();
    assert!(matches!(
        DispatchWorker::start(&lobby, options(), QueueLimits::default(), |_, _| {}),
        Err(Error::NameCollision)
    ));
    let invalid = QueueLimits {
        commands: 0,
        ..QueueLimits::default()
    };
    assert!(matches!(
        DispatchWorker::start(&name(), options(), invalid, |_, _| {}),
        Err(Error::InvalidConfig)
    ));
    first.stop().unwrap();
    let mut next =
        DispatchWorker::start(&lobby, options(), QueueLimits::default(), |_, _| {}).unwrap();
    next.stop().unwrap();
}

#[test]
fn worker_owner_can_be_dropped_in_its_callback_without_self_join() {
    let _deadline = Deadline::start();
    let lobby = name();
    let owner = Arc::new(std::sync::Mutex::new(None::<DispatchWorker>));
    let callback_owner = owner.clone();
    let (connected_tx, connected_rx) = mpsc::channel();
    let (dropped_tx, dropped_rx) = mpsc::channel();
    let worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits::default(),
        move |_sender, event| {
            match event {
                DispatchEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
                DispatchEvent::Message { .. } => {
                    let worker = callback_owner.lock().unwrap().take().unwrap();
                    drop(worker); // запрос stop без попытки join самого себя
                    dropped_tx.send(()).unwrap();
                }
                _ => {}
            }
        },
    )
    .unwrap();
    let sender = worker.sender();
    *owner.lock().unwrap() = Some(worker);
    let mut client = connect(&lobby).unwrap();
    let peer = connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    client.try_send(b"drop owner").unwrap();
    dropped_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        client.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    assert!(owner.lock().unwrap().is_none());
    assert!(matches!(
        sender.submit_try_send(&peer, b"late"),
        Err(Error::WorkerStopped)
    ));
}

#[test]
#[cfg(panic = "unwind")]
fn worker_reports_admission_failure_once_and_returns_the_same_error_from_stop() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (event_tx, event_rx) = mpsc::channel();
    let same_lobby = lobby.clone();
    let (client_gone, gone) = mpsc::channel::<()>();
    let mut worker = DispatchWorker::start_with_admission(
        &lobby,
        options(),
        QueueLimits::default(),
        |_| panic!("ошибка допуска"),
        move |sender, event| {
            // К последнему событию закрыты и очередь, и сервер.
            let failed = match event {
                DispatchEvent::Failed { error } => Some(error),
                _ => None,
            };
            // Объекты лобби держит и отказанный клиент, пока connect не вернулся.
            gone.recv_timeout(Duration::from_secs(5)).unwrap();
            let rebound = DispatchServer::bind(&same_lobby, options()).map(drop);
            event_tx
                .send((failed, sender.is_stopped(), rebound))
                .unwrap();
        },
    )
    .unwrap();
    let sender = worker.sender();
    assert!(!sender.is_stopped());
    assert!(matches!(connect(&lobby), Err(Error::Rejected)));
    client_gone.send(()).unwrap();
    let (failed, closed, rebound) = event_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let failed = failed.expect("единственное событие — Failed");
    assert!(matches!(failed.as_ref(), Error::AdmissionPanicked));
    assert!(closed);
    rebound.expect("прежний сервер освобождён до Failed");
    for _ in 0..2 {
        assert!(
            matches!(worker.stop(), Err(Error::WorkerFailed(error)) if Arc::ptr_eq(&error, &failed))
        );
    }
    assert!(sender.is_stopped());
    // Обработчик освобождён вместе с потоком: после Failed событий не было.
    assert!(matches!(
        event_rx.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

/// Обработчик держит первый кадр, пока копятся `frames` кадров и команды;
/// возвращает для каждого кадра число уже исполненных команд.
fn commands_done_at_each_frame(frames: usize, commands: usize) -> Vec<usize> {
    let lobby = name();
    let (connected_tx, connected_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel::<Vec<xshm::CommandCompletion>>();
    let (seen_tx, seen_rx) = mpsc::channel();
    let mut completions = None::<Vec<xshm::CommandCompletion>>;
    let mut done = 0;
    let mut worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits::default(),
        move |_, event| match event {
            DispatchEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchEvent::Message { .. } => {
                let completions = completions.get_or_insert_with(|| {
                    entered_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(5)).unwrap()
                });
                while completions
                    .get(done)
                    .is_some_and(|c| c.try_result().unwrap().is_some())
                {
                    done += 1;
                }
                seen_tx.send(done).unwrap();
            }
            _ => {}
        },
    )
    .unwrap();
    let sender = worker.sender();
    let mut client = connect(&lobby).unwrap();
    let peer = connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    client.try_send(b"hold").unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    for _ in 0..frames {
        client.try_send(b"data").unwrap();
    }
    let completions = (0..commands)
        .map(|_| sender.submit_overwriting(&peer, b"push").unwrap())
        .collect();
    resume_tx.send(completions).unwrap();
    let seen = (0..=frames)
        .map(|_| seen_rx.recv_timeout(Duration::from_secs(5)).unwrap())
        .collect();
    worker.stop().unwrap();
    seen
}

#[test]
fn queued_commands_and_waiting_frames_share_the_worker() {
    let _deadline = Deadline::start();
    // Много команд: 32 кадра проходят не более чем за две пачки команд.
    let seen = commands_done_at_each_frame(32, 320);
    assert!(seen[32] <= 64, "приём голодает: {seen:?}");
    // Много кадров: 64 команды исполняются в пределах двух пачек кадров.
    let seen = commands_done_at_each_frame(160, 64);
    assert_eq!(seen[96], 64, "отправка голодает: {seen:?}");
}

#[test]
fn stop_requested_in_a_callback_ends_the_batch_of_waiting_frames() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let messages = Arc::new(AtomicU32::new(0));
    let observed = messages.clone();
    let mut worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits::default(),
        move |sender, event| {
            if let DispatchEvent::Message { .. } = event {
                observed.fetch_add(1, Ordering::Relaxed);
                entered_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                sender.request_stop().unwrap();
            }
        },
    )
    .unwrap();
    let mut client = connect(&lobby).unwrap();
    client.try_send(b"stop").unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    for _ in 0..8 {
        client.try_send(b"late").unwrap();
    }
    resume_tx.send(()).unwrap();
    worker.stop().unwrap();
    assert_eq!(messages.load(Ordering::Relaxed), 1);
}

#[test]
fn stop_requested_after_a_reply_in_the_same_callback_cancels_the_reply() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (reply_tx, reply_rx) = mpsc::channel();
    let mut worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits::default(),
        move |sender, event| {
            if let DispatchEvent::Message { peer, data, .. } = event {
                reply_tx
                    .send(sender.submit_try_send(&peer, data).unwrap())
                    .unwrap();
                sender.request_stop().unwrap();
            }
        },
    )
    .unwrap();
    let mut client = connect(&lobby).unwrap();
    client.try_send(b"echo").unwrap();
    let reply = reply_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(reply.wait(), Err(Error::WorkerStopped)));
    worker.stop().unwrap();
}

#[test]
fn stop_cancels_commands_the_worker_has_already_taken() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (connected_tx, connected_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let frames = Arc::new(AtomicU32::new(0));
    let counter = frames.clone();
    let mut worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits::default(),
        move |sender, event| match event {
            DispatchEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchEvent::Message { .. } => {
                let frame = counter.fetch_add(1, Ordering::Relaxed) + 1;
                if frame == 1 {
                    entered_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                // Первый кадр второй пачки: часть команд исполнена.
                if frame == 33 {
                    sender.request_stop().unwrap();
                    entered_tx.send(()).unwrap();
                }
            }
            _ => {}
        },
    )
    .unwrap();
    let sender = worker.sender();
    let mut client = connect(&lobby).unwrap();
    let peer = connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    client.try_send(b"hold").unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    for _ in 0..40 {
        client.try_send(b"data").unwrap();
    }
    let mut completions: Vec<_> = (0..64)
        .map(|_| sender.submit_overwriting(&peer, b"push").unwrap())
        .collect();
    resume_tx.send(()).unwrap();
    for completion in completions.drain(..32) {
        completion.wait().unwrap();
    }
    // Остановку запрашивает обработчик: иначе число кадров зависело бы от того,
    // кто успел раньше.
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.stop().unwrap();
    for completion in completions {
        assert!(matches!(completion.wait(), Err(Error::WorkerStopped)));
    }
    // Забранные команды не дают worker уснуть, но и не мешают увидеть stop:
    // из ждавших в кольце кадров после запроса не доставлен ни один.
    assert_eq!(frames.load(Ordering::Relaxed), 33);
}

#[test]
fn replies_from_the_callback_do_not_pile_up_while_frames_are_waiting() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let (reply_tx, reply_rx) = mpsc::channel();
    let mut held = false;
    let mut worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits {
            commands: 3,
            bytes: 64,
        },
        move |sender, event| {
            if let DispatchEvent::Message { peer, data, .. } = event {
                if !std::mem::replace(&mut held, true) {
                    entered_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                for _ in 0..3 {
                    reply_tx
                        .send(sender.submit_try_send(&peer, data).is_ok())
                        .unwrap();
                }
            }
        },
    )
    .unwrap();
    let mut client = connect(&lobby).unwrap();
    for n in 0..64 {
        client.try_send(b"echo").unwrap();
        if n == 0 {
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
    resume_tx.send(()).unwrap();
    let accepted = (0..64 * 3)
        .filter(|_| reply_rx.recv_timeout(Duration::from_secs(5)).unwrap())
        .count();
    assert_eq!(accepted, 64 * 3);
    worker.stop().unwrap();
}

#[test]
fn worker_reports_transport_full_without_losing_the_previous_frame() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (connected_tx, connected_rx) = mpsc::channel();
    let mut config = options();
    config.channel.layout.s2c = xshm::RingConfig {
        capacity: 4096,
        max_messages: 1,
        max_message_size: 1024,
    };
    let mut worker = DispatchWorker::start(
        &lobby,
        config,
        QueueLimits::default(),
        move |_sender, event| {
            if let DispatchEvent::Connected { peer, .. } = event {
                connected_tx.send(peer).unwrap();
            }
        },
    )
    .unwrap();
    let mut client = connect(&lobby).unwrap();
    let peer = connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let sender = worker.sender();
    sender
        .submit_try_send(&peer, b"one!")
        .unwrap()
        .wait()
        .unwrap();
    assert!(matches!(
        sender.submit_try_send(&peer, b"two!").unwrap().wait(),
        Err(Error::Full)
    ));
    let mut bytes = [0; 4];
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"one!");
    sender
        .submit_try_send(&peer, b"next")
        .unwrap()
        .wait()
        .unwrap();
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"next");
    worker.stop().unwrap();
}

#[test]
#[cfg(panic = "unwind")]
fn a_panic_payload_that_panics_in_drop_does_not_escape_the_owner() {
    let _deadline = Deadline::start();
    let lobby = name();
    let start = || {
        DispatchWorker::start(&lobby, options(), QueueLimits::default(), |_, event| {
            if matches!(event, DispatchEvent::Connected { .. }) {
                std::panic::panic_any(Bomb(2));
            }
        })
    };
    let mut worker = start().unwrap();
    let mut client = connect(&lobby).unwrap();
    assert!(matches!(
        client.wait_readable(finite(), None),
        Err(Error::Disconnected(_))
    ));
    for _ in 0..2 {
        assert!(
            matches!(without_panic(|| worker.stop()), Err(Error::WorkerFailed(error)) if matches!(error.as_ref(), Error::WorkerPanicked))
        );
    }
    drop(client);
    // Паника до старта worker: ту же нагрузку получает start.
    xshm::set_thread_start_hook(Some(|| std::panic::panic_any(Bomb(2))));
    let result = without_panic(start);
    xshm::set_thread_start_hook(None);
    assert!(matches!(result, Err(Error::WorkerPanicked)));
}

/// Остановка, когда отправители не прекращают ставить команды двум клиентам, а
/// те — присылать кадры. Подтверждённое доставлено, исход есть у каждой команды.
#[test]
fn stop_under_load_leaves_no_command_without_an_outcome() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (peer_tx, peers) = mpsc::channel();
    let (busy_tx, busy) = mpsc::channel();
    let mut frames = 0;
    let mut opts = options();
    opts.max_clients = 2;
    let limits = QueueLimits {
        commands: 64,
        bytes: 4096,
    };
    let mut worker = DispatchWorker::start(&lobby, opts, limits, move |_, event| match event {
        DispatchEvent::Connected { peer, .. } => peer_tx.send(peer).unwrap(),
        DispatchEvent::Message { .. } => {
            frames += 1;
            if frames == 200 {
                busy_tx.send(()).unwrap();
            }
        }
        _ => {}
    })
    .unwrap();
    let clients = [(); 2].map(|()| {
        let client = connect(&lobby).unwrap();
        (client, peers.recv_timeout(Duration::from_secs(5)).unwrap())
    });
    std::thread::scope(|scope| {
        let mut sessions = Vec::new();
        let (served_tx, served) = mpsc::channel();
        for (mut client, peer) in clients {
            let served_tx = served_tx.clone();
            let reading = scope.spawn(move || {
                let mut bytes = vec![0; 65535];
                let mut received = 0;
                loop {
                    match client.try_send(b"load") {
                        Ok(()) | Err(Error::Full | Error::Disconnected(_)) => {}
                        Err(error) => panic!("{error:?}"),
                    }
                    match client.receive_into(&mut bytes) {
                        Ok(_) => {
                            received += 1;
                            if received == 50 {
                                served_tx.send(()).unwrap();
                            }
                        }
                        Err(Error::Empty) => std::thread::yield_now(),
                        Err(Error::Disconnected(_)) => break received,
                        Err(error) => panic!("{error:?}"),
                    }
                }
            });
            let senders = [(); 2].map(|()| {
                let (sender, peer) = (worker.sender(), peer.clone());
                scope.spawn(move || {
                    let mut accepted = Vec::new();
                    loop {
                        match sender.submit_try_send(&peer, b"data") {
                            Ok(completion) => accepted.push(completion),
                            Err(Error::Full) => std::thread::yield_now(),
                            Err(Error::WorkerStopped) => break accepted,
                            Err(error) => panic!("{error:?}"),
                        }
                    }
                })
            });
            sessions.push((reading, senders));
        }
        for event in [&busy, &served, &served] {
            event.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        worker.stop().unwrap();
        for (reading, senders) in sessions {
            let mut delivered = 0;
            for completion in senders.into_iter().flat_map(|s| s.join().unwrap()) {
                match completion.result_timeout(Duration::ZERO) {
                    Ok(Some(())) => delivered += 1,
                    Err(Error::WorkerStopped | Error::Full) => {}
                    other => panic!("после stop исход известен: {other:?}"),
                }
            }
            assert_eq!(reading.join().unwrap(), delivered);
        }
    });
}
