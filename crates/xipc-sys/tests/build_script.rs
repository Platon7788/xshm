//! Поведение build.rs в отдельных сборках cargo.
//!
//! Каждая сборка идёт в копии крейта внутри `target/abi-*`; рабочие файлы не
//! меняются. Тесты долгие и нагружают машину, поэтому запускаются отдельно, с
//! `XIPC_SOURCE_DIR`: `cargo test -p xipc-sys --test build_script -- --ignored`.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "вспомогательные функции теста: паника и есть его провал"
)]
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

const TARGET: &str = if cfg!(target_pointer_width = "64") {
    "x86_64-pc-windows-msvc"
} else {
    "i686-pc-windows-msvc"
};
const OTHER_TARGET: &str = if cfg!(target_pointer_width = "64") {
    "i686-pc-windows-msvc"
} else {
    "x86_64-pc-windows-msvc"
};
const STATIC_CRT: &str = "-Ctarget-feature=+crt-static";
const DYNAMIC_CRT: &str = "-Ctarget-feature=-crt-static";
const CRT: &str = if cfg!(target_feature = "crt-static") {
    STATIC_CRT
} else {
    DYNAMIC_CRT
};
const OTHER_CRT: &str = if cfg!(target_feature = "crt-static") {
    DYNAMIC_CRT
} else {
    STATIC_CRT
};

fn source() -> PathBuf {
    std::env::var_os("XIPC_SOURCE_DIR")
        .expect("задайте XIPC_SOURCE_DIR")
        .into()
}

/// SDK, который build.rs собрал для этого же теста. В режиме готового SDK
/// build.rs его удаляет, поэтому устаревшего здесь не бывает.
fn sdk() -> PathBuf {
    source();
    let sdk = Path::new(env!("OUT_DIR")).join("sdk");
    assert!(sdk.is_dir(), "соберите тест с XIPC_SOURCE_DIR");
    sdk
}

fn copy(from: &Path, to: &Path) {
    if from.is_dir() {
        fs::create_dir_all(to).unwrap();
        for item in fs::read_dir(from).unwrap() {
            let item = item.unwrap();
            copy(&item.path(), &to.join(item.file_name()));
        }
    } else {
        fs::copy(from, to).unwrap();
    }
}

fn edit(path: &Path, from: &str, to: &str) {
    let text = fs::read_to_string(path).unwrap().replace("\r\n", "\n");
    assert_eq!(text.matches(from).count(), 1, "{from}: {}", path.display());
    fs::write(path, text.replace(from, to)).unwrap();
}

/// Копия крейта со своим каталогом сборки.
struct Copy {
    root: PathBuf,
    environment: Vec<(String, PathBuf)>,
    crt: &'static str,
    target: &'static str,
}

impl Copy {
    fn new(name: &str) -> Self {
        // Не CARGO_TARGET_TMPDIR: пути MSBuild ограничены 260 символами, а
        // внутри копии появляется ещё одно дерево target.
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        // Одновременные прогоны не должны трогать копии друг друга.
        let bits = if TARGET.starts_with('x') { 64 } else { 86 };
        let profile = if cfg!(debug_assertions) { 'd' } else { 'r' };
        let run = format!("abi-x{bits}{profile}-{}", std::process::id());
        let workspace = manifest.ancestors().nth(2).unwrap();
        let root = workspace.join("target").join(run).join(name);
        // Остаток упавшего прогона, чей номер процесса система выдала снова.
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        for part in ["Cargo.toml", "build.rs", "build", "native", "src"] {
            fs::create_dir_all(root.join("crate")).unwrap();
            copy(&manifest.join(part), &root.join("crate").join(part));
        }
        // Иначе cargo отнесёт копию к workspace, внутри которого лежит target.
        // Манифест берёт линты у workspace, поэтому таблица нужна и копии.
        let manifest = root.join("crate/Cargo.toml");
        let text = fs::read_to_string(&manifest).unwrap() + "\n[workspace.lints]\n";
        fs::write(manifest, text).unwrap();
        Self {
            root,
            environment: Vec::new(),
            crt: CRT,
            target: TARGET,
        }
    }

    fn set(&mut self, key: &str, value: impl AsRef<OsStr>) {
        self.unset(key);
        self.environment.push((key.into(), value.as_ref().into()));
    }

    fn unset(&mut self, key: &str) {
        self.environment.retain(|(name, _)| name != key);
    }

    /// Успех и весь вывод `cargo build -v`.
    fn build(&self) -> (bool, String) {
        let mut cargo = Command::new(env!("CARGO"));
        cargo
            .current_dir(self.root.join("crate"))
            .args(["build", "-v", "--offline", "--target", self.target])
            .env("CARGO_TARGET_DIR", self.root.join("t"))
            .env("RUSTFLAGS", self.crt);
        for key in ["XIPC_SOURCE_DIR", "XIPC_SDK_PREFIX", "CL", "_CL_", "CFLAGS"] {
            cargo.env_remove(key);
        }
        cargo.envs(self.environment.iter().map(|(k, v)| (k, v)));
        let output = cargo.output().unwrap();
        let text = [output.stdout, output.stderr].concat();
        let text = String::from_utf8_lossy(&text).into_owned();
        (output.status.success(), text)
    }

    fn fresh(&self, step: &str) {
        let (success, text) = self.build();
        assert!(success && text.contains("Fresh xipc-sys"), "{step}: {text}");
    }

    /// Сборка заново по указанной cargo причине, затем повторная — Fresh.
    fn dirty(&self, step: &str, reason: &str) {
        let (success, text) = self.build();
        let dirty = text.lines().find(|line| line.contains("Dirty xipc-sys"));
        assert!(
            success && dirty.is_some_and(|line| line.contains(reason)),
            "{step}: {text}"
        );
        self.fresh(step);
    }

    fn core_library(&self) -> SystemTime {
        fn find(directory: &Path) -> Option<SystemTime> {
            for item in fs::read_dir(directory).ok()?.flatten() {
                let path = item.path();
                if path.ends_with("sdk/lib/xipc.lib") {
                    return item.metadata().ok()?.modified().ok();
                }
                if let Some(found) = path.is_dir().then(|| find(&path)).flatten() {
                    return Some(found);
                }
            }
            None
        }
        find(&self.root.join("t").join(TARGET)).expect("xipc.lib")
    }
}

impl Drop for Copy {
    /// Копия упавшей проверки остаётся для разбора.
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _busy = fs::remove_dir_all(&self.root);
            // Общий каталог прогона уходит с последней копией: непустой останется.
            let _shared = self.root.parent().map(fs::remove_dir);
        }
    }
}

/// Имя, замена в `src/lib.rs`, поправка закреплённого числа функций и текст,
/// который обязан быть в ошибке сборки.
type Mutant = (&'static str, [&'static str; 2], &'static str, &'static str);

/// Закреплённое в `build/abi.rs` число функций.
const FUNCTIONS: &str = "70";

const MUTANTS: [Mutant; 19] = [
    (
        "status",
        ["TIMEOUT: i32 = 4", "TIMEOUT: i32 = 5"],
        FUNCTIONS,
        "XIPC_E_TIMEOUT is not 5",
    ),
    (
        "infinite",
        [
            "0xFFFF_FFFF;\n/// Предел слотов",
            "0x7FFF_FFFF;\n/// Предел слотов",
        ],
        FUNCTIONS,
        "XIPC_INFINITE is not",
    ),
    (
        "security-kind",
        ["EVERYONE: i32 = 2", "EVERYONE: i32 = 3"],
        FUNCTIONS,
        "XIPC_SECURITY_EVERYONE is not 3",
    ),
    (
        "parameter",
        ["payload_len: u32", "payload_len: u16"],
        FUNCTIONS,
        "xipc_wait_for_space: signature differs",
    ),
    (
        "constness",
        [
            "xipc_try_send(conn: *mut Conn, data: *const",
            "xipc_try_send(conn: *mut Conn, data: *mut",
        ],
        FUNCTIONS,
        "xipc_try_send: signature differs",
    ),
    (
        "result",
        [
            "xipc_peer_pid(conn: *const Conn) -> u32",
            "xipc_peer_pid(conn: *const Conn) -> i32",
        ],
        FUNCTIONS,
        "xipc_peer_pid: signature differs",
    ),
    (
        "enum",
        ["-> DisconnectReason", "-> u32"],
        FUNCTIONS,
        "xipc_conn_end_reason: signature differs",
    ),
    (
        "arity",
        [
            "xipc_beacon_lower(beacon: *mut Beacon",
            "xipc_beacon_lower(beacon: *mut Beacon, x: u32",
        ],
        FUNCTIONS,
        "xipc_beacon_lower: signature differs",
    ),
    (
        "callback",
        [
            "*const Registration) -> AdmitVerdict",
            "*mut Registration) -> AdmitVerdict",
        ],
        FUNCTIONS,
        "xipc_admit_fn: signature differs",
    ),
    // Прежний допуск 1.x: его `false` стал бы номером ошибки, а `true` — допуском.
    (
        "callback-result",
        [
            "*const Registration) -> AdmitVerdict",
            "*const Registration) -> bool",
        ],
        FUNCTIONS,
        "xipc_admit_fn: signature differs",
    ),
    (
        "verdicts",
        [
            "ADMIT: i32 = 1;\n    pub const REJECT: i32 = 2;",
            "ADMIT: i32 = 2;\n    pub const REJECT: i32 = 1;",
        ],
        FUNCTIONS,
        "XIPC_REJECT is not 1",
    ),
    (
        "session",
        [
            "slot: u32, session: u64) -> Status;",
            "slot: u32, session: u32) -> Status;",
        ],
        FUNCTIONS,
        "xipc_multi_disconnect_client: signature differs",
    ),
    (
        "overwritten",
        [
            "id: u32,\n        data: *const c_void,\n        len: u32,\n        overwritten: *mut u32,\n",
            "id: u32,\n        data: *const c_void,\n        len: u32,\n",
        ],
        FUNCTIONS,
        "xipc_dispatch_send: signature differs",
    ),
    (
        "field-order",
        [
            "pub capacity: u32,\n    pub max_messages: u32,",
            "pub max_messages: u32,\n    pub capacity: u32,",
        ],
        FUNCTIONS,
        "xipc_ring_config.capacity: offset is not 4",
    ),
    (
        "field-type",
        [
            "pub descriptor: *const c_void",
            "pub descriptor: *mut c_void",
        ],
        FUNCTIONS,
        "xipc_security.descriptor: type differs",
    ),
    (
        "array",
        ["pub name: [u8; 65]", "pub name: [u8; 64]"],
        FUNCTIONS,
        "xipc_registration.name: type differs",
    ),
    (
        "extra-function",
        [
            "    pub safe fn xipc_conn_alloc",
            "    pub fn xipc_absent();\n    pub safe fn xipc_conn_alloc",
        ],
        "71",
        "xipc_absent: signature differs",
    ),
    (
        "lost-function",
        ["    pub fn xipc_conn_free(conn: *mut Conn);\n", ""],
        FUNCTIONS,
        "состав src/lib.rs изменился",
    ),
    (
        "unknown-line",
        [
            "    pub safe fn xipc_conn_alloc",
            "    #[cfg(any())]\n    pub safe fn xipc_conn_alloc",
        ],
        FUNCTIONS,
        "ожидалось `pub`, есть `#`",
    ),
];

#[test]
#[ignore = "отдельные сборки cargo, около 20 секунд"]
fn a_broken_declaration_stops_the_build() {
    let check = |(name, [from, to], functions, expected): &Mutant| {
        let mut copy = Copy::new(&format!("abi-{name}"));
        copy.set("XIPC_SDK_PREFIX", sdk());
        edit(&copy.root.join("crate/src/lib.rs"), from, to);
        let counts = copy.root.join("crate/build/abi.rs");
        edit(
            &counts,
            &format!("functions: {FUNCTIONS}"),
            &format!("functions: {functions}"),
        );
        let (success, text) = copy.build();
        assert!(!success && text.contains(expected), "{name}: {text}");
    };
    for batch in MUTANTS.chunks(5) {
        std::thread::scope(|scope| {
            for mutant in batch {
                scope.spawn(move || check(mutant));
            }
        });
    }
}

/// Имя, заголовок, строка, к которой добавлено, добавка и ожидаемый текст.
type HeaderMutant = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

const HEADERS: [HeaderMutant; 12] = [
    // Оба поля x64 занимают промежуток выравнивания: размер не меняется.
    (
        "middle",
        "dispatch.h",
        "int32_t                   ntstatus;",
        " uint32_t hidden;",
        "xipc_dispatch_event: fields do not take",
    ),
    (
        "tail",
        "security.h",
        "uint32_t           descriptor_len;",
        " uint32_t hidden;",
        "xipc_security: fields do not take",
    ),
    (
        "status",
        "types.h",
        "XIPC_E_SECURITY_MISMATCH    = 28,",
        " XIPC_E_NEW = 29,",
        "XIPC_E_NEW",
    ),
    (
        "reason",
        "types.h",
        "XIPC_DISC_ERROR     = 4,",
        " XIPC_DISC_NEW = 5,",
        "XIPC_DISC_NEW",
    ),
    (
        "security",
        "security.h",
        "XIPC_SECURITY_DESCRIPTOR             = 3,",
        " XIPC_SECURITY_NEW = 4,",
        "XIPC_SECURITY_NEW",
    ),
    (
        "multi",
        "multi.h",
        "XIPC_MEV_WRITABLE   = 6,",
        " XIPC_MEV_NEW = 7,",
        "XIPC_MEV_NEW",
    ),
    (
        "dispatch",
        "dispatch.h",
        "XIPC_DEV_WRITABLE          = 6,",
        " XIPC_DEV_NEW = 7,",
        "XIPC_DEV_NEW",
    ),
    (
        "trust",
        "types.h",
        "XIPC_TRUST_ANY_USER  = 1,",
        " XIPC_TRUST_NEW = 2,",
        "XIPC_TRUST_NEW",
    ),
    (
        "when-full",
        "types.h",
        "XIPC_WHEN_FULL_WAIT = 1,",
        " XIPC_WHEN_FULL_NEW = 2,",
        "XIPC_WHEN_FULL_NEW",
    ),
    (
        "verdict",
        "dispatch.h",
        "XIPC_REJECT      = 2,",
        " XIPC_ADMIT_NEW = 3,",
        "XIPC_ADMIT_NEW",
    ),
    (
        "server-kind",
        "watch.h",
        "XIPC_SERVER_DISPATCH = 3,",
        " XIPC_SERVER_NEW = 4,",
        "XIPC_SERVER_NEW",
    ),
    (
        "function",
        "session.h",
        "xipc_status xipc_try_send(xipc_conn* c, const void* data, uint32_t len",
        ", int extra",
        "xipc_try_send: signature differs",
    ),
];

#[test]
#[ignore = "отдельные сборки cargo, около 20 секунд"]
fn a_changed_header_stops_the_build() {
    let check = |(name, header, line, addition, expected): &HeaderMutant| {
        let mut copy = Copy::new(&format!("h-{name}"));
        let prefix = copy.root.join("sdk");
        self::copy(&sdk(), &prefix);
        copy.set("XIPC_SDK_PREFIX", &prefix);
        let (success, text) = copy.build();
        assert!(success, "{name}: {text}");

        let header = prefix.join("include/xipc").join(header);
        edit(&header, line, &format!("{line}{addition}"));
        let (success, text) = copy.build();
        let errors = || text.lines().filter(|line| line.contains("error C"));
        let found = errors().any(|line| line.contains(expected));
        assert!(!success && found, "{name}: {text}");
        if cfg!(target_pointer_width = "64") && matches!(*name, "middle" | "tail") {
            // Только проверка упакованных размеров, у самой структуры и
            // у содержащих её: без неё такое поле прошло бы.
            assert!(
                errors().all(|line| line.contains("fields do not take")),
                "{name}: {text}"
            );
        }
    };
    for batch in HEADERS.chunks(4) {
        std::thread::scope(|scope| {
            for mutant in batch {
                scope.spawn(move || check(mutant));
            }
        });
    }
}

/// Поменять в `types.h` только номер версии.
fn set_version(header: &Path, version: [&str; 3]) {
    let text = fs::read_to_string(header).unwrap();
    let other: String = text
        .lines()
        .map(|line| {
            let name = line.split_whitespace().nth(1);
            let part = ["MAJOR", "MINOR", "PATCH"]
                .iter()
                .position(|part| name == Some(format!("XIPC_VERSION_{part}").as_str()));
            part.map_or_else(
                || format!("{line}\n"),
                |i| format!("#define {} {}\n", name.unwrap(), version[i]),
            )
        })
        .collect();
    fs::write(header, other).unwrap();
}

/// Копия настоящего SDK и путь к её `types.h`.
fn versioned(name: &str) -> (Copy, PathBuf) {
    let mut copy = Copy::new(name);
    let prefix = copy.root.join("sdk");
    self::copy(&sdk(), &prefix);
    copy.set("XIPC_SDK_PREFIX", &prefix);
    (copy, prefix.join("include/xipc/types.h"))
}

fn refuses(copy: &Copy, declared: &str) {
    let (success, text) = copy.build();
    assert!(
        !success
            && text.contains("нужен xipc 3.0.0 или новее (3.x)")
            && text.contains(&format!("объявляет {declared}")),
        "{declared}: {text}"
    );
}

/// Заголовки здесь настоящие, поменян только номер: остановить сборку может лишь
/// проверка версии. Ошибку даёт build.rs, до компилятора C дело не доходит.
fn a_core_of_these_versions_stops_the_build(copy: &str, versions: &[[&str; 3]]) {
    let (copy, header) = versioned(copy);
    for version in versions {
        set_version(&header, *version);
        refuses(&copy, &version.join("."));
    }
}

#[test]
#[ignore = "отдельные сборки cargo, несколько секунд"]
fn a_core_older_than_the_minimum_stops_the_build() {
    let versions = [["2", "2", "9"], ["2", "3", "1"], ["2", "3", "2"]];
    a_core_of_these_versions_stops_the_build("old-core", &versions);
}

/// «Не старше 3.0.0» мало: у 4.0 могут быть те же объявления и другое поведение.
#[test]
#[ignore = "отдельные сборки cargo, несколько секунд"]
fn a_core_of_the_next_major_version_stops_the_build() {
    a_core_of_these_versions_stops_the_build("next-core", &[["4", "0", "0"]]);
}

/// Исправления и дополнения 3.x крейту подходят: он требует не меньше, а не ровно.
#[test]
#[ignore = "отдельные сборки cargo, около 20 секунд"]
fn a_later_core_of_the_same_major_version_is_accepted() {
    let (copy, header) = versioned("later-core");
    for version in [["3", "0", "1"], ["3", "1", "0"]] {
        set_version(&header, version);
        let (success, text) = copy.build();
        assert!(success, "{version:?}: {text}");
    }
}

/// Номер 3.1: у 3.0 непрочитанный PATCH меньше наименьшего и отвергнут сравнением.
#[test]
#[ignore = "отдельная сборка cargo, несколько секунд"]
fn a_version_that_cannot_be_read_stops_the_build() {
    let (copy, header) = versioned("unread-core");
    set_version(&header, ["3", "1", "0-rc1"]);
    refuses(&copy, "3.1.?");
}

/// В этом дереве, кроме заголовка, ничего нет: CMake остановился бы первым и с
/// другой ошибкой.
#[test]
#[ignore = "отдельная сборка cargo, несколько секунд"]
fn a_foreign_source_is_refused_before_it_is_built() {
    let mut copy = Copy::new("old-source");
    let tree = copy.root.join("xhook/ipc");
    let header = tree.join("include/xipc/types.h");
    fs::create_dir_all(header.parent().unwrap()).unwrap();
    self::copy(&source().join("include/xipc/types.h"), &header);
    set_version(&header, ["2", "3", "2"]);
    copy.set("XIPC_SOURCE_DIR", &tree);
    refuses(&copy, "2.3.2");
}

/// Библиотека другой архитектуры или с другим CRT иначе дошла бы до компоновки
/// приложения, где причину уже не видно.
#[test]
#[ignore = "отдельные сборки cargo, нужны обе цели MSVC"]
fn a_foreign_sdk_is_refused() {
    let mut copy = Copy::new("foreign-sdk");
    copy.set("XIPC_SDK_PREFIX", sdk());
    copy.crt = OTHER_CRT;
    let (success, text) = copy.build();
    assert!(!success && text.contains("CRT mismatch"), "{text}");
    copy.crt = CRT;
    copy.target = OTHER_TARGET;
    let (success, text) = copy.build();
    assert!(!success && text.contains("architecture mismatch"), "{text}");
}

#[test]
#[ignore = "отдельная сборка cargo, несколько секунд"]
fn a_build_without_a_core_says_what_to_set() {
    let (success, text) = Copy::new("no-core").build();
    let expected = "задайте XIPC_SOURCE_DIR=<xhook/ipc> или XIPC_SDK_PREFIX=";
    assert!(!success && text.contains(expected), "{text}");
}

#[test]
#[ignore = "отдельные сборки cargo, около 40 секунд"]
fn sdk_build_follows_its_inputs() {
    let mut copy = Copy::new("rebuild-sdk");
    let (first, second) = (copy.root.join("sdk-a"), copy.root.join("sdk-b"));
    self::copy(&sdk(), &first);
    self::copy(&sdk(), &second);
    copy.set("XIPC_SDK_PREFIX", &first);
    let (success, text) = copy.build();
    assert!(success, "{text}");
    copy.fresh("повтор");

    copy.set("XIPC_SDK_PREFIX", &second);
    copy.dirty("другой prefix", "XIPC_SDK_PREFIX");
    fs::write(second.join("include/xipc/new.h"), "").unwrap();
    copy.dirty("новый заголовок", "has changed");
    fs::remove_file(second.join("include/xipc/new.h")).unwrap();
    copy.dirty("удалённый заголовок", "has changed");
    for key in ["CL", "_CL_", "CFLAGS", &format!("CFLAGS_{TARGET}")] {
        copy.set(key, "/DXIPC_REBUILD_PROBE");
        copy.dirty(key, key);
        copy.unset(key);
        copy.dirty(key, key);
    }
    copy.set("CMAKE_GENERATOR_TOOLSET", "host=x64");
    copy.dirty("набор инструментов", "CMAKE_GENERATOR_TOOLSET");

    copy.set("XIPC_SOURCE_DIR", source());
    let (success, text) = copy.build();
    assert!(!success && text.contains("задайте только"), "{text}");
    copy.unset("XIPC_SOURCE_DIR");
    for relative in ["sdk-b", ""] {
        copy.set("XIPC_SDK_PREFIX", relative);
        let (success, text) = copy.build();
        let expected = "XIPC_SDK_PREFIX должен быть абсолютным путём";
        assert!(!success && text.contains(expected), "{text}");
    }
}

#[test]
#[ignore = "полные сборки C-ядра, около минуты"]
fn source_build_follows_its_files() {
    let mut copy = Copy::new("rebuild-files");
    let tree = copy.root.join("xhook");
    self::copy(&source(), &tree.join("ipc"));
    self::copy(&source().join("../syscalls"), &tree.join("syscalls"));
    copy.set("XIPC_SOURCE_DIR", tree.join("ipc"));
    let (success, text) = copy.build();
    assert!(success, "{text}");
    copy.fresh("повтор сразу после сборки ядра");

    let header = tree.join("ipc/include/xipc/new.h");
    fs::write(&header, "").unwrap();
    copy.dirty("новый файл", "has changed");
    fs::remove_file(&header).unwrap();
    copy.dirty("удалённый файл", "has changed");
    let mut installed = Vec::new();
    find_all(&copy.root.join("t"), "new.h", &mut installed);
    assert!(installed.is_empty(), "остались {installed:?}");
}

fn find_all(directory: &Path, name: &str, found: &mut Vec<PathBuf>) {
    for item in fs::read_dir(directory).unwrap() {
        let path = item.unwrap().path();
        if path.is_dir() {
            find_all(&path, name, found);
        } else if path.file_name() == Some(OsStr::new(name)) {
            found.push(path);
        }
    }
}

#[test]
#[ignore = "полные сборки C-ядра, около минуты"]
fn source_build_follows_the_compiler_settings() {
    let mut copy = Copy::new("rebuild-settings");
    copy.set("XIPC_SOURCE_DIR", source());
    let (success, text) = copy.build();
    assert!(success, "{text}");
    let before = copy.core_library();
    copy.set("CL", "/DXIPC_REBUILD_PROBE");
    copy.dirty("CL", "CL");
    // Перезапуска build.rs мало: MSBuild не замечает CL сам.
    assert!(copy.core_library() > before, "ядро не перекомпилировано");

    copy.crt = OTHER_CRT;
    let (success, text) = copy.build();
    assert!(success && !text.contains("Fresh xipc-sys"), "CRT: {text}");
    copy.fresh("CRT повторно");

    copy.unset("XIPC_SOURCE_DIR");
    copy.set("XIPC_SDK_PREFIX", sdk());
    copy.crt = CRT;
    let (success, text) = copy.build();
    assert!(success && !text.contains("Fresh xipc-sys"), "режим: {text}");
    copy.fresh("режим повторно");
}
