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
    Client, ConnectBudget, DisconnectReason, DispatchClientOptions, DispatchOptions, DispatchPeer,
    DispatchSender, DispatchWorker, DispatchWorkerEvent, DrainOutcome, Error, QueueLimits, Sent,
    Wait, WhenFull,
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
    // Место ушедшего клиента worker освобождает не в тот же миг.
    let options = DispatchClientOptions {
        when_full: WhenFull::Wait,
        ..DispatchClientOptions::default()
    };
    let budget = ConnectBudget::For(Duration::from_secs(5));
    Client::connect_dispatch(lobby, 7, "worker", options, budget, None).map(|(client, _)| client)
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
            DispatchWorkerEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchWorkerEvent::Message { peer, data, .. } => {
                let completion = sender.submit_try_send(&peer, data).unwrap();
                assert!(matches!(
                    completion.wait(finite()),
                    Err(Error::WouldDeadlock)
                ));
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
        .wait(finite())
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
    sender
        .submit_disconnect(&peer)
        .unwrap()
        .wait(finite())
        .unwrap();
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
            DispatchWorkerEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchWorkerEvent::Message { .. } => {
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
    // У отключений свой счёт, с тем же пределом.
    let ends = [(); 2].map(|()| sender.submit_disconnect(&peer).unwrap());
    assert!(matches!(sender.submit_disconnect(&peer), Err(Error::Full)));
    // Stop не требует свободной позиции в очереди и не блокируется callback.
    sender.request_stop().unwrap();
    resume_tx.send(()).unwrap();
    worker.stop().unwrap();
    assert!(matches!(first.wait(finite()), Err(Error::WorkerStopped)));
    assert!(matches!(second.wait(finite()), Err(Error::WorkerStopped)));
    for end in ends {
        assert!(matches!(end.wait(finite()), Err(Error::WorkerStopped)));
    }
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
            DispatchWorkerEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchWorkerEvent::Message { .. } => {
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
            if let DispatchWorkerEvent::Connected { peer, .. } = event {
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
                DispatchWorkerEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
                DispatchWorkerEvent::Message { .. } => {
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
fn a_panicking_admission_does_not_stop_the_worker() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (event_tx, event_rx) = mpsc::channel();
    let mut first = true;
    let mut worker = DispatchWorker::start_with_admission(
        &lobby,
        options(),
        QueueLimits::default(),
        move |_| {
            assert!(!std::mem::take(&mut first), "ошибка допуска");
            true
        },
        move |_, event| {
            let served = match event {
                DispatchWorkerEvent::Fault {
                    client_id: None,
                    error: Error::Rejected,
                    registration: Some(client),
                } => {
                    assert_eq!(client.name, "worker");
                    false
                }
                DispatchWorkerEvent::Connected { .. } => true,
                _ => return,
            };
            event_tx.send(served).unwrap();
        },
    )
    .unwrap();
    assert!(matches!(connect(&lobby), Err(Error::Rejected)));
    assert!(!event_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    let client = connect(&lobby).unwrap();
    assert!(event_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    drop(client);
    worker.stop().unwrap();
}

/// Обработчик держит первый кадр, пока копятся `frames` кадров и команды;
/// возвращает для каждого кадра число уже исполненных команд.
fn commands_done_at_each_frame(frames: usize, commands: usize) -> Vec<usize> {
    let lobby = name();
    let (connected_tx, connected_rx) = mpsc::channel();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel::<Vec<xshm::CommandCompletion<Sent>>>();
    let (seen_tx, seen_rx) = mpsc::channel();
    let mut completions = None::<Vec<xshm::CommandCompletion<Sent>>>;
    let mut done = 0;
    let mut worker = DispatchWorker::start(
        &lobby,
        options(),
        QueueLimits::default(),
        move |_, event| match event {
            DispatchWorkerEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchWorkerEvent::Message { .. } => {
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
            if let DispatchWorkerEvent::Message { .. } = event {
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
            if let DispatchWorkerEvent::Message { peer, data, .. } = event {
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
    assert!(matches!(reply.wait(finite()), Err(Error::WorkerStopped)));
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
            DispatchWorkerEvent::Connected { peer, .. } => connected_tx.send(peer).unwrap(),
            DispatchWorkerEvent::Message { .. } => {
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
        completion.wait(finite()).unwrap();
    }
    // Остановку запрашивает обработчик: иначе число кадров зависело бы от того,
    // кто успел раньше.
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.stop().unwrap();
    for completion in completions {
        assert!(matches!(
            completion.wait(finite()),
            Err(Error::WorkerStopped)
        ));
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
            if let DispatchWorkerEvent::Message { peer, data, .. } = event {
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
            if let DispatchWorkerEvent::Connected { peer, .. } = event {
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
        .wait(finite())
        .unwrap();
    assert!(matches!(
        sender
            .submit_try_send(&peer, b"two!")
            .unwrap()
            .wait(finite()),
        Err(Error::Full)
    ));
    let mut bytes = [0; 4];
    assert_eq!(client.receive_into(&mut bytes).unwrap(), 4);
    assert_eq!(&bytes, b"one!");
    sender
        .submit_try_send(&peer, b"next")
        .unwrap()
        .wait(finite())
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
            if matches!(event, DispatchWorkerEvent::Connected { .. }) {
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
        DispatchWorkerEvent::Connected { peer, .. } => peer_tx.send(peer).unwrap(),
        DispatchWorkerEvent::Message { .. } => {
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
                        Ok(()) | Err(Error::Full | Error::SendClosed | Error::Disconnected(_)) => {}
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
                match completion.result_timeout(Wait::Immediate) {
                    Ok(Some(_)) => delivered += 1,
                    Err(Error::WorkerStopped | Error::Full) => {}
                    other => panic!("после stop исход известен: {other:?}"),
                }
            }
            assert_eq!(reading.join().unwrap(), delivered);
        }
    });
}

/// Worker с `N` клиентами, в кольцо каждого помещается `messages` сообщений.
/// События клиентов обработчик пишет строками: номер и сообщение либо причина.
struct Hall<const N: usize> {
    worker: DispatchWorker,
    clients: [(DispatchPeer, Client); N],
    events: mpsc::Receiver<(usize, String)>,
}
impl<const N: usize> Hall<N> {
    fn open(messages: u32, limits: QueueLimits) -> Self {
        let lobby = name();
        let mut config = options();
        config.max_clients = 2;
        config.channel.layout.s2c = xshm::RingConfig {
            capacity: 4096,
            max_messages: messages,
            max_message_size: 1024,
        };
        let (peer_tx, peers) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let mut known = Vec::<DispatchPeer>::new();
        let worker = DispatchWorker::start(&lobby, config, limits, move |_, event| {
            let (peer, text) = match event {
                DispatchWorkerEvent::Connected { peer, .. } => {
                    known.push(peer.clone());
                    peer_tx.send(peer).unwrap();
                    return;
                }
                DispatchWorkerEvent::Message { peer, data, .. } => {
                    (peer, String::from_utf8_lossy(data).into_owned())
                }
                DispatchWorkerEvent::Disconnected { peer, reason, .. } => {
                    (peer, format!("{reason:?}"))
                }
                _ => return,
            };
            let index = known.iter().position(|known| *known == peer).unwrap();
            event_tx.send((index, text)).unwrap();
        })
        .unwrap();
        let clients = [(); N].map(|()| {
            let client = connect(&lobby).unwrap();
            (peers.recv_timeout(Duration::from_secs(5)).unwrap(), client)
        });
        Self {
            worker,
            clients,
            events,
        }
    }
    fn event(&self) -> (usize, String) {
        self.events.recv_timeout(Duration::from_secs(5)).unwrap()
    }
}
fn receive(client: &mut Client) -> Vec<u8> {
    let mut bytes = [0; 1024];
    client.wait_readable(finite(), None).unwrap();
    let len = client.receive_into(&mut bytes).unwrap();
    bytes[..len].to_vec()
}
/// Дождаться, пока stop_after_drain закроет очередь для новых команд.
fn wait_for_drain(sender: &DispatchSender) {
    while !sender.is_stopped() {
        std::thread::yield_now();
    }
}

/// Полное кольцо одного клиента держит только его команды, и держит все.
#[test]
fn a_client_that_does_not_read_holds_up_only_itself() {
    let _deadline = Deadline::start();
    let limits = QueueLimits {
        commands: 3,
        bytes: 64,
    };
    let mut hall = Hall::<2>::open(1, limits);
    let sender = hall.worker.sender();
    let [(silent, first), (reading, second)] = &mut hall.clients;
    let send = |peer: &DispatchPeer, data: &[u8]| sender.submit_lossless(peer, data).unwrap();
    send(silent, b"full").wait(finite()).unwrap();
    let waiting = send(silent, b"next");
    for data in [b"one!", b"two!"] {
        send(reading, data).wait(finite()).unwrap();
        assert_eq!(receive(second), data);
    }
    assert_eq!(waiting.try_result().unwrap(), None);
    // За отложенной ждёт и try: иначе он обогнал бы её или получил Full.
    let behind = sender.submit_try_send(silent, b"last").unwrap();
    // Эта поставлена позже и уже исполнена: до behind очередь тоже дошла.
    send(reading, b"more").wait(finite()).unwrap();
    assert_eq!(behind.try_result().unwrap(), None);
    assert_eq!(receive(first), b"full");
    assert_eq!(receive(first), b"next");
    let sent = waiting.wait(finite()).unwrap();
    assert_eq!(sent, Sent { overwritten: 0 });
    // Кольцо на одно сообщение: своя попытка у try одна, и исход зависит от того,
    // успел ли клиент прочитать.
    match behind.wait(finite()) {
        Ok(_) => assert_eq!(receive(first), b"last"),
        Err(Error::Full) => {}
        Err(error) => panic!("{error:?}"),
    }
    hall.worker.stop().unwrap();
}

#[test]
fn commands_to_one_client_keep_their_order() {
    const COMMANDS: u32 = 1000;
    let _deadline = Deadline::start();
    let mut hall = Hall::<1>::open(16, QueueLimits::default());
    let sender = hall.worker.sender();
    let [(peer, client)] = &mut hall.clients;
    let completions: Vec<_> = (0..COMMANDS)
        .map(|n| {
            let data = n.to_le_bytes();
            if n % 3 == 1 {
                sender.submit_try_send(peer, &data).unwrap()
            } else {
                sender.submit_lossless(peer, &data).unwrap()
            }
        })
        .collect();
    let mut received = Vec::new();
    while received.last() != Some(&(COMMANDS - 1)) {
        let data = receive(client);
        received.push(u32::from_le_bytes(data.try_into().unwrap()));
    }
    // Пропадает только та try, которой в этом отказано.
    let mut expected = Vec::new();
    for (n, completion) in (0..COMMANDS).zip(completions) {
        match completion.wait(finite()) {
            Ok(_) => expected.push(n),
            Err(Error::Full) if n % 3 == 1 => {}
            Err(error) => panic!("{n}: {error:?}"),
        }
    }
    assert_eq!(received, expected);
    hall.worker.stop().unwrap();
}

#[test]
fn an_overwriting_command_tells_how_much_was_lost() {
    let _deadline = Deadline::start();
    let mut hall = Hall::<1>::open(1, QueueLimits::default());
    let sender = hall.worker.sender();
    let [(peer, client)] = &mut hall.clients;
    for (data, overwritten) in [(b"old!", 0), (b"new!", 1)] {
        let sent = sender.submit_overwriting(peer, data).unwrap();
        assert_eq!(sent.wait(finite()).unwrap(), Sent { overwritten });
    }
    assert_eq!(receive(client), b"new!");
    hall.worker.stop().unwrap();
}

/// Клиента, который не читает, можно отключить, не дожидаясь его, даже когда его
/// отложенные заняли всю очередь.
#[test]
fn a_disconnect_does_not_wait_behind_a_blocked_message() {
    let _deadline = Deadline::start();
    let limits = QueueLimits {
        commands: 2,
        bytes: 64,
    };
    let mut hall = Hall::<2>::open(1, limits);
    let sender = hall.worker.sender();
    let [peer, other] = [0, 1].map(|index: usize| hall.clients[index].0.clone());
    let send = |data: &[u8]| sender.submit_lossless(&peer, data).unwrap();
    send(b"full").wait(finite()).unwrap();
    let waiting = [send(b"next"), send(b"last")];
    // Отложенные занимают место, сколько бы ни ждали.
    let refused = sender.submit_lossless(&other, b"more");
    assert!(matches!(refused, Err(Error::Full)));
    sender
        .submit_disconnect(&peer)
        .unwrap()
        .wait(finite())
        .unwrap();
    assert_eq!(hall.event(), (0, "Local".to_owned()));
    for completion in waiting {
        // Исход известен раньше события.
        assert!(matches!(
            completion.wait(Wait::Immediate),
            Err(Error::Disconnected(DisconnectReason::Local))
        ));
    }
    let sent = sender.submit_lossless(&other, b"more").unwrap();
    sent.wait(finite()).unwrap();
    hall.worker.stop().unwrap();
}

/// Причину узнаёт и lossless, исполненная между уходом клиента и событием о нём:
/// обработчик ставит её сам, поэтому она исполняется раньше следующего события.
#[test]
fn a_message_to_a_client_already_gone_learns_the_reason() {
    let _deadline = Deadline::start();
    let lobby = name();
    let (entered_tx, entered) = mpsc::channel();
    let (gone_tx, gone) = mpsc::channel();
    let (sent_tx, sent) = mpsc::channel();
    let (ended_tx, ended) = mpsc::channel();
    let limits = QueueLimits::default();
    let mut worker =
        DispatchWorker::start(
            &lobby,
            options(),
            limits,
            move |sender, event| match event {
                DispatchWorkerEvent::Message { peer, .. } => {
                    entered_tx.send(()).unwrap();
                    gone.recv_timeout(Duration::from_secs(5)).unwrap();
                    let completion = sender.submit_lossless(&peer, b"late").unwrap();
                    sent_tx.send(completion).unwrap();
                }
                DispatchWorkerEvent::Disconnected { peer, .. } => ended_tx.send(peer).unwrap(),
                _ => {}
            },
        )
        .unwrap();
    let mut client = connect(&lobby).unwrap();
    client.try_send(b"hold").unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(client);
    gone_tx.send(()).unwrap();
    let completion = sent.recv_timeout(Duration::from_secs(5)).unwrap();
    let result = completion.wait(finite());
    assert!(
        matches!(result, Err(Error::Disconnected(DisconnectReason::Graceful))),
        "{result:?}"
    );
    // О нём уже сообщили: ждать больше нечего.
    let peer = ended.recv_timeout(Duration::from_secs(5)).unwrap();
    let late = worker.sender().submit_lossless(&peer, b"late").unwrap();
    let result = late.wait(finite());
    assert!(
        matches!(result, Err(Error::Disconnected(DisconnectReason::Unknown))),
        "{result:?}"
    );
    worker.stop().unwrap();
}

#[test]
fn a_client_that_leaves_names_the_reason_to_its_waiting_messages() {
    let _deadline = Deadline::start();
    let Hall {
        mut worker,
        clients: [(peer, mut client)],
        events,
    } = Hall::<1>::open(1, QueueLimits::default());
    let sender = worker.sender();
    let send = |data: &[u8]| sender.submit_lossless(&peer, data).unwrap();
    send(b"full").wait(finite()).unwrap();
    let waiting = [send(b"next"), send(b"last")];
    client.try_send(b"BYE!").unwrap();
    drop(client);
    for expected in ["BYE!", "Graceful"] {
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(event, (0, expected.to_owned()));
    }
    for completion in waiting {
        assert!(matches!(
            completion.wait(Wait::Immediate),
            Err(Error::Disconnected(DisconnectReason::Graceful))
        ));
    }
    worker.stop().unwrap();
}

/// Досылка идёт всем сразу: ушедший клиент остальных не держит.
#[test]
fn drain_serves_every_client_and_forgets_those_who_leave() {
    let _deadline = Deadline::start();
    let Hall {
        mut worker,
        clients: [(gone, leaving), (peer, mut client)],
        events,
    } = Hall::<2>::open(1, QueueLimits::default());
    let sender = worker.sender();
    let mut accepted = Vec::new();
    for to in [&gone, &peer] {
        let full = sender.submit_lossless(to, b"full").unwrap();
        full.wait(finite()).unwrap();
        for data in [b"one!", b"two!"] {
            accepted.push(sender.submit_lossless(to, data).unwrap());
        }
    }
    std::thread::scope(|scope| {
        let draining = scope.spawn(|| worker.stop_after_drain(Wait::Infinite));
        wait_for_drain(&sender);
        let data = b"late".to_vec();
        let pointer = data.as_ptr();
        let refused = sender.submit_lossless_owned(&peer, data).unwrap_err();
        assert!(matches!(refused.error, Error::WorkerStopped));
        assert_eq!(refused.data.as_ptr(), pointer);
        assert_eq!(accepted[3].try_result().unwrap(), None);
        // Обработчик при этом работает.
        client.try_send(b"ping").unwrap();
        let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(event, (1, "ping".to_owned()));
        drop(leaving);
        for data in [b"full", b"one!", b"two!"] {
            assert_eq!(receive(&mut client), data);
        }
        let expected = DrainOutcome {
            sent: 2,
            cancelled: 2,
        };
        assert_eq!(draining.join().unwrap().unwrap(), expected);
    });
    for (index, completion) in accepted.into_iter().enumerate() {
        let result = completion.wait(Wait::Immediate);
        if index < 2 {
            assert!(
                matches!(result, Err(Error::Disconnected(DisconnectReason::Graceful))),
                "{result:?}"
            );
        } else {
            result.unwrap();
        }
    }
    assert_eq!(
        worker.stop_after_drain(Wait::Infinite).unwrap(),
        DrainOutcome::default()
    );
}

#[test]
fn the_time_of_a_drain_is_one_for_all_clients() {
    let _deadline = Deadline::start();
    let mut hall = Hall::<2>::open(1, QueueLimits::default());
    let sender = hall.worker.sender();
    let mut accepted = Vec::new();
    for (peer, _) in &hall.clients {
        let full = sender.submit_lossless(peer, b"full").unwrap();
        full.wait(finite()).unwrap();
        accepted.push(sender.submit_lossless(peer, b"next").unwrap());
    }
    assert!(matches!(
        hall.worker.stop_after_drain(Wait::For(Duration::MAX)),
        Err(Error::TimeoutTooLarge)
    ));
    assert!(!sender.is_stopped());
    let limit = Duration::from_secs(1);
    let started = std::time::Instant::now();
    let outcome = hall.worker.stop_after_drain(Wait::For(limit)).unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed >= limit && elapsed < limit * 2, "{elapsed:?}");
    let expected = DrainOutcome {
        sent: 0,
        cancelled: 2,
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
    let mut hall = Hall::<1>::open(1, QueueLimits::default());
    let sender = hall.worker.sender();
    let peer = &hall.clients[0].0;
    let full = sender.submit_lossless(peer, b"full").unwrap();
    full.wait(finite()).unwrap();
    let pending = sender.submit_lossless(peer, b"next").unwrap();
    std::thread::scope(|scope| {
        let draining = scope.spawn(|| hall.worker.stop_after_drain(Wait::Infinite));
        wait_for_drain(&sender);
        // Клиент не читает: сам worker уже не проснётся.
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

/// Один проход: у отложенных ещё одна попытка, и ни одного ожидания.
#[test]
fn an_immediate_drain_is_one_pass_over_every_client() {
    let _deadline = Deadline::start();
    let lobby = name();
    let mut config = options();
    config.channel.layout.s2c = xshm::RingConfig {
        capacity: 4096,
        max_messages: 40,
        max_message_size: 1024,
    };
    let (connected_tx, connected_rx) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let mut worker =
        DispatchWorker::start(&lobby, config, QueueLimits::default(), move |_, event| {
            if let DispatchWorkerEvent::Connected { peer, .. } = event {
                connected_tx.send(peer).unwrap();
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        })
        .unwrap();
    let sender = worker.sender();
    let _client = connect(&lobby).unwrap();
    let peer = connected_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Больше одной пачки: проход не кончается вместе с ней.
    let accepted: Vec<_> = (0..42)
        .map(|_| sender.submit_lossless(&peer, b"data").unwrap())
        .collect();
    let outcome = std::thread::scope(|scope| {
        let draining = scope.spawn(|| worker.stop_after_drain(Wait::Immediate));
        wait_for_drain(&sender);
        release.send(()).unwrap();
        draining.join().unwrap().unwrap()
    });
    let expected = DrainOutcome {
        sent: 40,
        cancelled: 2,
    };
    assert_eq!(outcome, expected);
    let sent = accepted
        .into_iter()
        .take_while(|completion| matches!(completion.try_result(), Ok(Some(_))))
        .count();
    assert_eq!(sent, 40);
}
