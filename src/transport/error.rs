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
    /// Повреждение протокола или ошибка ожидания.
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
    /// Admission-обработчик запаниковал при panic=unwind. Клиенту, которого он
    /// проверял, отказано, но сервер после этого неработоспособен: каждый
    /// следующий `next_event` сразу возвращает эту ошибку, поэтому не
    /// обслуживаются ни новые, ни уже подключённые клиенты. DispatchWorker
    /// завершается. При panic=abort завершается весь процесс.
    #[error("паника обработчика допуска клиентов")]
    AdmissionPanicked,
    /// Неверный аргумент C API.
    #[error("неверный аргумент")]
    InvalidArgument,
    /// Недопустимая конфигурация канала.
    #[error("недопустимая конфигурация канала")]
    InvalidConfig,
    /// Имя превышает предел NT-объекта.
    #[error("имя слишком длинное")]
    NameTooLong,
    /// Канал, лобби или сервер Multi ещё не существует. Все виды подключения
    /// сообщают об отсутствии сервера этой ошибкой.
    #[error("канал не найден")]
    NotFound,
    /// Имя уже занято другим сервером.
    #[error("имя уже занято")]
    NameCollision,
    /// Доступ запрещён политикой безопасности.
    #[error("доступ запрещён")]
    AccessDenied,
    /// Создатель ещё не опубликовал канал.
    #[error("канал ещё не опубликован")]
    NotReady,
    /// Несовместимая версия wire-протокола.
    #[error("несовместимая версия канала")]
    VersionMismatch,
    /// Нарушен протокол или повреждена память канала.
    #[error("повреждён протокол канала")]
    Corrupted,
    /// Заявка или сессия занята другим клиентом.
    #[error("канал занят")]
    Busy,
    /// Рукопожатие не завершилось успешно.
    #[error("ошибка рукопожатия")]
    HandshakeFailed,
    /// Сообщение меньше минимально допустимого.
    #[error("сообщение слишком мало")]
    MessageTooSmall,
    /// Сообщение превышает лимит направления.
    #[error("сообщение слишком велико")]
    MessageTooLarge,
    /// Нет доступного слота.
    #[error("нет свободного слота")]
    NoFreeSlot,
    /// Сервер отказал в регистрации.
    #[error("сервер отказал в регистрации")]
    Rejected,
    /// Именованный объект имеет другой тип.
    #[error("несовпадение типа объекта")]
    ObjectTypeMismatch,
    /// Не классифицированная ядром ошибка NT-вызова.
    #[error("ошибка NT-вызова в C-ядре")]
    KernelCall,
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
    /// Сессия завершилась. От отправки приходит и тогда, когда последние
    /// сообщения ушедшего пира ещё не прочитаны: они доступны для чтения.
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
    /// C-аллокатор не смог создать соединение.
    #[error("не удалось выделить соединение")]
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

/// BUFFER_TOO_SMALL здесь остаётся Core: необходимый размер знает только recv.
pub(super) const fn check(code: i32) -> Result<()> {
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
        status::HANDSHAKE_FAILED => Err(Error::HandshakeFailed),
        status::NOT_CONNECTED => Err(Error::Disconnected(DisconnectReason::Unknown)),
        status::PEER_DIED => Err(Error::Disconnected(DisconnectReason::PeerDied)),
        status::QUEUE_FULL => Err(Error::Full),
        status::QUEUE_EMPTY => Err(Error::Empty),
        status::MESSAGE_TOO_SMALL => Err(Error::MessageTooSmall),
        status::MESSAGE_TOO_LARGE => Err(Error::MessageTooLarge),
        status::NO_FREE_SLOT => Err(Error::NoFreeSlot),
        status::REJECTED => Err(Error::Rejected),
        status::OBJECT_TYPE_MISMATCH => Err(Error::ObjectTypeMismatch),
        status::NT => Err(Error::KernelCall),
        status::NO_MEMORY => Err(Error::Allocation),
        code => Err(Error::Core(code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_core_status_is_classified() {
        assert!(check(status::OK).is_ok());
        for code in status::INVALID_ARG..=status::NO_MEMORY {
            let raw = matches!(check(code), Err(Error::Core(_)));
            assert_eq!(raw, code == status::BUFFER_TOO_SMALL, "код {code}");
        }
        assert!(matches!(
            check(status::PEER_DIED),
            Err(Error::Disconnected(DisconnectReason::PeerDied))
        ));
        assert!(matches!(check(26), Err(Error::Core(26))));
    }
}
