//! Конфигурация — только значения и преобразование ABI, не проверка протокола.
use super::{Error, PrivateNamespace, Result};
use std::time::Duration;
use xipc_sys::{security, trust, when_full};

/// Явная политика ожидания. Конечное значение никогда не становится Infinite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// Однократная проверка без ожидания события.
    Immediate,
    /// Конечный срок с округлением вверх до миллисекунды. Считается по тактам
    /// системных часов, поэтому ожидание может кончиться раньше, примерно до 17 мс.
    /// Если срок нельзя сократить, проверьте время сами и ждите остаток.
    For(Duration),
    /// Ожидание без срока, прерываемое токеном отмены.
    Infinite,
}
impl Wait {
    pub(super) fn milliseconds(self) -> Result<u32> {
        match self {
            Self::Immediate => Ok(0),
            Self::Infinite => Ok(xipc_sys::INFINITE),
            Self::For(duration) => {
                let ms = duration.as_nanos().div_ceil(1_000_000);
                let ms = u32::try_from(ms).map_err(|_| Error::TimeoutTooLarge)?;
                if ms == xipc_sys::INFINITE {
                    return Err(Error::TimeoutTooLarge);
                }
                Ok(ms)
            }
        }
    }
}

/// Предел протокола: от 1 мс до 10 минут. Вне его — ошибка, а не ближайшее
/// допустимое значение: срок не меняется молча.
pub(super) fn protocol_milliseconds(limit: Duration) -> Result<u32> {
    if !(Duration::from_millis(1)..=Duration::from_mins(10)).contains(&limit) {
        return Err(Error::InvalidArgument);
    }
    Wait::For(limit).milliseconds()
}

/// Срок страхующей проверки. C считает всё больше 10 с за 10 с, поэтому
/// непредставимо большой срок — не ошибка.
pub(super) fn fallback_milliseconds(fallback: Option<Duration>) -> Result<u32> {
    match fallback {
        Some(duration) if duration.is_zero() => Err(Error::InvalidArgument),
        Some(duration) => Ok(Wait::For(duration)
            .milliseconds()
            .unwrap_or(xipc_sys::INFINITE)),
        None => Ok(xipc_sys::INFINITE),
    }
}

/// Кого клиент принимает за сервер. Проверяется до того, как клиент что-либо
/// прочтёт или запишет; отказ — [`Error::Untrusted`].
///
/// При любом значении сервер обязан работать с меткой не ниже Medium, а для
/// клиента с меткой ниже — не ниже его собственной. Клиент от Medium к серверу
/// Low не подключается никогда.
///
/// Это не [`Security`]: та говорит, кому можно к своим объектам.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ServerTrust {
    /// Сервер того же пользователя, SYSTEM или Administrators.
    #[default]
    SameUser,
    /// Сервер любого пользователя.
    AnyUser,
}
impl ServerTrust {
    pub(super) const fn raw(self) -> xipc_sys::Trust {
        match self {
            Self::SameUser => trust::SAME_USER,
            Self::AnyUser => trust::ANY_USER,
        }
    }
}

/// Что делает клиент Dispatch, когда мест нет, а срок ещё есть. При
/// [`ConnectBudget::Attempt`] оба значения дают [`Error::NoFreeSlot`] сразу.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WhenFull {
    /// Сразу вернуть [`Error::NoFreeSlot`].
    #[default]
    Fail,
    /// Ждать места до конца срока.
    Wait,
}
impl WhenFull {
    const fn raw(self) -> xipc_sys::WhenFull {
        match self {
            Self::Fail => when_full::FAIL,
            Self::Wait => when_full::WAIT,
        }
    }
}

/// Готовность, проверенная C-ядром; оба направления могут быть готовы вместе.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Readiness {
    pub(super) readable: bool,
    pub(super) writable: bool,
}
impl Readiness {
    /// Доступен приём: сообщение копируется последующим receive_into.
    pub const fn readable(self) -> bool {
        self.readable
    }
    /// Есть место для длины, переданной в wait_activity.
    pub const fn writable(self) -> bool {
        self.writable
    }
}

/// Ограничения одного направления кольца.
pub type RingConfig = xipc_sys::RingConfig;
/// Ограничения обоих направлений канала.
pub type Layout = xipc_sys::Layout;

/// Политика доступа к создаваемым объектам. Её выбирает сервер; клиент вместо
/// неё говорит, какому серверу доверяет ([`ServerTrust`]).
///
/// После старта сервера не понижайте уровень его процесса ниже Medium, кроме
/// политики [`Self::CurrentUserAllowLow`]: новые клиенты не доверяют тому, что
/// создаёт процесс Low, и ждут до своего срока. Начатые сеансы продолжаются.
#[derive(Debug, Clone, Default)]
pub enum Security {
    /// Текущий пользователь и SYSTEM.
    #[default]
    CurrentUser,
    /// Текущий пользователь и SYSTEM, с разрешением Low Integrity.
    CurrentUserAllowLow,
    /// Любой пользователь с меткой от Medium. Клиенту другого пользователя нужен
    /// ещё [`ServerTrust::AnyUser`].
    Everyone,
    /// Неизменяемые байты SELF-RELATIVE security descriptor. Действует как есть
    /// для всех объектов канала; без владельца им становится пользователь
    /// процесса. C проверяет структуру и копирует её до возврата из вызова.
    /// Клиенту нужны права `0x0012_0007`: к прежним `0x0010_0007` добавился
    /// `READ_CONTROL`. Владельцу нужна и запись, иначе следующий сервер не смог
    /// бы занять имя: такой дескриптор — [`Error::InvalidConfig`].
    Descriptor(std::sync::Arc<[u8]>),
}

impl Security {
    pub(super) fn raw(&self) -> Result<xipc_sys::Security> {
        let (descriptor, descriptor_len) = match self {
            Self::Descriptor(bytes) => (
                bytes.as_ptr().cast(),
                u32::try_from(bytes.len()).map_err(|_| Error::LengthTooLarge)?,
            ),
            _ => (std::ptr::null(), 0),
        };
        Ok(xipc_sys::Security {
            kind: match self {
                Self::CurrentUser => security::CURRENT_USER,
                Self::CurrentUserAllowLow => security::CURRENT_USER_ALLOW_LOW,
                Self::Everyone => security::EVERYONE,
                Self::Descriptor(_) => security::DESCRIPTOR,
            },
            descriptor,
            descriptor_len,
        })
    }
}

/// Конфигурация сервера.
#[derive(Debug, Clone)]
pub struct ChannelConfig {
    /// Параметры колец; проверяются C-ядром.
    pub layout: Layout,
    /// Политика доступа к создаваемым объектам.
    pub security: Security,
    /// Приватное пространство; None — открытое имя.
    pub namespace: Option<PrivateNamespace>,
}
impl Default for ChannelConfig {
    fn default() -> Self {
        let config = xipc_sys::xipc_channel_config_default();
        Self {
            layout: config.layout,
            security: Security::default(),
            namespace: None,
        }
    }
}
impl ChannelConfig {
    pub(super) fn raw(&self) -> Result<xipc_sys::ChannelConfig> {
        Ok(xipc_sys::ChannelConfig {
            layout: self.layout,
            security: self.security.raw()?,
            ns: PrivateNamespace::raw_or_null(self.namespace.as_ref()),
        })
    }
}

/// Общий срок подключения. Со сроком клиент ждёт только сервера и места:
/// остальные ошибки возвращаются сразу, сколько бы времени ни оставалось, и
/// повторяет после них само приложение, с паузой.
#[derive(Debug, Clone, Copy)]
pub enum ConnectBudget {
    /// Одна попытка. Нет сервера или места — ответ сразу; ответа живого сервера
    /// она ждёт до `handshake_timeout`, поэтому не называется Immediate.
    Attempt,
    /// Общий срок поиска и рукопожатия. Нулевой срок сразу даёт Timeout.
    For(Duration),
    /// Ждать сервера и места, пока не подключится или не сработает отмена.
    Infinite,
}
impl ConnectBudget {
    pub(super) fn milliseconds(self) -> Result<u32> {
        match self {
            Self::Attempt => Ok(0),
            Self::Infinite => Ok(xipc_sys::INFINITE),
            Self::For(duration) if duration.is_zero() => Err(Error::Timeout),
            Self::For(duration) => Wait::For(duration).milliseconds(),
        }
    }
}

/// Параметры сервера Multi.
#[derive(Debug, Clone)]
pub struct MultiOptions {
    /// Раскладка каждой сессии, политика доступа и приватное пространство.
    pub channel: ChannelConfig,
    /// Сколько событий одной сессии идёт подряд, пока ждут другие; 0 означает 32.
    pub receive_batch: u32,
}
impl Default for MultiOptions {
    fn default() -> Self {
        let raw = xipc_sys::xipc_multi_options_default();
        Self {
            channel: ChannelConfig {
                layout: raw.layout,
                ..ChannelConfig::default()
            },
            receive_batch: raw.recv_batch,
        }
    }
}

/// Параметры подключения к [`Server`](crate::Server) и
/// [`MultiServer`](crate::MultiServer).
#[derive(Debug, Clone)]
pub struct ClientConnectOptions {
    /// Сколько одна попытка ждёт ответа сервера, от 1 мс до 10 минут; вне этих
    /// пределов — [`Error::InvalidArgument`]. Пока общий срок не вышел, за
    /// попыткой без ответа следует новая.
    pub handshake_timeout: Duration,
    /// Как часто смотреть, не появился ли сервер, если сигнал о нём потерян. Так
    /// бывает и без чужого умысла: прежний сервер умер, едва запустившись. None и всё
    /// больше 10 с значат 10 с; ноль — [`Error::InvalidArgument`].
    pub discovery_fallback: Option<Duration>,
    /// Какому серверу доверять.
    pub trust: ServerTrust,
    /// Приватное пространство; None — открытое имя.
    pub namespace: Option<PrivateNamespace>,
}
impl Default for ClientConnectOptions {
    fn default() -> Self {
        let raw = xipc_sys::xipc_client_wait_options_default();
        Self {
            handshake_timeout: Duration::from_millis(u64::from(raw.handshake_timeout_ms)),
            discovery_fallback: Some(Duration::from_millis(u64::from(raw.discovery_fallback_ms))),
            trust: ServerTrust::default(),
            namespace: None,
        }
    }
}
impl ClientConnectOptions {
    /// Указатель на пространство действителен, пока жив `self`.
    pub(super) fn raw(&self) -> Result<xipc_sys::ClientWaitOptions> {
        Ok(xipc_sys::ClientWaitOptions {
            handshake_timeout_ms: protocol_milliseconds(self.handshake_timeout)?,
            discovery_fallback_ms: fallback_milliseconds(self.discovery_fallback)?,
            trust: self.trust.raw(),
            ns: PrivateNamespace::raw_or_null(self.namespace.as_ref()),
        })
    }
}

/// Параметры сервера Dispatch.
#[derive(Debug, Clone)]
pub struct DispatchOptions {
    /// Сколько клиентов подключено одновременно, от 1 до 256; другое число —
    /// [`Error::InvalidArgument`].
    pub max_clients: u32,
    /// Сколько клиент, начавший регистрацию, может её заканчивать, от 1 мс до 10
    /// минут; вне этих пределов — [`Error::InvalidArgument`]. Не успевший
    /// теряет попытку и пробует снова, сервер об этом не узнаёт.
    pub registration_timeout: Duration,
    /// Раскладка каждой сессии, политика доступа и приватное пространство.
    pub channel: ChannelConfig,
}
impl Default for DispatchOptions {
    fn default() -> Self {
        let raw = xipc_sys::xipc_dispatch_options_default();
        Self {
            max_clients: raw.max_clients,
            registration_timeout: Duration::from_millis(u64::from(raw.registration_timeout_ms)),
            channel: ChannelConfig {
                layout: raw.channel_layout,
                ..ChannelConfig::default()
            },
        }
    }
}

/// Параметры подключения к [`DispatchServer`](crate::DispatchServer).
#[derive(Debug, Clone)]
pub struct DispatchClientOptions {
    /// Сколько одна попытка ждёт ответа сервера, от 1 мс до 10 минут; вне этих
    /// пределов — [`Error::InvalidArgument`]. Сервер отвечает после решения
    /// своего приложения о допуске, поэтому срок должен быть длиннее решения.
    pub handshake_timeout: Duration,
    /// То же, что [`ClientConnectOptions::discovery_fallback`].
    pub discovery_fallback: Option<Duration>,
    /// Ждать ли места.
    pub when_full: WhenFull,
    /// Какому серверу доверять.
    pub trust: ServerTrust,
    /// Приватное пространство; None — открытое имя.
    pub namespace: Option<PrivateNamespace>,
}
impl Default for DispatchClientOptions {
    fn default() -> Self {
        let raw = xipc_sys::xipc_dispatch_client_options_default();
        Self {
            handshake_timeout: Duration::from_millis(u64::from(raw.handshake_timeout_ms)),
            discovery_fallback: Some(Duration::from_millis(u64::from(raw.discovery_fallback_ms))),
            when_full: WhenFull::default(),
            trust: ServerTrust::default(),
            namespace: None,
        }
    }
}
impl DispatchClientOptions {
    /// Указатель на пространство действителен, пока жив `self`.
    pub(super) fn raw(&self) -> Result<xipc_sys::DispatchClientOptions> {
        Ok(xipc_sys::DispatchClientOptions {
            handshake_timeout_ms: protocol_milliseconds(self.handshake_timeout)?,
            discovery_fallback_ms: fallback_milliseconds(self.discovery_fallback)?,
            when_full: self.when_full.raw(),
            trust: self.trust.raw(),
            ns: PrivateNamespace::raw_or_null(self.namespace.as_ref()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finite_timeouts_do_not_become_infinite_or_zero_by_rounding() {
        assert_eq!(
            Wait::For(Duration::from_nanos(1)).milliseconds().unwrap(),
            1
        );
        assert_eq!(Wait::For(Duration::ZERO).milliseconds().unwrap(), 0);
        assert_eq!(
            Wait::For(Duration::from_millis(u64::from(u32::MAX - 1)))
                .milliseconds()
                .unwrap(),
            u32::MAX - 1
        );
        assert!(matches!(
            Wait::For(Duration::from_millis(u64::from(u32::MAX))).milliseconds(),
            Err(Error::TimeoutTooLarge)
        ));
        assert!(matches!(
            Wait::For(Duration::MAX).milliseconds(),
            Err(Error::TimeoutTooLarge)
        ));
        assert_eq!(Wait::Infinite.milliseconds().unwrap(), u32::MAX);
    }
    /// Срок вне предела не обрезается и не округляется внутрь него.
    #[test]
    fn protocol_limits_are_rejected_and_never_cut() {
        const LONGEST: Duration = Duration::from_millis(600_000);
        for (limit, expected) in [
            (Duration::from_millis(1), 1),
            (Duration::from_nanos(1_000_001), 2),
            (LONGEST, 600_000),
        ] {
            assert_eq!(protocol_milliseconds(limit).unwrap(), expected, "{limit:?}");
        }
        for limit in [
            Duration::ZERO,
            Duration::from_micros(1),
            Duration::from_nanos(999_999),
            LONGEST + Duration::from_nanos(1),
            LONGEST + Duration::from_millis(1),
            Duration::from_millis(u64::from(u32::MAX)),
            Duration::MAX,
        ] {
            let result = protocol_milliseconds(limit);
            assert!(
                matches!(result, Err(Error::InvalidArgument)),
                "{limit:?}: {result:?}"
            );
        }
    }
    #[test]
    fn a_long_discovery_fallback_is_no_error_and_zero_is() {
        assert_eq!(fallback_milliseconds(None).unwrap(), xipc_sys::INFINITE);
        let longest = fallback_milliseconds(Some(Duration::MAX)).unwrap();
        assert_eq!(longest, xipc_sys::INFINITE);
        let short = fallback_milliseconds(Some(Duration::from_nanos(1))).unwrap();
        assert_eq!(short, 1);
        assert!(matches!(
            fallback_milliseconds(Some(Duration::ZERO)),
            Err(Error::InvalidArgument)
        ));
    }
    /// Умолчания Rust и C обязаны совпадать: обнулённое доверие самое строгое.
    #[test]
    fn choices_of_a_client_reach_the_core() {
        assert_eq!(ServerTrust::SameUser.raw(), trust::SAME_USER);
        assert_eq!(ServerTrust::AnyUser.raw(), trust::ANY_USER);
        let core = xipc_sys::xipc_client_wait_options_default();
        let own = ClientConnectOptions::default();
        assert_eq!(own.raw().unwrap().trust, core.trust);
        assert!(own.raw().unwrap().ns.is_null());
        let core = xipc_sys::xipc_dispatch_client_options_default();
        let own = DispatchClientOptions::default().raw().unwrap();
        assert_eq!((own.trust, own.when_full), (core.trust, core.when_full));
        let options = DispatchClientOptions {
            when_full: WhenFull::Wait,
            trust: ServerTrust::AnyUser,
            ..DispatchClientOptions::default()
        };
        let raw = options.raw().unwrap();
        assert_eq!(
            (raw.trust, raw.when_full),
            (trust::ANY_USER, when_full::WAIT)
        );
    }
}
