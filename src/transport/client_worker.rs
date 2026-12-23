//! Фоновое обслуживание уже подключённого C-клиента одним владельцем.
use super::client_queue::{ClientCommand, CloseClientQueue, SendMode};
use super::worker::{BATCH, Sleep};
use super::{Client, ClientSender, DisconnectReason, Error, Layout, QueueLimits, Result, Wait};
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
    /// Команда завершена, в локальной очереди освобождён её объём.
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
                sender.close();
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
                thread.join().map_err(|_| Error::WorkerPanicked)??;
                return Err(error);
            }
            Err(_) => {
                thread.join().map_err(|_| Error::WorkerPanicked)??;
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
    pub fn stop(&mut self) -> Result<()> {
        if let Some(thread) = &self.thread {
            if thread.thread().id() == thread::current().id() {
                self.sender.request_stop()?;
                return Err(Error::WouldDeadlock);
            }
            self.sender.request_stop()?;
        }
        if let Some(thread) = self.thread.take() {
            let result = match thread.join() {
                Ok(result) => result,
                Err(_) => Err(Error::WorkerPanicked),
            };
            if let Err(error) = result {
                self.failure = Some(match error {
                    Error::WorkerFailed(error) => error,
                    error => Arc::new(error),
                });
            }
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

/// Цикл одной сессии. При выходе в `pending` остаётся неисполненная команда:
/// её завершает вызывающий, зная исход.
fn service<F>(
    client: &mut Client,
    sender: &ClientSender,
    capacity: usize,
    pending: &mut Option<ClientCommand>,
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
            // Под lock только наблюдаем очередь и stop. Ни C-соединение,
            // ни callback под этим lock не вызываются.
            match sender.next(pending.is_none() && !closing) {
                Ok(Some(command)) => *pending = Some(command),
                Ok(None) => {}
                Err(Error::WorkerStopped) => return Ok(DisconnectReason::Local),
                Err(error) => return Err(error),
            }
            let Some(command) = pending.take() else {
                break;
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
        } else if pending.is_none() && !closing {
            Sleep::Idle
        } else {
            Sleep::Blocked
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
