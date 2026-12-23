//! Ограниченная локальная очередь одной клиентской сессии, без протокола IPC.
use super::worker::Sleep;
use super::{Beacon, CommandCompletion, Error, OwnedSendError, QueueLimits, Result, Wait};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, ThreadId};

#[derive(Debug, Clone, Copy)]
pub(super) enum SendMode {
    Try,
    Lossless,
    Overwrite,
}
#[derive(Debug)]
pub(super) struct ClientCommand {
    pub data: Vec<u8>,
    pub mode: SendMode,
    bytes: usize,
    reply: mpsc::Sender<Result<()>>,
}
#[derive(Debug, Default)]
struct Queue {
    commands: VecDeque<ClientCommand>,
    count: usize,
    bytes: usize,
    closed: bool,
    sleep: Sleep,
    /// Событие wake поднято: ручной сброс делает worker перед сном.
    raised: bool,
}
#[derive(Debug)]
struct Shared {
    queue: Mutex<Queue>,
    wake: Beacon,
    limits: QueueLimits,
    worker: ThreadId,
    stop: AtomicBool,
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
    /// Место в очереди для команды: новый занятый объём либо причина отказа.
    fn admit(&self, queue: &Queue, bytes: usize) -> Result<usize> {
        if self.stop.load(Ordering::Acquire) || queue.closed {
            return Err(Error::WorkerStopped);
        }
        queue
            .bytes
            .checked_add(bytes)
            .filter(|&total| queue.count < self.limits.commands && total <= self.limits.bytes)
            .ok_or(Error::Full)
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
            limits,
            worker: thread::current().id(),
            stop: AtomicBool::new(false),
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
        self.0.admit(&self.0.lock(), len)?;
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
        let bytes = match self.0.admit(&queue, retained_bytes) {
            Ok(bytes) => bytes,
            Err(error) => return Err(OwnedSendError { error, data }),
        };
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
        queue.count += 1;
        queue.bytes = bytes;
        Ok(CommandCompletion::new(receiver, self.0.worker))
    }
    /// Поставить одну попытку C try_send. Подтверждение может вернуть Full;
    /// событие Writable сообщит о последующем появлении места.
    /// Данные копируются до постановки: на время вызова копия существует сверх
    /// лимита очереди, даже если затем вернётся Full.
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
        let queue = self.0.lock();
        self.0.stop.load(Ordering::Acquire) || queue.closed
    }
    /// Следующая команда, если take; WorkerStopped — запрошен stop.
    pub(super) fn next(&self, take: bool) -> Result<Option<ClientCommand>> {
        let mut queue = self.0.lock();
        if self.0.stop.load(Ordering::Acquire) {
            return Err(Error::WorkerStopped);
        }
        queue.sleep = Sleep::Awake;
        Ok(if take {
            queue.commands.pop_front()
        } else {
            None
        })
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
    pub(super) fn wake(&self) -> &Beacon {
        &self.0.wake
    }
    pub(super) fn finish(&self, command: ClientCommand, result: Result<()>) {
        {
            let mut queue = self.0.lock();
            queue.count -= 1;
            queue.bytes -= command.bytes;
        }
        let _delivered = command.reply.send(result);
    }
    pub(super) fn close(&self) {
        let commands = {
            let mut queue = self.0.lock();
            queue.closed = true;
            queue.count = 0;
            queue.bytes = 0;
            std::mem::take(&mut queue.commands)
        };
        for command in commands {
            let _delivered = command.reply.send(Err(Error::WorkerStopped));
        }
    }
}
pub(super) struct CloseClientQueue(pub ClientSender);
impl Drop for CloseClientQueue {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::super::worker::tests::{Delay, LOST};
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
            let command = sender.next(true).unwrap().unwrap();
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
            let command = sender.next(true).unwrap().unwrap();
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
        {
            let queue = sender.0.lock();
            assert_eq!((queue.count, queue.bytes, queue.commands.len()), (1, 5, 1));
        }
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
        for _ in 0..2 {
            let command = sender.next(true).unwrap().unwrap();
            sender.finish(command, Ok(()));
        }
        sender.submit_try_send(b"3").unwrap();
        assert!(!raised(), "worker не спит и сам увидит команду");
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
            while expected.iter().any(|&n| n < ROUNDS) {
                while let Some(command) = sender.next(true).unwrap() {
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
            let queue = sender.0.lock();
            assert_eq!((queue.commands.len(), queue.count, queue.bytes), (0, 0, 0));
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
    fn close_cancels_owned_commands_and_returns_later_buffers() {
        let sender = ClientSender::new(QueueLimits::default()).unwrap();
        let pending = sender.submit_lossless_owned(vec![1, 2, 3]).unwrap();
        sender.close();
        assert!(matches!(pending.try_result(), Err(Error::WorkerStopped)));
        let data = vec![4, 5];
        let pointer = data.as_ptr();
        let error = sender.submit_try_send_owned(data).unwrap_err();
        assert!(matches!(error.error, Error::WorkerStopped));
        assert_eq!(error.data.as_ptr(), pointer);
        assert_eq!(error.data, [4, 5]);
    }
}
