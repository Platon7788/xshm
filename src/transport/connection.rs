//! Эксклюзивное владение C-соединениями и заимствованная серверная сессия.
use super::error::check;
use super::options::protocol_milliseconds;
use super::{
    CancellationToken, ChannelConfig, ClientConnectOptions, ConnectBudget, DispatchClientOptions,
    DispatchConnectionInfo, Error, PrivateNamespace, Result, ServerTrust, Wait,
};
use std::cell::Cell;
use std::ffi::CString;
use std::marker::PhantomData;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle};
use std::ptr::NonNull;
use std::time::Duration;
use xipc_sys::{ready, status};

#[derive(Debug)]
struct Owned {
    ptr: NonNull<xipc_sys::Conn>,
    _not_sync: PhantomData<Cell<()>>,
}
// SAFETY: перемещаем только эксклюзивного владельца, C conn не привязан к потоку.
unsafe impl Send for Owned {}
impl Owned {
    fn activity(
        &mut self,
        pending: Option<usize>,
        wait: Wait,
        signal: Option<BorrowedHandle<'_>>,
    ) -> Result<super::Readiness> {
        let pending = match pending {
            Some(0) => return Err(Error::MessageTooSmall),
            Some(len) => u32::try_from(len).map_err(|_| Error::LengthTooLarge)?,
            None => 0,
        };
        let timeout = wait.milliseconds()?;
        let mut ready = 0;
        // SAFETY: уникальный conn, живой заимствованный HANDLE и доступное
        // выходное число. Проверки протокола/arm/recheck выполняет только C.
        let code = unsafe {
            xipc_sys::xipc_wait_activity(
                self.ptr.as_ptr(),
                pending,
                timeout,
                signal.map_or(std::ptr::null_mut(), |h| h.as_raw_handle()),
                &raw mut ready,
                std::ptr::null_mut(),
            )
        };
        self.status(code)?;
        if ready == 0
            || ready & !(ready::READABLE | ready::WRITABLE) != 0
            || (pending == 0 && ready & ready::WRITABLE != 0)
        {
            return Err(Error::InvalidCoreResult);
        }
        Ok(super::Readiness {
            readable: ready & ready::READABLE != 0,
            writable: ready & ready::WRITABLE != 0,
        })
    }
    fn new() -> Result<Self> {
        let ptr = NonNull::new(xipc_sys::xipc_conn_alloc()).ok_or(Error::Allocation)?;
        Ok(Self {
            ptr,
            _not_sync: PhantomData,
        })
    }
    fn status(&self, code: i32) -> Result<()> {
        if code == status::NOT_CONNECTED {
            // SAFETY: живое принадлежащее нам C-соединение; Owned не Sync, поэтому
            // одновременных вызовов нет.
            let reason = unsafe { xipc_sys::xipc_conn_end_reason(self.ptr.as_ptr()) };
            return Err(Error::Disconnected(reason.into()));
        }
        check(code, || {
            // SAFETY: то же соединение; после отказа C его уже закрыл, но NTSTATUS
            // оставил.
            unsafe { xipc_sys::xipc_last_ntstatus(self.ptr.as_ptr()) }
        })
    }
    fn try_send(&mut self, message: &[u8]) -> Result<()> {
        let len = u32::try_from(message.len()).map_err(|_| Error::LengthTooLarge)?;
        // SAFETY: &mut self исключает параллельные вызовы; message живёт до возврата.
        let code =
            unsafe { xipc_sys::xipc_try_send(self.ptr.as_ptr(), message.as_ptr().cast(), len) };
        self.status(code)
    }
    fn overwrite(&mut self, message: &[u8]) -> Result<u32> {
        let len = u32::try_from(message.len()).map_err(|_| Error::LengthTooLarge)?;
        let mut overwritten = 0;
        // SAFETY: эксклюзивный conn, читаемый message и записываемый счётчик.
        let code = unsafe {
            xipc_sys::xipc_send(
                self.ptr.as_ptr(),
                message.as_ptr().cast(),
                len,
                &raw mut overwritten,
            )
        };
        self.status(code)?;
        Ok(overwritten)
    }
    fn receive(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let capacity = u32::try_from(buffer.len()).map_err(|_| Error::LengthTooLarge)?;
        let mut len = 0;
        // SAFETY: уникальный conn; buffer доступен для записи capacity байт,
        // C не сохраняет его адрес; len доступен для записи до возврата.
        let code = unsafe {
            xipc_sys::xipc_recv(
                self.ptr.as_ptr(),
                buffer.as_mut_ptr().cast(),
                capacity,
                &raw mut len,
            )
        };
        if code == status::BUFFER_TOO_SMALL {
            return Err(Error::BufferTooSmall {
                required: len as usize,
            });
        }
        self.status(code)?;
        let len = len as usize;
        if len > buffer.len() {
            return Err(Error::InvalidCoreResult);
        }
        Ok(len)
    }
    fn wait(&mut self, wait: Wait, cancel: Option<&CancellationToken>) -> Result<()> {
        let ms = wait.milliseconds()?;
        // SAFETY: conn эксклюзивен; cancel заимствован и держит HANDLE живым
        // всё ожидание. Причину конца даст status.
        let code = unsafe {
            xipc_sys::xipc_wait_readable(
                self.ptr.as_ptr(),
                ms,
                CancellationToken::handle(cancel),
                std::ptr::null_mut(),
            )
        };
        self.status(code)
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: указатель получен C-аллокатором, единственный владелец;
        // &mut исключает незавершённые вызовы. free завершает нужную роль.
        unsafe { xipc_sys::xipc_conn_free(self.ptr.as_ptr()) };
    }
}

/// У Single одно место, и «мест нет» означает «занят другим клиентом».
fn occupied(result: Result<()>) -> Result<()> {
    match result {
        Err(Error::NoFreeSlot) => Err(Error::Busy),
        other => other,
    }
}

/// Один запуск сервера: у следующего с тем же именем значение другое. Пригодно
/// для сравнения и журнала; конца этого запуска ждёт
/// [`ServerWatch::wait_gone`](crate::ServerWatch::wait_gone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServerInstance(pub(super) u64);

/// Клиентская сторона: перемещаема между потоками, но не разделяется без lock.
///
/// # Подключение
///
/// Все виды ждут только сервера и места, и только если для этого есть срок
/// ([`ConnectBudget`](crate::ConnectBudget)). Остальные ошибки возвращаются сразу
/// и при бесконечном сроке: нет доступа, чужой сервер ([`Error::Untrusted`]),
/// xipc 2.x под этим именем ([`Error::VersionMismatch`]), сервер другого вида,
/// нехватка памяти. Повторяет после них приложение, с паузой.
///
/// Если сервер принял клиента в тот миг, когда вышел срок, подключение
/// состоялось. При отмене такое соединение закрывается, ответ — `Cancelled`.
/// В приватном пространстве срок и отмена могут запоздать на 1,6 с.
///
/// # Последние сообщения
///
/// Отказ отправки не означает, что читать больше нечего:
///
/// ```
/// use xshm::{ChannelConfig, Client, Error, Server, ServerTrust, Wait};
/// let limit = std::time::Duration::from_secs(5);
/// let wait = Wait::For(limit);
/// let name = format!("xshm_doc_last_frame_{}", std::process::id());
/// let mut server = Server::bind(&name, ChannelConfig::default())?;
/// let connecting = std::thread::spawn(move || {
///     Client::connect(&name, ServerTrust::SameUser, limit, None)
/// });
/// let mut session = server.accept(wait, None)?;
/// let mut client = connecting.join().unwrap()?;
/// session.try_send(b"BYE")?;
/// drop(session);
/// assert!(matches!(client.try_send(b"data"), Err(Error::SendClosed)));
/// let mut buffer = [0; 3];
/// assert_eq!(client.receive_into(&mut buffer)?, 3); // последнее сообщение цело
/// assert!(matches!(client.receive_into(&mut buffer), Err(Error::Disconnected(_))));
/// # Ok::<(), Error>(())
/// ```
///
/// ```compile_fail
/// fn requires_sync<T: Sync>() {}
/// requires_sync::<xshm::Client>();
/// ```
#[derive(Debug)]
pub struct Client(Owned);
impl Client {
    pub(super) fn wait_activity_with_wake(
        &mut self,
        pending: Option<usize>,
        wait: Wait,
        wake: &super::Beacon,
    ) -> Result<super::Readiness> {
        self.0.activity(pending, wait, Some(wake.as_handle()))
    }
    /// Подключиться к [`Server`], дождавшись его самого и свободного места.
    ///
    /// Одна попытка ([`ConnectBudget::Attempt`](crate::ConnectBudget::Attempt)) у
    /// занятого сервера даёт [`Error::Busy`], без сервера — [`Error::NotFound`].
    pub fn connect_when_available(
        name: &str,
        options: ClientConnectOptions,
        budget: ConnectBudget,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self> {
        let name = CString::new(name)?;
        let raw = options.raw()?;
        let timeout = budget.milliseconds()?;
        let conn = Owned::new()?;
        // SAFETY: нулевой уникальный conn; строка, параметры с пространством и
        // токен живы весь вызов, C их не сохраняет.
        let code = unsafe {
            xipc_sys::xipc_client_connect_wait(
                conn.ptr.as_ptr(),
                name.as_ptr(),
                &raw const raw,
                timeout,
                CancellationToken::handle(cancel),
            )
        };
        occupied(conn.status(code))?;
        Ok(Self(conn))
    }

    /// Зарегистрироваться в [`DispatchServer`](crate::DispatchServer) и
    /// подключиться к нему. Имя клиента C сокращает до 64 байт на границе символа
    /// UTF-8.
    ///
    /// [`Error::Rejected`] — приложение сервера отказало или не смогло решить.
    /// Когда мест нет, поведение задаёт
    /// [`when_full`](crate::DispatchClientOptions::when_full).
    pub fn connect_dispatch(
        lobby: &str,
        revision: u16,
        client_name: &str,
        options: DispatchClientOptions,
        budget: ConnectBudget,
        cancel: Option<&CancellationToken>,
    ) -> Result<(Self, DispatchConnectionInfo)> {
        let lobby = CString::new(lobby)?;
        let client_name = CString::new(client_name)?;
        let raw = options.raw()?;
        let timeout = budget.milliseconds()?;
        let conn = Owned::new()?;
        let mut id = 0;
        // SAFETY: нулевой уникальный conn; строки, параметры с пространством и
        // токен живы весь вызов, id доступен для записи. C адресов не сохраняет.
        let code = unsafe {
            xipc_sys::xipc_dispatch_connect(
                conn.ptr.as_ptr(),
                lobby.as_ptr(),
                revision,
                client_name.as_ptr(),
                &raw const raw,
                timeout,
                CancellationToken::handle(cancel),
                &raw mut id,
            )
        };
        conn.status(code)?;
        // SAFETY: подключённый conn, которым владеет только этот вызов.
        let instance = unsafe { xipc_sys::xipc_conn_server_instance(conn.ptr.as_ptr()) };
        Ok((Self(conn), connection_info(id, instance)))
    }

    /// Подключиться к [`MultiServer`](crate::MultiServer). Место выбирает сервер.
    ///
    /// Номер места служит только показу: его прочли из общей памяти без проверки.
    /// Не берите его индексом и не считайте идентификатором сессии.
    pub fn connect_multi(
        base: &str,
        options: ClientConnectOptions,
        budget: ConnectBudget,
        cancel: Option<&CancellationToken>,
    ) -> Result<(Self, u32)> {
        let base = CString::new(base)?;
        let raw = options.raw()?;
        let timeout = budget.milliseconds()?;
        let conn = Owned::new()?;
        let mut slot = xipc_sys::MULTI_NO_SLOT;
        // SAFETY: нулевой уникальный conn; строка, параметры с пространством и
        // токен живы весь вызов, slot доступен для записи. C адресов не сохраняет.
        let code = unsafe {
            xipc_sys::xipc_multi_client_connect(
                conn.ptr.as_ptr(),
                base.as_ptr(),
                &raw const raw,
                timeout,
                CancellationToken::handle(cancel),
                &raw mut slot,
            )
        };
        conn.status(code)?;
        Ok((Self(conn), slot))
    }

    /// Одна попытка подключения к [`Server`]. Имя проверяет C-ядро; NUL
    /// отвергается Rust.
    ///
    /// Нет сервера, он умер или остановился до ответа — [`Error::NotFound`], место
    /// занято — [`Error::Busy`]; оба сразу. `handshake_timeout`, от 1 мс до 10
    /// минут, — сколько ждать ответа живого сервера: он отвечает в `accept`.
    /// Другие значения — [`Error::InvalidArgument`]. Кто готов ждать дольше,
    /// берёт [`Self::connect_when_available`].
    pub fn connect(
        name: &str,
        trust: ServerTrust,
        handshake_timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self> {
        Self::connect_once(name, None, trust, handshake_timeout, cancel)
    }
    /// То же в приватном пространстве. Описание после вызова не нужно.
    pub fn connect_in(
        name: &str,
        namespace: &PrivateNamespace,
        trust: ServerTrust,
        handshake_timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self> {
        Self::connect_once(name, Some(namespace), trust, handshake_timeout, cancel)
    }
    fn connect_once(
        name: &str,
        namespace: Option<&PrivateNamespace>,
        trust: ServerTrust,
        handshake_timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Self> {
        let name = CString::new(name)?;
        let timeout = protocol_milliseconds(handshake_timeout)?;
        let trust = trust.raw();
        #[cfg(test)]
        tests::PASSED.set(Some(trust));
        let conn = Owned::new()?;
        // SAFETY: нулевой уникальный conn; строка, пространство и токен
        // заимствованы на весь вызов, C их не сохраняет.
        let code = unsafe {
            xipc_sys::xipc_client_connect(
                conn.ptr.as_ptr(),
                name.as_ptr(),
                PrivateNamespace::raw_or_null(namespace),
                trust,
                timeout,
                CancellationToken::handle(cancel),
            )
        };
        occupied(conn.status(code))?;
        Ok(Self(conn))
    }

    /// Запуск сервера, который принял это подключение, для
    /// [`ServerWatch::wait_gone`](crate::ServerWatch::wait_gone).
    ///
    /// Известен всё время, пока жив `Client`, и после конца сессии тоже: сервер
    /// отказал или упал — ждать надо конца именно этого запуска, хотя под тем же
    /// именем мог появиться следующий. [`ServerWatch::current`] назвал бы уже его.
    /// None означал бы, что сессии ещё не было; у подключённого клиента его нет.
    ///
    /// Если соединение уходит в [`ClientWorker`](crate::ClientWorker), возьмите номер
    /// до этого.
    ///
    /// [`ServerWatch::current`]: crate::ServerWatch::current
    pub fn server_instance(&self) -> Option<ServerInstance> {
        // SAFETY: C только читает живой объект; тип не Sync, а изменяющие вызовы
        // требуют &mut self, поэтому одновременных нет.
        let instance = unsafe { xipc_sys::xipc_conn_server_instance(self.0.ptr.as_ptr()) };
        (instance != 0).then_some(ServerInstance(instance))
    }
}

/// `client_id` прочитан из памяти, куда может писать любой допущенный клиент,
/// поэтому ноль — не нарушение ABI, а чужая запись, и сессии она не касается.
const fn connection_info(client_id: u32, instance: u64) -> DispatchConnectionInfo {
    DispatchConnectionInfo {
        client_id,
        server: ServerInstance(instance),
    }
}

/// Слушатель одного канала. `accept` выдаёт эксклюзивную заимствованную сессию.
///
/// ```compile_fail
/// use xshm::{ChannelConfig, Server, Wait};
/// let mut server = Server::bind("borrow_example", ChannelConfig::default()).unwrap();
/// let mut session = server.accept(Wait::Infinite, None).unwrap();
/// drop(server); // слушатель ещё заимствован сессией
/// session.try_send(b"still borrowing").unwrap();
/// ```
#[derive(Debug)]
pub struct Server(Owned);
impl Server {
    /// Занять имя канала. Политика по умолчанию ограничена пользователем.
    ///
    /// Живой сервер под этим именем — [`Error::NameCollision`] сразу. Сразу после
    /// гибели прежнего вызов ждёт, пока исчезнут его объекты: обычно 10 мс, в
    /// худшем случае 6,3 с, а в приватном пространстве и дольше. Отменить это
    /// нельзя: не вызывайте `bind` из потока, которому нельзя стоять.
    ///
    /// `NameCollision` бывает и без второго сервера: копию описателя прежнего ещё
    /// держит другой процесс, например монитор, или прежний умирает, а открыть его
    /// нельзя. Помогает повтор чуть позже.
    ///
    /// Под именем `Global\` процесс без `SeCreateGlobalPrivilege` сервером не
    /// станет: [`Error::AccessDenied`] сразу. Есть ли там сервер, этот код не
    /// говорит. Программа, которая хочет быть сервером, а если не вышло —
    /// клиентом, подключается и после него, со сроком; к серверу другого
    /// пользователя — с [`ServerTrust::AnyUser`](crate::ServerTrust::AnyUser).
    pub fn bind(name: &str, config: ChannelConfig) -> Result<Self> {
        let name = CString::new(name)?;
        let raw_config = config.raw()?;
        let conn = Owned::new()?;
        // SAFETY: нулевой уникальный conn; строка и параметры с пространством и
        // дескриптором живы весь вызов, C их не сохраняет.
        let code = unsafe {
            xipc_sys::xipc_server_start(conn.ptr.as_ptr(), name.as_ptr(), &raw const raw_config)
        };
        conn.status(code)?;
        Ok(Self(conn))
    }
    /// Принять клиента. Пока Session жива, повторный accept и Drop сервера недоступны.
    /// Уже пришедший клиент выигрывает и у отмены, и у срока.
    ///
    /// Пока не хватает памяти на место для следующего клиента, вместо `Timeout`
    /// приходит [`Error::Allocation`] (исчерпана куча процесса) или
    /// [`Error::KernelCall`] (отказала система); при [`Wait::Infinite`] — примерно
    /// через 1,5 с. Следующий вызов продолжает попытки, не чаще раза в секунду.
    ///
    /// Сессию, оставленную через [`std::mem::forget`], новый accept завершает
    /// так же, как её Drop: клиент получает отключение.
    pub fn accept(
        &mut self,
        wait: Wait,
        cancel: Option<&CancellationToken>,
    ) -> Result<Session<'_>> {
        let ms = wait.milliseconds()?;
        let server = self.0.ptr.as_ptr();
        let accept = || {
            // SAFETY: эксклюзивный живой сервер; заимствованный cancel держит HANDLE.
            unsafe { xipc_sys::xipc_server_accept(server, ms, CancellationToken::handle(cancel)) }
        };
        let mut code = accept();
        if code == status::ALREADY_CONNECTED {
            // Session заимствует сервер, поэтому живой она быть не может: её
            // Drop пропущен. Этот отказ C даёт до ожидания, и срок не тратится.
            drop(Session(&mut self.0));
            code = accept();
        }
        self.0.status(code)?;
        Ok(Session(&mut self.0))
    }
}

/// Принятая сессия. Drop отключает клиента, сохраняя слушатель для нового accept.
///
/// Забытая сессия закрывается сразу, поэтому это предупреждение компилятора:
///
/// ```compile_fail
/// #![deny(unused_must_use)]
/// fn serve(server: &mut xshm::Server) -> xshm::Result<()> {
///     server.accept(xshm::Wait::Infinite, None)?;
///     Ok(())
/// }
/// ```
/// ```
/// #![deny(unused_must_use)]
/// fn serve(server: &mut xshm::Server) -> xshm::Result<()> {
///     drop(server.accept(xshm::Wait::Infinite, None)?);
///     Ok(())
/// }
/// ```
#[derive(Debug)]
#[must_use = "Drop сессии сразу отключает клиента"]
pub struct Session<'server>(&'server mut Owned);
impl Drop for Session<'_> {
    fn drop(&mut self) {
        // SAFETY: заимствование удерживает сервер и эксклюзивно владеет сессией.
        // Сессию, которую уже отпустили, C узнаёт сам и ничего не делает.
        unsafe { xipc_sys::xipc_server_disconnect(self.0.ptr.as_ptr()) };
    }
}

macro_rules! channel_methods {
    () => {
        /// Одним ожиданием дождаться входящих данных либо места для pending
        /// (о пире, чей процесс нельзя открыть, см. `wait_readable`).
        /// None отключает ожидание записи; Some(0) отвергается. Оба флага
        /// могут быть готовы вместе; проверка и уведомления реализованы в C.
        /// Порча кольца завершает сессию и возвращает Corrupted.
        pub fn wait_activity(
            &mut self,
            pending: Option<usize>,
            wait: Wait,
            cancel: Option<&CancellationToken>,
        ) -> Result<super::Readiness> {
            self.0
                .activity(pending, wait, cancel.map(AsHandle::as_handle))
        }
        /// Жива ли сессия, насколько это известно. Уход пира виден сразу, и
        /// тогда false не означает, что всё прочитано. Смерть его процесса — только
        /// после ожидания или [`Self::check_peer`].
        pub fn is_connected(&self) -> bool {
            // SAFETY: C только читает живой объект; тип не Sync, а изменяющие
            // вызовы требуют &mut self, поэтому одновременных нет.
            unsafe { xipc_sys::xipc_is_connected(self.0.ptr.as_ptr()) }
        }
        /// Спросить, на месте ли пир, не дожидаясь ничего и не читая. Нужен тому,
        /// кто только отправляет: отправка смерти процесса не замечает.
        ///
        /// [`Error::SendClosed`] — пир ушёл или умер, но есть что прочесть;
        /// [`Error::Disconnected`] — читать больше нечего. Процесс, который нельзя
        /// открыть, проверяется раз в 3 с и до того считается живым.
        pub fn check_peer(&mut self) -> Result<()> {
            // SAFETY: эксклюзивный живой conn.
            let code = unsafe { xipc_sys::xipc_conn_check_peer(self.0.ptr.as_ptr()) };
            self.0.status(code)
        }
        /// Собственная копия раскладки; None, когда C уже освободил канал. У
        /// клиента она в пределах протокола, но прочитана из общей памяти, где её
        /// мог изменить другой допущенный клиент.
        pub fn layout(&self) -> Option<super::Layout> {
            // SAFETY: C возвращает свой layout либо NULL; тип не Sync, и &self не
            // даёт изменить conn до конца копирования простой repr(C)-структуры.
            let ptr = unsafe { xipc_sys::xipc_conn_layout(self.0.ptr.as_ptr()) };
            // SAFETY: непустой указатель C валиден, пока conn заимствован.
            unsafe { ptr.as_ref() }.copied()
        }
        /// PID пира; None — процесс нельзя открыть. Не подтверждает, кто это: на
        /// стороне сервера его назвал сам клиент.
        pub fn peer_pid(&self) -> Option<u32> {
            // SAFETY: C только читает живой объект, число возвращается по значению.
            let pid = unsafe { xipc_sys::xipc_peer_pid(self.0.ptr.as_ptr()) };
            (pid != 0).then_some(pid)
        }
        /// Дождаться места для конкретного сообщения без таймерного опроса;
        /// только если процесс пира нельзя открыть, раз в 3 с проверяется,
        /// жив ли он (см. `wait_readable`).
        /// Уход и смерть пира дают те же ответы, что у [`Self::check_peer`].
        /// Порча кольца завершает сессию и возвращает Corrupted.
        pub fn wait_for_space(
            &mut self,
            payload_len: usize,
            wait: Wait,
            cancel: Option<&CancellationToken>,
        ) -> Result<()> {
            let len = u32::try_from(payload_len).map_err(|_| Error::LengthTooLarge)?;
            let timeout = wait.milliseconds()?;
            // SAFETY: уникальный conn; заимствованный token удерживает HANDLE
            // всё ожидание. Arm/recheck/Dekker выполняет единое C-ядро.
            let code = unsafe {
                xipc_sys::xipc_wait_for_space(
                    self.0.ptr.as_ptr(),
                    len,
                    timeout,
                    CancellationToken::handle(cancel),
                )
            };
            self.0.status(code)
        }
        /// Отправить без потери старых сообщений; Full означает отсутствие места.
        /// После ухода пира: SendClosed, пока его последние сообщения не прочитаны
        /// (дочитайте их через receive_into), затем Disconnected. Смерть процесса
        /// отправка не замечает, см. [`Self::check_peer`].
        pub fn try_send(&mut self, message: &[u8]) -> Result<()> {
            self.0.try_send(message)
        }
        /// Явно разрешить вытеснение старых сообщений; вернуть их количество.
        /// После ухода пира — то же, что у try_send.
        pub fn send_overwriting(&mut self, message: &[u8]) -> Result<u32> {
            self.0.overwrite(message)
        }
        /// Прочитать кадр в буфер. BufferTooSmall сохраняет кадр для повтора.
        /// Empty не доказывает, что пир на месте: его уход или смерть замечают
        /// ожидания (wait_readable, wait_activity) и check_peer. Кто только
        /// опрашивает receive_into и try_send, о смерти пира не узнает никогда.
        /// Не доказывает Empty и пустоты кольца: если пир всё время двигает
        /// позиции (в том числе честно вытесняет на полной скорости), чтение
        /// сдаётся, а следующее ожидание возвращается сразу.
        pub fn receive_into(&mut self, buffer: &mut [u8]) -> Result<usize> {
            self.0.receive(buffer)
        }
        /// Дождаться данных; после ухода пира сначала доступны его последние кадры.
        /// При непрочитанных данных возвращает Ok раньше, чем смотрит на срок и
        /// cancel, и следующий receive_into всё же может вернуть Empty: срок и
        /// отмену проверяйте и в своём цикле.
        /// Если процесс пира нельзя открыть, о его смерти сигналить нечему: C-ядро
        /// просыпается раз в 3 с и проверяет PID. В остальных сессиях ожидание
        /// прерывают только события. KernelCall сессию не завершает: ожидание
        /// можно повторить, но не бесконечно.
        pub fn wait_readable(
            &mut self,
            wait: Wait,
            cancel: Option<&CancellationToken>,
        ) -> Result<()> {
            self.0.wait(wait, cancel)
        }
    };
}
impl Client {
    channel_methods!();
}
impl Session<'_> {
    channel_methods!();
}

#[cfg(test)]
mod tests {
    use super::*;
    const LIMIT: Duration = Duration::from_secs(5);
    thread_local! {
        /// Доверие, с которым последнее подключение обратилось к C.
        pub(super) static PASSED: Cell<Option<xipc_sys::Trust>> =
            const { Cell::new(None) };
    }

    /// Отличить одно доверие от другого по ответу сервера может только второй
    /// пользователь, поэтому сверяется само переданное значение.
    #[test]
    fn the_trust_of_the_caller_reaches_the_core() {
        let name = format!("xshm_unit_trust_{}", std::process::id());
        let namespace = PrivateNamespace::open(&name).unwrap();
        for trust in [ServerTrust::SameUser, ServerTrust::AnyUser] {
            let result = Client::connect(&name, trust, LIMIT, None);
            assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
            assert_eq!(PASSED.take(), Some(trust.raw()));
            let result = Client::connect_in(&name, &namespace, trust, LIMIT, None);
            assert!(result.is_err());
            assert_eq!(PASSED.take(), Some(trust.raw()));
        }
    }

    fn pair(name: &str) -> (Server, Client) {
        let name = format!("xshm_unit_{name}_{}", std::process::id());
        let mut server = Server::bind(&name, ChannelConfig::default()).unwrap();
        let connecting =
            std::thread::spawn(move || Client::connect(&name, ServerTrust::default(), LIMIT, None));
        // Сессия забыта, а не закрыта: иначе её Drop отключил бы клиента.
        std::mem::forget(server.accept(Wait::For(LIMIT), None).unwrap());
        (server, connecting.join().unwrap().unwrap())
    }

    /// NTSTATUS отказа ожидания доходит от C, а сам отказ сессию не кончает.
    #[test]
    fn a_failed_wait_names_the_reason_and_leaves_the_session() {
        const ACCESS_DENIED: i32 = 0xC000_0022_u32.cast_signed();
        let (server, mut client) = pair("failed_wait");
        let file = std::fs::File::open("Cargo.toml").unwrap();
        let unwaitable = no_synchronize(file.as_handle());
        let result = client.0.activity(
            None,
            Wait::For(Duration::from_millis(50)),
            Some(unwaitable.as_handle()),
        );
        assert!(
            matches!(result, Err(Error::KernelCall { status }) if status == ACCESS_DENIED),
            "{result:?}"
        );
        assert!(client.is_connected());
        client.try_send(b"alive").unwrap();
        drop(server);
    }

    /// Копия HANDLE без права SYNCHRONIZE.
    fn no_synchronize(handle: BorrowedHandle<'_>) -> std::os::windows::io::OwnedHandle {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        const READ_CONTROL: u32 = 0x0002_0000;
        #[link(name = "kernel32")]
        // SAFETY: стандартные Windows ABI-сигнатуры, только для этого теста.
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn DuplicateHandle(
                source_process: *mut std::ffi::c_void,
                source: *mut std::ffi::c_void,
                target_process: *mut std::ffi::c_void,
                target: *mut *mut std::ffi::c_void,
                access: u32,
                inherit: i32,
                options: u32,
            ) -> i32;
        }
        // SAFETY: предусловий нет, это псевдо-HANDLE.
        let process = unsafe { GetCurrentProcess() };
        let mut target = std::ptr::null_mut();
        // SAFETY: источник заимствован на весь вызов, target доступен для записи.
        let done = unsafe {
            DuplicateHandle(
                process,
                handle.as_raw_handle(),
                process,
                &raw mut target,
                READ_CONTROL,
                0,
                0,
            )
        };
        assert_ne!(done, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: успешный DuplicateHandle отдал новый HANDLE, владелец один.
        unsafe { OwnedHandle::from_raw_handle(target) }
    }

    #[test]
    fn a_full_single_is_busy_and_nothing_else_changes() {
        assert!(matches!(occupied(Err(Error::NoFreeSlot)), Err(Error::Busy)));
        assert!(matches!(
            occupied(Err(Error::NotFound)),
            Err(Error::NotFound)
        ));
        assert!(occupied(Ok(())).is_ok());
    }

    #[test]
    fn a_forged_client_id_is_no_failure_of_the_core() {
        let info = connection_info(0, 7);
        assert_eq!((info.client_id, info.server), (0, ServerInstance(7)));
    }
}
