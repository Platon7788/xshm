//! Паника обработчика в процессе с `panic = "abort"`.
//!
//! Cargo всегда собирает тесты с раскруткой, поэтому дочерняя программа — это
//! отдельный крейт в каталоге сборки, как у настоящего потребителя. Запуск:
//! `cargo test --test panic_abort -- --ignored`.
use std::io::Write;
use std::time::Duration;
use xshm::{
    DispatchOptions, DispatchServer, DispatchWorker, DispatchWorkerEvent, QueueLimits, Wait,
};

/// Программа крейта: аргументы — место паники и имя лобби.
pub fn child() {
    let [place, lobby] = [1, 2].map(|index| std::env::args().nth(index).unwrap_or_default());
    let options = DispatchOptions::default();
    let mut started = std::io::stdout();
    if place == "admission" {
        let mut server =
            DispatchServer::bind_with_admission(&lobby, options, |_| panic!("admission"))
                .expect("сервер");
        started.write_all(b"+").expect("stdout");
        started.flush().expect("stdout");
        let mut buffer = vec![0; 65535];
        let result = server.next_event(&mut buffer, Wait::For(Duration::from_secs(10)));
        // Сюда можно попасть, только если панику перехватили.
        println!("{}", result.is_err());
    } else {
        let worker = DispatchWorker::start(&lobby, options, QueueLimits::default(), |_, event| {
            if let DispatchWorkerEvent::Connected { .. } = event {
                panic!("callback");
            }
        });
        started.write_all(b"+").expect("stdout");
        started.flush().expect("stdout");
        std::thread::sleep(Duration::from_secs(10));
        drop(worker);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use xshm::{
        Client, ConnectBudget, DispatchClientOptions, DispatchOptions, DispatchServer, Error,
    };

    /// Процесс завершён `abort`: STATUS_STACK_BUFFER_OVERRUN от `__fastfail`.
    const ABORTED: i32 = 0xC000_0409_u32.cast_signed();

    /// Собрать крейт потребителя с `panic = "abort"`; вернуть путь к программе.
    fn build() -> std::path::PathBuf {
        let target = if cfg!(target_pointer_width = "64") {
            "x86_64-pc-windows-msvc"
        } else {
            "i686-pc-windows-msvc"
        };
        let crt = if cfg!(target_feature = "crt-static") {
            "-Ctarget-feature=+crt-static"
        } else {
            "-Ctarget-feature=-crt-static"
        };
        let xshm = env!("CARGO_MANIFEST_DIR").replace('\\', "/");
        // Не CARGO_TARGET_TMPDIR: пути MSBuild ограничены 260 символами. Если
        // глубоко лежит сам репозиторий, сборка C-ядра и здесь откажет с FTK1011.
        let bits = if target.starts_with('x') { 64 } else { 86 };
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("target/abort-x{bits}"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let manifest = format!(
            "[package]\nname = \"child\"\nedition = \"2024\"\n[workspace]\n\
             [dependencies]\nxshm = {{ path = \"{xshm}\" }}\n\
             [profile.dev]\npanic = \"abort\"\n"
        );
        let main = format!(
            "#[path = \"{xshm}/tests/panic_abort.rs\"]\nmod scenario;\n\
             fn main() {{\n    scenario::child();\n}}\n"
        );
        std::fs::write(root.join("Cargo.toml"), manifest).unwrap();
        std::fs::write(root.join("src/main.rs"), main).unwrap();
        let built = Command::new(env!("CARGO"))
            .current_dir(&root)
            .args(["build", "--offline", "--target", target])
            .env("CARGO_TARGET_DIR", root.join("t"))
            .env("RUSTFLAGS", crt)
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&built.stderr);
        assert!(built.status.success(), "{log}");
        root.join("t").join(target).join("debug/child.exe")
    }

    #[test]
    #[ignore = "отдельная сборка cargo вместе с C-ядром, около 20 секунд"]
    fn a_panic_ends_the_process_and_the_client_is_told() {
        let program = build();
        for place in ["admission", "callback"] {
            let lobby = format!("xshm_abort_{place}_{}", std::process::id());
            let mut child = Command::new(&program)
                .args([place, &lobby])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut started = [0];
            let output = child.stdout.as_mut().unwrap();
            output.read_exact(&mut started).unwrap();
            let options = DispatchClientOptions::default();
            let connected =
                Client::connect_dispatch(&lobby, 1, "", options, ConnectBudget::Attempt, None);
            let exit = child.wait_with_output().unwrap();
            let log = String::from_utf8_lossy(&exit.stderr);
            assert_eq!(exit.status.code(), Some(ABORTED), "{place}: {log}");
            assert!(log.contains(place), "{log}");
            assert!(exit.stdout.is_empty(), "панику перехватили");
            // Сервер умер: до ответа — отказ подключения, после — конец сессии.
            match connected {
                Err(Error::NotFound) => {}
                Ok((mut client, _)) if place == "callback" => {
                    let wait = xshm::Wait::For(std::time::Duration::from_secs(5));
                    let ended = client.wait_readable(wait, None);
                    assert!(matches!(ended, Err(Error::Disconnected(_))), "{ended:?}");
                }
                other => panic!("{place}: {other:?}"),
            }
            // Имя свободно: сервер можно запустить снова.
            drop(DispatchServer::bind(&lobby, DispatchOptions::default()).unwrap());
        }
    }
}
