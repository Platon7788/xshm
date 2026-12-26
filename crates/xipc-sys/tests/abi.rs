//! Разбор `src/lib.rs`, из которого build.rs создаёт проверку C ABI.
#![expect(
    clippy::expect_used,
    reason = "вспомогательные функции теста: паника и есть его провал"
)]
#[path = "../build/abi.rs"]
mod abi;

const SOURCE: &str = include_str!("../src/lib.rs");
const INCLUDE: &str = r#"include!(concat!(env!("OUT_DIR"), "/abi_layout.rs"));"#;

fn generate(text: &str) -> abi::Checks {
    abi::generate(&format!("{text}\n{INCLUDE}"), 8).expect("разбор")
}

fn refused(text: &str, expected: &str) {
    let error = abi::generate(&format!("{INCLUDE}\n{text}"), 8).expect_err(text);
    assert!(error.contains(expected), "{text}: {error}");
}

#[test]
fn every_declaration_of_the_crate_is_checked() {
    for pointer in [4, 8] {
        let checks = abi::generate(SOURCE, pointer).unwrap();
        abi::check_counts(checks.counts).unwrap();
        // Независимо от разбора: строки файла, начинающие объявление.
        let starts = |prefix: &str| {
            let lines = SOURCE.lines().map(str::trim_start);
            lines.filter(|line| line.starts_with(prefix)).count()
        };
        let abi::Counts {
            constants,
            enums,
            opaque,
            structs,
            fields,
            callbacks,
            functions,
        } = checks.counts;
        assert_eq!(functions, starts("pub fn ") + starts("pub safe fn "));
        assert_eq!(constants, starts("pub const "));
        assert_eq!(structs + opaque, starts("pub struct "));
        assert_eq!(enums + callbacks, starts("pub type "));
        // Вид события сверяется с двумя перечислениями C, поле — по смещению
        // и по типу.
        let events = 7;
        let total =
            constants + events + enums + opaque + structs + 2 * fields + callbacks + functions;
        assert_eq!(checks.c.matches("_Static_assert(").count(), total);
        assert_eq!(checks.packed.matches("_Static_assert(").count(), structs);
        // Каждый код события назван в двух перечислениях, остальные — в одном.
        let codes = SOURCE
            .lines()
            .filter(|line| line.starts_with("    pub const "));
        let codes = codes.filter(|line| line.contains(": i32")).count();
        assert_eq!(checks.c.matches("case ").count(), codes + events);
        assert_eq!(checks.rust.matches("assert!(").count(), structs + fields);
        assert!(checks.c.is_ascii());
    }
}

#[test]
fn a_lost_declaration_changes_the_pinned_counts() {
    let line = "    pub fn xipc_conn_free(conn: *mut Conn);\n";
    let source = SOURCE.replace("\r\n", "\n");
    assert!(source.contains(line));
    let checks = abi::generate(&source.replace(line, ""), 8).unwrap();
    let error = abi::check_counts(checks.counts).unwrap_err();
    assert!(error.contains("functions: 69"), "{error}");
}

#[test]
fn signatures_keep_constness_nesting_and_line() {
    let checks = generate(
        "#[repr(C)]\npub struct Conn {\n    _private: [u8; 0],\n    \
         _marker: PhantomData<(*mut u8, PhantomPinned)>,\n}\npub type Status = i32;\n\
         unsafe extern \"C\" {\n    pub fn f(\n        a: *const *mut c_void, // пояснение\n        \
         b: *mut *const Conn,\n        c: u16,\n    ) -> Status;\n    pub fn g();\n}",
    );
    let expected = [
        "ABI_IS(f, xipc_status(__cdecl*)(void* const*, xipc_conn const**, uint16_t))",
        "lib.rs:8: f: signature",
        "ABI_IS(g, void(__cdecl*)(void))",
    ];
    for part in expected {
        assert!(checks.c.contains(part), "{part}\n{}", checks.c);
    }
}

#[test]
fn constants_map_to_c_names() {
    let checks = generate(
        "pub type DispatchEventKind = i32;\npub const LIMIT: u32 = 0xFFFF_FFFF;\npub mod status {\n    pub const OK: i32 = 0;\n}\n\
         pub mod event {\n    pub const CONNECT: i32 = 1;\n}",
    );
    for part in [
        "(XIPC_LIMIT) == 4294967295ll",
        "(XIPC_OK) == 0ll",
        "(XIPC_MEV_CONNECT) == 1ll",
        "(XIPC_DEV_CLIENT_CONNECT) == 1ll",
        "xipc_dispatch_event_kind code) { switch (code) {\ncase XIPC_DEV_CLIENT_CONNECT:\nreturn 1;",
    ] {
        assert!(checks.c.contains(part), "{part}\n{}", checks.c);
    }
}

#[test]
fn enums_of_the_third_abi_map_to_c_names() {
    let checks = generate(
        "pub type Trust = i32;\npub type WhenFull = i32;\npub type AdmitVerdict = i32;\n\
         pub type ServerKind = i32;\n\
         pub mod trust {\n    pub const ANY_USER: i32 = 1;\n}\n\
         pub mod when_full {\n    pub const WAIT: i32 = 1;\n}\n\
         pub mod verdict {\n    pub const ERROR: i32 = 0;\n    pub const ADMIT: i32 = 1;\n    \
         pub const REJECT: i32 = 2;\n}\n\
         pub mod server_kind {\n    pub const DISPATCH: i32 = 3;\n}\n\
         pub type AdmitFn = unsafe extern \"C\" fn(*mut c_void) -> AdmitVerdict;\n\
         unsafe extern \"C\" {\n    pub fn f(a: Trust, b: *mut i32) -> i32;\n}",
    );
    for part in [
        "(XIPC_TRUST_ANY_USER) == 1ll",
        "(XIPC_WHEN_FULL_WAIT) == 1ll",
        "(XIPC_ADMIT_ERROR) == 0ll",
        "(XIPC_ADMIT) == 1ll",
        "(XIPC_REJECT) == 2ll",
        "(XIPC_SERVER_DISPATCH) == 3ll",
        "sizeof(xipc_server_trust) == 4",
        "xipc_admit_verdict code) { switch (code) {\ncase XIPC_ADMIT_ERROR:\ncase XIPC_ADMIT:\ncase XIPC_REJECT:\nreturn 1;",
        "_Generic((xipc_admit_fn)0, xipc_admit_verdict(__cdecl*)(void*): 1",
        "ABI_IS(f, int32_t(__cdecl*)(xipc_server_trust, int32_t*))",
    ] {
        assert!(checks.c.contains(part), "{part}\n{}", checks.c);
    }
}

/// `uint64_t` выравнивает структуру на 8 и там, где указатель занимает 4 байта.
#[test]
fn sixty_four_bit_fields_keep_their_alignment_on_x86() {
    let text = "#[repr(C)]\npub struct Event {\n    pub reg: *const c_void,\n    pub session: u64,\n    \
                pub tail: u32,\n}";
    for pointer in [4, 8] {
        let checks = abi::generate(&format!("{text}\n{INCLUDE}"), pointer).unwrap();
        for part in [
            "sizeof(xipc_event) == 24 && _Alignof(xipc_event) == 8",
            "offsetof(xipc_event, session) == 8",
            "->session, uint64_t*)",
        ] {
            assert!(checks.c.contains(part), "{part}\n{}", checks.c);
        }
        assert!(checks.rust.contains("offset_of!(Event, session) == 8"));
        let packed = format!("sizeof(xipc_event) == {}", pointer + 12);
        assert!(checks.packed.contains(&packed), "{}", checks.packed);
    }
}

#[test]
fn layout_follows_the_target_pointer() {
    let text = "#[repr(C)]\npub struct Outer {\n    pub a: u8,\n    pub b: Inner,\n    pub c: u16,\n}\n\
                #[repr(C)]\n#[derive(Debug, Clone)]\npub struct Inner {\n    pub p: *mut c_void,\n    \
                pub n: u8,\n}";
    for (pointer, size, tail) in [(8, 32, 24), (4, 16, 12)] {
        let checks = abi::generate(&format!("{text}\n{INCLUDE}"), pointer).unwrap();
        for part in [
            format!("size_of::<Outer>() == {size} && align_of::<Outer>() == {pointer}"),
            format!("offset_of!(Outer, b) == {pointer}"),
            format!("offset_of!(Outer, c) == {tail}"),
        ] {
            assert!(checks.rust.contains(&part), "{part}\n{}", checks.rust);
        }
        let packed = format!("sizeof(xipc_outer) == {}", pointer + 4);
        assert!(checks.packed.contains(&packed), "{}", checks.packed);
        assert!(
            checks
                .c
                .contains(&format!("offsetof(xipc_outer, c) == {tail}"))
        );
    }
}

#[test]
fn unknown_forms_are_errors() {
    // Строка 1 — include!, поэтому объявление начинается со строки 2.
    refused(
        "pub static X: i32 = 0;",
        "src/lib.rs:2: объявление `pub static`",
    );
    refused(
        "pub struct Plain {}",
        "src/lib.rs:2: объявление `pub struct`",
    );
    refused("const X: i32 = 0;", "неизвестное объявление `const`");
    refused("/* скрыто */", "неожиданный символ");
    refused(
        "#[cfg(windows)]\npub struct A {}",
        "ожидалось `repr`, есть `cfg`",
    );
    refused(
        "#[repr(C, packed)]\npub struct A {}",
        "ожидалось `)`, есть `,`",
    );
    refused("pub use other::*;", "объявление `pub use`");
    refused("use std::ffi::c_long as c_char;", "ожидалось `{`");
    refused("use other::PhantomData;", "ожидалось `std`, есть `other`");
    refused(
        "#[repr(C)]\npub struct Conn {\n    _private: [u8; 0],\n}",
        "src/lib.rs:5: ожидалось `_marker`",
    );
    refused(
        "#[repr(C)]\npub struct Conn {\n    _private: [u8; 0],\n    _marker: PhantomData<*mut u8>,\n}",
        "src/lib.rs:5: ожидалось `(`",
    );
    refused("pub const X: u64 = 0;", "тип константы `u64`, нужен `u32`");
    refused(
        "pub mod status {\n    pub const OK: u32 = 0;\n}",
        "src/lib.rs:3: тип константы `u32`, нужен `i32`",
    );
    refused("pub type NewKind = i32;", "`NewKind` не связано с модулем");
    refused("pub const X: u32 = 1 + 1;", "неожиданный символ");
    refused("pub const X: u32 = OTHER;", "не целое число");
    refused(
        "pub mod other {\n    pub const X: i32 = 0;\n}",
        "src/lib.rs:3: модуль `other`",
    );
    refused("pub type Status = u32;", "ожидалось `i32`, есть `u32`");
    refused("pub type u32 = i32;", "не CamelCase");
    let functions = |body: &str| format!("unsafe extern \"C\" {{\n    {body}\n}}");
    refused("unsafe extern \"system\" {\n}", "есть `\"system\"`");
    refused(
        &functions("#[link_name = \"x\"]"),
        "src/lib.rs:3: ожидалось `pub`",
    );
    refused(
        &functions("pub fn f(a: usize);"),
        "тип `usize` здесь не проверяется",
    );
    refused(&functions("pub fn f(a: *mut Missing);"), "тип `Missing`");
    refused(&functions("pub fn f(a: &u32);"), "неожиданный символ");
    refused(&functions("pub fn f(a: u32, ...);"), "неожиданный символ");
    refused(
        &functions("pub fn f(a: [u8; 4]);"),
        "массив допустим только как поле",
    );
    refused(
        &functions("pub fn f() -> c_void;"),
        "тип `c_void` здесь не проверяется",
    );
    refused(&functions("pub fn f(a: u32)"), "ожидалось `;`");
    refused(&functions("fn f();"), "ожидалось `pub`, есть `fn`");
    refused(
        &functions("pub unsafe fn f();"),
        "ожидалось `fn`, есть `unsafe`",
    );
    // Предусловия указателя Rust не проверит, а числа — не доказательство.
    refused(
        &functions("pub safe fn f(a: *mut c_void);"),
        "src/lib.rs:3: безопасная функция `f` принимает параметры",
    );
    refused("unsafe extern \"C\" {", "неожиданный конец файла");
    refused(INCLUDE, "ровно один include!");
}

#[test]
fn safe_functions_are_checked_like_the_others() {
    let checks = generate(
        "pub type Status = i32;\nunsafe extern \"C\" {\n    pub safe fn f() -> Status;\n    \
         pub fn g();\n}",
    );
    assert_eq!(checks.counts.functions, 2);
    for part in [
        "ABI_IS(f, xipc_status(__cdecl*)(void))",
        "lib.rs:3: f: signature",
    ] {
        assert!(checks.c.contains(part), "{part}\n{}", checks.c);
    }
}

#[test]
fn opaque_types_promise_no_auto_traits() {
    let checks = generate(
        "#[repr(C)]\npub struct Dispatch {\n    _private: [u8; 0],\n    \
         _marker: PhantomData<(*mut u8, PhantomPinned)>,\n}",
    );
    for name in ["Send", "Sync", "Unpin"] {
        let part = format!("no_auto_trait!(Dispatch: {name});");
        assert!(checks.rust.contains(&part), "{part}\n{}", checks.rust);
    }
    // Размер неполного типа C не спросить, только указателя на него.
    assert!(checks.c.contains("sizeof(xipc_dispatch_server*) == 8"));
    assert!(!checks.c.contains("sizeof(xipc_dispatch_server)"));
}
