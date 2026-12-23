//! Один поток владеет C-диспетчером; команды будят его, не опрашивая таймер.
use super::{
    DispatchEvent, DispatchOptions, DispatchPeer, DispatchServer, DispatchWake, Error,
    Registration, Result, Wait,
};
use std::collections::VecDeque;
use std::fmt;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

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

/// Место в очереди, занятое в том числе командами, которые worker уже забрал.
///
/// Прибавляют только под lock очереди, поэтому проверка под ним окончательна:
/// остальные могут лишь освобождать. Без lock ответ предварительный.
///
/// Отказ и освобождение упорядочены парой барьеров SeqCst. Отправитель отмечает,
/// что ждёт места, получает Full и засыпает; worker освобождает место, затем в
/// событии читает отметку. Release и Acquire не запрещают обоим прочесть старое:
/// отправитель — занятое место, worker — снятую отметку, и тогда будить некому.
/// Барьер стоит у отправителя между отметкой и повторным чтением счётчиков, а у
/// worker между вычитанием и событием. Чей барьер раньше в общем порядке, того
/// запись видит другой: либо отправитель находит место, либо worker — отметку.
#[derive(Debug)]
pub(super) struct Budget {
    limits: QueueLimits,
    commands: AtomicUsize,
    bytes: AtomicUsize,
}
impl Budget {
    pub(super) const fn new(limits: QueueLimits) -> Self {
        Self {
            limits,
            commands: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
        }
    }
    fn fits(&self, bytes: usize) -> bool {
        self.commands.load(Ordering::Acquire) < self.limits.commands
            && self
                .bytes
                .load(Ordering::Acquire)
                .checked_add(bytes)
                .is_some_and(|total| total <= self.limits.bytes)
    }
    /// Full возвращается только после барьера: успешный путь его не платит.
    pub(super) fn check(&self, bytes: usize) -> Result<()> {
        if self.fits(bytes) {
            return Ok(());
        }
        #[cfg(test)]
        tests::reach(tests::Point::BeforeFull);
        fence(Ordering::SeqCst);
        if self.fits(bytes) {
            Ok(())
        } else {
            Err(Error::Full)
        }
    }
    /// Занять место; вызывающий держит lock очереди и уже проверил лимит.
    pub(super) fn charge(&self, bytes: usize) {
        self.commands.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }
    /// Освободить место одной команды. Вызывается до её подтверждения и
    /// событий: узнавший о них увидит и место.
    pub(super) fn release(&self, bytes: usize) {
        #[cfg(test)]
        tests::reach(tests::Point::BeforeRelease);
        self.bytes.fetch_sub(bytes, Ordering::Release);
        self.commands.fetch_sub(1, Ordering::Release);
        fence(Ordering::SeqCst);
    }
    #[cfg(test)]
    pub(super) fn used(&self) -> (usize, usize) {
        (
            self.commands.load(Ordering::Acquire),
            self.bytes.load(Ordering::Acquire),
        )
    }
}

/// Дождаться потока worker и вернуть его исход.
pub(super) fn join(thread: JoinHandle<Result<()>>) -> Result<()> {
    thread.join().unwrap_or_else(|payload| {
        // Нагрузка чужая: её Drop тоже может паниковать, а stop вызывают и из
        // Drop владельца. Вторую не освобождаем: цепочка может не кончиться.
        if let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
            std::mem::forget(second);
        }
        Err(Error::WorkerPanicked)
    })
}

/// Отказ постановки owned-буфера в очередь. Команда не принята и не будет
/// выполнена; исходный Vec возвращён без копирования или изменения capacity.
/// После успешной постановки ошибки C приходят через CommandCompletion:
/// в этом случае буфер уже принадлежит worker и не возвращается.
/// `Debug` показывает длину буфера, но не содержимое: ошибку пишут в журнал.
#[derive(thiserror::Error)]
#[error("{error}")]
pub struct OwnedSendError {
    /// Причина отказа, например Full или WorkerStopped.
    #[source]
    pub error: Error,
    /// Исходный буфер для повторной попытки или повторного использования.
    pub data: Vec<u8>,
}
impl fmt::Debug for OwnedSendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedSendError")
            .field("error", &self.error)
            .field("data", &Hidden(&self.data))
            .finish()
    }
}
/// Сообщение в `Debug`: только длина.
pub(super) struct Hidden<'a>(pub &'a [u8]);
impl fmt::Debug for Hidden<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} байт", self.0.len())
    }
}

/// Однократное подтверждение фактической операции C, а не постановки в очередь.
/// Drop подтверждения не отменяет команду; stop отменяет невыполненные команды.
/// Постановка в очередь ещё не отправка: Full кольца и обрыв приходят только сюда.
#[derive(Debug)]
pub struct CommandCompletion {
    receiver: mpsc::Receiver<Result<()>>,
    worker: ThreadId,
}
impl CommandCompletion {
    #[cfg(test)]
    pub(super) fn is_pending(&self) -> bool {
        matches!(self.receiver.try_recv(), Err(mpsc::TryRecvError::Empty))
    }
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
    ///
    /// Подтверждение расходуется и при Timeout: исход команды узнать уже
    /// нельзя. Чтобы продолжить ожидание, используйте
    /// [`result_timeout`](Self::result_timeout).
    pub fn wait_timeout(self, duration: Duration) -> Result<()> {
        self.result_timeout(duration)?.ok_or(Error::Timeout)
    }
    /// Как wait_timeout, но подтверждение сохраняется: None означает, что срок
    /// истёк, а команда ещё не исполнена, и ждать можно снова.
    /// После результата подтверждение повторно не используется.
    pub fn result_timeout(&self, duration: Duration) -> Result<Option<()>> {
        if self.worker == thread::current().id() {
            return Err(Error::WouldDeadlock);
        }
        match self.receiver.recv_timeout(duration) {
            Ok(result) => result.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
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

enum Operation {
    Send { data: Vec<u8>, overwrite: bool },
    Disconnect,
}
impl fmt::Debug for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Send { data, overwrite } => f
                .debug_struct("Send")
                .field("data", &Hidden(data))
                .field("overwrite", overwrite)
                .finish(),
            Self::Disconnect => f.write_str("Disconnect"),
        }
    }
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
    sleep: Sleep,
}
#[derive(Debug)]
struct Shared {
    queue: Mutex<Queue>,
    wake: DispatchWake,
    budget: Budget,
    worker: ThreadId,
    /// Меняются только под lock очереди, читаются и без него.
    stop: AtomicBool,
    closed: AtomicBool,
    /// Команды, поставленные самим worker из обработчика и ещё не учтённые
    /// циклом. Пишет и читает только поток worker.
    own: AtomicUsize,
    /// Подмена отказа ядра при пробуждении.
    #[cfg(test)]
    fail_wake: AtomicBool,
}
impl Shared {
    fn new(wake: DispatchWake, limits: QueueLimits) -> Self {
        Self {
            queue: Mutex::new(Queue::default()),
            wake,
            budget: Budget::new(limits),
            worker: thread::current().id(),
            stop: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            own: AtomicUsize::new(0),
            #[cfg(test)]
            fail_wake: AtomicBool::new(false),
        }
    }
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Разбудить worker; ошибка не меняет состояние сна.
    fn signal(&self, queue: &mut Queue) -> Result<()> {
        #[cfg(test)]
        if self.fail_wake.load(Ordering::Relaxed) {
            return Err(Error::KernelCall);
        }
        self.wake.wake()?;
        queue.sleep = Sleep::Awake;
        Ok(())
    }
    fn stop(&self) -> Result<()> {
        let mut queue = self.lock();
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        self.stop.store(true, Ordering::Release);
        if queue.sleep != Sleep::Awake {
            self.signal(&mut queue)?;
        }
        Ok(())
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire)
    }
    /// Причина отказа команде. Окончательна только под lock очереди.
    fn admit(&self, bytes: usize) -> Result<()> {
        if self.stopped() {
            return Err(Error::WorkerStopped);
        }
        self.budget.check(bytes)
    }
    /// Следующая команда; Break — запрошен stop. Очередь забирается целиком,
    /// чтобы не брать её lock на каждую команду.
    fn take(&self, taken: &mut VecDeque<Command>) -> ControlFlow<(), Option<Command>> {
        if self.stop.load(Ordering::Acquire) {
            return ControlFlow::Break(());
        }
        if taken.is_empty() {
            let mut queue = self.lock();
            queue.sleep = Sleep::Awake;
            std::mem::swap(&mut queue.commands, taken);
        }
        let command = taken.pop_front();
        if let Some(command) = &command {
            self.budget.release(command.bytes);
        }
        ControlFlow::Continue(command)
    }
    /// Выбрать ожидание. Infinite разрешён, только если под этим же lock
    /// очередь пуста: команда, вставленная позже, увидит Idle и подаст сигнал,
    /// а он сохраняется до ожидания, даже если worker ещё не уснул.
    fn park(&self, taken: &VecDeque<Command>) -> ControlFlow<(), Wait> {
        if !taken.is_empty() {
            return if self.stop.load(Ordering::Acquire) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(Wait::Immediate)
            };
        }
        let mut queue = self.lock();
        if self.stop.load(Ordering::Acquire) {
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
    /// Закрыть очередь, затем отменить уже забранные и оставшиеся команды.
    fn close(&self, taken: VecDeque<Command>) {
        let commands = {
            let mut queue = self.lock();
            self.closed.store(true, Ordering::Release);
            std::mem::take(&mut queue.commands)
        };
        for command in taken.into_iter().chain(commands) {
            self.budget.release(command.bytes);
            let _delivered = command.reply.send(Err(Error::WorkerStopped));
        }
    }
}
struct CloseQueue(Arc<Shared>);
impl Drop for CloseQueue {
    fn drop(&mut self) {
        self.0.close(VecDeque::new());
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
        if let Err(error) = self.0.admit(bytes) {
            return Err((error, input));
        }
        // Worker берёт команды под этим же lock. Сигнал до вставки безопасен:
        // он не увидит пустую очередь, а при ошибке исходный input не потреблён.
        if queue.sleep == Sleep::Idle
            && let Err(error) = self.0.signal(&mut queue)
        {
            return Err((error, input));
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
        self.0.budget.charge(bytes);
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
        self.0.admit(len)?;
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
    /// Место команды освобождается до её подтверждения.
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
/// Не вызывайте stop и не освобождайте worker в `DllMain` и в деструкторах
/// статических объектов DLL. Там удерживается блокировка загрузчика, без
/// которой поток worker не завершится: ожидание не кончится никогда.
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
                let mut taken = VecDeque::new();
                // Очередь закрывается перед C free, также при unwind worker-а.
                let _close = CloseQueue(shared.clone());
                if ready.send(Ok(shared.clone())).is_err() {
                    return Ok(());
                }
                let sender = DispatchSender(shared);
                let result = serve(&mut server, &sender, capacity, &mut taken, &mut handler);
                sender.0.close(taken);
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
                join(thread)?;
                return Err(error);
            }
            Err(_) => {
                join(thread)?;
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
    taken: &mut VecDeque<Command>,
    handler: &mut F,
) -> Result<()>
where
    F: for<'a> FnMut(&DispatchSender, DispatchEvent<'a>),
{
    let shared = &sender.0;
    let mut buffer = vec![0; capacity];
    loop {
        if run_commands(server, shared, taken, BATCH).is_break() {
            return Ok(());
        }
        for _ in 0..BATCH {
            let ControlFlow::Continue(wait) = shared.park(taken) else {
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
            if run_commands(server, shared, taken, own).is_break() {
                return Ok(());
            }
        }
    }
}

/// Исполнить не более limit команд; Break — запрошен stop.
fn run_commands(
    server: &mut DispatchServer,
    shared: &Shared,
    taken: &mut VecDeque<Command>,
    limit: usize,
) -> ControlFlow<()> {
    for _ in 0..limit {
        let Some(command) = shared.take(taken)? else {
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

    /// Место в Budget, где тест вмешивается вместо другого потока.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(in crate::transport) enum Point {
        /// Первая проверка места не нашла.
        BeforeFull,
        /// Место команды ещё занято.
        BeforeRelease,
    }
    type Observer = Box<dyn FnMut(Point)>;
    thread_local! {
        static OBSERVER: std::cell::RefCell<Option<Observer>> =
            const { std::cell::RefCell::new(None) };
    }
    /// На время вызова наблюдатель снят: его действия сами себя не наблюдают.
    pub(in crate::transport) fn reach(point: Point) {
        if let Some(mut observer) = OBSERVER.take() {
            observer(point);
            OBSERVER.set(Some(observer));
        }
    }
    /// Наблюдать за Budget в этом потоке, пока выполняется `run`.
    pub(in crate::transport) fn observed(
        observer: impl FnMut(Point) + 'static,
        run: impl FnOnce(),
    ) {
        OBSERVER.set(Some(Box::new(observer)));
        run();
        OBSERVER.set(None);
    }

    /// Отказ, во время которого место освободилось, — уже не отказ: событие об
    /// этом месте могло пройти до того, как отправитель начал его ждать.
    #[test]
    fn space_released_during_the_check_is_not_reported_as_full() {
        for limits in [
            QueueLimits {
                commands: 1,
                bytes: 8,
            },
            QueueLimits {
                commands: 2,
                bytes: 4,
            },
        ] {
            let budget = Arc::new(Budget::new(limits));
            budget.charge(4);
            assert!(matches!(budget.check(4), Err(Error::Full)));
            let other = budget.clone();
            observed(
                move |point| {
                    if point == Point::BeforeFull {
                        other.release(4);
                    }
                },
                || budget.check(4).unwrap(),
            );
            assert_eq!(budget.used(), (0, 0));
        }
    }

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
        assert_eq!(sender.0.budget.used(), (1, 5));
        assert_eq!(sender.0.lock().commands.len(), 1);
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
        let taken = &mut VecDeque::new();
        let infinite =
            |taken: &_| matches!(sender.0.park(taken), ControlFlow::Continue(Wait::Infinite));
        assert!(infinite(taken));
        sender.submit_try_send(&peer, b"1").unwrap();
        assert!(woken());
        // Сигнал уже подан: следующие команды его не повторяют.
        sender.submit_try_send(&peer, b"2").unwrap();
        assert!(!woken());
        assert!(!infinite(taken), "очередь не пуста: спать нельзя");
        while let ControlFlow::Continue(Some(_)) = sender.0.take(taken) {}
        sender.submit_try_send(&peer, b"3").unwrap();
        assert!(!woken(), "worker не спит и сам увидит команду");
        while let ControlFlow::Continue(Some(_)) = sender.0.take(taken) {}
        assert!(infinite(taken));
        assert!(matches!(sender.0.take(taken), ControlFlow::Continue(None)));
        sender.submit_try_send(&peer, b"4").unwrap();
        assert!(!woken(), "worker взялся за очередь после пробуждения");
        while let ControlFlow::Continue(Some(_)) = sender.0.take(taken) {}
        assert!(infinite(taken));
        sender.request_stop().unwrap();
        assert!(woken());
        assert!(sender.0.park(taken).is_break());
    }

    #[test]
    fn taken_commands_keep_order_and_budget_without_the_lock() {
        let (server, peer, _client) = connected("taken_dispatch");
        let limits = QueueLimits {
            commands: 3,
            bytes: 64,
        };
        let sender = DispatchSender(Arc::new(Shared::new(server.wake_handle(), limits)));
        let byte = |command: ControlFlow<(), Option<Command>>| match command {
            ControlFlow::Continue(Some(Command {
                operation: Operation::Send { data, .. },
                ..
            })) => data[0],
            command => panic!("{command:?}"),
        };
        for n in 0..3 {
            sender.submit_try_send(&peer, &[n]).unwrap();
        }
        let mut taken = VecDeque::new();
        assert_eq!(byte(sender.0.take(&mut taken)), 0);
        assert_eq!((taken.len(), sender.0.lock().commands.len()), (2, 0));
        // Не начатые команды занимают место, начатая — уже нет.
        assert_eq!(sender.0.budget.used(), (2, 2));
        sender.submit_try_send(&peer, &[3]).unwrap();
        assert!(matches!(
            sender.submit_try_send(&peer, &[4]),
            Err(Error::Full)
        ));
        let (done_tx, done_rx) = mpsc::channel();
        let guard = sender.0.lock();
        let shared = sender.0.clone();
        let worker = thread::spawn(move || {
            assert!(shared.admit(1).is_err());
            assert!(matches!(
                shared.park(&taken),
                ControlFlow::Continue(Wait::Immediate)
            ));
            let command = shared.take(&mut taken);
            done_tx.send((command, taken)).unwrap();
        });
        let result = done_rx.recv_timeout(LOST);
        drop(guard);
        worker.join().unwrap();
        let (command, mut taken) = result.expect("ожидание занятого lock");
        assert_eq!(byte(command), 1);
        // Новая команда не обгоняет забранные.
        assert_eq!(byte(sender.0.take(&mut taken)), 2);
        assert_eq!(byte(sender.0.take(&mut taken)), 3);
        assert_eq!(sender.0.budget.used(), (0, 0));
    }

    #[test]
    fn debug_shows_the_length_of_messages_and_not_their_bytes() {
        let (server, peer, _client) = connected("debug_dispatch");
        let limits = QueueLimits::default();
        let sender = DispatchSender(Arc::new(Shared::new(server.wake_handle(), limits)));
        sender.submit_try_send(&peer, &[201; 3]).unwrap();
        let queue = format!("{:?}", sender.0.lock().commands);
        assert!(
            queue.contains("3 байт") && !queue.contains("201, 201"),
            "{queue}"
        );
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
            let mut taken = VecDeque::new();
            loop {
                while let ControlFlow::Continue(Some(command)) = sender.0.take(&mut taken) {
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
                if matches!(sender.0.park(&taken), ControlFlow::Continue(Wait::Infinite)) {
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
    fn cancelled_commands_release_their_space_before_the_outcome() {
        let (server, peer, _client) = connected("release_dispatch");
        let limits = QueueLimits::default();
        let sender = DispatchSender(Arc::new(Shared::new(server.wake_handle(), limits)));
        let pending = [(); 2].map(|()| sender.submit_try_send(&peer, b"data").unwrap());
        let mut taken = VecDeque::new();
        std::mem::swap(&mut taken, &mut sender.0.lock().commands);
        let queued = sender.submit_try_send(&peer, b"last").unwrap();
        let mut order = pending.into_iter().chain([queued]);
        let shared = sender.0.clone();
        observed(
            move |_| {
                let next = order.next().unwrap();
                assert!(next.is_pending(), "исход известен раньше места");
            },
            || shared.close(taken),
        );
        assert_eq!(sender.0.budget.used(), (0, 0));
    }

    #[test]
    fn stop_can_be_repeated_after_a_failed_wake() {
        let lobby = format!("xshm_stop_dispatch_{}", std::process::id());
        let limits = QueueLimits::default();
        let options = DispatchOptions::default();
        let mut worker = DispatchWorker::start(&lobby, options, limits, |_, _| {}).unwrap();
        let shared = worker.sender.0.clone();
        // Новая очередь тоже считается спящей. После исполненной команды сон
        // означает, что поток дошёл до ожидания и сам stop уже не увидит.
        let (_server, foreign, _client) = connected("stop_foreign");
        let completion = worker.sender().submit_disconnect(&foreign).unwrap();
        assert!(matches!(
            completion.wait_timeout(LOST),
            Err(Error::Disconnected(_))
        ));
        shared.fail_wake.store(true, Ordering::Relaxed);
        let started = std::time::Instant::now();
        while shared.lock().sleep != Sleep::Idle {
            assert!(started.elapsed() < LOST, "worker не засыпает");
            thread::yield_now();
        }
        for _ in 0..2 {
            assert!(matches!(worker.stop(), Err(Error::KernelCall)));
            assert!(worker.is_stopped());
        }
        shared.fail_wake.store(false, Ordering::Relaxed);
        worker.stop().unwrap();
        assert!(shared.closed.load(Ordering::Acquire), "поток завершён");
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
            assert_eq!(sender.0.budget.used(), (1, 64));
            let ControlFlow::Continue(Some(command)) = sender.0.take(&mut VecDeque::new()) else {
                panic!("команда не принята");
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
            assert!(sender.0.lock().commands.is_empty());
            assert_eq!(sender.0.budget.used(), (0, 0));
        }
        // Stop с отказавшим сигналом тоже можно повторить, а не считать поданным.
        for _ in 0..2 {
            assert!(matches!(sender.request_stop(), Err(Error::Disconnected(_))));
        }
    }
}
