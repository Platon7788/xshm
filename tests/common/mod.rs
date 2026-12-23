//! Общее для интеграционных тестов worker.
use std::io::Write;
use std::sync::mpsc;
use std::time::Duration;

/// Срок всего теста, включая stop, join, ожидания подтверждений и Drop worker
/// при раскрутке паники. Объявляйте первым: тогда он снимается последним.
/// Зависший поток прервать нельзя, поэтому процесс завершается с ошибкой.
#[must_use]
pub struct Deadline {
    _finished: mpsc::Sender<()>,
}
impl Deadline {
    pub fn start() -> Self {
        const LIMIT: Duration = Duration::from_secs(30);
        let (finished, running) = mpsc::channel::<()>();
        let test = std::thread::current().name().unwrap_or("?").to_owned();
        std::thread::spawn(move || {
            if running.recv_timeout(LIMIT) == Err(mpsc::RecvTimeoutError::Timeout) {
                // Мимо перехвата вывода: после exit его никто не напечатает.
                let _written = writeln!(
                    std::io::stderr(),
                    "test {test} ... FAILED: не завершился за {LIMIT:?}"
                );
                std::process::exit(101);
            }
        });
        Self {
            _finished: finished,
        }
    }
}
