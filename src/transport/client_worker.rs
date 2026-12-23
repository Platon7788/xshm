//! Фоновое обслуживание уже подключённого C-клиента одним владельцем.
use super::client_queue::{ClientCommand, CloseClientQueue, SendMode};
use super::worker::{BATCH, Sleep, join};
use super::{Client, ClientSender, DisconnectReason, Error, Layout, QueueLimits, Result, Wait};
use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};

/// Событие одной сессии. Данные принадлежат буферу worker до возврата callback.
#[derive(Debug)]
#[non_exhaustive]
pub enum ClientEvent<'buffer> {
    /// Соединение передано worker; это не аутентификация PID.
    Connected {
        peer_pid: Option<u32>,
        layout: Layout,
    },
    /// Копия сообщения, полученная C recv.
    Message { data: &'buffer [u8] },
    /// Команда завершена, в локальной очереди освобождён её объём. Отправитель,
    /// отметивший ожидание до вызова submit и получивший Full, либо виден
    /// обработчику этого события, либо Full не получает: пробуждение не теряется.
    QueueAvailable,
    /// После отказа Full у submit_try_send появилось место для `payload_len`
    /// байт: наибольшей из отказанных длин. Событие одно на все отказы до него и
    /// не резервирует место: повтор может снова получить Full и тогда снова
    /// дождётся события. Если такое же или большее сообщение прошло раньше без
    /// вытеснения, событие приходит сразу после него. Ожидание кончается вместе
    /// с сессией: вместо Writable придёт Disconnected или Failed.
    Writable { payload_len: usize },
    /// Пир отключился; последние входящие кадры прочитаны. Локальный stop
    /// завершает worker без вызова новых обработчиков.
    Disconnected { reason: DisconnectReason },
    /// Неустранимая ошибка сессии; тот же исход доступен через stop.
    Failed { error: Arc<Error> },
}

/// Владелец одного фонового C-клиента без автоматической перепривязки очереди
/// к новой сессии. Сначала выполните Client::connect/connect_dispatch либо
/// connect_when_available, затем передайте единственного клиента в spawn.
/// Drop/stop из другого потока ждут callbacks; self-join из callback отвергается.
/// Команды и входящие кадры делят поток пачками до 32, stop проверяется перед
/// каждым шагом.
///
/// Не вызывайте stop и не освобождайте worker в `DllMain` и в деструкторах
/// статических объектов DLL. Там удерживается блокировка загрузчика, без
/// которой поток worker не завершится: ожидание не кончится никогда.
#[derive(Debug)]
pub struct ClientWorker {
    sender: ClientSender,
    thread: Option<JoinHandle<Result<()>>>,
    failure: Option<Arc<Error>>,
}
impl ClientWorker {
    /// Перенести подключённый Client в выделенный поток. Handler сразу
    /// получает отправителя: внешняя инициализация через OnceLock не нужна.
    pub fn spawn<F>(mut client: Client, limits: QueueLimits, mut handler: F) -> Result<Self>
    where
        F: for<'a> FnMut(&ClientSender, ClientEvent<'a>) + Send + 'static,
    {
        if limits.commands == 0 || limits.bytes == 0 {
            return Err(Error::InvalidConfig);
        }
        let layout = client
            .layout()
            .ok_or(Error::Disconnected(DisconnectReason::Unknown))?;
        let peer_pid = client.peer_pid();
        let (ready, receiver) = mpsc::channel();
        let thread = crate::thread_hook::spawn(
            thread::Builder::new().name("xshm-client".to_owned()),
            move || {
                let sender = match ClientSender::new(limits) {
                    Ok(sender) => sender,
                    Err(error) => {
                        let _delivered = ready.send(Err(error));
                        return Ok(());
                    }
                };
                let mut taken = VecDeque::new();
                let _close = CloseClientQueue(sender.clone());
                if ready.send(Ok(sender.clone())).is_err() {
                    return Ok(());
                }
                handler(&sender, ClientEvent::Connected { peer_pid, layout });
                let mut pending = None;
                let result = service(
                    &mut client,
                    &sender,
                    layout.s2c.max_message_size as usize,
                    &mut pending,
                    &mut taken,
                    &mut handler,
                )
                .map_err(Arc::new);
                // Команда, на которой прервался цикл, узнаёт настоящую причину
                // и раньше обработчика; остальные до C не дошли и отменяются.
                if let Some(command) = pending {
                    sender.finish(
                        command,
                        Err(match &result {
                            Ok(_) => Error::WorkerStopped,
                            Err(error) => Error::WorkerFailed(error.clone()),
                        }),
                    );
                }
                sender.close(taken);
                drop(client);
                match result {
                    Ok(DisconnectReason::Local) => Ok(()),
                    Ok(reason) => {
                        handler(&sender, ClientEvent::Disconnected { reason });
                        Ok(())
                    }
                    Err(error) => {
                        handler(
                            &sender,
                            ClientEvent::Failed {
                                error: error.clone(),
                            },
                        );
                        Err(Error::WorkerFailed(error))
                    }
                }
            },
        )?;
        let sender = match receiver.recv() {
            Ok(Ok(sender)) => sender,
            Ok(Err(error)) => {
                join(thread)?;
                return Err(error);
            }
            Err(_) => {
                join(thread)?;
                return Err(Error::WorkerStopped);
            }
        };
        Ok(Self {
            sender,
            thread: Some(thread),
            failure: None,
        })
    }
    /// Безопасный клон отправителя, связанного только с этой сессией.
    pub fn sender(&self) -> ClientSender {
        self.sender.clone()
    }
    /// Остановить, дождаться worker и вернуть сохранённый исход завершения.
    /// При вызове на самом worker запрашивает stop и возвращает WouldDeadlock.
    ///
    /// Если разбудить поток не удалось (например, [`Error::KernelCall`]), stop
    /// возвращает ошибку, не дожидаясь его. Остановка при этом уже запрошена,
    /// поток остаётся у владельца, и stop можно повторить. Drop повторить
    /// нельзя: при таком отказе он не ждёт, и callbacks возможны после него.
    pub fn stop(&mut self) -> Result<()> {
        if let Some(thread) = &self.thread {
            if thread.thread().id() == thread::current().id() {
                self.sender.request_stop()?;
                return Err(Error::WouldDeadlock);
            }
            self.sender.request_stop()?;
        }
        if let Some(thread) = self.thread.take()
            && let Err(error) = join(thread)
        {
            self.failure = Some(match error {
                Error::WorkerFailed(error) => error,
                error => Arc::new(error),
            });
        }
        match &self.failure {
            Some(error) => Err(Error::WorkerFailed(error.clone())),
            None => Ok(()),
        }
    }
    /// Остановка запрошена либо сессия закрывает очередь отправки.
    pub fn is_stopped(&self) -> bool {
        self.sender.is_stopped()
    }
}
impl Drop for ClientWorker {
    fn drop(&mut self) {
        let _stopped = self.stop();
    }
}

/// Цикл одной сессии. При выходе в `pending` остаётся команда, на которой он
/// прервался, в `taken` — забранные, но не начатые: их завершает вызывающий,
/// зная исход.
fn service<F>(
    client: &mut Client,
    sender: &ClientSender,
    capacity: usize,
    pending: &mut Option<ClientCommand>,
    taken: &mut VecDeque<ClientCommand>,
    handler: &mut F,
) -> Result<DisconnectReason>
where
    F: for<'a> FnMut(&ClientSender, ClientEvent<'a>),
{
    let mut buffer = vec![0; capacity];
    let mut closing = false;
    // Наибольшая длина, получившая Full: место для неё подойдёт и остальным.
    let mut space_interest: Option<usize> = None;
    loop {
        for _ in 0..BATCH {
            if sender.stop_requested() {
                return Ok(DisconnectReason::Local);
            }
            let command = match pending.take() {
                Some(command) => command,
                None if closing => break,
                None => match sender.next(taken) {
                    Some(command) => command,
                    None => break,
                },
            };
            // Вытеснение не доказывает, что место было: ожидающим Writable
            // оно ничего не даёт.
            let (result, had_space) = match command.mode {
                SendMode::Overwrite => match client.send_overwriting(&command.data) {
                    Ok(evicted) => (Ok(()), evicted == 0),
                    Err(error) => (Err(error), false),
                },
                SendMode::Try | SendMode::Lossless => {
                    let result = client.try_send(&command.data);
                    let sent = result.is_ok();
                    (result, sent)
                }
            };
            let len = command.data.len();
            let mut satisfied = None;
            match &result {
                Err(Error::Full) if matches!(command.mode, SendMode::Lossless) => {
                    *pending = Some(command);
                    break;
                }
                Err(Error::Corrupted | Error::KernelCall) => {
                    *pending = Some(command);
                    return result.map(|()| DisconnectReason::Local);
                }
                Err(Error::Full) => space_interest = space_interest.max(Some(len)),
                Err(Error::Disconnected(_)) => closing = true,
                // Место появилось и уже занято: другой отправитель, получивший
                // Full, без события не узнал бы об этом никогда.
                Ok(()) if had_space => {
                    satisfied = space_interest.take_if(|wanted| *wanted <= len);
                }
                _ => {}
            }
            sender.finish(command, result);
            // При отказе TX сначала доставляем остаток RX. Публикация
            // WorkerStopped раньше последнего callback позволяла
            // потребителю остановить worker и потерять финальный BYE.
            // Новые команды пока могут войти в bounded очередь; после
            // drain они отменяются общим close, исполнения не обещано.
            if closing {
                break;
            }
            handler(sender, ClientEvent::QueueAvailable);
            if let Some(payload_len) = satisfied
                && !sender.stop_requested()
            {
                handler(sender, ClientEvent::Writable { payload_len });
            }
        }
        let mut drained = false;
        for _ in 0..BATCH {
            if sender.stop_requested() {
                return Ok(DisconnectReason::Local);
            }
            match client.receive_into(&mut buffer) {
                Ok(len) => handler(
                    sender,
                    ClientEvent::Message {
                        data: &buffer[..len],
                    },
                ),
                Err(Error::Empty) => {
                    drained = true;
                    break;
                }
                Err(Error::Disconnected(reason)) => return Ok(reason),
                Err(error) => return Err(error),
            }
        }
        let wait = match sender.park(if !drained {
            Sleep::Awake
        } else if pending.is_some() || closing {
            Sleep::Blocked
        } else if taken.is_empty() {
            Sleep::Idle
        } else {
            Sleep::Awake
        }) {
            Ok(wait) => wait,
            Err(Error::WorkerStopped) => return Ok(DisconnectReason::Local),
            Err(error) => return Err(error),
        };
        // Без сна ожидание нужно, только чтобы проверить место для Writable:
        // непрерывная работа не должна откладывать его бесконечно.
        if matches!(wait, Wait::Immediate) && space_interest.is_none() {
            continue;
        }
        let wanted = if closing {
            None
        } else {
            pending.as_ref().map(|c| c.data.len()).or(space_interest)
        };
        match client.wait_activity_with_wake(wanted, wait, sender.wake()) {
            Ok(ready) => {
                if ready.writable()
                    && pending.is_none()
                    && let Some(payload_len) = space_interest.take()
                {
                    handler(sender, ClientEvent::Writable { payload_len });
                }
            }
            // Новая команда или stop; проверяется под lock. Timeout даёт
            // только проверка без сна.
            Err(Error::Cancelled | Error::Timeout) => {}
            Err(Error::Disconnected(reason)) => return Ok(reason),
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::worker::tests::LOST;
    use super::super::{ChannelConfig, Server};
    use super::*;

    /// Worker ждёт места для Lossless: новые команды его не будят, иначе он
    /// крутился бы, не имея права их исполнить.
    #[test]
    fn commands_behind_a_waiting_lossless_do_not_wake_the_worker() {
        let name = format!("xshm_blocked_client_{}", std::process::id());
        let mut config = ChannelConfig::default();
        config.layout.c2s.max_messages = 1;
        let mut server = Server::bind(&name, config).unwrap();
        let connecting =
            thread::spawn(move || Client::connect(&name, Wait::For(LOST), None).unwrap());
        let mut session = server.accept(Wait::For(LOST), None).unwrap();
        let mut client = connecting.join().unwrap();
        client.try_send(b"0").unwrap();
        let mut worker = ClientWorker::spawn(client, QueueLimits::default(), |_, _| {}).unwrap();
        let sender = worker.sender();
        let mut completions = vec![sender.submit_lossless(b"1").unwrap()];
        // submit разбудил worker, поэтому сон после него — уже с этой командой.
        let started = std::time::Instant::now();
        while !sender.asleep() {
            assert!(started.elapsed() < LOST, "worker не засыпает");
            thread::yield_now();
        }
        for data in [b"2", b"3"] {
            completions.push(sender.submit_lossless(data).unwrap());
            assert!(
                sender.asleep(),
                "worker разбужен командой, которой нет места"
            );
        }
        for expected in b"0123" {
            let mut byte = [0];
            session.wait_readable(Wait::For(LOST), None).unwrap();
            session.receive_into(&mut byte).unwrap();
            assert_eq!(byte[0], *expected);
        }
        for completion in completions {
            completion.wait_timeout(LOST).unwrap();
        }
        worker.stop().unwrap();
    }

    #[test]
    fn stop_can_be_repeated_after_a_failed_wake() {
        let name = format!("xshm_stop_client_{}", std::process::id());
        let mut server = Server::bind(&name, ChannelConfig::default()).unwrap();
        let connecting =
            thread::spawn(move || Client::connect(&name, Wait::For(LOST), None).unwrap());
        let mut session = server.accept(Wait::For(LOST), None).unwrap();
        let client = connecting.join().unwrap();
        let mut worker = ClientWorker::spawn(client, QueueLimits::default(), |_, _| {}).unwrap();
        let sender = worker.sender();
        // Новая очередь тоже считается спящей. После исполненной команды сон
        // означает, что поток дошёл до ожидания и сам stop уже не увидит.
        let completion = sender.submit_try_send(b"x").unwrap();
        completion.wait_timeout(LOST).unwrap();
        sender.fail_wake(true);
        let started = std::time::Instant::now();
        while !sender.asleep() {
            assert!(started.elapsed() < LOST, "worker не засыпает");
            thread::yield_now();
        }
        for _ in 0..2 {
            assert!(matches!(worker.stop(), Err(Error::KernelCall)));
            assert!(worker.is_stopped() && worker.thread.is_some());
        }
        sender.fail_wake(false);
        worker.stop().unwrap();
        assert!(worker.thread.is_none());
        assert_eq!(session.receive_into(&mut [0]).unwrap(), 1);
        assert!(matches!(
            session.wait_readable(Wait::For(LOST), None),
            Err(Error::Disconnected(_))
        ));
    }
}
