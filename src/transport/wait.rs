//! Ожидания принадлежащих Rust HANDLE через C-ядро, без нового NT-слоя.
use super::error::check;
use super::{Beacon, CancellationToken, Error, Result, Wait};
use std::ffi::c_void;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle};
use std::ptr::NonNull;
use std::sync::Arc;

/// Дождаться любого объекта. При нескольких сигналах выигрывает меньший
/// индекс. Не более 64 объектов; пустой список сразу возвращает Timeout, и при
/// [`Wait::Infinite`]: дождаться там нечего.
///
/// Мьютекс, чей владелец умер, не отпустив его, даёт
/// [`Error::KernelCall`] со `status` 0x80 + индекс, а не индекс. Вызывающий поток
/// при этом стал его владельцем и обязан его отпустить.
pub fn wait_any(objects: &[&dyn AsHandle], wait: Wait) -> Result<usize> {
    let timeout = wait.milliseconds()?;
    // MAXIMUM_WAIT_OBJECTS: предел самой Windows, константы xipc для него нет.
    if objects.len() > 64 {
        return Err(Error::InvalidArgument);
    }
    let mut handles = [std::ptr::null_mut(); 64];
    for (handle, object) in handles.iter_mut().zip(objects) {
        *handle = object.as_handle().as_raw_handle();
    }
    let mut status = 0;
    // SAFETY: каждый объект заимствован на весь вызов, AsHandle обещает живой
    // HANDLE. C не сохраняет массив и читает только проверенное число элементов;
    // status доступен для записи до возврата.
    let code = unsafe {
        xipc_sys::xipc_wait_any(
            handles.as_ptr(),
            objects.len() as u32,
            timeout,
            &raw mut status,
        )
    };
    match code {
        -1 => Err(Error::Timeout),
        -2 => Err(Error::KernelCall { status }),
        code => usize::try_from(code)
            .ok()
            .filter(|&index| index < objects.len())
            .ok_or(Error::InvalidCoreResult),
    }
}

impl AsHandle for Beacon {
    /// Событие маяка для ожидания, в том числе вместе с чужими объектами.
    ///
    /// Права дескриптора — только `SYNCHRONIZE | EVENT_MODIFY_STATE |
    /// EVENT_QUERY_STATE` (у [`Beacon::unnamed`] без последнего). Его можно
    /// ждать и дублировать с теми же правами; чтение и смена DACL, метки или
    /// владельца через него дают отказ доступа.
    /// Не вызывайте на нём `SetEvent` и `ResetEvent`: они обходят состояние
    /// маяка. Для этого есть методы [`Beacon`].
    fn as_handle(&self) -> BorrowedHandle<'_> {
        // SAFETY: открытый Beacon держит HANDLE через Arc и не допускает close
        // до Drop последнего владельца; заимствование ограничено &self.
        unsafe { BorrowedHandle::borrow_raw(self.handle()) }
    }
}
impl AsHandle for CancellationToken {
    /// Безымянное событие отмены для ожидания.
    ///
    /// Права дескриптора — только `SYNCHRONIZE | EVENT_MODIFY_STATE`: его
    /// можно ждать и дублировать с теми же правами, но нельзя запросить
    /// состояние через `NtQueryEvent`, прочитать или сменить DACL и владельца.
    /// Отменяйте методом токена, а не через `SetEvent`.
    fn as_handle(&self) -> BorrowedHandle<'_> {
        // SAFETY: токен держит открытый Beacon через Arc до конца &self.
        unsafe { BorrowedHandle::borrow_raw(Self::handle(Some(self))) }
    }
}

#[derive(Debug)]
struct OwnedProcess(NonNull<c_void>);
// SAFETY: NT process HANDLE переносим; единственная изменяющая операция —
// Close после последнего Arc, когда ни одно заимствованное ожидание не живёт.
unsafe impl Send for OwnedProcess {}
// SAFETY: конкурентные ожидания на process HANDLE разрешены NT; закрытие
// невозможно до окончания заимствований владельцев Arc.
unsafe impl Sync for OwnedProcess {}
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        // SAFETY: последний владелец HANDLE, полученного C open; ожиданий нет.
        unsafe { xipc_sys::xipc_process_exit_close(self.0.as_ptr()) };
    }
}
/// Сигнал выхода конкретного объекта процесса. Удерживаемый HANDLE не меняет
/// идентичность при последующем повторном использовании его PID системой.
#[derive(Debug, Clone)]
pub struct ProcessExit(Arc<OwnedProcess>);
impl ProcessExit {
    /// Открыть процесс для ожидания завершения, с проверкой доступа в C.
    pub fn open(pid: u32) -> Result<Self> {
        let mut handle = std::ptr::null_mut();
        let mut status = 0;
        // SAFETY: оба выходных адреса доступны для записи на всё время вызова.
        let code =
            unsafe { xipc_sys::xipc_process_exit_open(pid, &raw mut handle, &raw mut status) };
        check(code, || status)?;
        let handle = NonNull::new(handle).ok_or(Error::InvalidCoreResult)?;
        Ok(Self(Arc::new(OwnedProcess(handle))))
    }
    /// Дождаться выхода процесса, не удерживая никаких пользовательских locks.
    pub fn wait(&self, wait: Wait) -> Result<()> {
        wait_any(&[self], wait).map(|_| ())
    }
}
impl AsHandle for ProcessExit {
    /// Процесс для ожидания его завершения.
    ///
    /// Права дескриптора — только `SYNCHRONIZE |
    /// PROCESS_QUERY_LIMITED_INFORMATION`: можно ждать и узнать время, код
    /// выхода и путь образа. Завершить процесс, читать его память или
    /// дублировать его дескрипторы нельзя.
    fn as_handle(&self) -> BorrowedHandle<'_> {
        // SAFETY: Arc удерживает process HANDLE весь срок заимствования &self.
        unsafe { BorrowedHandle::borrow_raw(self.0.0.as_ptr()) }
    }
}
