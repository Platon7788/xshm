#![expect(
    clippy::expect_used,
    reason = "паника скрипта сборки — это и есть сообщение об ошибке Cargo"
)]
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "build/abi.rs"]
mod abi;

/// Переменные, от которых зависит результат CMake, MSBuild, cl и ml.
/// `CFLAGS_<цель>` CMake не читает, но ими настраивают C-код в Cargo.
const ENVIRONMENT: [&str; 25] = [
    "XIPC_SOURCE_DIR",
    "XIPC_SDK_PREFIX",
    "CMAKE",
    "CMAKE_GENERATOR",
    "CMAKE_GENERATOR_INSTANCE",
    "CMAKE_GENERATOR_PLATFORM",
    "CMAKE_GENERATOR_TOOLSET",
    "CMAKE_TOOLCHAIN_FILE",
    "CC",
    "CL",
    "_CL_",
    "ML",
    "LINK",
    "_LINK_",
    "CFLAGS",
    "TARGET_CFLAGS",
    "HOST_CFLAGS",
    "ASMFLAGS",
    "ASM_MASMFLAGS",
    "VSINSTALLDIR",
    "VisualStudioVersion",
    "PlatformToolset",
    "VCToolsVersion",
    "WindowsSDKVersion",
    "WindowsTargetPlatformVersion",
];

/// Наименьшая версия ядра: MAJOR обязан совпасть, остальное — не меньше.
const MINIMUM: [Option<u32>; 3] = [Some(3), Some(0), Some(0)];

fn run(command: &mut Command) {
    let status = command.status().expect("не удалось запустить CMake");
    assert!(status.success(), "ошибка сборки C ABI: {command:?}");
}

fn normalized(path: PathBuf) -> PathBuf {
    let canonical = path.canonicalize().expect("путь C SDK не существует");
    let text = canonical.to_str().expect("CMake требует Unicode-путь");
    // Verbatim-пути Rust (\\?\D:\...) MSBuild превращает в ///?/D:/...,
    // что не является путём исходника. UNC сохраняет свою семантику.
    let text = if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(text).to_owned()
    };
    PathBuf::from(text.replace('\\', "/"))
}

/// Каталог из переменной окружения. Скрипт запускается в каталоге xipc-sys, а
/// не там, где вызван cargo, поэтому относительный путь указал бы не туда.
fn input(key: &str) -> Option<PathBuf> {
    let path = PathBuf::from(env::var_os(key)?);
    assert!(
        path.is_absolute(),
        "{key} должен быть абсолютным путём, получено {path:?}. Путь относительно \
         проекта задайте в .cargo/config.toml: \
         [env] {key} = {{ value = \"путь\", relative = true }}"
    );
    assert!(path.is_dir(), "{key}: нет каталога {}", path.display());
    Some(normalized(path))
}

/// Следить за файлом или деревом. Правки и новые файлы cargo находит во всём
/// дереве сам, а удаление видит только в каталоге, названном явно.
fn watch(path: &Path) {
    println!("cargo::rerun-if-changed={}", path.display());
    if path.is_dir() {
        for item in fs::read_dir(path).expect("не удалось прочитать каталог C")
        {
            let item = item.expect("ошибка каталога C").path();
            if item.is_dir() {
                watch(&item);
            }
        }
    }
}

/// Обновление Visual Studio меняет компилятор, не меняя переменных окружения.
fn watch_toolset(probe: &Path) {
    let compiler = fs::read_to_string(probe.join("compiler.txt")).expect("compiler.txt");
    let compiler = Path::new(compiler.trim());
    watch(compiler);
    let default = "Auxiliary/Build/Microsoft.VCToolsVersion.default.txt";
    for directory in compiler.ancestors() {
        let version = directory.join(default);
        if version.is_file() {
            watch(&version);
            break;
        }
    }
}

/// Всё, кроме исходников, от чего зависят объекты ядра. MSBuild не учитывает
/// CL и _CL_ и оставил бы старые; путь набора инструментов есть в кэше CMake.
fn core_settings(build: &Path) -> String {
    let cache = fs::read_to_string(build.join("CMakeCache.txt")).expect("CMakeCache.txt");
    let environment = ENVIRONMENT.map(|key| (key, env::var_os(key)));
    format!("{environment:?}\n{cache}")
}

/// Остановить сборку на чужом ядре. Без этого сверка объявлений дала бы десятки
/// ошибок cl, и ни одна не назвала бы причину. Следующий MAJOR вправе сменить и
/// поведение, которого компилятор не видит. Возвращает объявленную версию.
fn require_version(include: &Path) -> String {
    let header = include.join("xipc/types.h");
    let text = fs::read_to_string(&header)
        .unwrap_or_else(|error| panic!("нет заголовка xipc {}: {error}", header.display()));
    let number = |name: &str| {
        text.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            if words.next() == Some("#define") && words.next() == Some(name) {
                words.next().and_then(|n| n.parse::<u32>().ok())
            } else {
                None
            }
        })
    };
    let version = ["MAJOR", "MINOR", "PATCH"].map(|part| number(&format!("XIPC_VERSION_{part}")));
    let text = version
        .map(|part| part.map_or_else(|| "?".into(), |part| part.to_string()))
        .join(".");
    assert!(
        version.iter().all(Option::is_some) && version[0] == MINIMUM[0] && version >= MINIMUM,
        "нужен xipc 3.0.0 или новее (3.x), а {} объявляет {text}",
        header.display()
    );
    text
}

fn main() {
    for key in ENVIRONMENT {
        println!("cargo::rerun-if-env-changed={key}");
    }
    // Нужен явно: при любом rerun-if-changed cargo следит только за названным.
    watch(Path::new("src/lib.rs"));
    watch(Path::new("native"));
    let target = env::var("TARGET").expect("TARGET");
    let platform = match target.as_str() {
        "x86_64-pc-windows-msvc" => "x64",
        "i686-pc-windows-msvc" => "Win32",
        _ => panic!("xipc-sys поддерживает только Windows MSVC x86/x64, получено {target}"),
    };
    for form in [target.clone(), target.replace('-', "_")] {
        println!("cargo::rerun-if-env-changed=CFLAGS_{form}");
    }
    if let Ok(generator) = env::var("CMAKE_GENERATOR") {
        assert!(
            generator.starts_with("Visual Studio "),
            "нужен генератор CMake Visual Studio"
        );
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    // До сборки ядра: ошибка в объявлениях не должна ждать его компиляции.
    let declarations = fs::read_to_string("src/lib.rs").expect("src/lib.rs");
    let pointer = if platform == "x64" { 8 } else { 4 };
    let checks = abi::generate(&declarations, pointer)
        .and_then(|checks| abi::check_counts(checks.counts).map(|()| checks))
        .unwrap_or_else(|error| panic!("проверка C ABI: {error}"));
    let generated = out.join("abi");
    fs::create_dir_all(&generated).expect("OUT_DIR/abi");
    fs::write(generated.join("abi_generated.h"), checks.c).expect("abi_generated.h");
    fs::write(generated.join("abi_packed.h"), checks.packed).expect("abi_packed.h");

    let cmake = env::var_os("CMAKE").unwrap_or_else(|| "cmake".into());
    // Rust debug тоже использует обычный CRT. C всегда собирается Release,
    // а статический/динамический CRT выбирается по целевым фичам rustc.
    let features = env::var("CARGO_CFG_TARGET_FEATURE").unwrap_or_default();
    let runtime = if features.split(',').any(|f| f == "crt-static") {
        "MultiThreaded"
    } else {
        "MultiThreadedDLL"
    };
    let source = input("XIPC_SOURCE_DIR");
    let sdk = input("XIPC_SDK_PREFIX");
    assert!(
        !(source.is_some() && sdk.is_some()),
        "задайте только XIPC_SOURCE_DIR либо XIPC_SDK_PREFIX"
    );
    // Установка не удаляет заголовки, которых в источнике больше нет, а в
    // режиме готового SDK прежняя сборка ядра только вводила бы в заблуждение.
    let built = out.join("sdk");
    if built.exists() {
        fs::remove_dir_all(&built).expect("не удалось очистить OUT_DIR/sdk");
    }
    let prefix = if let Some(source) = source {
        for part in ["CMakeLists.txt", "cmake", "include", "src", "../syscalls"] {
            watch(&source.join(part));
        }
        // До CMake: чужое ядро незачем собирать целую минуту.
        require_version(&source.join("include"));
        let build = out.join("c-core");
        run(Command::new(&cmake)
            .arg("--fresh")
            .arg("-S")
            .arg(&source)
            .arg("-B")
            .arg(&build)
            .args(["-A", platform, "-DXIPC_CRT_FREE=OFF", "-DXIPC_INSTALL=ON"])
            .arg(format!("-DCMAKE_MSVC_RUNTIME_LIBRARY={runtime}"))
            .arg(format!("-DCMAKE_INSTALL_PREFIX={}", built.display())));
        let stamp = out.join("c-core.settings");
        let settings = core_settings(&build);
        let mut compile = Command::new(&cmake);
        compile
            .arg("--build")
            .arg(&build)
            .args(["--config", "Release"]);
        if fs::read_to_string(&stamp).ok().as_ref() != Some(&settings) {
            compile.arg("--clean-first");
        }
        // Прерванная сборка могла оставить объекты с другими настройками.
        let _absent = fs::remove_file(&stamp);
        run(&mut compile);
        fs::write(&stamp, settings).expect("OUT_DIR/c-core.settings");
        run(Command::new(&cmake)
            .arg("--install")
            .arg(&build)
            .args(["--config", "Release"]));
        built
    } else {
        let prefix = sdk.expect(
            "задайте XIPC_SOURCE_DIR=<xhook/ipc> или XIPC_SDK_PREFIX=<установленный hosted SDK>",
        );
        // Только готовый SDK: собранный здесь новее отметки cargo, и слежение
        // за ним пересобирало бы крейт после каждой сборки ядра.
        watch(&prefix.join("include/xipc"));
        watch(&prefix.join("lib/xipc.lib"));
        prefix
    };
    // И после установки: сверка пойдёт с этими заголовками.
    let version = require_version(&prefix.join("include"));
    let layout = format!(
        "{}\n/// Версия ядра `MAJOR.MINOR.PATCH`, с которым собран крейт.\n\
         pub const CORE_VERSION: &str = \"{version}\";\n",
        checks.rust
    );
    fs::write(out.join("abi_layout.rs"), layout).expect("abi_layout.rs");
    let archive = prefix.join("lib/xipc.lib");
    assert!(
        archive.is_file(),
        "нет Release xipc.lib: {}",
        archive.display()
    );
    let probe = out.join("abi-check");
    run(Command::new(&cmake)
        .args(["--fresh", "-S", "native", "-B"])
        .arg(&probe)
        .args(["-A", platform])
        .arg(format!("-DXIPC_ARCHIVE={}", archive.display()))
        .arg(format!("-DXIPC_RUNTIME={runtime}"))
        .arg(format!("-DXIPC_GENERATED={}", generated.display()))
        .arg(format!(
            "-DXIPC_INCLUDE={}",
            prefix.join("include").display()
        )));
    watch_toolset(&probe);
    let mut check = Command::new(&cmake);
    check
        .arg("--build")
        .arg(&probe)
        .args(["--config", "Release", "--clean-first"]);
    assert!(
        check
            .status()
            .expect("не удалось запустить CMake")
            .success(),
        "объявления xipc-sys не совпали с заголовками C в {}: \
         строки src/lib.rs названы выше в ошибках компилятора C",
        prefix.join("include").display()
    );
    println!(
        "cargo::rustc-link-search=native={}",
        prefix.join("lib").display()
    );
    println!("cargo::rustc-link-lib=static=xipc");
    println!("cargo::rustc-link-lib=kernel32");
    println!(
        "cargo::metadata=include={}",
        prefix.join("include").display()
    );
}
