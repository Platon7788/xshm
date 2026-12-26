//! Совместное владение непрозрачными объектами C без копирования их раскладки.
use super::error::check;
use super::{CancellationToken, Error, Result, Security, Wait};
use std::ffi::{CString, c_void};
use std::ptr::NonNull;
use std::sync::Arc;
use xipc_sys::status;

#[derive(Debug)]
struct NamespaceInner(NonNull<xipc_sys::Namespace>);
// SAFETY: это описание в куче C, не привязанное к потоку. Освобождает его
// последний Arc, а каждый вызов C с ним держит заимствование до возврата.
unsafe impl Send for NamespaceInner {}
// SAFETY: после open описание неизменно, разделяемая ссылка даёт C только читать.
unsafe impl Sync for NamespaceInner {}
impl Drop for NamespaceInner {
    fn drop(&mut self) {
        // SAFETY: последний владелец C-аллокации. Объекты, созданные с ней, открыли
        // пространство сами и к описанию не обращаются.
        unsafe { xipc_sys::xipc_namespace_free(self.0.as_ptr()) };
    }
}

/// Описание приватного пространства имён: граница и допуск процессов Low.
///
/// Объекты внутри не видит другой пользователь, и занять их имена заранее он не
/// может. Обе стороны называют одну границу одним и тем же конструктором.
///
/// Само описание в ядре ничего не создаёт и не держит, и его можно освободить
/// сразу после вызова, который его получил. Пространство открывают для себя
/// сервер, клиент, маяк; оно исчезает с последним из них. Отсюда и ошибки: о
/// недоступном или чужом пространстве говорят их вызовы, а не `open`.
///
/// [`Error::SecurityMismatch`] от них значит, что пространство держит тот, кто
/// описал его другим конструктором.
#[derive(Debug, Clone)]
pub struct PrivateNamespace(Arc<NamespaceInner>);
impl PrivateNamespace {
    /// Пространство для процессов этого пользователя с меткой от Medium.
    ///
    /// Процесс Low с таким описанием внутрь не войдёт: сервер, клиент и маяк
    /// получат [`Error::AccessDenied`], какой бы ни была политика канала.
    ///
    /// Пустая граница и граница с `\` — [`Error::InvalidConfig`].
    pub fn open(boundary: &str) -> Result<Self> {
        Self::describe(boundary, false)
    }
    /// То же, но внутрь пускают и процессы Low этого пользователя. Подключиться
    /// такой процесс сможет, только если разрешает и [`Security`] сервера.
    pub fn open_allow_low(boundary: &str) -> Result<Self> {
        Self::describe(boundary, true)
    }
    fn describe(boundary: &str, allow_low: bool) -> Result<Self> {
        let boundary = CString::new(boundary)?;
        let ptr = NonNull::new(xipc_sys::xipc_namespace_alloc()).ok_or(Error::Allocation)?;
        let inner = NamespaceInner(ptr);
        // SAFETY: уникальный нулевой объект; границу C копирует до возврата.
        let code =
            unsafe { xipc_sys::xipc_namespace_open(ptr.as_ptr(), boundary.as_ptr(), allow_low) };
        // Системных вызовов здесь нет, поэтому NT не приходит.
        check(code, || 0)?;
        Ok(Self(Arc::new(inner)))
    }
    pub(super) fn raw(&self) -> *const xipc_sys::Namespace {
        self.0.0.as_ptr()
    }
    /// NULL для C — открытое имя.
    pub(super) fn raw_or_null(namespace: Option<&Self>) -> *const xipc_sys::Namespace {
        namespace.map_or(std::ptr::null(), Self::raw)
    }
}

#[derive(Debug)]
struct BeaconInner(NonNull<xipc_sys::Beacon>);
// SAFETY: после open C разрешает вызывать raise/lower/wait из разных потоков.
// Drop закрывает объект только после последнего Arc и завершения вызовов.
unsafe impl Send for BeaconInner {}
// SAFETY: разделяемая ссылка доступна только этим вызовам, а open и close с ними
// не пересекаются: до open объект не разделён, close ждёт последнего Arc.
unsafe impl Sync for BeaconInner {}
impl BeaconInner {
    fn new() -> Result<Self> {
        NonNull::new(xipc_sys::xipc_beacon_alloc())
            .map(Self)
            .ok_or(Error::Allocation)
    }
    fn check(&self, code: i32) -> Result<()> {
        check(code, || {
            // SAFETY: self держит объект; C разрешает спрашивать из любого потока.
            unsafe { xipc_sys::xipc_beacon_last_ntstatus(self.0.as_ptr()) }
        })
    }
}
impl Drop for BeaconInner {
    fn drop(&mut self) {
        // SAFETY: последний владелец, все вызовы и ожидания завершились.
        unsafe { xipc_sys::xipc_beacon_free(self.0.as_ptr()) };
    }
}

/// Именованное событие приложения с ручным сбросом. Закрывается после последнего
/// клона и всех ожиданий.
///
/// Маяк ничего не говорит о сервере: процесс, поднявший его, мог умереть, и
/// маяк остался поднятым. Сам xshm маяков не поднимает. Есть ли сервер, говорит
/// [`ServerWatch`](crate::ServerWatch).
///
/// Маяк xipc 2.x — другое событие, и вместе они не работают: под открытым именем
/// тот, кто пришёл вторым, получает ошибку (здесь — [`Error::VersionMismatch`]).
/// В приватном пространстве ошибки нет, и стороны друг друга не услышат.
///
/// NTSTATUS в [`Error::KernelCall`] один на маяк со всеми его клонами: если
/// отказы случились сразу в нескольких потоках, поток может получить чужой.
#[derive(Debug, Clone)]
pub struct Beacon(Arc<BeaconInner>);
impl Beacon {
    /// Открыть именованный маяк с политикой текущего пользователя.
    pub fn open(name: &str) -> Result<Self> {
        Self::open_with(name, Security::default(), None)
    }
    /// Открыть маяк. `security` действует, если событие создаёт этот вызов.
    pub fn open_with(
        name: &str,
        security: Security,
        namespace: Option<PrivateNamespace>,
    ) -> Result<Self> {
        let name = CString::new(name)?;
        let raw_security = security.raw()?;
        let inner = BeaconInner::new()?;
        // SAFETY: уникальная C-аллокация; строка, политика и пространство живут до
        // возврата, дольше они C не нужны.
        let code = unsafe {
            xipc_sys::xipc_beacon_open(
                inner.0.as_ptr(),
                name.as_ptr(),
                &raw const raw_security,
                PrivateNamespace::raw_or_null(namespace.as_ref()),
            )
        };
        inner.check(code)?;
        Ok(Self(Arc::new(inner)))
    }
    /// Создать безымянное manual-reset событие через C-ядро.
    pub fn unnamed() -> Result<Self> {
        let inner = BeaconInner::new()?;
        // SAFETY: уникальный нулевой C-объект; ошибка очищает его.
        inner.check(unsafe { xipc_sys::xipc_beacon_unnamed(inner.0.as_ptr()) })?;
        Ok(Self(Arc::new(inner)))
    }
    /// Поднять маяк: просыпаются все, кто его ждёт, и он остаётся поднятым.
    pub fn raise(&self) -> Result<()> {
        // SAFETY: Arc удерживает объект; C разрешает эту конкурентную операцию.
        self.0
            .check(unsafe { xipc_sys::xipc_beacon_raise(self.0.0.as_ptr()) })
    }
    /// Опустить маяк.
    pub fn lower(&self) -> Result<()> {
        // SAFETY: Arc удерживает объект; C разрешает эту конкурентную операцию.
        self.0
            .check(unsafe { xipc_sys::xipc_beacon_lower(self.0.0.as_ptr()) })
    }
    /// Проверить состояние, сохраняя ошибку NT-ожидания вместо ложного false.
    pub fn is_raised(&self) -> Result<bool> {
        // SAFETY: Arc удерживает событие; timeout=0 не блокирует и не сбрасывает его.
        match unsafe { xipc_sys::xipc_beacon_wait(self.0.0.as_ptr(), 0) } {
            status::OK => Ok(true),
            status::TIMEOUT => Ok(false),
            code => {
                self.0.check(code)?;
                Err(Error::InvalidCoreResult)
            }
        }
    }
    /// Дождаться маяка или отмены. Поднятый маяк выигрывает одновременный сигнал.
    pub fn wait(&self, wait: Wait, cancel: Option<&CancellationToken>) -> Result<()> {
        let ms = wait.milliseconds()?;
        let handles = [self.handle(), CancellationToken::handle(cancel)];
        let count = if cancel.is_some() { 2 } else { 1 };
        let mut status = 0;
        // SAFETY: оба Arc заимствованы до возврата, массив содержит count
        // валидных HANDLE, status доступен для записи; C адресов не сохраняет.
        match unsafe { xipc_sys::xipc_wait_any(handles.as_ptr(), count, ms, &raw mut status) } {
            0 => Ok(()),
            1 if cancel.is_some() => Err(Error::Cancelled),
            -1 => Err(Error::Timeout),
            -2 => Err(Error::KernelCall { status }),
            _ => Err(Error::InvalidCoreResult),
        }
    }
    pub(super) fn handle(&self) -> *mut c_void {
        // SAFETY: Arc удерживает открытый маяк; возвращаемый HANDLE заимствован.
        unsafe { xipc_sys::xipc_beacon_handle(self.0.0.as_ptr()) }
    }
}
