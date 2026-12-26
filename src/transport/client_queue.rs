//! Ограниченная локальная очередь одной клиентской сессии, без протокола IPC.
use super::worker::{Budget, Drain, Hidden, Sleep, Tally};
use super::{
    Beacon, CommandCompletion, DisconnectReason, DrainOutcome, Error, OwnedSendError, QueueLimits,
    Result, Sent, Wait,
};
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, ThreadId};

#[derive(Debug, Clone, Copy)]
pub(super) enum SendMode {
    Try,
    Lossless,
    Overwrite,
}
pub(super) struct ClientCommand {
    pub data: Vec<u8>,
    pub mode: SendMode,
    pub sender: Arc<SenderId>,
    bytes: usize,
    reply: mpsc::Sender<Result<Sent>>,
}
impl fmt::Debug for ClientCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientCommand")
            .field("data", &Hidden(&self.data))
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}
#[derive(Debug, Default)]
struct Queue {
    commands: VecDeque<ClientCommand>,
    sleep: Sleep,
    drain: Option<Drain>,
    /// Событие wake поднято: ручной сброс делает worker перед сном.
    raised: bool,
}
#[derive(Debug)]
struct Shared {
    queue: Mutex<Queue>,
    wake: Beacon,
    budget: Budget,
    worker: ThreadId,
    /// Меняются только под lock очереди, читаются и без него.
    stop: AtomicBool,
    draining: AtomicBool,
    closed: AtomicBool,
    tally: Tally,
    /// Подмена отказа ядра при подъёме события.
    #[cfg(test)]
    fail_wake: AtomicBool,
    /// Подмена отказа ожидания.
    #[cfg(test)]
    fail_wait: AtomicBool,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Новых команд больше нет.
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
            || self.draining.load(Ordering::Acquire)
            || self.closed.load(Ordering::Acquire)
    }
    /// Причина отказа команде. Окончательна только под lock очереди.
    fn admit(&self, bytes: usize) -> Result<()> {
        if self.stopped() {
            return Err(Error::WorkerStopped);
        }
        self.budget.check(bytes)
    }
    /// Поднять событие; ошибка не меняет состояние сна.
    fn signal(&self, queue: &mut Queue) -> Result<()> {
        #[cfg(test)]
        if self.fail_wake.load(Ordering::Relaxed) {
            return Err(Error::KernelCall { status: 0 });
        }
        self.wake.raise()?;
        queue.raised = true;
        queue.sleep = Sleep::Awake;
        Ok(())
    }
    /// Подать сигнал, если новая команда иначе осталась бы незамеченной. До вставки
    /// это безопасно: worker берёт команды под этим же lock.
    fn rouse(&self, queue: &mut Queue) -> Result<()> {
        if queue.sleep == Sleep::Idle {
            self.signal(queue)?;
        }
        Ok(())
    }
}

/// Отличает отправителей: по нему [`ClientEvent::Writable`](super::ClientEvent)
/// находит того, кто получил Full. В пределах процесса не повторяется.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SenderId(u64);
impl SenderId {
    fn next() -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Arc::new(Self(NEXT.fetch_add(1, Ordering::Relaxed)))
    }
}

/// Отправитель одной клиентской сессии. Старый экземпляр не адресует новое
/// подключение. Ограничения очереди учитывают и сообщение, ожидающее места.
///
/// У каждого клона свой номер, и Writable за чужой Full ему не приходит. Поэтому
/// держите того, которым отправляете, а не берите нового на каждое сообщение.
#[derive(Debug)]
pub struct ClientSender(Arc<Shared>, Arc<SenderId>);
impl Clone for ClientSender {
    fn clone(&self) -> Self {
        Self(self.0.clone(), SenderId::next())
    }
}
impl ClientSender {
    pub(super) fn new(limits: QueueLimits) -> Result<Self> {
        let shared = Shared {
            queue: Mutex::new(Queue::default()),
            wake: Beacon::unnamed()?,
            budget: Budget::new(limits),
            worker: thread::current().id(),
            stop: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            tally: Tally::default(),
            #[cfg(test)]
            fail_wake: AtomicBool::new(false),
            #[cfg(test)]
            fail_wait: AtomicBool::new(false),
        };
        Ok(Self(Arc::new(shared), SenderId::next()))
    }
    /// Номер этого отправителя; у клона он другой.
    pub fn id(&self) -> SenderId {
        *self.1
    }
    /// Место занимается до копии, поэтому при Full её нет, а сама копия снимается
    /// без lock: другие отправители и worker её не ждут.
    fn submit_copied(
        &self,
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
        let mut queue = self.0.lock();
        // Остановка, начатая во время копии, команду уже не увидит.
        if self.0.stopped() {
            return Err(Error::WorkerStopped);
        }
        self.0.rouse(&mut queue)?;
        let completion = self.push(&mut queue, data, len, mode);
        place.hand_over();
        Ok(completion)
    }
    fn submit_owned(
        &self,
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
        let mut queue = self.0.lock();
        let admitted = self.0.admit(bytes);
        if let Err(error) = admitted.and_then(|()| self.0.rouse(&mut queue)) {
            return Err(OwnedSendError { error, data });
        }
        self.0.budget.charge(bytes);
        Ok(self.push(&mut queue, data, bytes, mode))
    }
    /// Вставить команду, место которой уже занято.
    fn push(
        &self,
        queue: &mut Queue,
        data: Vec<u8>,
        bytes: usize,
        mode: SendMode,
    ) -> CommandCompletion<Sent> {
        let (reply, receiver) = mpsc::channel();
        queue.commands.push_back(ClientCommand {
            data,
            mode,
            sender: self.1.clone(),
            bytes,
            reply,
        });
        CommandCompletion::new(receiver, self.0.worker)
    }
    /// Поставить одну попытку C try_send. Подтверждение может вернуть Full;
    /// событие Writable с номером этого отправителя ([`id`](Self::id)) сообщит о
    /// последующем появлении места. Отправителя, которого уже нет, событие может
    /// миновать.
    ///
    /// Full из самого вызова, у любого submit, означает заполненную очередь
    /// команд. Дождаться места можно без опроса: атомарно отметьте ожидание (не
    /// слабее Release), затем вызовите submit. После Full отметку увидит
    /// обработчик `ClientEvent::QueueAvailable` о следующем освобождении; если
    /// оно было последним в сессии — обработчик Disconnected либо Failed.
    /// Локальный stop событий не даёт: ждущих будит тот, кто его вызвал. Нет
    /// события и о месте, которое освободил чужой submit, вернув KernelCall.
    /// Сообщение больше `QueueLimits::bytes` получает Full всегда.
    pub fn submit_try_send(&self, data: &[u8]) -> Result<CommandCompletion<Sent>> {
        self.submit_copied(data.len(), SendMode::Try, || data.to_vec())
    }
    /// Дождаться места и записать без вытеснения. Пока место не освободилось,
    /// worker продолжает принимать данные и команды остановки. Порча канала или
    /// сбой ядра во время ожидания приходят в подтверждение той же ошибкой
    /// WorkerFailed, что и в stop. Уход пира даёт Disconnected с его причиной, stop —
    /// WorkerStopped.
    pub fn submit_lossless(&self, data: &[u8]) -> Result<CommandCompletion<Sent>> {
        self.submit_copied(data.len(), SendMode::Lossless, || data.to_vec())
    }
    /// Явно разрешить вытеснение старых сообщений кольца C; сколько их было, скажет
    /// [`Sent::overwritten`].
    pub fn submit_overwriting(&self, data: &[u8]) -> Result<CommandCompletion<Sent>> {
        self.submit_copied(data.len(), SendMode::Overwrite, || data.to_vec())
    }
    /// Одна попытка C try_send без копии при постановке в очередь.
    /// В лимите очереди учитывается capacity буфера, включая запас памяти.
    /// При отказе возвращается исходный Vec; при успехе им владеет worker.
    /// Подтверждение относится к C-операции, а не чтению пиром.
    pub fn submit_try_send_owned(
        &self,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion<Sent>, OwnedSendError> {
        self.submit_owned(data, SendMode::Try)
    }
    /// Ожидание места в C-кольце без копии при постановке в очередь.
    /// В лимите очереди учитывается capacity буфера, включая запас памяти.
    /// При отказе возвращается исходный Vec; при успехе им владеет worker.
    /// Подтверждение относится к C-операции, а не чтению пиром.
    pub fn submit_lossless_owned(
        &self,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion<Sent>, OwnedSendError> {
        self.submit_owned(data, SendMode::Lossless)
    }
    /// Вытесняющая отправка без копии при постановке в очередь.
    /// В лимите очереди учитывается capacity буфера, включая запас памяти.
    /// При отказе возвращается исходный Vec; при успехе им владеет worker.
    /// Подтверждение относится к C-операции, а не чтению пиром.
    pub fn submit_overwriting_owned(
        &self,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion<Sent>, OwnedSendError> {
        self.submit_owned(data, SendMode::Overwrite)
    }
    /// Запросить остановку без ожидания; разрешено из собственного callback.
    pub fn request_stop(&self) -> Result<()> {
        let mut queue = self.0.lock();
        self.0.stop.store(true, Ordering::Release);
        if queue.sleep != Sleep::Awake {
            self.0.signal(&mut queue)?;
        }
        Ok(())
    }
    /// Запросить досылку. Новых команд с этого момента нет.
    pub(super) fn request_drain(&self, drain: Drain) -> Result<()> {
        let mut queue = self.0.lock();
        if self.0.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        queue.drain = Some(drain);
        self.0.draining.store(true, Ordering::Release);
        if queue.sleep != Sleep::Awake {
            self.0.signal(&mut queue)?;
        }
        Ok(())
    }
    /// Запрошенная досылка.
    pub(super) fn drain(&self) -> Option<Drain> {
        if self.0.draining.load(Ordering::Acquire) {
            self.0.lock().drain
        } else {
            None
        }
    }
    pub(super) fn drained(&self) -> DrainOutcome {
        self.0.tally.outcome()
    }
    /// Незабранных команд нет.
    pub(super) fn is_empty(&self) -> bool {
        self.0.lock().commands.is_empty()
    }
    /// Остановка запрошена либо очередь уже закрыта для новых отправок.
    pub fn is_stopped(&self) -> bool {
        self.0.stopped()
    }
    /// Следующая команда. Очередь забирается целиком, чтобы не брать её lock
    /// на каждую команду; место забранных занято до finish.
    pub(super) fn next(&self, taken: &mut VecDeque<ClientCommand>) -> Option<ClientCommand> {
        if taken.is_empty() {
            let mut queue = self.0.lock();
            queue.sleep = Sleep::Awake;
            std::mem::swap(&mut queue.commands, taken);
        }
        taken.pop_front()
    }
    /// Выбрать ожидание перед wait. `sleep`: Idle — worker готов к командам,
    /// Blocked — ждёт только кольцо, Awake — работа ещё есть, спать нельзя.
    ///
    /// Infinite выдаётся, только если под этим же lock ждать действительно
    /// нечего, а событие сброшено. Команда или stop, пришедшие позже, увидят
    /// состояние сна и поднимут событие; оно остаётся поднятым до следующего
    /// park, поэтому сигнал между park и ожиданием не теряется.
    pub(super) fn park(&self, sleep: Sleep) -> Result<Wait> {
        let mut queue = self.0.lock();
        if self.0.stop.load(Ordering::Acquire) {
            return Err(Error::WorkerStopped);
        }
        if sleep == Sleep::Awake || (sleep == Sleep::Idle && !queue.commands.is_empty()) {
            return Ok(Wait::Immediate);
        }
        let wait = match queue.drain {
            None => Wait::Infinite,
            // Досылать нечего: это заметит следующий проход команд.
            Some(_) if sleep == Sleep::Idle => Wait::Immediate,
            Some(drain) => drain.wait(),
        };
        if wait == Wait::Immediate {
            return Ok(wait);
        }
        if queue.raised {
            self.0.wake.lower()?;
            queue.raised = false;
        }
        queue.sleep = sleep;
        Ok(wait)
    }
    pub(super) fn stop_requested(&self) -> bool {
        self.0.stop.load(Ordering::Acquire)
    }
    /// Worker уснул либо сейчас уснёт.
    #[cfg(test)]
    pub(super) fn asleep(&self) -> bool {
        self.0.lock().sleep != Sleep::Awake
    }
    #[cfg(test)]
    pub(super) fn fail_wake(&self, fail: bool) {
        self.0.fail_wake.store(fail, Ordering::Relaxed);
    }
    /// Сорвать ожидание worker: оно вернёт отказ системы.
    #[cfg(test)]
    pub(super) fn break_wait(&self) {
        self.0.fail_wait.store(true, Ordering::Relaxed);
        self.0.wake.raise().unwrap();
    }
    #[cfg(test)]
    pub(super) fn wait_broken(&self) -> bool {
        self.0.fail_wait.load(Ordering::Relaxed)
    }
    pub(super) fn wake(&self) -> &Beacon {
        &self.0.wake
    }
    pub(super) fn finish(&self, command: ClientCommand, result: Result<Sent>) {
        self.0.budget.release(command.bytes);
        if self.0.draining.load(Ordering::Acquire) {
            self.0.tally.count(&result, true);
        }
        let _delivered = command.reply.send(result);
    }
    /// Закрыть очередь, затем отменить уже забранные и оставшиеся команды.
    /// `left` — причина, если сессию закончил пир.
    pub(super) fn close(&self, taken: VecDeque<ClientCommand>, left: Option<DisconnectReason>) {
        let commands = {
            let mut queue = self.0.lock();
            self.0.closed.store(true, Ordering::Release);
            std::mem::take(&mut queue.commands)
        };
        for command in taken.into_iter().chain(commands) {
            self.finish(
                command,
                Err(left.map_or(Error::WorkerStopped, Error::Disconnected)),
            );
        }
    }
}
pub(super) struct CloseClientQueue(pub ClientSender);
impl Drop for CloseClientQueue {
    fn drop(&mut self) {
        self.0.close(VecDeque::new(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::super::worker::tests::{Delay, LOST, observed};
    use super::*;
    const SENT: Sent = Sent { overwritten: 0 };

    #[test]
    fn owned_buffers_keep_allocation_and_bound_capacity_until_completion() {
        let sender = ClientSender::new(QueueLimits {
            commands: 2,
            bytes: 64,
        })
        .unwrap();
        for mode in [SendMode::Try, SendMode::Lossless, SendMode::Overwrite] {
            let mut data = Vec::with_capacity(64);
            data.extend_from_slice(b"move");
            let pointer = data.as_ptr();
            let capacity = data.capacity();
            let completion = match mode {
                SendMode::Try => sender.submit_try_send_owned(data),
                SendMode::Lossless => sender.submit_lossless_owned(data),
                SendMode::Overwrite => sender.submit_overwriting_owned(data),
            }
            .unwrap();
            let command = sender.next(&mut VecDeque::new()).unwrap();
            assert_eq!(command.data.as_ptr(), pointer);
            assert_eq!(command.data.capacity(), capacity);
            assert_eq!(command.data, b"move");
            assert!(matches!(
                (command.mode, mode),
                (SendMode::Try, SendMode::Try)
                    | (SendMode::Lossless, SendMode::Lossless)
                    | (SendMode::Overwrite, SendMode::Overwrite)
            ));
            // Извлечение команды worker-ом не освобождает бюджет до finish.
            let data = vec![9];
            let pointer = data.as_ptr();
            let rejected = sender.submit_lossless_owned(data).unwrap_err();
            assert!(matches!(rejected.error, Error::Full));
            assert_eq!(rejected.data.as_ptr(), pointer);
            assert_eq!(rejected.data, [9]);
            sender.finish(command, Ok(SENT));
            assert_eq!(completion.try_result().unwrap(), Some(SENT));
            drop(sender.submit_lossless(b"copy").unwrap());
            let command = sender.next(&mut VecDeque::new()).unwrap();
            sender.finish(command, Ok(SENT));
        }
        let mut oversized = Vec::with_capacity(65);
        oversized.push(1);
        let pointer = oversized.as_ptr();
        let capacity = oversized.capacity();
        let rejected = sender.submit_try_send_owned(oversized).unwrap_err();
        assert!(matches!(rejected.error, Error::Full));
        assert_eq!(rejected.data.as_ptr(), pointer);
        assert_eq!(rejected.data.capacity(), capacity);
        sender.request_stop().unwrap();
        let rejected = sender.submit_overwriting_owned(rejected.data).unwrap_err();
        assert!(matches!(rejected.error, Error::WorkerStopped));
        assert_eq!(rejected.data.as_ptr(), pointer);
    }

    #[test]
    fn a_place_is_taken_before_the_copy_and_returned_on_every_refusal() {
        let sender = ClientSender::new(QueueLimits {
            commands: 2,
            bytes: 8,
        })
        .unwrap();
        // Пока идёт копия, lock свободен, а место уже занято: отказ получает
        // другой отправитель, и до копии у него не доходит.
        let accepted = sender.submit_copied(4, SendMode::Try, || {
            assert!(sender.0.queue.try_lock().is_ok());
            assert_eq!(sender.0.budget.used(), (1, 4));
            let refused = sender.submit_copied(5, SendMode::Try, || panic!("лишняя копия"));
            assert!(matches!(refused, Err(Error::Full)));
            vec![2; 4]
        });
        drop(accepted.unwrap());
        assert_eq!(sender.0.budget.used(), (1, 4));
        // Отказ сигнала возвращает и место.
        sender.0.lock().sleep = Sleep::Idle;
        sender.fail_wake(true);
        let refused = sender.submit_try_send(b"lost");
        assert!(matches!(refused, Err(Error::KernelCall { .. })));
        assert_eq!(sender.0.budget.used(), (1, 4));
        sender.fail_wake(false);
        // Stop и досылка во время копии тоже не оставляют ни команды, ни места.
        for drain in [true, false] {
            let refused = sender.submit_copied(3, SendMode::Lossless, || {
                if drain {
                    sender.request_drain(Drain::Endless).unwrap();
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
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        let raised = || sender.wake().is_raised().unwrap();
        assert!(matches!(sender.park(Sleep::Idle).unwrap(), Wait::Infinite));
        assert!(!raised());
        drop(sender.submit_try_send(b"1").unwrap());
        assert!(raised());
        // Сигнал уже подан: следующие команды и stop его не повторяют.
        sender.wake().lower().unwrap();
        drop(sender.submit_try_send(b"2").unwrap());
        assert!(!raised());
        assert!(matches!(sender.park(Sleep::Idle).unwrap(), Wait::Immediate));
        let mut taken = VecDeque::new();
        for _ in 0..2 {
            let command = sender.next(&mut taken).unwrap();
            sender.finish(command, Ok(SENT));
        }
        drop(sender.submit_try_send(b"3").unwrap());
        assert!(!raised(), "worker не спит и сам увидит команду");
        // То же, когда worker разбудило кольцо, а не команда.
        let command = sender.next(&mut taken).unwrap();
        sender.finish(command, Ok(SENT));
        assert!(matches!(sender.park(Sleep::Idle).unwrap(), Wait::Infinite));
        assert!(sender.next(&mut taken).is_none());
        drop(sender.submit_try_send(b"5").unwrap());
        assert!(!raised());
        // Голова ждёт кольцо: новая команда её не ускорит, а stop разбудит.
        assert!(matches!(
            sender.park(Sleep::Blocked).unwrap(),
            Wait::Infinite
        ));
        drop(sender.submit_try_send(b"4").unwrap());
        assert!(!raised());
        sender.request_stop().unwrap();
        assert!(raised());
        assert!(matches!(
            sender.park(Sleep::Idle),
            Err(Error::WorkerStopped)
        ));
    }

    /// Настоящая очередь и событие, но с задержками в окнах между park и
    /// ожиданием, между пробуждением и чтением очереди и у отправителей.
    #[test]
    fn no_wakeup_is_lost_when_every_window_is_delayed() {
        const SENDERS: u32 = 4;
        const ROUNDS: u32 = 1500;
        let sender = ClientSender::new(QueueLimits {
            commands: 3,
            bytes: 64,
        })
        .unwrap();
        thread::scope(|scope| {
            for id in 0..SENDERS {
                let sender = sender.clone();
                scope.spawn(move || {
                    let mut delay = Delay::new(id);
                    let started = std::time::Instant::now();
                    for n in 0..ROUNDS {
                        let data = [id.to_le_bytes(), n.to_le_bytes()].concat();
                        let completion = loop {
                            delay.pass();
                            match sender.submit_try_send(&data) {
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
            let mut taken = VecDeque::new();
            while expected.iter().any(|&n| n < ROUNDS) {
                while let Some(command) = sender.next(&mut taken) {
                    let (id, n) = command.data.split_at(4);
                    let id = u32::from_le_bytes(id.try_into().unwrap());
                    let next = &mut expected[id as usize];
                    assert_eq!(u32::from_le_bytes(n.try_into().unwrap()), *next);
                    *next += 1;
                    sender.finish(command, Ok(SENT));
                }
                delay.pass();
                if expected.iter().all(|&n| n == ROUNDS) {
                    break;
                }
                if matches!(sender.park(Sleep::Idle).unwrap(), Wait::Infinite) {
                    delay.pass();
                    sender.wake().wait(Wait::For(LOST), None).unwrap();
                    delay.pass();
                }
            }
        });
    }

    #[test]
    fn failed_wake_returns_the_buffer_and_the_next_call_signals_again() {
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        sender.0.fail_wake.store(true, Ordering::Relaxed);
        let mut data = vec![7; 3];
        let pointer = data.as_ptr();
        // Второй отказ доказывает, что первый не записал сигнал как поданный.
        for _ in 0..2 {
            let error = sender.submit_lossless_owned(data).unwrap_err();
            assert!(matches!(error.error, Error::KernelCall { .. }));
            assert_eq!(error.data.as_ptr(), pointer);
            data = error.data;
            assert!(sender.0.lock().commands.is_empty());
            assert_eq!(sender.0.budget.used(), (0, 0));
        }
        sender.0.fail_wake.store(false, Ordering::Relaxed);
        drop(sender.submit_lossless_owned(data).unwrap());
        assert!(sender.wake().is_raised().unwrap());
        // То же для stop: отказ можно повторить, и повтор разбудит worker.
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        sender.0.fail_wake.store(true, Ordering::Relaxed);
        for _ in 0..2 {
            assert!(matches!(
                sender.request_stop(),
                Err(Error::KernelCall { .. })
            ));
        }
        sender.0.fail_wake.store(false, Ordering::Relaxed);
        sender.request_stop().unwrap();
        assert!(sender.wake().is_raised().unwrap());
    }

    #[test]
    fn taken_commands_keep_order_and_budget_and_finish_without_the_lock() {
        let sender = ClientSender::new(QueueLimits {
            commands: 3,
            bytes: 64,
        })
        .unwrap();
        for n in 0..3 {
            drop(sender.submit_try_send(&[n]).unwrap());
        }
        let mut taken = VecDeque::new();
        let first = sender.next(&mut taken).unwrap();
        assert_eq!((taken.len(), sender.0.lock().commands.len()), (2, 0));
        assert_eq!(sender.0.budget.used(), (3, 3));
        let (done_tx, done_rx) = mpsc::channel();
        let guard = sender.0.lock();
        let other = sender.clone();
        let worker = thread::spawn(move || {
            // Отказ, исполнение и следующая команда обходятся без lock.
            assert!(matches!(other.submit_try_send(b"3"), Err(Error::Full)));
            other.finish(first, Ok(SENT));
            let second = other.next(&mut taken).unwrap();
            assert!(!other.is_stopped());
            done_tx.send((second, taken)).unwrap();
        });
        let result = done_rx.recv_timeout(LOST);
        drop(guard);
        worker.join().unwrap();
        let (second, mut taken) = result.expect("ожидание занятого lock");
        assert_eq!(second.data, [1]);
        // Новая команда не обгоняет забранные.
        drop(sender.submit_try_send(&[3]).unwrap());
        assert!(matches!(sender.submit_try_send(&[4]), Err(Error::Full)));
        let rest = std::iter::from_fn(|| sender.next(&mut taken));
        assert_eq!(rest.map(|c| c.data[0]).collect::<Vec<_>>(), [2, 3]);
    }

    #[test]
    fn debug_shows_the_length_of_messages_and_not_their_bytes() {
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        let secret = vec![201; 3];
        let content = "201, 201";
        drop(sender.submit_try_send(&secret).unwrap());
        let queue = format!("{sender:?}");
        assert!(
            queue.contains("3 байт") && !queue.contains(content),
            "{queue}"
        );
        sender.close(VecDeque::new(), None);
        let error = sender.submit_try_send_owned(secret).unwrap_err();
        let error = format!("{error:?}");
        assert!(error.contains("WorkerStopped") && error.contains("3 байт"));
        assert!(!error.contains(content), "{error}");
    }

    #[test]
    fn space_is_released_before_the_outcome_is_known() {
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        let completions = [(); 3].map(|()| sender.submit_try_send(b"data").unwrap());
        let mut taken = VecDeque::new();
        let first = sender.next(&mut taken).unwrap();
        let mut order = completions.into_iter();
        let worker = sender.clone();
        observed(
            move |_| {
                let next = order.next().unwrap();
                assert!(next.is_pending(), "исход известен раньше места");
            },
            || {
                worker.finish(first, Ok(SENT));
                worker.close(taken, None);
            },
        );
        assert_eq!(sender.0.budget.used(), (0, 0));
    }

    #[test]
    fn close_cancels_owned_commands_and_returns_later_buffers() {
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        let first = sender.submit_lossless_owned(vec![0]).unwrap();
        let taken = sender.submit_lossless_owned(vec![1]).unwrap();
        let mut commands = VecDeque::new();
        let command = sender.next(&mut commands).unwrap();
        let queued = sender.submit_lossless_owned(vec![1, 2, 3]).unwrap();
        sender.finish(command, Ok(SENT));
        sender.close(commands, None);
        assert_eq!(first.try_result().unwrap(), Some(SENT));
        assert!(matches!(taken.try_result(), Err(Error::WorkerStopped)));
        assert!(matches!(queued.try_result(), Err(Error::WorkerStopped)));
        assert_eq!(sender.0.budget.used(), (0, 0));
        let data = vec![4, 5];
        let pointer = data.as_ptr();
        let error = sender.submit_try_send_owned(data).unwrap_err();
        assert!(matches!(error.error, Error::WorkerStopped));
        assert_eq!(error.data.as_ptr(), pointer);
        assert_eq!(error.data, [4, 5]);
    }
}
