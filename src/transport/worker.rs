//! Один поток владеет C-диспетчером; команды будят его, не опрашивая таймер.
use super::{
    DispatchEvent, DispatchOptions, DispatchPeer, DispatchServer, DispatchWake, Error,
    Registration, Result, Wait,
};
use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle, ThreadId};

/// Наибольшая пачка команд либо входящих событий: ни одно направление не
/// занимает worker надолго, пока ждёт другое.
pub(super) const BATCH: usize = 32;

/// Что нужно worker, чтобы заметить новую команду. Читается и меняется только
/// под lock очереди, поэтому сигнал нужен ровно один на каждое засыпание.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Sleep {
    /// Очередь была пуста: worker спит либо сейчас уснёт. Также до его
    /// первого обращения к очереди.
    #[default]
    Idle,
    /// Worker ждёт кольцо, а не команды: будить его должен только stop.
    Blocked,
    /// Worker не спит либо сигнал уже подан: перед следующим сном он
    /// обязательно проверит очередь и stop под lock.
    Awake,
}

/// Ограничения очереди команд, отдельно от ограничений транспортного кольца.
#[derive(Debug, Clone, Copy)]
pub struct QueueLimits {
    /// Максимум команд, ожидающих выполнения.
    pub commands: usize,
    /// Максимум байт буферов: длина для `&[u8]`, capacity для `Vec<u8>`.
    /// Сверх него живёт по одной копии на каждый одновременный вызов отправки
    /// с `&[u8]`, каждая не больше этого лимита.
    pub bytes: usize,
}
impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            commands: 1024,
            bytes: 8 * 1024 * 1024,
        }
    }
}

/// Отказ постановки owned-буфера в очередь. Команда не принята и не будет
/// выполнена; исходный Vec возвращён без копирования или изменения capacity.
/// После успешной постановки ошибки C приходят через CommandCompletion:
/// в этом случае буфер уже принадлежит worker и не возвращается.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct OwnedSendError {
    /// Причина отказа, например Full или WorkerStopped.
    #[source]
    pub error: Error,
    /// Исходный буфер для повторной попытки или повторного использования.
    pub data: Vec<u8>,
}

/// Однократное подтверждение фактической операции C, а не постановки в очередь.
/// Drop подтверждения не отменяет команду; stop отменяет невыполненные команды.
#[derive(Debug)]
pub struct CommandCompletion {
    receiver: mpsc::Receiver<Result<()>>,
    worker: ThreadId,
}
impl CommandCompletion {
    pub(super) const fn new(receiver: mpsc::Receiver<Result<()>>, worker: ThreadId) -> Self {
        Self { receiver, worker }
    }
    /// Дождаться исполнения. В callback своего worker вернёт WouldDeadlock;
    /// команда останется в очереди и будет исполнена после callback.
    pub fn wait(self) -> Result<()> {
        if self.worker == thread::current().id() {
            return Err(Error::WouldDeadlock);
        }
        self.receiver.recv().map_err(|_| Error::WorkerStopped)?
    }
    /// Ждать подтверждение не дольше указанного срока. Timeout не отменяет
    /// команду; для отмены очереди остановите worker. В его callback ожидание
    /// запрещено так же, как для wait. Результат подтверждает C-операцию,
    /// но не чтение сообщения пиром.
    pub fn wait_timeout(self, duration: std::time::Duration) -> Result<()> {
        if self.worker == thread::current().id() {
            return Err(Error::WouldDeadlock);
        }
        match self.receiver.recv_timeout(duration) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(Error::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Error::WorkerStopped),
        }
    }
    /// Проверить подтверждение без ожидания. Some означает успешное завершение;
    /// после результата подтверждение повторно не используется.
    pub fn try_result(&self) -> Result<Option<()>> {
        match self.receiver.try_recv() {
            Ok(result) => result.map(Some),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(Error::WorkerStopped),
        }
    }
}

#[derive(Debug)]
enum Operation {
    Send { data: Vec<u8>, overwrite: bool },
    Disconnect,
}
#[derive(Debug)]
struct Command {
    peer: DispatchPeer,
    operation: Operation,
    reply: mpsc::Sender<Result<()>>,
    bytes: usize,
}
#[derive(Debug, Default)]
struct Queue {
    commands: VecDeque<Command>,
    bytes: usize,
    stop: bool,
    closed: bool,
    sleep: Sleep,
}
#[derive(Debug)]
struct Shared {
    queue: Mutex<Queue>,
    wake: DispatchWake,
    limits: QueueLimits,
    worker: ThreadId,
    /// Команды, поставленные самим worker из обработчика и ещё не учтённые
    /// циклом. Пишет и читает только поток worker.
    own: AtomicUsize,
}
impl Shared {
    fn new(wake: DispatchWake, limits: QueueLimits) -> Self {
        Self {
            queue: Mutex::new(Queue::default()),
            wake,
            limits,
            worker: thread::current().id(),
            own: AtomicUsize::new(0),
        }
    }
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn stop(&self) -> Result<()> {
        let mut queue = self.lock();
        if queue.closed {
            return Ok(());
        }
        queue.stop = true;
        if queue.sleep != Sleep::Awake {
            self.wake.wake()?;
            queue.sleep = Sleep::Awake;
        }
        Ok(())
    }
    fn stopped(&self) -> bool {
        let queue = self.lock();
        queue.stop || queue.closed
    }
    /// Место в очереди для команды: новый занятый объём либо причина отказа.
    fn admit(&self, queue: &Queue, bytes: usize) -> Result<usize> {
        if queue.stop || queue.closed {
            return Err(Error::WorkerStopped);
        }
        queue
            .bytes
            .checked_add(bytes)
            .filter(|&total| {
                queue.commands.len() < self.limits.commands && total <= self.limits.bytes
            })
            .ok_or(Error::Full)
    }
    /// Следующая команда; Break — запрошен stop.
    fn take(&self) -> ControlFlow<(), Option<Command>> {
        let mut queue = self.lock();
        if queue.stop {
            return ControlFlow::Break(());
        }
        queue.sleep = Sleep::Awake;
        let command = queue.commands.pop_front();
        if let Some(command) = &command {
            queue.bytes -= command.bytes;
        }
        ControlFlow::Continue(command)
    }
    /// Выбрать ожидание. Infinite разрешён, только если под этим же lock
    /// очередь пуста: команда, вставленная позже, увидит Idle и подаст сигнал,
    /// а он сохраняется до ожидания, даже если worker ещё не уснул.
    fn park(&self) -> ControlFlow<(), Wait> {
        let mut queue = self.lock();
        if queue.stop {
            return ControlFlow::Break(());
        }
        if queue.commands.is_empty() {
            queue.sleep = Sleep::Idle;
            ControlFlow::Continue(Wait::Infinite)
        } else {
            queue.sleep = Sleep::Awake;
            ControlFlow::Continue(Wait::Immediate)
        }
    }
    /// Сон закончился: до следующего park сигналы не нужны.
    fn unpark(&self) {
        self.lock().sleep = Sleep::Awake;
    }
}
struct CloseQueue(Arc<Shared>);
impl Drop for CloseQueue {
    fn drop(&mut self) {
        let commands = {
            let mut queue = self.0.lock();
            queue.closed = true;
            queue.bytes = 0;
            std::mem::take(&mut queue.commands)
        };
        for command in commands {
            let _delivered = command.reply.send(Err(Error::WorkerStopped));
        }
    }
}

/// Разделяемый отправитель команд. Не владеет C-сервером и не продлевает его работу.
#[derive(Debug, Clone)]
pub struct DispatchSender(Arc<Shared>);
impl DispatchSender {
    fn submit<T>(
        &self,
        peer: &DispatchPeer,
        bytes: usize,
        input: T,
        operation: impl FnOnce(T) -> Operation,
    ) -> std::result::Result<CommandCompletion, (Error, T)> {
        let own = thread::current().id() == self.0.worker;
        let mut queue = self.0.lock();
        let total = match self.0.admit(&queue, bytes) {
            Ok(total) => total,
            Err(error) => return Err((error, input)),
        };
        // Worker берёт команды под этим же lock. Сигнал до вставки безопасен:
        // он не увидит пустую очередь, а при ошибке исходный input не потреблён.
        if queue.sleep == Sleep::Idle {
            if let Err(error) = self.0.wake.wake() {
                return Err((error, input));
            }
            queue.sleep = Sleep::Awake;
        }
        if own {
            self.0.own.fetch_add(1, Ordering::Relaxed);
        }
        let (reply, receiver) = mpsc::channel();
        queue.commands.push_back(Command {
            peer: peer.clone(),
            operation: operation(input),
            reply,
            bytes,
        });
        queue.bytes = total;
        Ok(CommandCompletion {
            receiver,
            worker: self.0.worker,
        })
    }
    /// Копия снимается без lock: другие отправители и worker её не ждут.
    /// Предварительная проверка не копирует то, чему места заведомо нет, а
    /// окончательно лимит проверяет submit — за время копии место могли занять.
    fn submit_copied(
        &self,
        peer: &DispatchPeer,
        len: usize,
        overwrite: bool,
        copy: impl FnOnce() -> Vec<u8>,
    ) -> Result<CommandCompletion> {
        if u32::try_from(len).is_err() {
            return Err(Error::LengthTooLarge);
        }
        self.0.admit(&self.0.lock(), len)?;
        self.submit(peer, len, copy(), |data| Operation::Send {
            data,
            overwrite,
        })
        .map_err(|(error, _)| error)
    }
    fn submit_owned(
        &self,
        peer: &DispatchPeer,
        data: Vec<u8>,
        overwrite: bool,
    ) -> std::result::Result<CommandCompletion, OwnedSendError> {
        if u32::try_from(data.len()).is_err() {
            return Err(OwnedSendError {
                error: Error::LengthTooLarge,
                data,
            });
        }
        self.submit(peer, data.capacity(), data, |data| Operation::Send {
            data,
            overwrite,
        })
        .map_err(|(error, data)| OwnedSendError { error, data })
    }
    /// Поставить отправку без вытеснения. Full здесь означает очередь команд;
    /// Full в подтверждении означает заполненное кольцо. Автоповтора нет.
    /// Данные копируются до постановки: на время вызова копия существует сверх
    /// лимита очереди, даже если затем вернётся Full.
    pub fn submit_try_send(&self, peer: &DispatchPeer, data: &[u8]) -> Result<CommandCompletion> {
        self.submit_copied(peer, data.len(), false, || data.to_vec())
    }
    /// Явно разрешить C вытеснить старые сообщения транспортного кольца.
    /// Данные копируются так же, как в submit_try_send.
    pub fn submit_overwriting(
        &self,
        peer: &DispatchPeer,
        data: &[u8],
    ) -> Result<CommandCompletion> {
        self.submit_copied(peer, data.len(), true, || data.to_vec())
    }
    /// Одна попытка C try_send с передачей Vec без копирования в очередь.
    /// В лимите учитывается capacity; при отказе исходный Vec возвращается.
    /// Ошибки исполнения C приходят через CommandCompletion без возврата Vec.
    pub fn submit_try_send_owned(
        &self,
        peer: &DispatchPeer,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion, OwnedSendError> {
        self.submit_owned(peer, data, false)
    }
    /// Вытесняющая отправка с передачей Vec без копирования в очередь.
    /// В лимите учитывается capacity; при отказе исходный Vec возвращается.
    /// Ошибки исполнения C приходят через CommandCompletion без возврата Vec.
    pub fn submit_overwriting_owned(
        &self,
        peer: &DispatchPeer,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion, OwnedSendError> {
        self.submit_owned(peer, data, true)
    }
    /// Отключить конкретную сессию; повторно занятый id не адресуется.
    pub fn submit_disconnect(&self, peer: &DispatchPeer) -> Result<CommandCompletion> {
        self.submit(peer, 0, (), |()| Operation::Disconnect)
            .map_err(|(error, ())| error)
    }
    /// Попросить остановку, в том числе из callback; не ждёт завершения потока.
    pub fn request_stop(&self) -> Result<()> {
        self.0.stop()
    }
    /// Остановка запрошена либо worker завершился, в том числе из-за ошибки
    /// цикла: её сообщают событие Failed и stop владельца.
    pub fn is_stopped(&self) -> bool {
        self.0.stopped()
    }
}

/// Владелец фонового Dispatch. Drop из другого потока запрашивает остановку
/// и ждёт worker: после возврата callbacks больше не вызываются.
/// Из собственного callback используйте request_stop отправителя.
/// Если владелец всё же удалён на своём worker, self-join не производится;
/// поток завершится после возврата текущего callback.
///
/// Команды и входящие события делят поток: пока ждут обе стороны, после
/// каждых 32 команд обрабатывается до 32 событий. После события исполняется
/// столько команд с начала очереди, сколько поставил обработчик, но не более
/// 32; команды других отправителей, стоящие раньше, идут первыми.
///
/// Ошибка цикла, после которой сервер работать не может (например,
/// AdmissionPanicked), приходит обработчику один раз событием
/// [`DispatchEvent::Failed`], в том числе если stop уже запрошен. К этому
/// моменту очередь закрыта, C-сервер освобождён. Имя лобби освободится, когда
/// свои соединения закроют и клиенты: до этого новый сервер может получить
/// NameCollision. Больше обработчик не вызывается, stop возвращает ту же
/// ошибку. Обычная остановка и паника самого обработчика события Failed не дают.
///
/// ```no_run
/// use xshm::{DispatchEvent, DispatchOptions, DispatchWorker, QueueLimits};
/// let mut worker = DispatchWorker::start("my_lobby", DispatchOptions::default(),
///     QueueLimits::default(), |_, event| {
///         if let DispatchEvent::Connected { peer, registration } = event {
///             println!("{}: {}", peer.client_id(), registration.name);
///         }
///     })?;
/// let sender = worker.sender();
/// sender.request_stop()?;
/// worker.stop()?;
/// # Ok::<(), xshm::Error>(())
/// ```
#[derive(Debug)]
pub struct DispatchWorker {
    sender: DispatchSender,
    thread: Option<JoinHandle<Result<()>>>,
    failure: Option<Arc<Error>>,
}
type Admission = dyn FnMut(&Registration) -> bool + Send;
impl DispatchWorker {
    /// Запустить C-сервер в его потоке-владельце. Ошибка bind возвращается
    /// синхронно, без Failed. Handler работает без внутренних блокировок
    /// очереди и сразу получает отправителя, без инициализации через OnceLock.
    pub fn start<F>(
        lobby: &str,
        options: DispatchOptions,
        limits: QueueLimits,
        handler: F,
    ) -> Result<Self>
    where
        F: for<'a> FnMut(&DispatchSender, DispatchEvent<'a>) + Send + 'static,
    {
        Self::start_inner(lobby, options, limits, None, handler)
    }
    /// Как start, с обработчиком допуска, вызываемым внутри C next.
    pub fn start_with_admission<A, F>(
        lobby: &str,
        options: DispatchOptions,
        limits: QueueLimits,
        admission: A,
        handler: F,
    ) -> Result<Self>
    where
        A: FnMut(&Registration) -> bool + Send + 'static,
        F: for<'a> FnMut(&DispatchSender, DispatchEvent<'a>) + Send + 'static,
    {
        Self::start_inner(lobby, options, limits, Some(Box::new(admission)), handler)
    }
    fn start_inner<F>(
        lobby: &str,
        options: DispatchOptions,
        limits: QueueLimits,
        admission: Option<Box<Admission>>,
        mut handler: F,
    ) -> Result<Self>
    where
        F: for<'a> FnMut(&DispatchSender, DispatchEvent<'a>) + Send + 'static,
    {
        if limits.commands == 0 || limits.bytes == 0 {
            return Err(Error::InvalidConfig);
        }
        let capacity = options.channel.layout.c2s.max_message_size as usize;
        let lobby = lobby.to_owned();
        let (ready, receiver) = mpsc::channel();
        let thread = crate::thread_hook::spawn(
            thread::Builder::new().name("xshm-dispatch".to_owned()),
            move || {
                let server = match admission {
                    Some(admission) => {
                        DispatchServer::bind_with_admission(&lobby, options, admission)
                    }
                    None => DispatchServer::bind(&lobby, options),
                };
                let mut server = match server {
                    Ok(server) => server,
                    Err(error) => {
                        let _delivered = ready.send(Err(error));
                        return Ok(());
                    }
                };
                let shared = Arc::new(Shared::new(server.wake_handle(), limits));
                // Очередь закрывается перед C free, также при unwind worker-а.
                let close = CloseQueue(shared.clone());
                if ready.send(Ok(shared.clone())).is_err() {
                    return Ok(());
                }
                let sender = DispatchSender(shared);
                let result = serve(&mut server, &sender, capacity, &mut handler);
                drop(close);
                drop(server);
                result.map_err(|error| {
                    let error = Arc::new(error);
                    handler(
                        &sender,
                        DispatchEvent::Failed {
                            error: error.clone(),
                        },
                    );
                    Error::WorkerFailed(error)
                })
            },
        )?;
        let shared = match receiver.recv() {
            Ok(Ok(shared)) => shared,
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
            sender: DispatchSender(shared),
            thread: Some(thread),
            failure: None,
        })
    }
    /// Клон отправителя остаётся безопасен после stop/Drop, возвращая WorkerStopped.
    pub fn sender(&self) -> DispatchSender {
        self.sender.clone()
    }
    /// Остановить и дождаться worker. Отменяет ещё не выполненные команды.
    /// Повторный вызов сохраняет ошибку предыдущего завершения.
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
    /// Остановка уже запрошена или worker завершился.
    pub fn is_stopped(&self) -> bool {
        self.sender.0.stopped()
    }
}
impl Drop for DispatchWorker {
    fn drop(&mut self) {
        let _stopped = self.stop();
    }
}

/// Цикл владельца. Ok — остановка по запросу, Err — сервер неработоспособен.
fn serve<F>(
    server: &mut DispatchServer,
    sender: &DispatchSender,
    capacity: usize,
    handler: &mut F,
) -> Result<()>
where
    F: for<'a> FnMut(&DispatchSender, DispatchEvent<'a>),
{
    let shared = &sender.0;
    let mut buffer = vec![0; capacity];
    loop {
        if run_commands(server, shared, BATCH).is_break() {
            return Ok(());
        }
        for _ in 0..BATCH {
            let ControlFlow::Continue(wait) = shared.park() else {
                return Ok(());
            };
            let event = server.next_event(&mut buffer, wait)?;
            if matches!(wait, Wait::Infinite) {
                shared.unpark();
            }
            match event {
                // Событий нет либо пришла команда: её очередь.
                DispatchEvent::Wake | DispatchEvent::Timeout => break,
                event => handler(sender, event),
            }
            // Ответы обработчика не копятся всю пачку: иначе малая очередь,
            // которой хватало на одно событие, возвращала бы ему Full.
            let own = shared.own.swap(0, Ordering::Relaxed).min(BATCH);
            if run_commands(server, shared, own).is_break() {
                return Ok(());
            }
        }
    }
}

/// Исполнить не более limit команд; Break — запрошен stop.
fn run_commands(server: &mut DispatchServer, shared: &Shared, limit: usize) -> ControlFlow<()> {
    for _ in 0..limit {
        let Some(command) = shared.take()? else {
            break;
        };
        let result = match command.operation {
            Operation::Send {
                data,
                overwrite: false,
            } => server.try_send(&command.peer, &data),
            Operation::Send {
                data,
                overwrite: true,
            } => server.send_overwriting(&command.peer, &data),
            Operation::Disconnect => server.disconnect(&command.peer),
        };
        let _delivered = command.reply.send(result);
    }
    ControlFlow::Continue(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{Client, DispatchClientOptions};
    use std::time::Duration;

    /// Ожидание, которое не истекает, пока сигнал не потерян.
    pub(in crate::transport) const LOST: Duration = Duration::from_secs(10);
    /// Псевдослучайная задержка: от нуля до уступки кванта.
    pub(in crate::transport) struct Delay(u32);
    impl Delay {
        pub(in crate::transport) const fn new(seed: u32) -> Self {
            Self(seed.wrapping_mul(0x9E37_79B9) | 1)
        }
        pub(in crate::transport) fn pass(&mut self) {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            match self.0 % 8 {
                0..=3 => {}
                4 => thread::yield_now(),
                _ => (0..self.0 >> 20).for_each(|_| std::hint::spin_loop()),
            }
        }
    }
    fn connected(name: &str) -> (DispatchServer, DispatchPeer, Client) {
        let lobby = format!("xshm_{name}_{}", std::process::id());
        let mut server = DispatchServer::bind(&lobby, DispatchOptions::default()).unwrap();
        let connecting = thread::spawn(move || {
            Client::connect_dispatch(&lobby, 1, "owned", DispatchClientOptions::default(), None)
        });
        let mut buffer = vec![0; 65535];
        let peer = loop {
            if let DispatchEvent::Connected { peer, .. } = server
                .next_event(&mut buffer, Wait::For(Duration::from_secs(5)))
                .unwrap()
            {
                break peer;
            }
        };
        let (client, _) = connecting.join().unwrap().unwrap();
        (server, peer, client)
    }

    #[test]
    fn borrowed_data_is_copied_without_the_lock_and_limits_are_rechecked() {
        let (server, peer, _client) = connected("copy_dispatch");
        let limits = QueueLimits {
            commands: 2,
            bytes: 8,
        };
        let sender = DispatchSender(Arc::new(Shared::new(server.wake_handle(), limits)));
        let rejected = sender.submit_copied(&peer, 4, false, || {
            assert!(sender.0.queue.try_lock().is_ok());
            sender.submit_try_send_owned(&peer, vec![1; 5]).unwrap();
            vec![2; 4]
        });
        assert!(matches!(rejected, Err(Error::Full)));
        {
            let queue = sender.0.lock();
            assert_eq!((queue.bytes, queue.commands.len()), (5, 1));
        }
        let rejected = sender.submit_copied(&peer, 4, false, || panic!("лишняя копия"));
        assert!(matches!(rejected, Err(Error::Full)));
        let rejected = sender.submit_copied(&peer, 3, true, || {
            sender.request_stop().unwrap();
            vec![3; 3]
        });
        assert!(matches!(rejected, Err(Error::WorkerStopped)));
        assert_eq!(sender.0.lock().commands.len(), 1);
    }

    #[test]
    fn one_signal_wakes_a_sleeping_worker_for_the_whole_batch() {
        let (mut server, peer, _client) = connected("wake_dispatch");
        let limits = QueueLimits::default();
        let sender = DispatchSender(Arc::new(Shared::new(server.wake_handle(), limits)));
        let mut buffer = vec![0; 65535];
        let mut woken = || match server.next_event(&mut buffer, Wait::Immediate).unwrap() {
            DispatchEvent::Wake => true,
            DispatchEvent::Timeout => false,
            event => panic!("{event:?}"),
        };
        let infinite = || matches!(sender.0.park(), ControlFlow::Continue(Wait::Infinite));
        assert!(infinite());
        sender.submit_try_send(&peer, b"1").unwrap();
        assert!(woken());
        // Сигнал уже подан: следующие команды его не повторяют.
        sender.submit_try_send(&peer, b"2").unwrap();
        assert!(!woken());
        assert!(!infinite(), "очередь не пуста: спать нельзя");
        while let ControlFlow::Continue(Some(_)) = sender.0.take() {}
        sender.submit_try_send(&peer, b"3").unwrap();
        assert!(!woken(), "worker не спит и сам увидит команду");
        while let ControlFlow::Continue(Some(_)) = sender.0.take() {}
        assert!(infinite());
        sender.request_stop().unwrap();
        assert!(woken());
        assert!(sender.0.park().is_break());
    }

    /// Настоящие очередь и порт C, но с задержками в окнах между park и
    /// ожиданием, между пробуждением и чтением очереди и у отправителей.
    #[test]
    fn no_wakeup_is_lost_when_every_window_is_delayed() {
        const SENDERS: u32 = 4;
        const ROUNDS: u32 = 1500;
        let (mut server, peer, _client) = connected("stress_dispatch");
        let limits = QueueLimits {
            commands: 3,
            bytes: 64,
        };
        let sender = DispatchSender(Arc::new(Shared::new(server.wake_handle(), limits)));
        let mut buffer = vec![0; 65535];
        thread::scope(|scope| {
            for id in 0..SENDERS {
                let (sender, peer) = (sender.clone(), peer.clone());
                scope.spawn(move || {
                    let mut delay = Delay::new(id);
                    let started = std::time::Instant::now();
                    for n in 0..ROUNDS {
                        let data = [id.to_le_bytes(), n.to_le_bytes()].concat();
                        let completion = loop {
                            delay.pass();
                            match sender.submit_try_send(&peer, &data) {
                                Err(Error::Full) => {
                                    assert!(started.elapsed() < LOST * 2, "worker не отвечает");
                                    thread::yield_now();
                                }
                                result => break result.unwrap(),
                            }
                        };
                        // Нечётные ждут результата: worker успевает заснуть.
                        if n % 2 == 1 {
                            completion.wait_timeout(LOST).unwrap();
                        }
                    }
                });
            }
            let mut delay = Delay::new(SENDERS);
            let mut expected = [0; SENDERS as usize];
            loop {
                while let ControlFlow::Continue(Some(command)) = sender.0.take() {
                    let Operation::Send { data, .. } = &command.operation else {
                        panic!("expected send");
                    };
                    let (id, n) = data.split_at(4);
                    let id = u32::from_le_bytes(id.try_into().unwrap());
                    let next = &mut expected[id as usize];
                    assert_eq!(u32::from_le_bytes(n.try_into().unwrap()), *next);
                    *next += 1;
                    command.reply.send(Ok(())).unwrap_or_default();
                }
                if expected.iter().all(|&n| n == ROUNDS) {
                    break;
                }
                delay.pass();
                if matches!(sender.0.park(), ControlFlow::Continue(Wait::Infinite)) {
                    delay.pass();
                    let event = server.next_event(&mut buffer, Wait::For(LOST)).unwrap();
                    assert!(matches!(event, DispatchEvent::Wake), "{event:?}");
                    delay.pass();
                    sender.0.unpark();
                }
            }
        });
    }

    #[test]
    fn dispatch_owned_buffers_preserve_allocation_on_accept_full_and_close() {
        let (server, peer, _client) = connected("owned_dispatch");
        let sender = DispatchSender(Arc::new(Shared::new(
            server.wake_handle(),
            QueueLimits {
                commands: 1,
                bytes: 64,
            },
        )));
        for overwrite in [false, true] {
            let mut data = Vec::with_capacity(64);
            data.extend_from_slice(b"move");
            let pointer = data.as_ptr();
            let completion = if overwrite {
                sender.submit_overwriting_owned(&peer, data)
            } else {
                sender.submit_try_send_owned(&peer, data)
            }
            .unwrap();
            let mut oversized = Vec::with_capacity(65);
            oversized.push(9);
            let rejected_pointer = oversized.as_ptr();
            let error = sender.submit_try_send_owned(&peer, oversized).unwrap_err();
            assert!(matches!(error.error, Error::Full));
            assert_eq!(error.data.as_ptr(), rejected_pointer);
            let command = {
                let mut queue = sender.0.queue.lock().unwrap();
                assert_eq!(queue.bytes, 64);
                let command = queue.commands.pop_front().unwrap();
                queue.bytes -= command.bytes;
                command
            };
            match command.operation {
                Operation::Send {
                    data,
                    overwrite: actual,
                } => {
                    assert_eq!(data.as_ptr(), pointer);
                    assert_eq!(data, b"move");
                    assert_eq!(actual, overwrite);
                }
                Operation::Disconnect => panic!("expected send"),
            }
            command.reply.send(Ok(())).unwrap();
            assert_eq!(completion.try_result().unwrap(), Some(()));
            // Даже пустая очередь отказывает из-за capacity, а не len.
            let error = sender
                .submit_overwriting_owned(&peer, error.data)
                .unwrap_err();
            assert!(matches!(error.error, Error::Full));
            assert_eq!(error.data.as_ptr(), rejected_pointer);
        }
        let pending = sender.submit_try_send_owned(&peer, vec![1]).unwrap();
        drop(CloseQueue(sender.0.clone()));
        assert!(matches!(pending.try_result(), Err(Error::WorkerStopped)));
        let data = vec![2];
        let pointer = data.as_ptr();
        let error = sender.submit_overwriting_owned(&peer, data).unwrap_err();
        assert!(matches!(error.error, Error::WorkerStopped));
        assert_eq!(error.data.as_ptr(), pointer);
        // Отказ wake после закрытия C-сервера тоже возвращает исходный Vec,
        // не оставляя скрытой команды или занятого бюджета.
        let sender = DispatchSender(Arc::new(Shared::new(
            server.wake_handle(),
            QueueLimits::default(),
        )));
        drop(server);
        // Второй отказ доказывает, что первый не записал сигнал как поданный.
        let mut data = error.data;
        for _ in 0..2 {
            let error = sender.submit_try_send_owned(&peer, data).unwrap_err();
            assert!(matches!(
                error.error,
                Error::Disconnected(super::super::DisconnectReason::Local)
            ));
            assert_eq!(error.data.as_ptr(), pointer);
            data = error.data;
            let queue = sender.0.lock();
            assert!(queue.commands.is_empty());
            assert_eq!(queue.bytes, 0);
        }
        // Stop с отказавшим сигналом тоже можно повторить, а не считать поданным.
        for _ in 0..2 {
            assert!(matches!(sender.request_stop(), Err(Error::Disconnected(_))));
        }
    }
}
