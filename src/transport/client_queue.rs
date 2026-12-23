//! Ограниченная локальная очередь одной клиентской сессии, без протокола IPC.
use super::worker::{Budget, Hidden, Sleep};
use super::{Beacon, CommandCompletion, Error, OwnedSendError, QueueLimits, Result, Wait};
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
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
    bytes: usize,
    reply: mpsc::Sender<Result<()>>,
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
    closed: AtomicBool,
    /// Подмена отказа ядра при подъёме события.
    #[cfg(test)]
    fail_wake: AtomicBool,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    /// Поднять событие; ошибка не меняет состояние сна.
    fn signal(&self, queue: &mut Queue) -> Result<()> {
        #[cfg(test)]
        if self.fail_wake.load(Ordering::Relaxed) {
            return Err(Error::KernelCall);
        }
        self.wake.raise()?;
        queue.raised = true;
        queue.sleep = Sleep::Awake;
        Ok(())
    }
}

/// Отправитель одной клиентской сессии. Старый экземпляр не адресует новое
/// подключение. Ограничения очереди учитывают и сообщение, ожидающее места.
#[derive(Debug, Clone)]
pub struct ClientSender(Arc<Shared>);
impl ClientSender {
    pub(super) fn new(limits: QueueLimits) -> Result<Self> {
        Ok(Self(Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            wake: Beacon::unnamed()?,
            budget: Budget::new(limits),
            worker: thread::current().id(),
            stop: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            #[cfg(test)]
            fail_wake: AtomicBool::new(false),
        })))
    }
    /// Копия снимается без lock: другие отправители и worker её не ждут.
    /// Предварительная проверка не копирует то, чему места заведомо нет, а
    /// окончательно лимит проверяет submit — за время копии место могли занять.
    fn submit_copied(
        &self,
        len: usize,
        mode: SendMode,
        copy: impl FnOnce() -> Vec<u8>,
    ) -> Result<CommandCompletion> {
        if u32::try_from(len).is_err() {
            return Err(Error::LengthTooLarge);
        }
        self.0.admit(len)?;
        self.submit(copy(), len, mode).map_err(|error| error.error)
    }
    fn submit(
        &self,
        data: Vec<u8>,
        retained_bytes: usize,
        mode: SendMode,
    ) -> std::result::Result<CommandCompletion, OwnedSendError> {
        if u32::try_from(data.len()).is_err() {
            return Err(OwnedSendError {
                error: Error::LengthTooLarge,
                data,
            });
        }
        let mut queue = self.0.lock();
        if let Err(error) = self.0.admit(retained_bytes) {
            return Err(OwnedSendError { error, data });
        }
        // Сигнал и публикация команды под одним lock: worker не сможет
        // проверить очередь до вставки. Ошибка wake возвращает исходный буфер.
        if queue.sleep == Sleep::Idle
            && let Err(error) = self.0.signal(&mut queue)
        {
            return Err(OwnedSendError { error, data });
        }
        let (reply, receiver) = mpsc::channel();
        queue.commands.push_back(ClientCommand {
            data,
            mode,
            bytes: retained_bytes,
            reply,
        });
        self.0.budget.charge(retained_bytes);
        Ok(CommandCompletion::new(receiver, self.0.worker))
    }
    /// Поставить одну попытку C try_send. Подтверждение может вернуть Full;
    /// событие Writable сообщит о последующем появлении места.
    /// Данные копируются до постановки: на время вызова копия существует сверх
    /// лимита очереди, даже если затем вернётся Full.
    ///
    /// Full из самого вызова, у любого submit, означает заполненную очередь
    /// команд. Дождаться места можно без опроса: атомарно отметьте ожидание (не
    /// слабее Release), затем вызовите submit. После Full отметку увидит
    /// обработчик `ClientEvent::QueueAvailable` о следующем освобождении; если
    /// оно было последним в сессии — обработчик Disconnected либо Failed.
    /// Локальный stop событий не даёт: ждущих будит тот, кто его вызвал.
    /// Сообщение больше `QueueLimits::bytes` получает Full всегда.
    pub fn submit_try_send(&self, data: &[u8]) -> Result<CommandCompletion> {
        self.submit_copied(data.len(), SendMode::Try, || data.to_vec())
    }
    /// Дождаться места и записать без вытеснения. Пока место не освободилось,
    /// worker продолжает принимать данные и команды остановки. Порча канала или
    /// сбой ядра во время ожидания приходят в подтверждение той же ошибкой
    /// WorkerFailed, что и в stop. Уход пира и stop дают WorkerStopped.
    /// Данные копируются так же, как в submit_try_send.
    pub fn submit_lossless(&self, data: &[u8]) -> Result<CommandCompletion> {
        self.submit_copied(data.len(), SendMode::Lossless, || data.to_vec())
    }
    /// Явно разрешить вытеснение старых сообщений кольца C.
    /// Данные копируются так же, как в submit_try_send.
    pub fn submit_overwriting(&self, data: &[u8]) -> Result<CommandCompletion> {
        self.submit_copied(data.len(), SendMode::Overwrite, || data.to_vec())
    }
    /// Одна попытка C try_send без копии при постановке в очередь.
    /// В лимите очереди учитывается capacity буфера, включая запас памяти.
    /// При отказе возвращается исходный Vec; при успехе им владеет worker.
    /// Подтверждение относится к C-операции, а не чтению пиром.
    pub fn submit_try_send_owned(
        &self,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion, OwnedSendError> {
        let bytes = data.capacity();
        self.submit(data, bytes, SendMode::Try)
    }
    /// Ожидание места в C-кольце без копии при постановке в очередь.
    /// В лимите очереди учитывается capacity буфера, включая запас памяти.
    /// При отказе возвращается исходный Vec; при успехе им владеет worker.
    /// Подтверждение относится к C-операции, а не чтению пиром.
    pub fn submit_lossless_owned(
        &self,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion, OwnedSendError> {
        let bytes = data.capacity();
        self.submit(data, bytes, SendMode::Lossless)
    }
    /// Вытесняющая отправка без копии при постановке в очередь.
    /// В лимите очереди учитывается capacity буфера, включая запас памяти.
    /// При отказе возвращается исходный Vec; при успехе им владеет worker.
    /// Подтверждение относится к C-операции, а не чтению пиром.
    pub fn submit_overwriting_owned(
        &self,
        data: Vec<u8>,
    ) -> std::result::Result<CommandCompletion, OwnedSendError> {
        let bytes = data.capacity();
        self.submit(data, bytes, SendMode::Overwrite)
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
        if queue.raised {
            self.0.wake.lower()?;
            queue.raised = false;
        }
        queue.sleep = sleep;
        Ok(Wait::Infinite)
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
    pub(super) fn wake(&self) -> &Beacon {
        &self.0.wake
    }
    pub(super) fn finish(&self, command: ClientCommand, result: Result<()>) {
        self.0.budget.release(command.bytes);
        let _delivered = command.reply.send(result);
    }
    /// Закрыть очередь, затем отменить уже забранные и оставшиеся команды.
    pub(super) fn close(&self, taken: VecDeque<ClientCommand>) {
        let commands = {
            let mut queue = self.0.lock();
            self.0.closed.store(true, Ordering::Release);
            std::mem::take(&mut queue.commands)
        };
        for command in taken.into_iter().chain(commands) {
            self.finish(command, Err(Error::WorkerStopped));
        }
    }
}
pub(super) struct CloseClientQueue(pub ClientSender);
impl Drop for CloseClientQueue {
    fn drop(&mut self) {
        self.0.close(VecDeque::new());
    }
}

#[cfg(test)]
mod tests {
    use super::super::worker::tests::{Delay, LOST, observed};
    use super::*;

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
            sender.finish(command, Ok(()));
            assert_eq!(completion.try_result().unwrap(), Some(()));
            sender.submit_lossless(b"copy").unwrap();
            let command = sender.next(&mut VecDeque::new()).unwrap();
            sender.finish(command, Ok(()));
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
    fn borrowed_data_is_copied_without_the_lock_and_limits_are_rechecked() {
        let sender = ClientSender::new(QueueLimits {
            commands: 2,
            bytes: 8,
        })
        .unwrap();
        // Пока идёт копия, lock свободен: другой отправитель успевает занять место.
        let rejected = sender.submit_copied(4, SendMode::Try, || {
            assert!(sender.0.queue.try_lock().is_ok());
            sender.submit_try_send_owned(vec![1; 5]).unwrap();
            vec![2; 4]
        });
        assert!(matches!(rejected, Err(Error::Full)));
        assert_eq!(sender.0.budget.used(), (1, 5));
        assert_eq!(sender.0.lock().commands.len(), 1);
        // Заведомый отказ обходится без копии.
        let rejected = sender.submit_copied(4, SendMode::Try, || panic!("лишняя копия"));
        assert!(matches!(rejected, Err(Error::Full)));
        // Stop во время копии тоже не оставляет скрытой команды.
        let rejected = sender.submit_copied(3, SendMode::Lossless, || {
            sender.request_stop().unwrap();
            vec![3; 3]
        });
        assert!(matches!(rejected, Err(Error::WorkerStopped)));
        assert_eq!(sender.0.lock().commands.len(), 1);
    }

    #[test]
    fn one_signal_wakes_a_sleeping_worker_for_the_whole_batch() {
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        let raised = || sender.wake().is_raised().unwrap();
        assert!(matches!(sender.park(Sleep::Idle).unwrap(), Wait::Infinite));
        assert!(!raised());
        sender.submit_try_send(b"1").unwrap();
        assert!(raised());
        // Сигнал уже подан: следующие команды и stop его не повторяют.
        sender.wake().lower().unwrap();
        sender.submit_try_send(b"2").unwrap();
        assert!(!raised());
        assert!(matches!(sender.park(Sleep::Idle).unwrap(), Wait::Immediate));
        let mut taken = VecDeque::new();
        for _ in 0..2 {
            let command = sender.next(&mut taken).unwrap();
            sender.finish(command, Ok(()));
        }
        sender.submit_try_send(b"3").unwrap();
        assert!(!raised(), "worker не спит и сам увидит команду");
        // То же, когда worker разбудило кольцо, а не команда.
        let command = sender.next(&mut taken).unwrap();
        sender.finish(command, Ok(()));
        assert!(matches!(sender.park(Sleep::Idle).unwrap(), Wait::Infinite));
        assert!(sender.next(&mut taken).is_none());
        sender.submit_try_send(b"5").unwrap();
        assert!(!raised());
        // Голова ждёт кольцо: новая команда её не ускорит, а stop разбудит.
        assert!(matches!(
            sender.park(Sleep::Blocked).unwrap(),
            Wait::Infinite
        ));
        sender.submit_try_send(b"4").unwrap();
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
                            completion.wait_timeout(LOST).unwrap();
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
                    sender.finish(command, Ok(()));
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
            assert!(matches!(error.error, Error::KernelCall));
            assert_eq!(error.data.as_ptr(), pointer);
            data = error.data;
            assert!(sender.0.lock().commands.is_empty());
            assert_eq!(sender.0.budget.used(), (0, 0));
        }
        sender.0.fail_wake.store(false, Ordering::Relaxed);
        sender.submit_lossless_owned(data).unwrap();
        assert!(sender.wake().is_raised().unwrap());
        // То же для stop: отказ можно повторить, и повтор разбудит worker.
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        sender.0.fail_wake.store(true, Ordering::Relaxed);
        for _ in 0..2 {
            assert!(matches!(sender.request_stop(), Err(Error::KernelCall)));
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
            sender.submit_try_send(&[n]).unwrap();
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
            other.finish(first, Ok(()));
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
        sender.submit_try_send(&[3]).unwrap();
        assert!(matches!(sender.submit_try_send(&[4]), Err(Error::Full)));
        let rest = std::iter::from_fn(|| sender.next(&mut taken));
        assert_eq!(rest.map(|c| c.data[0]).collect::<Vec<_>>(), [2, 3]);
    }

    #[test]
    fn debug_shows_the_length_of_messages_and_not_their_bytes() {
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        let secret = vec![201; 3];
        let content = "201, 201";
        sender.submit_try_send(&secret).unwrap();
        let queue = format!("{sender:?}");
        assert!(
            queue.contains("3 байт") && !queue.contains(content),
            "{queue}"
        );
        sender.close(VecDeque::new());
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
                worker.finish(first, Ok(()));
                worker.close(taken);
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
        sender.finish(command, Ok(()));
        sender.close(commands);
        assert_eq!(first.try_result().unwrap(), Some(()));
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
