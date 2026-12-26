//! Один поток владеет C-диспетчером; команды будят его, не опрашивая таймер.
use super::client_queue::SendMode;
use super::{
    DisconnectReason, DispatchEvent, DispatchOptions, DispatchPeer, DispatchServer, DispatchWake,
    Error, Registration, Result, Wait,
};
use std::any::Any;
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::ops::ControlFlow;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

/// Наибольшая пачка команд либо входящих событий: ни одно направление не
/// занимает worker надолго, пока ждёт другое.
pub(super) const BATCH: usize = 32;

/// Как часто проверять очередь и остановку, пока отказывает порт C. Сигнал идёт
/// через него же и до починки не дойдёт, а вызов без срока не вернётся.
const DEAF_CHECK: Duration = Duration::from_secs(1);
/// То же после починки, до конца worker. Сообщая об отказе, C читает порт ещё раз
/// и может отдать сигнал, не закончив серию отказов; о следующем в ней не скажет.
/// В модульных тестах короче, чтобы не ждать её целиком.
const MENDED_CHECK: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });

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
    /// Максимум команд, ожидающих выполнения. Отключения
    /// ([`DispatchSender::submit_disconnect`]) считаются отдельно, их столько же.
    pub commands: usize,
    /// Максимум байт буферов: длина для `&[u8]`, capacity для `Vec<u8>`.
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
    /// Занять место до постановки команды; условия те же, что у charge.
    pub(super) fn reserve(&self, bytes: usize) -> Reserved<'_> {
        self.charge(bytes);
        Reserved {
            budget: self,
            bytes,
        }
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

/// Место, занятое до копирования сообщения. Drop его возвращает.
#[derive(Debug)]
pub(super) struct Reserved<'a> {
    budget: &'a Budget,
    bytes: usize,
}
impl Reserved<'_> {
    /// Передать место команде: теперь его освободит её исход.
    pub(super) const fn hand_over(self) {
        std::mem::forget(self);
    }
}
impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

/// Сколько worker досылает очередь. Меняется под lock очереди.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Drain {
    /// Один проход: всё, что можно отправить не ожидая.
    Pass,
    Until(Instant),
    Endless,
}
impl Drain {
    pub(super) fn new(wait: Wait) -> Result<Self> {
        let milliseconds = wait.milliseconds()?;
        match wait {
            Wait::Infinite => Ok(Self::Endless),
            Wait::For(limit) if milliseconds != 0 => Instant::now()
                .checked_add(limit)
                .map(Self::Until)
                .ok_or(Error::TimeoutTooLarge),
            Wait::For(_) | Wait::Immediate => Ok(Self::Pass),
        }
    }
    pub(super) fn expired(self) -> bool {
        matches!(self, Self::Until(end) if Instant::now() >= end)
    }
    /// Сколько можно ждать места.
    pub(super) fn wait(self) -> Wait {
        match self {
            Self::Pass => Wait::Immediate,
            Self::Until(end) => Wait::For(end.saturating_duration_since(Instant::now())),
            Self::Endless => Wait::Infinite,
        }
    }
}

/// Чем кончилась досылка очереди ([`ClientWorker::stop_after_drain`],
/// [`DispatchWorker::stop_after_drain`]).
///
/// Команда, которая исполнилась с собственной ошибкой, например try-отправка с
/// [`Error::Full`], не входит ни в одно из чисел; успешный `submit_disconnect` тоже.
///
/// [`ClientWorker::stop_after_drain`]: super::ClientWorker::stop_after_drain
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DrainOutcome {
    /// Сообщения, записанные в кольцо после вызова. Прочёл ли их пир, неизвестно.
    pub sent: usize,
    /// Команды, не исполненные из-за срока, `request_stop` или ухода пира.
    pub cancelled: usize,
}
/// Счёт досылки. Ведёт worker, владелец читает после join.
#[derive(Debug, Default)]
pub(super) struct Tally {
    sent: AtomicUsize,
    cancelled: AtomicUsize,
}
impl Tally {
    pub(super) fn count<T>(&self, result: &Result<T>, message: bool) {
        let counter = match result {
            Ok(_) if message => &self.sent,
            Err(
                Error::WorkerStopped
                | Error::WorkerFailed(_)
                | Error::SendClosed
                | Error::Disconnected(_),
            ) => &self.cancelled,
            _ => return,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) fn outcome(&self) -> DrainOutcome {
        DrainOutcome {
            sent: self.sent.load(Ordering::Relaxed),
            cancelled: self.cancelled.load(Ordering::Relaxed),
        }
    }
}

/// Освободить нагрузку перехваченной паники. Она чужая, её Drop тоже может
/// паниковать, а вызывают это из callback C и из Drop владельца. Вторую не
/// освобождаем: цепочка может не кончиться.
pub(super) fn discard_panic(payload: Box<dyn Any + Send>) {
    if let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        std::mem::forget(second);
    }
}

/// Последний вызов обработчика, после ошибки worker. Паника обработчика, в том
/// числе в Drop его значений, эту ошибку не подменяет.
pub(super) fn last_call<H>(mut handler: H, call: impl FnOnce(&mut H)) {
    let called = catch_unwind(AssertUnwindSafe(|| call(&mut handler)));
    let dropped = catch_unwind(AssertUnwindSafe(|| drop(handler)));
    for payload in [called, dropped]
        .into_iter()
        .filter_map(std::result::Result::err)
    {
        discard_panic(payload);
    }
}

/// Дождаться потока worker и вернуть его исход.
pub(super) fn join(thread: JoinHandle<Result<()>>) -> Result<()> {
    thread.join().unwrap_or_else(|payload| {
        discard_panic(payload);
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
/// Буфер теряется; кому он нужен, берёт поле `data`.
impl From<OwnedSendError> for Error {
    fn from(refused: OwnedSendError) -> Self {
        refused.error
    }
}
/// Сообщение в `Debug`: только длина.
pub(super) struct Hidden<'a>(pub &'a [u8]);
impl fmt::Debug for Hidden<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} байт", self.0.len())
    }
}

/// Сообщение записано в кольцо; прочёл ли его пир, неизвестно.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sent {
    /// Сколько непрочитанных сообщений вытеснила отправка; без вытеснения — 0.
    pub overwritten: u32,
}

/// Однократное подтверждение фактической операции C, а не постановки в очередь:
/// [`Sent`] у отправки, `()` у отключения.
/// Drop подтверждения не отменяет команду; stop отменяет невыполненные команды.
/// Постановка в очередь ещё не отправка: Full кольца и обрыв приходят только сюда.
#[derive(Debug)]
#[must_use = "отказ самой отправки приходит только сюда"]
pub struct CommandCompletion<T> {
    receiver: mpsc::Receiver<Result<T>>,
    worker: ThreadId,
}
impl<T> CommandCompletion<T> {
    #[cfg(test)]
    pub(super) fn is_pending(&self) -> bool {
        matches!(self.receiver.try_recv(), Err(mpsc::TryRecvError::Empty))
    }
    pub(super) const fn new(receiver: mpsc::Receiver<Result<T>>, worker: ThreadId) -> Self {
        Self { receiver, worker }
    }
    /// Дождаться исполнения. В callback своего worker вернёт WouldDeadlock;
    /// команда останется в очереди и будет исполнена после callback.
    ///
    /// Timeout не отменяет команду, но её исход узнать уже нельзя. Чтобы
    /// продолжить ожидание, используйте [`result_timeout`](Self::result_timeout).
    pub fn wait(self, wait: Wait) -> Result<T> {
        self.result_timeout(wait)?.ok_or(Error::Timeout)
    }
    /// Как wait, но подтверждение сохраняется: None означает, что срок
    /// истёк, а команда ещё не исполнена, и ждать можно снова.
    /// После результата подтверждение повторно не используется.
    pub fn result_timeout(&self, wait: Wait) -> Result<Option<T>> {
        if self.worker == thread::current().id() {
            return Err(Error::WouldDeadlock);
        }
        let result = match wait {
            Wait::Immediate => return self.try_result(),
            Wait::For(limit) => self.receiver.recv_timeout(limit),
            Wait::Infinite => self.receiver.recv().map_err(Into::into),
        };
        match result {
            Ok(result) => result.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Error::WorkerStopped),
        }
    }
    /// Проверить подтверждение без ожидания; можно и в callback. Some означает
    /// успешное завершение; после результата подтверждение повторно не используется.
    pub fn try_result(&self) -> Result<Option<T>> {
        match self.receiver.try_recv() {
            Ok(result) => result.map(Some),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(Error::WorkerStopped),
        }
    }
}

type Reply<T> = mpsc::Sender<Result<T>>;
enum Operation {
    Send {
        data: Vec<u8>,
        mode: SendMode,
        reply: Reply<Sent>,
    },
    Disconnect {
        reply: Reply<()>,
    },
}
impl fmt::Debug for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Send { data, mode, .. } => f
                .debug_struct("Send")
                .field("data", &Hidden(data))
                .field("mode", mode)
                .finish_non_exhaustive(),
            Self::Disconnect { .. } => f.write_str("Disconnect"),
        }
    }
}
#[derive(Debug)]
struct Command {
    peer: DispatchPeer,
    operation: Operation,
    bytes: usize,
}

/// Команды, которые worker уже забрал из общей очереди. Место в ней они занимают
/// до своего исхода.
#[derive(Debug, Default)]
struct Backlog {
    /// Ещё не начатые, в порядке постановки.
    taken: VecDeque<Command>,
    /// По клиенту: его lossless, которой не хватило места, и всё, что стоит за ней.
    /// Клиент выбывает отсюда, когда его команды кончились или ушёл он сам.
    waiting: HashMap<DispatchPeer, VecDeque<Command>>,
    /// Те из ожидавших, кому пора пробовать снова.
    ready: VecDeque<DispatchPeer>,
    /// Досылка началась, и ожидавшим дана ещё одна попытка.
    draining: bool,
}
impl Backlog {
    fn is_empty(&self) -> bool {
        self.taken.is_empty() && self.waiting.is_empty()
    }
    fn runnable(&self) -> bool {
        !self.taken.is_empty() || !self.ready.is_empty()
    }
    /// Клиенту есть место.
    fn wake(&mut self, peer: DispatchPeer) {
        if self.waiting.contains_key(&peer) && !self.ready.contains(&peer) {
            self.ready.push_back(peer);
        }
    }
    fn wake_all(&mut self) {
        self.ready = self.waiting.keys().cloned().collect();
    }
    /// Отдать команды ушедшего клиента.
    fn leave(&mut self, peer: &DispatchPeer) -> VecDeque<Command> {
        self.ready.retain(|ready| ready != peer);
        self.waiting.remove(peer).unwrap_or_default()
    }
}

#[derive(Debug, Default)]
struct Queue {
    commands: VecDeque<Command>,
    sleep: Sleep,
    drain: Option<Drain>,
}
#[derive(Debug)]
struct Shared {
    queue: Mutex<Queue>,
    wake: DispatchWake,
    budget: Budget,
    /// Отключения. Отдельно, чтобы отложенные lossless молчащего клиента не
    /// мешали его же отключить.
    disconnects: Budget,
    worker: ThreadId,
    /// Меняются только под lock очереди, читаются и без него.
    stop: AtomicBool,
    draining: AtomicBool,
    closed: AtomicBool,
    tally: Tally,
    /// Команды, поставленные самим worker из обработчика и ещё не учтённые
    /// циклом. Пишет и читает только поток worker.
    own: AtomicUsize,
    /// Подмена отказа ядра при пробуждении.
    #[cfg(test)]
    fail_wake: AtomicBool,
    /// Подмена отказа `next_event`.
    #[cfg(test)]
    fail_next: AtomicBool,
    /// Подмена отказавшего порта: сигнал принят, но не доставлен.
    #[cfg(test)]
    lose_wake: AtomicBool,
    /// Подмена следующего события отказом ожидания сервера.
    #[cfg(test)]
    fault_next: AtomicBool,
    /// Сколько ожиданий укорочено до DEAF_CHECK.
    #[cfg(test)]
    short_waits: AtomicUsize,
}
impl Shared {
    fn new(wake: DispatchWake, limits: QueueLimits) -> Self {
        Self {
            queue: Mutex::new(Queue::default()),
            wake,
            budget: Budget::new(limits),
            disconnects: Budget::new(QueueLimits { bytes: 0, ..limits }),
            worker: thread::current().id(),
            stop: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            tally: Tally::default(),
            own: AtomicUsize::new(0),
            #[cfg(test)]
            fail_wake: AtomicBool::new(false),
            #[cfg(test)]
            fail_next: AtomicBool::new(false),
            #[cfg(test)]
            lose_wake: AtomicBool::new(false),
            #[cfg(test)]
            fault_next: AtomicBool::new(false),
            #[cfg(test)]
            short_waits: AtomicUsize::new(0),
        }
    }
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Подать сигнал порту C.
    fn post(&self) -> Result<()> {
        #[cfg(test)]
        if self.fail_wake.load(Ordering::Relaxed) {
            return Err(Error::KernelCall { status: 0 });
        }
        #[cfg(test)]
        if self.lose_wake.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.wake.wake()
    }
    /// Разбудить worker; ошибка не меняет состояние сна.
    fn signal(&self, queue: &mut Queue) -> Result<()> {
        self.post()?;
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
    fn drain(&self, drain: Drain) -> Result<()> {
        let mut queue = self.lock();
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        queue.drain = Some(drain);
        self.draining.store(true, Ordering::Release);
        if queue.sleep != Sleep::Awake {
            self.signal(&mut queue)?;
        }
        Ok(())
    }
    /// Новых команд больше нет.
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
            || self.draining.load(Ordering::Acquire)
            || self.closed.load(Ordering::Acquire)
    }
    /// Дальше исполнять нельзя: запрошен stop либо вышел срок досылки.
    fn halted(&self) -> bool {
        self.stop.load(Ordering::Acquire)
            || self.draining.load(Ordering::Acquire)
                && self.lock().drain.is_some_and(Drain::expired)
    }
    /// Причина отказа отправке. Окончательна только под lock очереди.
    fn admit(&self, bytes: usize) -> Result<()> {
        if self.stopped() {
            return Err(Error::WorkerStopped);
        }
        self.budget.check(bytes)
    }
    /// Подать сигнал, если новая команда иначе осталась бы незамеченной. До вставки
    /// это безопасно: worker берёт команды под этим же lock и пустую очередь не
    /// увидит, а при ошибке команды ещё нет.
    fn rouse(&self, queue: &mut Queue) -> Result<()> {
        if queue.sleep == Sleep::Idle {
            self.signal(queue)?;
        }
        Ok(())
    }
    /// Вставить команду, место которой уже занято.
    fn push(&self, queue: &mut Queue, command: Command) {
        if thread::current().id() == self.worker {
            self.own.fetch_add(1, Ordering::Relaxed);
        }
        queue.commands.push_back(command);
    }
    /// Следующая команда. Очередь забирается целиком, чтобы не брать её lock на
    /// каждую команду.
    fn take(&self, taken: &mut VecDeque<Command>) -> Option<Command> {
        if taken.is_empty() {
            let mut queue = self.lock();
            queue.sleep = Sleep::Awake;
            std::mem::swap(&mut queue.commands, taken);
        }
        taken.pop_front()
    }
    /// Выбрать ожидание; Break — запрошен stop либо досылать больше нечего.
    /// Уснуть можно, только если под этим же lock очередь пуста: команда,
    /// вставленная позже, увидит Idle и подаст сигнал, а он сохраняется до
    /// ожидания, даже если worker ещё не уснул.
    fn park(&self, backlog: &Backlog) -> ControlFlow<(), Wait> {
        if backlog.runnable() {
            return if self.halted() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(Wait::Immediate)
            };
        }
        let mut queue = self.lock();
        if self.stop.load(Ordering::Acquire) {
            return ControlFlow::Break(());
        }
        // Досылку, начатую после прохода команд, замечает следующий проход.
        if !queue.commands.is_empty() || queue.drain.is_some() && !backlog.draining {
            queue.sleep = Sleep::Awake;
            return ControlFlow::Continue(Wait::Immediate);
        }
        let wait = match queue.drain {
            None => Wait::Infinite,
            Some(drain) if backlog.is_empty() || drain == Drain::Pass || drain.expired() => {
                return ControlFlow::Break(());
            }
            Some(drain) => drain.wait(),
        };
        queue.sleep = Sleep::Idle;
        ControlFlow::Continue(wait)
    }
    /// Сон закончился: до следующего park сигналы не нужны.
    fn unpark(&self) {
        self.lock().sleep = Sleep::Awake;
    }
    /// Сообщить исход. Место освобождается раньше: узнавший об исходе увидит и его.
    fn finish<T>(&self, bytes: usize, reply: &Reply<T>, result: Result<T>, message: bool) {
        let budget = if message {
            &self.budget
        } else {
            &self.disconnects
        };
        budget.release(bytes);
        if self.draining.load(Ordering::Acquire) {
            self.tally.count(&result, message);
        }
        let _delivered = reply.send(result);
    }
    fn cancel(&self, command: Command, error: Error) {
        match command.operation {
            Operation::Send { reply, .. } => self.finish(command.bytes, &reply, Err(error), true),
            Operation::Disconnect { reply } => {
                self.finish(command.bytes, &reply, Err(error), false);
            }
        }
    }
    /// Закрыть очередь, затем отменить уже забранные и оставшиеся команды.
    /// Ожидавшие места узнают ошибку, с которой кончил worker.
    fn close(&self, backlog: Backlog, failure: Option<&Arc<Error>>) {
        let commands = {
            let mut queue = self.lock();
            self.closed.store(true, Ordering::Release);
            std::mem::take(&mut queue.commands)
        };
        for command in backlog.waiting.into_values().flatten() {
            let error = failure.map_or(Error::WorkerStopped, |failure| {
                Error::WorkerFailed(failure.clone())
            });
            self.cancel(command, error);
        }
        for command in backlog.taken.into_iter().chain(commands) {
            self.cancel(command, Error::WorkerStopped);
        }
    }
}
struct CloseQueue(Arc<Shared>);
impl Drop for CloseQueue {
    fn drop(&mut self) {
        self.0.close(Backlog::default(), None);
    }
}

/// Событие [`DispatchWorker`]: то же, что у [`DispatchEvent`], и ошибка самого worker.
///
/// `Debug` показывает длину сообщения, но не содержимое: события пишут в журнал.
#[non_exhaustive]
pub enum DispatchWorkerEvent<'buffer> {
    /// См. [`DispatchEvent::Connected`].
    Connected {
        peer: DispatchPeer,
        registration: Arc<Registration>,
    },
    /// См. [`DispatchEvent::Message`].
    Message {
        peer: DispatchPeer,
        data: &'buffer [u8],
        registration: Arc<Registration>,
    },
    /// См. [`DispatchEvent::Disconnected`]. Отложенные lossless этого клиента уже
    /// получили `Error::Disconnected` с той же причиной.
    Disconnected {
        peer: DispatchPeer,
        reason: DisconnectReason,
        error: Option<Error>,
        registration: Arc<Registration>,
    },
    /// См. [`DispatchEvent::Fault`]: worker продолжает работать.
    Fault {
        client_id: Option<u32>,
        error: Error,
        registration: Option<Arc<Registration>>,
    },
    /// Неустранимая ошибка цикла: последнее событие, приходит ровно один раз.
    /// Очередь и C-сервер уже закрыты, клиенты отключены без отдельных
    /// Disconnected. Ту же ошибку вернёт stop.
    Failed { error: Arc<Error> },
}
impl fmt::Debug for DispatchWorkerEvent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connected { peer, registration } => f
                .debug_struct("Connected")
                .field("peer", peer)
                .field("registration", registration)
                .finish(),
            Self::Message {
                peer,
                data,
                registration,
            } => f
                .debug_struct("Message")
                .field("peer", peer)
                .field("data", &Hidden(data))
                .field("registration", registration)
                .finish(),
            Self::Disconnected {
                peer,
                reason,
                error,
                registration,
            } => f
                .debug_struct("Disconnected")
                .field("peer", peer)
                .field("reason", reason)
                .field("error", error)
                .field("registration", registration)
                .finish(),
            Self::Fault {
                client_id,
                error,
                registration,
            } => f
                .debug_struct("Fault")
                .field("client_id", client_id)
                .field("error", error)
                .field("registration", registration)
                .finish(),
            Self::Failed { error } => f.debug_struct("Failed").field("error", error).finish(),
        }
    }
}

/// Разделяемый отправитель команд. Не владеет C-сервером и не продлевает его работу.
#[derive(Debug, Clone)]
pub struct DispatchSender(Arc<Shared>);
impl DispatchSender {
    fn completion<T>(&self) -> (Reply<T>, CommandCompletion<T>) {
        let (reply, receiver) = mpsc::channel();
        (reply, CommandCompletion::new(receiver, self.0.worker))
    }
    /// Место занимается до копии, поэтому при Full её нет, а сама копия снимается
    /// без lock: другие отправители и worker её не ждут.
    fn submit_copied(
        &self,
        peer: &DispatchPeer,
        len: usize,
        mode: SendMode,
        copy: impl FnOnce() -> Vec<u8>,
    ) -> Result<CommandCompletion<Sent>> {
        if u32::try_from(len).is_err() {
            return Err(Error::LengthTooLarge);
        }
        // Отказ lock не ждёт. Под ним проверка повторяется: место могли занять.
        self.0.admit(len)?;
        let place = {
            let _queue = self.0.lock();
            self.0.admit(len)?;
            self.0.budget.reserve(len)
        };
        let data = copy();
        let (reply, completion) = self.completion();
        let mut queue = self.0.lock();
        // Остановка, начатая во время копии, команду уже не увидит.
        if self.0.stopped() {
            return Err(Error::WorkerStopped);
        }
        self.0.rouse(&mut queue)?;
        let command = Command {
            peer: peer.clone(),
            operation: Operation::Send { data, mode, reply },
            bytes: len,
        };
        self.0.push(&mut queue, command);
        place.hand_over();
        Ok(completion)
    }
    fn submit_owned(
        &self,
        peer: &DispatchPeer,
        data: Vec<u8>,
        mode: SendMode,
    ) -> std::result::Result<CommandCompletion<Sent>, OwnedSendError> {
        if u32::try_from(data.len()).is_err() {
            return Err(OwnedSendError {
                error: Error::LengthTooLarge,
                data,
            });
        }
        let bytes = data.capacity();
        let (reply, completion) = self.completion();
        let mut queue = self.0.lock();
        let admitted = self.0.admit(bytes);
        if let Err(error) = admitted.and_then(|()| self.0.rouse(&mut queue)) {
            return Err(OwnedSendError { error, data });
        }
        let command = Command {
            peer: peer.clone(),
            operation: Operation::Send { data, mode, reply },
            bytes,
        };
        self.0.push(&mut queue, command);
        self.0.budget.charge(bytes);
        Ok(completion)
    }
    /// Поставить отправку без вытеснения. Full здесь означает очередь команд;
    /// Full в подтверждении означает заполненное кольцо. Автоповтора нет.
    /// Место команды освобождается до её подтверждения.
    ///
    /// Команды одному клиенту исполняются по порядку: за отложенной lossless ждут и
    /// они. Исключение — [`submit_disconnect`](Self::submit_disconnect).
    pub fn submit_try_send(
        &self,
        peer: &DispatchPeer,
        data: &[u8],
    ) -> Result<CommandCompletion<Sent>> {
        self.submit_copied(peer, data.len(), SendMode::Try, || data.to_vec())
    }
    /// Дождаться места в кольце клиента и записать без вытеснения. Клиент, который
    /// не читает, других не задерживает: ждут только команды ему самому.
    /// Но место в общей очереди они занимают, и когда отложенных накопится на весь
    /// [`QueueLimits`], Full получат и отправки другим. Такого клиента отключают:
    /// [`submit_disconnect`](Self::submit_disconnect) это место не нужно.
    ///
    /// Клиент ушёл — принятая отправка получает [`Error::Disconnected`] с его
    /// причиной, а после его [`DispatchWorkerEvent::Disconnected`] — с `Unknown`.
    /// Stop — WorkerStopped, отказ worker — WorkerFailed.
    pub fn submit_lossless(
        &self,
        peer: &DispatchPeer,
        data: &[u8],
    ) -> Result<CommandCompletion<Sent>> {
        self.submit_copied(peer, data.len(), SendMode::Lossless, || data.to_vec())
    }
    /// Явно разрешить C вытеснить старые сообщения транспортного кольца; сколько их
    /// было, скажет [`Sent::overwritten`].
    pub fn submit_overwriting(
        &self,
        peer: &DispatchPeer,
        data: &[u8],
    ) -> Result<CommandCompletion<Sent>> {
        self.submit_copied(peer, data.len(), SendMode::Overwrite, || data.to_vec())
    }
    /// Одна попытка C try_send с передачей Vec без копирования в очередь.
    /// В лимите учитывается capacity; при отказе исходный Vec возвращается.
    /// Ошибки исполнения C приходят через CommandCompletion без возврата Vec.
    pub fn submit_try_send_owned(
        &self,
        peer: &DispatchPeer,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion<Sent>, OwnedSendError> {
        self.submit_owned(peer, data, SendMode::Try)
    }
    /// То же, что [`submit_lossless`](Self::submit_lossless), с передачей Vec без
    /// копирования в очередь.
    /// В лимите учитывается capacity; при отказе исходный Vec возвращается.
    /// Ошибки исполнения C приходят через CommandCompletion без возврата Vec.
    pub fn submit_lossless_owned(
        &self,
        peer: &DispatchPeer,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion<Sent>, OwnedSendError> {
        self.submit_owned(peer, data, SendMode::Lossless)
    }
    /// Вытесняющая отправка с передачей Vec без копирования в очередь.
    /// В лимите учитывается capacity; при отказе исходный Vec возвращается.
    /// Ошибки исполнения C приходят через CommandCompletion без возврата Vec.
    pub fn submit_overwriting_owned(
        &self,
        peer: &DispatchPeer,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion<Sent>, OwnedSendError> {
        self.submit_owned(peer, data, SendMode::Overwrite)
    }
    /// Отключить конкретную сессию; повторно занятый id не адресуется.
    ///
    /// **Сначала дождитесь подтверждения последнего сообщения**, если оно должно
    /// дойти: отключение отложенных [`submit_lossless`](Self::submit_lossless) не
    /// ждёт, и они получат `Disconnected`. Иначе клиента, который не читает, было
    /// бы не отключить. По той же причине отключения не занимают места отправок:
    /// Full значит, что их самих ждёт [`QueueLimits::commands`].
    pub fn submit_disconnect(&self, peer: &DispatchPeer) -> Result<CommandCompletion<()>> {
        let (reply, completion) = self.completion();
        let mut queue = self.0.lock();
        if self.0.stopped() {
            return Err(Error::WorkerStopped);
        }
        self.0.disconnects.check(0)?;
        self.0.rouse(&mut queue)?;
        let command = Command {
            peer: peer.clone(),
            operation: Operation::Disconnect { reply },
            bytes: 0,
        };
        self.0.push(&mut queue, command);
        self.0.disconnects.charge(0);
        Ok(completion)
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
/// Ошибка цикла, после которой сервер работать не может, приходит обработчику
/// один раз событием [`DispatchWorkerEvent::Failed`], в том числе если stop уже
/// запрошен. К этому моменту очередь закрыта, C-сервер освобождён, и под тем же
/// именем можно запустить следующий, даже если прежние клиенты своих соединений
/// ещё не закрыли. Больше обработчик не вызывается, stop возвращает ту же ошибку,
/// даже если обработчик на этом событии запаниковал. Обычная остановка и паника
/// самого обработчика события Failed не дают.
///
/// Не вызывайте stop и не освобождайте worker в `DllMain` и в деструкторах
/// статических объектов DLL. Там удерживается блокировка загрузчика, без
/// которой поток worker не завершится: ожидание не кончится никогда.
///
/// ```no_run
/// use xshm::{DispatchOptions, DispatchWorker, DispatchWorkerEvent, QueueLimits};
/// let mut worker = DispatchWorker::start("my_lobby", DispatchOptions::default(),
///     QueueLimits::default(), |_, event| {
///         if let DispatchWorkerEvent::Connected { peer, registration } = event {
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
        F: for<'a> FnMut(&DispatchSender, DispatchWorkerEvent<'a>) + Send + 'static,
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
        F: for<'a> FnMut(&DispatchSender, DispatchWorkerEvent<'a>) + Send + 'static,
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
        F: for<'a> FnMut(&DispatchSender, DispatchWorkerEvent<'a>) + Send + 'static,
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
                let mut backlog = Backlog::default();
                // Очередь закрывается перед C free, также при unwind worker-а.
                let _close = CloseQueue(shared.clone());
                if ready.send(Ok(shared.clone())).is_err() {
                    return Ok(());
                }
                let sender = DispatchSender(shared);
                let result = serve(&mut server, &sender, capacity, &mut backlog, &mut handler)
                    .map_err(Arc::new);
                sender.0.close(backlog, result.as_ref().err());
                drop(server);
                result.map_err(|error| {
                    last_call(handler, |handler| {
                        handler(
                            &sender,
                            DispatchWorkerEvent::Failed {
                                error: error.clone(),
                            },
                        );
                    });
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
        self.end(DispatchSender::request_stop).map(drop)
    }
    /// Дослать очередь и остановиться. Новые команды с этого момента получают
    /// WorkerStopped, а принятые раньше исполняются, и lossless ждут места не
    /// дольше `wait`. Дослано — значит записано в кольцо, а не прочитано клиентом.
    ///
    /// Срок один на всех клиентов, и ушедший клиент остальных не держит. Вышел срок —
    /// остаток отменяется, как при [`stop`](Self::stop). [`Wait::Immediate`] —
    /// один проход без ожидания; остаток получает WorkerStopped, даже если клиент
    /// уже ушёл, но worker об этом ещё не узнал. [`Wait::Infinite`] ждёт, пока
    /// клиенты прочитают, уйдут или умрут; прервать его можно через
    /// [`request_stop`](DispatchSender::request_stop) из другого потока или из
    /// обработчика, и это конец для всех: одного клиента во время досылки уже не
    /// отключить, `submit_disconnect` получает WorkerStopped. Обработчик всё это
    /// время получает сообщения как обычно, и его вызовы в `wait` не укладываются.
    ///
    /// Из обработчика запрашивает досылку и возвращает WouldDeadlock. Отказ worker и
    /// отказ разбудить его — как у [`stop`](Self::stop). Worker уже
    /// остановлен — `DrainOutcome { sent: 0, cancelled: 0 }`.
    pub fn stop_after_drain(&mut self, wait: Wait) -> Result<DrainOutcome> {
        let drain = Drain::new(wait)?;
        let ended = self.end(|sender| sender.0.drain(drain))?;
        Ok(if ended {
            self.sender.0.tally.outcome()
        } else {
            DrainOutcome::default()
        })
    }
    /// Попросить конца и дождаться его; false — поток завершён прежним вызовом.
    fn end(&mut self, request: impl FnOnce(&DispatchSender) -> Result<()>) -> Result<bool> {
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
    backlog: &mut Backlog,
    handler: &mut F,
) -> Result<()>
where
    F: for<'a> FnMut(&DispatchSender, DispatchWorkerEvent<'a>),
{
    let shared = &sender.0;
    let mut buffer = vec![0; capacity];
    // Дольше этого не спать; None — порт ещё ни разу не отказывал.
    let mut longest = None;
    loop {
        if run_commands(server, shared, backlog, BATCH).is_break() {
            return Ok(());
        }
        for _ in 0..BATCH {
            let ControlFlow::Continue(wait) = shared.park(backlog) else {
                return Ok(());
            };
            let wait = match (wait, longest) {
                (Wait::Infinite, Some(longest)) => Wait::For(longest),
                (Wait::For(limit), Some(longest)) => Wait::For(limit.min(longest)),
                (wait, _) => wait,
            };
            #[cfg(test)]
            if longest == Some(DEAF_CHECK) && wait != Wait::Immediate {
                shared.short_waits.fetch_add(1, Ordering::Relaxed);
            }
            let event = server.next_event(&mut buffer, wait)?;
            #[cfg(test)]
            let event = if shared.fault_next.swap(false, Ordering::Relaxed) {
                DispatchEvent::Fault {
                    client_id: None,
                    error: tests::INJECTED,
                    registration: None,
                }
            } else {
                event
            };
            #[cfg(test)]
            if shared.fail_next.load(Ordering::Relaxed) {
                return Err(tests::INJECTED);
            }
            if wait != Wait::Immediate {
                shared.unpark();
            }
            let event = match event {
                // Событий нет, вышел срок либо пришла команда: её очередь.
                DispatchEvent::Timeout => break,
                DispatchEvent::Wake => {
                    longest = longest.map(|_| MENDED_CHECK);
                    break;
                }
                // Место просил сам worker.
                DispatchEvent::Writable { peer, .. } => {
                    backlog.wake(peer);
                    break;
                }
                DispatchEvent::Connected { peer, registration } => {
                    DispatchWorkerEvent::Connected { peer, registration }
                }
                DispatchEvent::Message {
                    peer,
                    data,
                    registration,
                } => DispatchWorkerEvent::Message {
                    peer,
                    data,
                    registration,
                },
                DispatchEvent::Disconnected {
                    peer,
                    reason,
                    error,
                    registration,
                } => {
                    for command in backlog.leave(&peer) {
                        shared.cancel(command, Error::Disconnected(reason));
                    }
                    DispatchWorkerEvent::Disconnected {
                        peer,
                        reason,
                        error,
                        registration,
                    }
                }
                DispatchEvent::Fault {
                    client_id,
                    error,
                    registration,
                } => {
                    // Так C сообщает и об отказе порта. Свой сигнал дойдёт, когда
                    // порт заработает. Сообщения этого не доказывают: уже
                    // лежащие в кольцах C читает без порта. Если сигнал не подан,
                    // проверки идут до любого следующего.
                    if client_id.is_none() && registration.is_none() {
                        longest = Some(DEAF_CHECK);
                        let _posted = shared.post();
                    }
                    DispatchWorkerEvent::Fault {
                        client_id,
                        error,
                        registration,
                    }
                }
            };
            handler(sender, event);
            // Ответы обработчика не копятся всю пачку: иначе малая очередь,
            // которой хватало на одно событие, возвращала бы ему Full.
            let own = shared.own.swap(0, Ordering::Relaxed).min(BATCH);
            if run_commands(server, shared, backlog, own).is_break() {
                return Ok(());
            }
        }
    }
}

/// Исполнить не более limit команд; Break — запрошен stop либо вышел срок досылки.
fn run_commands(
    server: &mut DispatchServer,
    shared: &Shared,
    backlog: &mut Backlog,
    limit: usize,
) -> ControlFlow<()> {
    if !backlog.draining && shared.draining.load(Ordering::Acquire) {
        backlog.draining = true;
        backlog.wake_all();
    }
    for _ in 0..limit {
        if shared.halted() {
            return ControlFlow::Break(());
        }
        // Сначала те, кто дождался места: их команды поставлены раньше.
        if let Some(peer) = backlog.ready.pop_front() {
            let Some(lane) = backlog.waiting.get_mut(&peer) else {
                continue;
            };
            let blocked = lane
                .pop_front()
                .and_then(|command| execute(server, shared, command, true));
            if let Some(command) = blocked {
                lane.push_front(command);
            } else if lane.is_empty() {
                backlog.waiting.remove(&peer);
            } else {
                backlog.ready.push_front(peer);
            }
            continue;
        }
        let Some(command) = shared.take(&mut backlog.taken) else {
            break;
        };
        if matches!(command.operation, Operation::Send { .. })
            && let Some(lane) = backlog.waiting.get_mut(&command.peer)
        {
            lane.push_back(command);
        } else if let Some(command) = execute(server, shared, command, false) {
            let peer = command.peer.clone();
            backlog.waiting.insert(peer, VecDeque::from([command]));
        }
    }
    ControlFlow::Continue(())
}

/// Исполнить команду. Возвращает её, если она ждёт события своего клиента:
/// Writable, запрошенного здесь, либо Disconnected с причиной. `waited` — клиент
/// уже ждал места, и причину обещано назвать всем его командам.
fn execute(
    server: &mut DispatchServer,
    shared: &Shared,
    command: Command,
    waited: bool,
) -> Option<Command> {
    let (data, mode, reply) = match &command.operation {
        Operation::Send { data, mode, reply } => (data, *mode, reply),
        Operation::Disconnect { reply } => {
            let result = server.disconnect(&command.peer);
            shared.finish(command.bytes, reply, result, false);
            return None;
        }
    };
    let lossless = matches!(mode, SendMode::Lossless);
    let mut result = match mode {
        SendMode::Overwrite => server.send_overwriting(&command.peer, data),
        SendMode::Try | SendMode::Lossless => server.try_send(&command.peer, data).map(|()| 0),
    };
    if lossless && matches!(result, Err(Error::Full)) {
        match server.request_writable(&command.peer, data.len()) {
            // Ушедший после отказа клиент ещё даст Disconnected.
            Ok(()) | Err(Error::SendClosed | Error::Disconnected(_)) => return Some(command),
            Err(error) => result = Err(error),
        }
    }
    // Чужой либо уже объявленный ушедшим клиент события не даст: ждать нечего.
    if matches!(result, Err(Error::SendClosed | Error::Disconnected(_)))
        && (lossless || waited)
        && server.knows(&command.peer)
    {
        return Some(command);
    }
    let result = result.map(|overwritten| Sent { overwritten });
    shared.finish(command.bytes, reply, result, true);
    None
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{Client, ConnectBudget, DispatchClientOptions};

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

    /// Подменённый отказ, на котором кончается worker.
    pub(in crate::transport) const INJECTED: Error = Error::KernelCall {
        status: 0xC000_00E5_u32.cast_signed(),
    };
    const SENT: Sent = Sent { overwritten: 0 };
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
            let options = DispatchClientOptions::default();
            Client::connect_dispatch(&lobby, 1, "owned", options, ConnectBudget::Attempt, None)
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
    fn a_place_is_taken_before_the_copy_and_returned_on_every_refusal() {
        let (server, peer, _client) = connected("copy_dispatch");
        let limits = QueueLimits {
            commands: 2,
            bytes: 8,
        };
        let sender = DispatchSender(Arc::new(Shared::new(server.wake_handle(), limits)));
        let accepted = sender.submit_copied(&peer, 4, SendMode::Try, || {
            assert!(sender.0.queue.try_lock().is_ok());
            assert_eq!(sender.0.budget.used(), (1, 4));
            let refused = sender.submit_copied(&peer, 5, SendMode::Try, || panic!("лишняя копия"));
            assert!(matches!(refused, Err(Error::Full)));
            vec![2; 4]
        });
        drop(accepted.unwrap());
        sender.0.lock().sleep = Sleep::Idle;
        sender.0.fail_wake.store(true, Ordering::Relaxed);
        let refused = sender.submit_try_send(&peer, b"lost");
        assert!(matches!(refused, Err(Error::KernelCall { .. })));
        assert_eq!(sender.0.budget.used(), (1, 4));
        sender.0.fail_wake.store(false, Ordering::Relaxed);
        for drain in [true, false] {
            let refused = sender.submit_copied(&peer, 3, SendMode::Overwrite, || {
                if drain {
                    sender.0.drain(Drain::Endless).unwrap();
                } else {
                    sender.request_stop().unwrap();
                }
                vec![3; 3]
            });
            assert!(matches!(refused, Err(Error::WorkerStopped)));
            assert_eq!(sender.0.lock().commands.len(), 1);
            assert_eq!(sender.0.budget.used(), (1, 4));
            sender.0.draining.store(false, Ordering::Release);
        }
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
        let backlog = &mut Backlog::default();
        let infinite = |backlog: &Backlog| {
            matches!(
                sender.0.park(backlog),
                ControlFlow::Continue(Wait::Infinite)
            )
        };
        assert!(infinite(backlog));
        drop(sender.submit_try_send(&peer, b"1").unwrap());
        assert!(woken());
        // Сигнал уже подан: следующие команды его не повторяют.
        drop(sender.submit_try_send(&peer, b"2").unwrap());
        assert!(!woken());
        assert!(!infinite(backlog), "очередь не пуста: спать нельзя");
        while sender.0.take(&mut backlog.taken).is_some() {}
        drop(sender.submit_try_send(&peer, b"3").unwrap());
        assert!(!woken(), "worker не спит и сам увидит команду");
        while sender.0.take(&mut backlog.taken).is_some() {}
        assert!(infinite(backlog));
        assert!(sender.0.take(&mut backlog.taken).is_none());
        drop(sender.submit_try_send(&peer, b"4").unwrap());
        assert!(!woken(), "worker взялся за очередь после пробуждения");
        while sender.0.take(&mut backlog.taken).is_some() {}
        assert!(infinite(backlog));
        sender.request_stop().unwrap();
        assert!(woken());
        assert!(sender.0.park(backlog).is_break());
    }

    #[test]
    fn taken_commands_keep_order_and_budget_without_the_lock() {
        let (server, peer, _client) = connected("taken_dispatch");
        let limits = QueueLimits {
            commands: 3,
            bytes: 64,
        };
        let sender = DispatchSender(Arc::new(Shared::new(server.wake_handle(), limits)));
        // Прочитать команду и сообщить её исход.
        let byte = |command: Option<Command>| {
            let Some(command) = command else {
                panic!("команды нет");
            };
            let Operation::Send { data, .. } = &command.operation else {
                panic!("{command:?}");
            };
            let first = data[0];
            sender.0.cancel(command, Error::Full);
            first
        };
        for n in 0..3 {
            drop(sender.submit_try_send(&peer, &[n]).unwrap());
        }
        let mut taken = VecDeque::new();
        let first = sender.0.take(&mut taken);
        assert_eq!((taken.len(), sender.0.lock().commands.len()), (2, 0));
        // Забранная команда занимает место до исхода: она может ещё ждать кольца.
        assert_eq!(sender.0.budget.used(), (3, 3));
        assert_eq!(byte(first), 0);
        assert_eq!(sender.0.budget.used(), (2, 2));
        drop(sender.submit_try_send(&peer, &[3]).unwrap());
        assert!(matches!(
            sender.submit_try_send(&peer, &[4]),
            Err(Error::Full)
        ));
        let (done_tx, done_rx) = mpsc::channel();
        let guard = sender.0.lock();
        let shared = sender.0.clone();
        let (other, target) = (sender.clone(), peer);
        let worker = thread::spawn(move || {
            // Отказ, park и следующая команда обходятся без lock.
            let refused = other.submit_try_send(&target, &[4]);
            assert!(matches!(refused, Err(Error::Full)));
            let mut backlog = Backlog {
                taken,
                ..Backlog::default()
            };
            assert!(matches!(
                shared.park(&backlog),
                ControlFlow::Continue(Wait::Immediate)
            ));
            let command = shared.take(&mut backlog.taken);
            done_tx.send((command, backlog.taken)).unwrap();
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
        drop(sender.submit_try_send(&peer, &[201; 3]).unwrap());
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
                    let started = Instant::now();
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
                            completion.wait(Wait::For(LOST)).unwrap();
                        }
                    }
                });
            }
            let mut delay = Delay::new(SENDERS);
            let mut expected = [0; SENDERS as usize];
            let mut backlog = Backlog::default();
            loop {
                while let Some(command) = sender.0.take(&mut backlog.taken) {
                    let Operation::Send { data, reply, .. } = &command.operation else {
                        panic!("expected send");
                    };
                    let (id, n) = data.split_at(4);
                    let id = u32::from_le_bytes(id.try_into().unwrap());
                    let next = &mut expected[id as usize];
                    assert_eq!(u32::from_le_bytes(n.try_into().unwrap()), *next);
                    *next += 1;
                    sender.0.finish(command.bytes, reply, Ok(SENT), true);
                }
                if expected.iter().all(|&n| n == ROUNDS) {
                    break;
                }
                delay.pass();
                if matches!(
                    sender.0.park(&backlog),
                    ControlFlow::Continue(Wait::Infinite)
                ) {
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
        let mut backlog = Backlog::default();
        std::mem::swap(&mut backlog.taken, &mut sender.0.lock().commands);
        let queued = sender.submit_try_send(&peer, b"last").unwrap();
        let mut order = pending.into_iter().chain([queued]);
        let shared = sender.0.clone();
        observed(
            move |_| {
                let next = order.next().unwrap();
                assert!(next.is_pending(), "исход известен раньше места");
            },
            || shared.close(backlog, None),
        );
        assert_eq!(sender.0.budget.used(), (0, 0));
    }

    /// Ошибка цикла приходит один раз и последней: очередь и сервер закрыты, stop
    /// повторяет её же, обработчик освобождён. `handler_panics` — и на ней самой.
    fn failure_is_reported_once(name: &str, handler_panics: bool) {
        let lobby = format!("xshm_{name}_{}", std::process::id());
        let same_lobby = lobby.clone();
        let (event_tx, events) = mpsc::channel();
        let limits = QueueLimits::default();
        let options = DispatchOptions::default();
        let mut worker = DispatchWorker::start(&lobby, options, limits, move |sender, event| {
            let failed = match event {
                DispatchWorkerEvent::Failed { error } => Some(error),
                _ => None,
            };
            let rebound = DispatchServer::bind(&same_lobby, DispatchOptions::default());
            event_tx
                .send((failed, sender.is_stopped(), rebound.map(drop)))
                .unwrap();
            assert!(!handler_panics, "ошибка обработчика на Failed");
        })
        .unwrap();
        let sender = worker.sender();
        assert!(!sender.is_stopped());
        sender.0.fail_next.store(true, Ordering::Relaxed);
        sender.0.wake.wake().unwrap();
        let (failed, closed, rebound) = events.recv_timeout(LOST).unwrap();
        let failed = failed.expect("единственное событие — Failed");
        assert!(
            matches!((failed.as_ref(), INJECTED), (Error::KernelCall { status: a }, Error::KernelCall { status: b }) if *a == b)
        );
        assert!(closed);
        rebound.expect("прежний сервер освобождён до Failed");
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
    fn a_failed_server_ends_the_worker_once_and_for_all() {
        failure_is_reported_once("failed_dispatch", false);
    }
    #[test]
    #[cfg(panic = "unwind")]
    fn a_panic_on_failed_does_not_replace_the_error() {
        failure_is_reported_once("failed_panic_dispatch", true);
    }

    /// Паникует и Drop того, что захватил обработчик.
    #[test]
    #[cfg(panic = "unwind")]
    fn the_last_call_survives_every_panic_of_the_handler() {
        struct Fragile;
        impl Drop for Fragile {
            fn drop(&mut self) {
                panic!("ошибка Drop обработчика");
            }
        }
        last_call(Fragile, |_| panic!("ошибка обработчика"));
    }

    /// К приходу Failed отложенная lossless уже знает ту же самую ошибку, а имя
    /// свободно, хотя её клиент подключён.
    #[test]
    fn a_waiting_message_knows_the_failure_before_the_handler_does() {
        let lobby = format!("xshm_failed_waiting_{}", std::process::id());
        let mut options = DispatchOptions::default();
        options.channel.layout.s2c = crate::RingConfig {
            capacity: 4096,
            max_messages: 1,
            max_message_size: 1024,
        };
        let (peer_tx, peers) = mpsc::channel();
        let same_lobby = lobby.clone();
        let (waiting_tx, waiting) = mpsc::channel::<CommandCompletion<Sent>>();
        let (known_tx, known) = mpsc::channel();
        let limits = QueueLimits::default();
        let mut worker = DispatchWorker::start(&lobby, options, limits, move |_, event| match event {
            DispatchWorkerEvent::Connected { peer, .. } => peer_tx.send(peer).unwrap(),
            DispatchWorkerEvent::Failed { error } => {
                let result = waiting.try_recv().unwrap().try_result();
                let same = matches!(&result, Err(Error::WorkerFailed(known)) if Arc::ptr_eq(known, &error));
                let rebound = DispatchServer::bind(&same_lobby, DispatchOptions::default());
                let text = format!("{result:?}");
                known_tx.send((same, text, rebound.map(drop))).unwrap();
            }
            _ => {}
        })
        .unwrap();
        let options = DispatchClientOptions::default();
        let attempt = ConnectBudget::Attempt;
        let _client = Client::connect_dispatch(&lobby, 1, "", options, attempt, None).unwrap();
        let peer = peers.recv_timeout(LOST).unwrap();
        let sender = worker.sender();
        let full = sender.submit_lossless(&peer, b"full").unwrap();
        full.wait(Wait::For(LOST)).unwrap();
        let blocked = sender.submit_lossless(&peer, b"wait").unwrap();
        // Команда после неё исполнена: значит, сама она уже отложена.
        let (_server, foreign, _other) = connected("failed_foreign");
        let after = sender.submit_disconnect(&foreign).unwrap();
        assert!(after.wait(Wait::For(LOST)).is_err());
        waiting_tx.send(blocked).unwrap();
        sender.0.fail_next.store(true, Ordering::Relaxed);
        sender.0.wake.wake().unwrap();
        let (same, result, rebound) = known.recv_timeout(LOST).unwrap();
        assert!(same, "{result}");
        rebound.unwrap();
        assert!(matches!(worker.stop(), Err(Error::WorkerFailed(_))));
    }

    /// Дождаться, пока worker решит спать.
    fn wait_for_sleep(shared: &Shared) {
        let started = Instant::now();
        while shared.lock().sleep != Sleep::Idle {
            assert!(started.elapsed() < LOST, "worker не засыпает");
            thread::yield_now();
        }
    }

    /// Пока порт C отказывает, сигналы до worker не доходят. Команды и stop он
    /// всё равно замечает, и сообщение клиента его не усыпляет. Порт ожил —
    /// проверки редкие, но они есть: о новом отказе C мог не сказать.
    #[test]
    fn a_broken_port_does_not_make_the_worker_deaf() {
        let (_server, foreign, _other) = connected("deaf_foreign");
        for broken in [true, false] {
            let lobby = format!("xshm_deaf_{broken}_{}", std::process::id());
            let (seen_tx, seen) = mpsc::channel();
            let options = DispatchOptions::default();
            let limits = QueueLimits::default();
            let mut worker = DispatchWorker::start(&lobby, options, limits, move |_, event| {
                let _ended = seen_tx.send(match event {
                    DispatchWorkerEvent::Connected { .. } => "connected",
                    DispatchWorkerEvent::Fault { .. } => "fault",
                    DispatchWorkerEvent::Message { .. } => "message",
                    _ => return,
                });
            })
            .unwrap();
            let event = || seen.recv_timeout(LOST).unwrap();
            let options = DispatchClientOptions::default();
            let attempt = ConnectBudget::Attempt;
            let (mut client, _) =
                Client::connect_dispatch(&lobby, 1, "", options, attempt, None).unwrap();
            assert_eq!(event(), "connected");
            let sender = worker.sender();
            let shared = sender.0.clone();
            shared.lose_wake.store(broken, Ordering::Relaxed);
            shared.fault_next.store(true, Ordering::Relaxed);
            shared.wake.wake().unwrap();
            assert_eq!(event(), "fault");
            client.try_send(b"data").unwrap();
            assert_eq!(event(), "message");
            if !broken {
                thread::sleep(DEAF_CHECK * 5 / 2);
                let waits = shared.short_waits.load(Ordering::Relaxed);
                assert!(waits <= 2, "порт исправен, а worker просыпался {waits} раз");
            }
            wait_for_sleep(&shared);
            let command = sender.submit_disconnect(&foreign).unwrap();
            let result = command.wait(Wait::For(DEAF_CHECK * 3));
            assert!(matches!(result, Err(Error::Disconnected(_))), "{result:?}");
            wait_for_sleep(&shared);
            shared.lose_wake.store(true, Ordering::Relaxed);
            let check = if broken { DEAF_CHECK } else { MENDED_CHECK };
            // В своём потоке: потерянная остановка не вернулась бы никогда.
            let (stopped_tx, stopped) = mpsc::channel();
            thread::spawn(move || stopped_tx.send(worker.stop()));
            stopped
                .recv_timeout(check + DEAF_CHECK * 2)
                .unwrap()
                .unwrap();
        }
    }

    /// Отложенные lossless узнают ошибку worker, не начатые команды — остановку.
    #[test]
    fn waiting_commands_learn_why_the_worker_has_failed() {
        let (server, peer, _client) = connected("close_dispatch");
        let limits = QueueLimits::default();
        let sender = DispatchSender(Arc::new(Shared::new(server.wake_handle(), limits)));
        let waiting = sender.submit_lossless(&peer, b"wait").unwrap();
        let queued = sender.submit_lossless(&peer, b"next").unwrap();
        let mut backlog = Backlog::default();
        let command = sender.0.take(&mut backlog.taken).unwrap();
        backlog.waiting.insert(peer, VecDeque::from([command]));
        let failure = Arc::new(INJECTED);
        sender.0.close(backlog, Some(&failure));
        assert!(
            matches!(waiting.try_result(), Err(Error::WorkerFailed(error)) if Arc::ptr_eq(&error, &failure))
        );
        assert!(matches!(queued.try_result(), Err(Error::WorkerStopped)));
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
            completion.wait(Wait::For(LOST)),
            Err(Error::Disconnected(_))
        ));
        shared.fail_wake.store(true, Ordering::Relaxed);
        wait_for_sleep(&shared);
        for _ in 0..2 {
            assert!(matches!(worker.stop(), Err(Error::KernelCall { .. })));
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
            let command = sender.0.take(&mut VecDeque::new()).unwrap();
            let Operation::Send { data, mode, reply } = &command.operation else {
                panic!("expected send");
            };
            assert_eq!(data.as_ptr(), pointer);
            assert_eq!(data, b"move");
            assert_eq!(matches!(mode, SendMode::Overwrite), overwrite);
            sender.0.finish(command.bytes, reply, Ok(SENT), true);
            assert_eq!(completion.try_result().unwrap(), Some(SENT));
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
                Error::Disconnected(DisconnectReason::Local)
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
