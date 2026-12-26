//! Наблюдение за сервером без подключения к нему.
use super::error::check;
use super::options::fallback_milliseconds;
use super::{
    CancellationToken, Error, PrivateNamespace, Result, ServerInstance, ServerTrust, Wait,
};
use std::ffi::CString;
use std::ptr::NonNull;
use std::time::Duration;
use xipc_sys::{server_kind, status};

/// Вид сервера. Все три занимают одно и то же имя.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ServerKind {
    /// [`Server`](crate::Server).
    Single,
    /// [`MultiServer`](crate::MultiServer).
    Multi,
    /// [`DispatchServer`](crate::DispatchServer) и
    /// [`DispatchWorker`](crate::DispatchWorker).
    Dispatch,
}

/// Работающий сервер. Сведения написал он сам; кто он, проверено по
/// [`WatchOptions::trust`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServerInfo {
    /// PID процесса сервера.
    pub pid: u32,
    /// Вид сервера.
    pub kind: ServerKind,
    /// Этот запуск, для [`ServerWatch::wait_gone`].
    pub instance: ServerInstance,
}
const fn translate(raw: &xipc_sys::ServerInfo) -> Result<ServerInfo> {
    let kind = match raw.kind {
        server_kind::SINGLE => ServerKind::Single,
        server_kind::MULTI => ServerKind::Multi,
        server_kind::DISPATCH => ServerKind::Dispatch,
        _ => return Err(Error::InvalidCoreResult),
    };
    if raw.instance == 0 {
        return Err(Error::InvalidCoreResult);
    }
    Ok(ServerInfo {
        pid: raw.pid,
        kind,
        instance: ServerInstance(raw.instance),
    })
}

/// Параметры [`ServerWatch::open`].
#[derive(Debug, Clone)]
pub struct WatchOptions {
    /// Какому серверу верить.
    pub trust: ServerTrust,
    /// Приватное пространство; None — открытое имя.
    pub namespace: Option<PrivateNamespace>,
    /// Как часто смотреть, не появился ли сервер, если сигнал о нём потерян.
    /// None и всё больше 10 с значат 10 с; ноль — [`Error::InvalidArgument`].
    pub discovery_fallback: Option<Duration>,
}
impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            trust: ServerTrust::default(),
            namespace: None,
            discovery_fallback: Some(Duration::from_secs(10)),
        }
    }
}

/// Наблюдатель: есть ли сервер, дождаться его, дождаться его конца. Места у
/// сервера не занимает и никого не будит.
///
/// Сервер есть, когда его уже находят клиенты, он не начал останавливаться и его
/// процесс жив. Зависший сервер тоже есть: от занятого его не отличить.
///
/// «Сервера нет» — ответ, а «узнать нельзя» — ошибка, и одно за другое не
/// выдаётся: [`Error::Untrusted`], [`Error::AccessDenied`],
/// [`Error::VersionMismatch`] (под именем xipc 2.x), [`Error::ObjectTypeMismatch`],
/// [`Error::Corrupted`], [`Error::SecurityMismatch`], [`Error::KernelCall`].
///
/// Одним наблюдателем пользуется один поток за раз: его можно передать другому, но
/// не разделить. Второму потоку — свой, он дёшев. Описателя для
/// [`wait_any`](crate::wait_any) нет, ожидания прерывает токен отмены.
///
/// Найденное приватное пространство наблюдатель держит до Drop, и сервер, который
/// описал его другим конструктором, до тех пор получает
/// [`Error::SecurityMismatch`].
///
/// ```
/// use xshm::{ChannelConfig, Client, Server, ServerTrust, ServerWatch, Wait, WatchOptions};
/// let limit = std::time::Duration::from_secs(5);
/// let wait = Wait::For(limit);
/// let name = format!("xshm_doc_watch_{}", std::process::id());
/// let mut watch = ServerWatch::open(&name, WatchOptions::default())?;
/// assert_eq!(watch.current()?, None);
///
/// let mut server = Server::bind(&name, ChannelConfig::default())?;
/// let found = watch.wait_present(wait, None)?; // без сервера вызов спал бы
/// assert_eq!(found.pid, std::process::id());
///
/// let connecting = std::thread::spawn(move || {
///     Client::connect(&name, ServerTrust::SameUser, limit, None)
/// });
/// let session = server.accept(wait, None)?;
/// let client = connecting.join().unwrap()?;
/// drop(session);
/// drop(server);
/// // Ждут конца того запуска, который принял, а не того, который видели раньше.
/// let accepted = client.server_instance().unwrap();
/// watch.wait_gone(accepted, wait, None)?;
/// # Ok::<(), xshm::Error>(())
/// ```
///
/// ```compile_fail
/// fn requires_sync<T: Sync>() {}
/// requires_sync::<xshm::ServerWatch>();
/// ```
/// ```compile_fail
/// fn requires_clone<T: Clone>() {}
/// requires_clone::<xshm::ServerWatch>();
/// ```
#[derive(Debug)]
pub struct ServerWatch(NonNull<xipc_sys::ServerWatch>);
// SAFETY: наблюдатель C к потоку не привязан, перемещаем единственного владельца.
// NonNull не даёт Sync, а все вызовы берут &mut self, поэтому они не пересекаются.
unsafe impl Send for ServerWatch {}
impl ServerWatch {
    /// Назвать, за кем следить. Сервер здесь ещё не ищется, и его может не быть.
    /// Описание пространства после вызова не нужно.
    pub fn open(name: &str, options: WatchOptions) -> Result<Self> {
        let name = CString::new(name)?;
        let fallback = fallback_milliseconds(options.discovery_fallback)?;
        let trust = options.trust.raw();
        #[cfg(test)]
        tests::PASSED.set(Some((trust, fallback)));
        let watch = xipc_sys::xipc_server_watch_alloc();
        let watch = Self(NonNull::new(watch).ok_or(Error::Allocation)?);
        // SAFETY: уникальный закрытый наблюдатель; строка и описание пространства
        // живы до возврата, C их копирует.
        let code = unsafe {
            xipc_sys::xipc_server_watch_open(
                watch.0.as_ptr(),
                name.as_ptr(),
                PrivateNamespace::raw_or_null(options.namespace.as_ref()),
                trust,
                fallback,
            )
        };
        watch.check(code)?;
        Ok(watch)
    }
    /// Посмотреть один раз, без ожидания. None — сервера нет: не запущен,
    /// запускается, останавливается или умер.
    pub fn current(&mut self) -> Result<Option<ServerInfo>> {
        let mut info = xipc_sys::ServerInfo::default();
        // SAFETY: эксклюзивный открытый наблюдатель, info доступен для записи.
        let code = unsafe { xipc_sys::xipc_server_watch_current(self.0.as_ptr(), &raw mut info) };
        if code == status::NOT_FOUND {
            return Ok(None);
        }
        self.check(code)?;
        translate(&info).map(Some)
    }
    /// Дождаться сервера; если он уже есть, ответ сразу.
    ///
    /// Ошибка поиска кончает и бесконечное ожидание, повторяет после неё само
    /// приложение, с паузой. [`Error::SecurityMismatch`] приходит примерно через
    /// секунду. При ненулевом сроке создаёт приватное пространство, которого ещё
    /// нет.
    pub fn wait_present(
        &mut self,
        wait: Wait,
        cancel: Option<&CancellationToken>,
    ) -> Result<ServerInfo> {
        let timeout = wait.milliseconds()?;
        let mut info = xipc_sys::ServerInfo::default();
        // SAFETY: эксклюзивный открытый наблюдатель, info доступен для записи;
        // заимствованный токен держит HANDLE всё ожидание.
        let code = unsafe {
            xipc_sys::xipc_server_watch_wait_present(
                self.0.as_ptr(),
                timeout,
                CancellationToken::handle(cancel),
                &raw mut info,
            )
        };
        self.check(code)?;
        translate(&info)
    }
    /// Дождаться конца этого запуска: сервер остановился и закрыл все сессии, убит
    /// или его сменил другой. Если так уже есть, ответ сразу, и он важнее срока и
    /// отмены.
    ///
    /// Номер берите у подключения ([`Client::server_instance`],
    /// [`DispatchConnectionInfo::server`]): увиденный раньше мог принадлежать
    /// предыдущему запуску. Он годится только наблюдателю того же имени и того же
    /// пространства: для другого этого запуска нет, и ответ был бы сразу. Пока
    /// сервер останавливается, [`Self::current`] уже отвечает None, а этот вызов ещё
    /// ждёт. Конец процесса, который нельзя открыть, замечается с опозданием до 3 с.
    ///
    /// Ошибка значит, что узнать нельзя, а не что сервер ушёл.
    ///
    /// [`Client::server_instance`]: crate::Client::server_instance
    /// [`DispatchConnectionInfo::server`]: crate::DispatchConnectionInfo::server
    pub fn wait_gone(
        &mut self,
        instance: ServerInstance,
        wait: Wait,
        cancel: Option<&CancellationToken>,
    ) -> Result<()> {
        let timeout = wait.milliseconds()?;
        // SAFETY: эксклюзивный открытый наблюдатель; заимствованный токен держит
        // HANDLE всё ожидание.
        let code = unsafe {
            xipc_sys::xipc_server_watch_wait_gone(
                self.0.as_ptr(),
                instance.0,
                timeout,
                CancellationToken::handle(cancel),
            )
        };
        self.check(code)
    }
    fn check(&self, code: i32) -> Result<()> {
        check(code, || {
            // SAFETY: живой наблюдатель; он не Sync, поэтому других вызовов нет.
            unsafe { xipc_sys::xipc_server_watch_last_ntstatus(self.0.as_ptr()) }
        })
    }
}
impl Drop for ServerWatch {
    fn drop(&mut self) {
        // SAFETY: единственный владелец, &mut исключает незавершённые вызовы. free
        // сам закрывает наблюдателя.
        unsafe { xipc_sys::xipc_server_watch_free(self.0.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    thread_local! {
        /// Доверие и срок проверки, с которыми последний open обратился к C.
        pub(super) static PASSED: std::cell::Cell<Option<(xipc_sys::Trust, u32)>> =
            const { std::cell::Cell::new(None) };
    }

    /// По ответам доверия различил бы только второй пользователь, а срока — только
    /// потерянный сигнал, поэтому сверяются сами переданные значения.
    #[test]
    fn the_options_of_the_caller_reach_the_core() {
        for (trust, fallback, expected) in [
            (ServerTrust::SameUser, None, xipc_sys::INFINITE),
            (ServerTrust::AnyUser, Some(Duration::from_millis(70)), 70),
        ] {
            let options = WatchOptions {
                trust,
                discovery_fallback: fallback,
                ..WatchOptions::default()
            };
            drop(ServerWatch::open("xshm_unit_watch", options).unwrap());
            assert_eq!(PASSED.take(), Some((trust.raw(), expected)));
        }
    }

    #[test]
    fn what_the_core_tells_of_a_server_is_translated_or_refused() {
        let raw = |kind, instance| xipc_sys::ServerInfo {
            pid: 7,
            kind,
            instance,
        };
        for (code, kind) in [
            (server_kind::SINGLE, ServerKind::Single),
            (server_kind::MULTI, ServerKind::Multi),
            (server_kind::DISPATCH, ServerKind::Dispatch),
        ] {
            let instance = ServerInstance(9);
            let expected = ServerInfo {
                pid: 7,
                kind,
                instance,
            };
            assert_eq!(translate(&raw(code, 9)).unwrap(), expected);
        }
        for wrong in [raw(0, 9), raw(4, 9), raw(server_kind::SINGLE, 0)] {
            let result = translate(&wrong);
            assert!(
                matches!(result, Err(Error::InvalidCoreResult)),
                "{result:?}"
            );
        }
    }
}
