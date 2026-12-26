//! Ошибки Rust-границы и C-ядра, без преобразования чужого enum через transmute.
use xipc_sys::{reason, status};

/// Результат безопасного интерфейса.
pub type Result<T> = std::result::Result<T, Error>;

/// Почему завершилась сессия.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DisconnectReason {
    /// Сессия отсутствует или причина пока неизвестна.
    Unknown,
    /// Пир штатно завершил сессию.
    Graceful,
    /// Процесс пира завершился.
    PeerDied,
    /// Сессию завершила локальная сторона.
    Local,
    /// В общей памяти оказалось то, чего честная сторона не пишет.
    Error,
}
impl From<i32> for DisconnectReason {
    fn from(value: i32) -> Self {
        match value {
            reason::GRACEFUL => Self::Graceful,
            reason::PEER_DIED => Self::PeerDied,
            reason::LOCAL => Self::Local,
            reason::ERROR => Self::Error,
            _ => Self::Unknown,
        }
    }
}

/// Ошибка операции. Неизвестный код C сохраняется для диагностики.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Рабочий поток уже завершён либо его очередь закрыта.
    #[error("рабочий поток завершён")]
    WorkerStopped,
    /// Рабочий поток завершился паникой при panic=unwind.
    #[error("паника рабочего потока")]
    WorkerPanicked,
    /// Синхронное ожидание из собственного рабочего потока привело бы к deadlock.
    #[error("нельзя ждать собственный рабочий поток")]
    WouldDeadlock,
    /// Сохранённая ошибка рабочего потока; повторный stop возвращает тот же исход.
    #[error("ошибка рабочего потока: {0}")]
    WorkerFailed(std::sync::Arc<Error>),
    /// Неверный аргумент C API.
    #[error("неверный аргумент")]
    InvalidArgument,
    /// Недопустимая конфигурация канала.
    #[error("недопустимая конфигурация канала")]
    InvalidConfig,
    /// Имя превышает предел NT-объекта.
    #[error("имя слишком длинное")]
    NameTooLong,
    /// Сервера нет, либо он умер или остановился, не успев ответить. Все виды
    /// подключения сообщают об этом одинаково; получает её одна попытка,
    /// а вызов со сроком сервера ждёт.
    #[error("канал не найден")]
    NotFound,
    /// Имя уже занято другим сервером.
    #[error("имя уже занято")]
    NameCollision,
    /// Доступ запрещён: этот процесс не пускает политика сервера либо приватное
    /// пространство, куда не допущены процессы Low.
    #[error("доступ запрещён")]
    AccessDenied,
    /// Вызов сейчас недопустим: сервер занят решением о допуске клиента.
    #[error("вызов недопустим во время решения о допуске")]
    NotReady,
    /// Под этим именем работает xipc 2.x или его объект ещё удерживают.
    /// Возвращается сразу и при бесконечном сроке подключения. Клиент, который
    /// начал ждать раньше, чем такой сервер появился, узнаёт о нём за 10 с.
    #[error("несовместимая версия канала")]
    VersionMismatch,
    /// Нарушен протокол или повреждена память канала.
    #[error("повреждён протокол канала")]
    Corrupted,
    /// Единственное место сервера [`Server`](crate::Server) занято. Прежний клиент
    /// занимает его и после ухода, пока сервер не закончит сессию и не вызовет
    /// `accept` снова. У Multi и Dispatch то же самое — [`Error::NoFreeSlot`].
    #[error("канал занят")]
    Busy,
    /// Сообщение меньше минимально допустимого.
    #[error("сообщение слишком мало")]
    MessageTooSmall,
    /// Сообщение превышает лимит направления.
    #[error("сообщение слишком велико")]
    MessageTooLarge,
    /// У сервера Multi или Dispatch нет места ещё для одного клиента. Пока
    /// серверу не хватает памяти на новое место, ответ может быть устаревшим.
    #[error("нет свободного слота")]
    NoFreeSlot,
    /// Приложение сервера отказало клиенту или не смогло решить, пускать ли его.
    #[error("сервер отказал в регистрации")]
    Rejected,
    /// Имя занято сервером другого вида или посторонним объектом.
    #[error("несовпадение типа объекта")]
    ObjectTypeMismatch,
    /// Сервер создан не тем, кому доверяет клиент: другим пользователем при
    /// [`ServerTrust::SameUser`](crate::ServerTrust::SameUser) либо процессом
    /// с меткой ниже Medium.
    #[error("сервер создан тем, кому клиент не доверяет")]
    Untrusted,
    /// Объект этого имени или приватное пространство ещё держат с другой
    /// политикой. Проходит, когда уйдут прежние держатели, поэтому приходит не
    /// сразу, а примерно через секунду повторов.
    #[error("объект создан с другой политикой безопасности")]
    SecurityMismatch,
    /// Отказал системный вызов, в том числе по нехватке памяти системы.
    /// Отказ ожидания сессию не завершает.
    #[error("ошибка системного вызова: NTSTATUS {status:#010x}")]
    KernelCall {
        /// NTSTATUS отказавшего вызова; 0 — ядро его не сообщило, так бывает у
        /// пробуждения сервера ([`MultiWake::wake`](crate::MultiWake::wake),
        /// [`DispatchWake::wake`](crate::DispatchWake::wake) и постановка команд
        /// в очередь).
        status: i32,
    },
    /// Истёк срок ожидания.
    #[error("истёк срок ожидания")]
    Timeout,
    /// Сработал токен отмены.
    #[error("операция отменена")]
    Cancelled,
    /// Сообщения сейчас нет: очередь пуста либо пир двигал её всё время чтения.
    /// Во втором случае следующее ожидание возвращается сразу.
    #[error("очередь пуста")]
    Empty,
    /// Для отправки без перезаписи нет места.
    #[error("очередь заполнена")]
    Full,
    /// Пир ушёл или умер, отправить больше ничего нельзя, но его последние
    /// сообщения ещё не прочитаны. Не закрывайте соединение, пока `receive_into`
    /// не вернёт [`Error::Disconnected`].
    #[error("отправка закрыта, есть непрочитанные сообщения")]
    SendClosed,
    /// Сессия завершилась, и читать больше нечего.
    #[error("сессия завершилась: {0:?}")]
    Disconnected(DisconnectReason),
    /// Кадр сохранён; можно повторить чтение в больший буфер.
    #[error("буфер мал: необходимо {required} байт")]
    BufferTooSmall {
        /// Необходимая ёмкость буфера.
        required: usize,
    },
    /// Имя содержит нулевой байт, недопустимый в C-строке.
    #[error("имя содержит нулевой байт")]
    NameContainsNul(#[from] std::ffi::NulError),
    /// Конечный таймаут не помещается в миллисекунды C ABI.
    #[error("конечный таймаут превышает диапазон C ABI")]
    TimeoutTooLarge,
    /// Размер буфера или сообщения не помещается в C ABI.
    #[error("размер превышает u32")]
    LengthTooLarge,
    /// Исчерпана куча этого процесса. Нехватка памяти у системы — это
    /// [`Error::KernelCall`].
    #[error("не хватило памяти в куче процесса")]
    Allocation,
    /// Ошибка создания локального ресурса или рабочего потока.
    #[error("ошибка ОС: {0}")]
    Os(#[from] std::io::Error),
    /// C вернул недопустимый размер результата.
    #[error("нарушен контракт размера результата C ABI")]
    InvalidCoreResult,
    /// Прочий стабильный код xipc_status.
    #[error("ошибка C-ядра xipc: код {0}")]
    Core(i32),
}

/// Перевести код C. `ntstatus` спрашивается только при отказе системного вызова,
/// сразу после него: следующий вызов того же объекта сменит ответ.
///
/// BUFFER_TOO_SMALL здесь остаётся Core: необходимый размер знает только recv.
/// HANDSHAKE_FAILED — тоже: ядро 3.0 его не возвращает.
/// NO_FREE_SLOT не зависит от вида сервера, поэтому Busy у Single даёт само
/// подключение.
pub(super) fn check(code: i32, ntstatus: impl FnOnce() -> i32) -> Result<()> {
    match code {
        status::OK => Ok(()),
        status::INVALID_ARG => Err(Error::InvalidArgument),
        status::INVALID_CONFIG => Err(Error::InvalidConfig),
        status::NAME_TOO_LONG => Err(Error::NameTooLong),
        status::TIMEOUT => Err(Error::Timeout),
        status::CANCELLED => Err(Error::Cancelled),
        status::NOT_FOUND => Err(Error::NotFound),
        status::NAME_COLLISION => Err(Error::NameCollision),
        status::ACCESS_DENIED => Err(Error::AccessDenied),
        status::NOT_READY => Err(Error::NotReady),
        status::VERSION_MISMATCH => Err(Error::VersionMismatch),
        status::CORRUPTED => Err(Error::Corrupted),
        status::ALREADY_CONNECTED => Err(Error::Busy),
        status::NOT_CONNECTED => Err(Error::Disconnected(DisconnectReason::Unknown)),
        status::PEER_DIED => Err(Error::Disconnected(DisconnectReason::PeerDied)),
        status::QUEUE_FULL => Err(Error::Full),
        status::QUEUE_EMPTY => Err(Error::Empty),
        status::MESSAGE_TOO_SMALL => Err(Error::MessageTooSmall),
        status::MESSAGE_TOO_LARGE => Err(Error::MessageTooLarge),
        status::NO_FREE_SLOT => Err(Error::NoFreeSlot),
        status::REJECTED => Err(Error::Rejected),
        status::OBJECT_TYPE_MISMATCH => Err(Error::ObjectTypeMismatch),
        status::NT => Err(Error::KernelCall { status: ntstatus() }),
        status::NO_MEMORY => Err(Error::Allocation),
        status::UNTRUSTED => Err(Error::Untrusted),
        status::SEND_CLOSED => Err(Error::SendClosed),
        status::SECURITY_MISMATCH => Err(Error::SecurityMismatch),
        code => Err(Error::Core(code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const NO_MEMORY_IN_SYSTEM: i32 = 0xC000_009A_u32.cast_signed();

    fn translate(code: i32) -> Result<()> {
        check(code, || {
            assert_eq!(code, status::NT, "NTSTATUS спрошен без отказа системы");
            NO_MEMORY_IN_SYSTEM
        })
    }
    #[test]
    fn every_core_status_is_classified() {
        assert!(translate(status::OK).is_ok());
        for code in status::INVALID_ARG..=status::SECURITY_MISMATCH {
            let raw = matches!(translate(code), Err(Error::Core(_)));
            let unnamed = [status::BUFFER_TOO_SMALL, status::HANDSHAKE_FAILED];
            assert_eq!(raw, unnamed.contains(&code), "код {code}");
        }
        assert!(matches!(translate(29), Err(Error::Core(29))));
    }
    /// Уход с непрочитанным и конец — разные ответы: приняв первый за второй,
    /// приложение закроет соединение и потеряет последнее сообщение.
    #[test]
    fn unread_frames_are_not_reported_as_the_end() {
        assert!(matches!(
            translate(status::SEND_CLOSED),
            Err(Error::SendClosed)
        ));
        assert!(matches!(
            translate(status::NOT_CONNECTED),
            Err(Error::Disconnected(DisconnectReason::Unknown))
        ));
    }
    #[test]
    fn exhausted_heap_and_refusal_of_the_system_differ() {
        assert!(matches!(
            translate(status::NO_MEMORY),
            Err(Error::Allocation)
        ));
        let error = translate(status::NT).unwrap_err();
        assert!(
            matches!(error, Error::KernelCall { status } if status == NO_MEMORY_IN_SYSTEM),
            "{error:?}"
        );
        assert!(error.to_string().contains("0xc000009a"), "{error}");
    }
    #[test]
    fn a_stranger_and_another_policy_differ() {
        assert!(matches!(
            translate(status::UNTRUSTED),
            Err(Error::Untrusted)
        ));
        assert!(matches!(
            translate(status::SECURITY_MISMATCH),
            Err(Error::SecurityMismatch)
        ));
    }
}
