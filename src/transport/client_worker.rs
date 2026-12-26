//! Фоновое обслуживание уже подключённого C-клиента одним владельцем.
use super::client_queue::{ClientCommand, CloseClientQueue, SendMode};
use super::worker::{BATCH, Drain, Sleep, join, last_call};
use super::{
    Client, ClientSender, DisconnectReason, DrainOutcome, Error, Layout, QueueLimits, Result,
    SenderId, Sent, Wait,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Как часто спрашивать, жив ли пир. Отправка смерти процесса не замечает, а под
/// непрерывной отправкой worker не засыпает и от ожидания о ней не узнаёт.
const PEER_CHECK: Duration = Duration::from_secs(1);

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
    /// После отказа Full у submit_try_send отправителя `sender` появилось место для
    /// `payload_len` байт: наибольшей из отказанных ему длин. Событие одно на все
    /// его отказы до него и не резервирует место: повтор может снова получить Full
    /// и тогда снова дождётся события. Если такое же или большее сообщение, чьё
    /// угодно, прошло раньше без вытеснения, событие приходит сразу после него.
    /// Ожидание кончается вместе с сессией: вместо Writable придёт Disconnected
    /// или Failed.
    Writable {
        sender: SenderId,
        payload_len: usize,
    },
    /// Пир отключился; последние входящие кадры прочитаны. Локальный stop
    /// завершает worker без вызова новых обработчиков.
    Disconnected { reason: DisconnectReason },
    /// Неустранимая ошибка сессии; тот же исход доступен через stop.
    Failed { error: Arc<Error> },
}

/// Отказ [`ClientWorker::spawn`]. Соединение цело и возвращается через
/// [`into_parts`](Self::into_parts); Drop ошибки, как и `?` в [`Error`], его закрывает.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct SpawnError {
    #[source]
    error: Error,
    /// Client не Sync, а ошибку передают и как `Box<dyn Error + Send + Sync>`.
    client: Mutex<Client>,
}
impl SpawnError {
    const fn new(error: Error, client: Client) -> Self {
        Self {
            error,
            client: Mutex::new(client),
        }
    }
    /// Причина отказа.
    pub const fn error(&self) -> &Error {
        &self.error
    }
    /// Причина отказа и соединение, готовое к работе или новой попытке.
    pub fn into_parts(self) -> (Error, Client) {
        let client = self.client.into_inner();
        (self.error, client.unwrap_or_else(PoisonError::into_inner))
    }
}
impl From<SpawnError> for Error {
    fn from(refused: SpawnError) -> Self {
        refused.error
    }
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
    ///
    /// При отказе соединение остаётся у вызывающего, см. [`SpawnError`].
    pub fn spawn<F>(
        client: Client,
        limits: QueueLimits,
        handler: F,
    ) -> std::result::Result<Self, SpawnError>
    where
        F: for<'a> FnMut(&ClientSender, ClientEvent<'a>) + Send + 'static,
    {
        let (mut worker, handoff) = match Self::start(&client, limits, handler) {
            Ok(started) => started,
            Err(error) => return Err(SpawnError::new(error, client)),
        };
        match handoff.send(client) {
            Ok(()) => Ok(worker),
            Err(mpsc::SendError(client)) => {
                let error = worker.stop().err().unwrap_or(Error::WorkerStopped);
                Err(SpawnError::new(error, client))
            }
        }
    }
    /// Запустить поток, который ждёт соединения. Оно передаётся последним: замыкание
    /// незапущенного или упавшего потока уничтожило бы его вместе с собой.
    fn start<F>(
        client: &Client,
        limits: QueueLimits,
        mut handler: F,
    ) -> Result<(Self, mpsc::Sender<Client>)>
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
        let (handoff, connection) = mpsc::channel::<Client>();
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
                let Ok(mut client) = connection.recv() else {
                    return Ok(());
                };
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
                let left = result
                    .as_ref()
                    .ok()
                    .copied()
                    .filter(|reason| *reason != DisconnectReason::Local);
                // Команда, на которой прервался цикл, узнаёт настоящую причину
                // и раньше обработчика; остальные до C не дошли и отменяются.
                if let Some(command) = pending {
                    sender.finish(
                        command,
                        Err(match &result {
                            Ok(_) => left.map_or(Error::WorkerStopped, Error::Disconnected),
                            Err(error) => Error::WorkerFailed(error.clone()),
                        }),
                    );
                }
                sender.close(taken, left);
                drop(client);
                match result {
                    Ok(_) => {
                        if let Some(reason) = left {
                            handler(&sender, ClientEvent::Disconnected { reason });
                        }
                        Ok(())
                    }
                    Err(error) => {
                        last_call(handler, |handler| {
                            handler(
                                &sender,
                                ClientEvent::Failed {
                                    error: error.clone(),
                                },
                            );
                        });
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
        let worker = Self {
            sender,
            thread: Some(thread),
            failure: None,
        };
        Ok((worker, handoff))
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
        self.end(ClientSender::request_stop).map(drop)
    }
    /// Дослать очередь и остановиться. Новые команды с этого момента получают
    /// WorkerStopped, а принятые раньше исполняются, и lossless ждут места не
    /// дольше `wait`. Дослано — значит записано в кольцо, а не прочитано пиром.
    ///
    /// Вышел срок — остаток отменяется, как при [`stop`](Self::stop).
    /// [`Wait::Immediate`] — один проход без ожидания: отправляется всё до первой
    /// lossless, которой нет места. [`Wait::Infinite`] ждёт, пока пир прочитает,
    /// уйдёт или умрёт; прервать его можно через
    /// [`request_stop`](ClientSender::request_stop) из другого потока или из
    /// обработчика. Ушёл пир — остаток получает `Disconnected` с его причиной.
    /// Обработчик всё это время получает сообщения как обычно, и его вызовы в `wait`
    /// не укладываются.
    ///
    /// Из обработчика запрашивает досылку и возвращает WouldDeadlock. Отказ worker и
    /// отказ разбудить его — как у [`stop`](Self::stop). Worker уже
    /// остановлен — `DrainOutcome { sent: 0, cancelled: 0 }`.
    pub fn stop_after_drain(&mut self, wait: Wait) -> Result<DrainOutcome> {
        let drain = Drain::new(wait)?;
        let ended = self.end(|sender| sender.request_drain(drain))?;
        Ok(if ended {
            self.sender.drained()
        } else {
            DrainOutcome::default()
        })
    }
    /// Попросить конца и дождаться его; false — поток завершён прежним вызовом.
    fn end(&mut self, request: impl FnOnce(&ClientSender) -> Result<()>) -> Result<bool> {
        if let Some(thread) = &self.thread {
            request(&self.sender)?;
            if thread.thread().id() == thread::current().id() {
                return Err(Error::WouldDeadlock);
            }
        }
        let thread = self.thread.take();
        let ended = thread.is_some();
        if let Some(Err(error)) = thread.map(join) {
            self.failure = Some(match error {
                Error::WorkerFailed(error) => error,
                error => Arc::new(error),
            });
        }
        match &self.failure {
            Some(error) => Err(Error::WorkerFailed(error.clone())),
            None => Ok(ended),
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

/// Кто получил Full и ждёт Writable: по одной записи на отправителя.
#[derive(Debug, Default)]
struct Refused(Vec<(Arc<SenderId>, usize)>);
impl Refused {
    fn add(&mut self, sender: Arc<SenderId>, len: usize) {
        if let Some((_, wanted)) = self.0.iter_mut().find(|(known, _)| *known == sender) {
            *wanted = len.max(*wanted);
            return;
        }
        // Остальные владельцы номера — отправитель и его команды. Их нет, значит
        // событие отдать некому; иначе список рос бы с каждым новым клоном.
        self.0.retain(|(known, _)| Arc::strong_count(known) > 1);
        self.0.push((sender, len));
    }
    /// Наименьшая длина: малому сообщению незачем ждать места для большого.
    fn wanted(&self) -> Option<usize> {
        self.0.iter().map(|(_, wanted)| *wanted).min()
    }
    /// Забрать одного из тех, кому хватит `space` байт.
    fn satisfied(&mut self, space: usize) -> Option<(Arc<SenderId>, usize)> {
        let index = self.0.iter().position(|(_, wanted)| *wanted <= space)?;
        Some(self.0.remove(index))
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
    let mut refused = Refused::default();
    let mut asked = Instant::now();
    loop {
        // Прочитано до прохода команд: досылка без ожидания обещает его целиком.
        let drain = sender.drain();
        for _ in 0..BATCH {
            if sender.stop_requested() {
                return Ok(DisconnectReason::Local);
            }
            // Пир ушёл: досылать некому, но его последние сообщения ещё дочитать.
            if closing {
                break;
            }
            if drain.is_some_and(Drain::expired) {
                return Ok(DisconnectReason::Local);
            }
            let Some(command) = pending.take().or_else(|| sender.next(taken)) else {
                break;
            };
            let result = match command.mode {
                SendMode::Overwrite => client.send_overwriting(&command.data),
                SendMode::Try | SendMode::Lossless => client.try_send(&command.data).map(|()| 0),
            }
            .map(|overwritten| Sent { overwritten });
            match &result {
                // Lossless ждёт места, а после ухода пира — его причины.
                Err(Error::Full | Error::SendClosed | Error::Disconnected(_))
                    if matches!(command.mode, SendMode::Lossless) =>
                {
                    closing = !matches!(result, Err(Error::Full));
                    *pending = Some(command);
                    break;
                }
                Err(Error::Corrupted | Error::KernelCall { .. }) => {
                    *pending = Some(command);
                    return result.map(|_| DisconnectReason::Local);
                }
                Err(Error::Full) => refused.add(command.sender.clone(), command.data.len()),
                Err(Error::Disconnected(_) | Error::SendClosed) => closing = true,
                _ => {}
            }
            // Вытеснение не доказывает, что место было: ожидающим Writable
            // оно ничего не даёт.
            let space = match &result {
                Ok(Sent { overwritten: 0 }) => Some(command.data.len()),
                _ => None,
            };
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
            // Место появилось и уже занято: другой отправитель, получивший
            // Full, без события не узнал бы об этом никогда.
            while let Some(space) = space
                && !sender.stop_requested()
                && let Some((sender_id, payload_len)) = refused.satisfied(space)
            {
                writable(sender, handler, &sender_id, payload_len);
            }
        }
        if let Some(drain) = drain
            && !closing
            && match pending {
                Some(_) => drain == Drain::Pass,
                None => taken.is_empty() && sender.is_empty(),
            }
        {
            return Ok(DisconnectReason::Local);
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
        if !closing && asked.elapsed() >= PEER_CHECK {
            asked = Instant::now();
            match client.check_peer() {
                Ok(()) => {}
                Err(Error::SendClosed) => closing = true,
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
        let wanted = if closing {
            None
        } else {
            pending
                .as_ref()
                .map(|c| c.data.len())
                .or_else(|| refused.wanted())
        };
        // Без сна ожидание нужно, только чтобы проверить место для Writable:
        // непрерывная работа не должна откладывать его бесконечно.
        if matches!(wait, Wait::Immediate) && (wanted.is_none() || pending.is_some()) {
            continue;
        }
        let ready = client.wait_activity_with_wake(wanted, wait, sender.wake());
        #[cfg(test)]
        let ready = if sender.wait_broken() {
            Err(super::worker::tests::INJECTED)
        } else {
            ready
        };
        match ready {
            Ok(ready) => {
                if ready.writable()
                    && pending.is_none()
                    && let Some(space) = wanted
                    && let Some((sender_id, payload_len)) = refused.satisfied(space)
                {
                    writable(sender, handler, &sender_id, payload_len);
                }
            }
            // Новая команда или stop; проверяется под lock. Timeout даёт
            // проверка без сна либо срок досылки.
            Err(Error::Cancelled | Error::Timeout) => {}
            Err(Error::Disconnected(reason)) => return Ok(reason),
            Err(error) => return Err(error),
        }
    }
}
fn writable<F>(sender: &ClientSender, handler: &mut F, refused: &SenderId, payload_len: usize)
where
    F: for<'a> FnMut(&ClientSender, ClientEvent<'a>),
{
    handler(
        sender,
        ClientEvent::Writable {
            sender: *refused,
            payload_len,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::super::worker::tests::{INJECTED, LOST};
    use super::super::{ChannelConfig, Server, ServerTrust};
    use super::*;

    /// Ошибка worker приходит один раз и последней: очередь и соединение закрыты,
    /// stop повторяет её же, обработчик освобождён.
    fn failure_is_reported_once(name: &str, handler_panics: bool) {
        let name = format!("xshm_{name}_{}", std::process::id());
        let mut config = ChannelConfig::default();
        config.layout.c2s.max_messages = 1;
        let mut server = Server::bind(&name, config).unwrap();
        let connecting = thread::spawn(move || {
            Client::connect(&name, ServerTrust::SameUser, LOST, None).unwrap()
        });
        let mut session = server.accept(Wait::For(LOST), None).unwrap();
        let mut client = connecting.join().unwrap();
        client.try_send(b"0").unwrap();
        let (event_tx, events) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let mut worker =
            ClientWorker::spawn(client, QueueLimits::default(), move |sender, event| {
                let ClientEvent::Failed { error } = event else {
                    return;
                };
                event_tx.send((error, sender.is_stopped())).unwrap();
                gate.recv_timeout(LOST).unwrap();
                assert!(!handler_panics, "ошибка обработчика на Failed");
            })
            .unwrap();
        let sender = worker.sender();
        let waiting = sender.submit_lossless(b"1").unwrap();
        let queued = sender.submit_lossless(b"2").unwrap();
        // Уснуть он может, только уже держа первую команду.
        while !sender.asleep() {
            thread::yield_now();
        }
        sender.break_wait();
        let (failed, closed) = events.recv_timeout(LOST).unwrap();
        assert!(
            matches!((failed.as_ref(), INJECTED), (Error::KernelCall { status: a }, Error::KernelCall { status: b }) if *a == b)
        );
        assert!(closed);
        let result = waiting.wait(Wait::Immediate);
        assert!(
            matches!(&result, Err(Error::WorkerFailed(error)) if Arc::ptr_eq(error, &failed)),
            "{result:?}"
        );
        assert!(matches!(
            queued.wait(Wait::Immediate),
            Err(Error::WorkerStopped)
        ));
        assert_eq!(session.receive_into(&mut [0]).unwrap(), 1);
        assert!(matches!(
            session.wait_readable(Wait::For(LOST), None),
            Err(Error::Disconnected(DisconnectReason::Graceful))
        ));
        release.send(()).unwrap();
        for _ in 0..2 {
            let result = worker.stop();
            assert!(
                matches!(&result, Err(Error::WorkerFailed(error)) if Arc::ptr_eq(error, &failed)),
                "{result:?}"
            );
        }
        let drained = worker.stop_after_drain(Wait::Immediate);
        assert!(matches!(drained, Err(Error::WorkerFailed(_))));
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
    #[test]
    fn a_failed_wait_ends_the_worker_once_and_for_all() {
        failure_is_reported_once("failed_client", false);
    }
    #[test]
    #[cfg(panic = "unwind")]
    fn a_panic_on_failed_does_not_replace_the_error() {
        failure_is_reported_once("failed_panic_client", true);
    }

    /// Каждый новый клон — новый номер, и без уборки список рос бы вечно.
    #[test]
    fn refusals_of_dropped_senders_do_not_pile_up() {
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        let mut refused = Refused::default();
        let refuse = |refused: &mut Refused, sender: &ClientSender, len| {
            let completion = sender.submit_try_send(&vec![0; len]).unwrap();
            let command = sender.next(&mut VecDeque::new()).unwrap();
            refused.add(command.sender.clone(), len);
            sender.finish(command, Err(Error::Full));
            assert!(matches!(completion.try_result(), Err(Error::Full)));
        };
        refuse(&mut refused, &sender, 7);
        refuse(&mut refused, &sender, 5);
        for _ in 0..100 {
            refuse(&mut refused, &sender.clone(), 9);
        }
        assert!(refused.0.len() <= 2, "{refused:?}");
        assert_eq!(refused.wanted(), Some(7), "запись одна, длина наибольшая");
        let (sender_id, len) = refused.satisfied(8).unwrap();
        assert_eq!((*sender_id, len), (sender.id(), 7));
        assert!(refused.satisfied(8).is_none());
    }

    /// Worker ждёт места для Lossless: новые команды его не будят, иначе он
    /// крутился бы, не имея права их исполнить.
    #[test]
    fn commands_behind_a_waiting_lossless_do_not_wake_the_worker() {
        let name = format!("xshm_blocked_client_{}", std::process::id());
        let mut config = ChannelConfig::default();
        config.layout.c2s.max_messages = 1;
        let mut server = Server::bind(&name, config).unwrap();
        let connecting = thread::spawn(move || {
            Client::connect(&name, ServerTrust::SameUser, LOST, None).unwrap()
        });
        let mut session = server.accept(Wait::For(LOST), None).unwrap();
        let mut client = connecting.join().unwrap();
        client.try_send(b"0").unwrap();
        let mut worker = ClientWorker::spawn(client, QueueLimits::default(), |_, _| {}).unwrap();
        let sender = worker.sender();
        let mut completions = vec![sender.submit_lossless(b"1").unwrap()];
        // submit разбудил worker, поэтому сон после него — уже с этой командой.
        let started = Instant::now();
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
            completion.wait(Wait::For(LOST)).unwrap();
        }
        worker.stop().unwrap();
    }

    #[test]
    fn stop_can_be_repeated_after_a_failed_wake() {
        let name = format!("xshm_stop_client_{}", std::process::id());
        let mut server = Server::bind(&name, ChannelConfig::default()).unwrap();
        let connecting = thread::spawn(move || {
            Client::connect(&name, ServerTrust::SameUser, LOST, None).unwrap()
        });
        let mut session = server.accept(Wait::For(LOST), None).unwrap();
        let client = connecting.join().unwrap();
        let mut worker = ClientWorker::spawn(client, QueueLimits::default(), |_, _| {}).unwrap();
        let sender = worker.sender();
        // Новая очередь тоже считается спящей. После исполненной команды сон
        // означает, что поток дошёл до ожидания и сам stop уже не увидит.
        let completion = sender.submit_try_send(b"x").unwrap();
        completion.wait(Wait::For(LOST)).unwrap();
        sender.fail_wake(true);
        let started = Instant::now();
        while !sender.asleep() {
            assert!(started.elapsed() < LOST, "worker не засыпает");
            thread::yield_now();
        }
        for _ in 0..2 {
            assert!(matches!(worker.stop(), Err(Error::KernelCall { .. })));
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
