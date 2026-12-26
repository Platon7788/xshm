//! Проверка C ABI, созданная из текста `src/lib.rs`.
//!
//! Разбор намеренно строгий: он знает только формы, которые есть в файле.
//! Любая другая — ошибка с номером строки, потому что пропущенное объявление
//! осталось бы непроверенным. Раскладка `repr(C)` считается здесь один раз, а
//! числа проверяют обе стороны: rustc и компилятор C.
//!
//! Пределы. MSVC считает разные перечисления одним типом: `Status` на месте
//! `DisconnectReason` не заметен, но двоичный вид у них одинаков. Тип C не
//! содержит имён параметров, поэтому перестановка однотипных (`slot` и `len`)
//! не видна. На x86 не видна замена `uint32_t` на `size_t`: там это один тип.
//! На x64 не видно `__stdcall`: соглашение вызова одно. Каждый из двух случаев
//! ловит другая цель, поэтому изменение ядра проверяют сборкой обеих. Новые
//! функции C не мешают сборке намеренно: Rust объявляет только нужные.

use std::collections::BTreeMap;
use std::fmt::Write;

/// Число разобранных объявлений каждого вида.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub constants: usize,
    pub enums: usize,
    pub opaque: usize,
    pub structs: usize,
    pub fields: usize,
    pub callbacks: usize,
    pub functions: usize,
}

/// Закреплённый состав `src/lib.rs`. Удалённое объявление C не заметит: там
/// функций больше, чем нужно Rust. Менять вместе с `src/lib.rs`.
pub const EXPECTED: Counts = Counts {
    constants: 62,
    enums: 9,
    opaque: 6,
    structs: 12,
    fields: 54,
    callbacks: 1,
    functions: 70,
};

/// Проверки для компилятора C и для rustc.
#[derive(Debug)]
pub struct Checks {
    pub c: String,
    /// Для заголовков, прочитанных без выравнивания полей.
    pub packed: String,
    pub rust: String,
    pub counts: Counts,
}

/// Байтовые массивы Rust, которые в C объявлены как `char[]`.
const CHAR_ARRAYS: [(&str, &str); 1] = [("Registration", "name")];

/// Перечисление, модуль с его кодами и номер имени из [`c_constants`].
const ENUM_CODES: [(&str, &str, usize); 9] = [
    ("Status", "status", 0),
    ("DisconnectReason", "reason", 0),
    ("SecurityKind", "security", 0),
    ("MultiEventKind", "event", 0),
    ("DispatchEventKind", "event", 1),
    ("Trust", "trust", 0),
    ("WhenFull", "when_full", 0),
    ("AdmitVerdict", "verdict", 0),
    ("ServerKind", "server_kind", 0),
];

const FFI_USE: &str = "ffi :: { c_char , c_void } ;";
const MARKER_USE: &str = "marker :: { PhantomData , PhantomPinned } ;";
/// Непрозрачный тип C целиком: маркер снимает Send, Sync и Unpin.
const OPAQUE_BODY: &str =
    "_private : [ u8 ; 0 ] , _marker : PhantomData < ( * mut u8 , PhantomPinned ) > , }";
/// Не компилируется, если у типа есть автотрейт: тогда подходят обе реализации
/// и вывод `_` неоднозначен.
const NO_AUTO_TRAIT: &str = "macro_rules! no_auto_trait {
    ($name:ident: $auto:ident) => {
        const _: () = {
            trait Ambiguous<Marker> {
                const CHECKED: () = ();
            }
            impl<T> Ambiguous<()> for T {}
            impl<T: $auto> Ambiguous<u8> for T {}
            <$name as Ambiguous<_>>::CHECKED
        };
    };
}
";
const LAYOUT_INCLUDE: &str =
    r#"include ! ( concat ! ( env ! ( "OUT_DIR" ) , "/abi_layout.rs" ) ) ;"#;

type Result<T> = std::result::Result<T, String>;

fn error<T>(line: usize, text: impl std::fmt::Display) -> Result<T> {
    Err(format!("src/lib.rs:{line}: {text}"))
}

#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    text: &'a str,
    line: usize,
}

fn tokenize(source: &str) -> Result<Vec<Token<'_>>> {
    let mut tokens = Vec::new();
    for (index, full) in source.lines().enumerate() {
        let line = index + 1;
        let mut rest = full.trim_start();
        while !rest.is_empty() && !rest.starts_with("//") {
            let word = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            let length = if word > 0 {
                word
            } else if rest.starts_with("::") || rest.starts_with("->") {
                2
            } else if let Some(tail) = rest.strip_prefix('"') {
                match tail.find(['"', '\\']) {
                    Some(end) if tail[end..].starts_with('"') => end + 2,
                    _ => return error(line, "неподдерживаемая строка"),
                }
            } else if rest.starts_with(|c| "{}()[]<>,;:=*#!".contains(c)) {
                1
            } else {
                return error(line, format_args!("неожиданный символ в `{rest}`"));
            };
            let (text, tail) = rest.split_at(length);
            tokens.push(Token { text, line });
            rest = tail.trim_start();
        }
    }
    Ok(tokens)
}

#[derive(Debug)]
enum Type<'a> {
    Name(Token<'a>),
    Pointer { constant: bool, target: Box<Self> },
    Array { item: Token<'a>, length: usize },
    Optional(Token<'a>),
}

#[derive(Debug)]
struct Signature<'a> {
    parameters: Vec<Type<'a>>,
    result: Option<Type<'a>>,
}

#[derive(Debug)]
struct Field<'a> {
    name: Token<'a>,
    kind: Type<'a>,
}

#[derive(Debug, Default)]
struct Declarations<'a> {
    /// Модуль (пустой для корня), имя и значение.
    constants: Vec<(&'a str, Token<'a>, u64)>,
    enums: Vec<Token<'a>>,
    opaque: Vec<Token<'a>>,
    structs: BTreeMap<&'a str, (usize, Vec<Field<'a>>)>,
    callbacks: Vec<(Token<'a>, Signature<'a>)>,
    functions: Vec<(Token<'a>, Signature<'a>)>,
    layout_includes: usize,
}

struct Parser<'a> {
    tokens: Vec<Token<'a>>,
    position: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &'a str {
        self.tokens.get(self.position).map_or("", |t| t.text)
    }

    fn next(&mut self) -> Result<Token<'a>> {
        let token = self.tokens.get(self.position).copied();
        self.position += 1;
        token.ok_or_else(|| "src/lib.rs: неожиданный конец файла".to_owned())
    }

    fn accept(&mut self, text: &str) -> bool {
        let found = self.peek() == text;
        self.position += usize::from(found);
        found
    }

    /// Точная последовательность лексем, разделённых пробелом.
    fn expect(&mut self, sequence: &str) -> Result<()> {
        for text in sequence.split(' ') {
            let token = self.next()?;
            if token.text != text {
                let found = token.text;
                return error(
                    token.line,
                    format_args!("ожидалось `{text}`, есть `{found}`"),
                );
            }
        }
        Ok(())
    }

    fn identifier(&mut self) -> Result<Token<'a>> {
        let token = self.next()?;
        if token
            .text
            .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        {
            Ok(token)
        } else {
            error(
                token.line,
                format_args!("ожидалось имя, есть `{}`", token.text),
            )
        }
    }

    /// Имя типа Rust. Заглавная буква не даёт перекрыть `u32` или `bool`.
    fn type_name(&mut self) -> Result<Token<'a>> {
        let token = self.identifier()?;
        if token.text.starts_with(|c: char| c.is_ascii_uppercase()) {
            Ok(token)
        } else {
            error(
                token.line,
                format_args!("имя типа `{}` не CamelCase", token.text),
            )
        }
    }

    fn number(&mut self) -> Result<u64> {
        let token = self.next()?;
        let digits = token.text.replace('_', "");
        let value = match digits.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16),
            None => digits.parse(),
        };
        value.or_else(|_| {
            error(
                token.line,
                format_args!("`{}` — не целое число", token.text),
            )
        })
    }

    fn declarations(mut self) -> Result<Declarations<'a>> {
        let mut found = Declarations::default();
        while self.position < self.tokens.len() {
            let start = self.tokens[self.position];
            match start.text {
                "use" => {
                    self.expect("use std ::")?;
                    let marker = self.peek() == "marker";
                    self.expect(if marker { MARKER_USE } else { FFI_USE })?;
                }
                "include" => {
                    self.expect(LAYOUT_INCLUDE)?;
                    found.layout_includes += 1;
                }
                "#" => self.structure(&mut found)?,
                "unsafe" => {
                    self.expect(r#"unsafe extern "C" {"#)?;
                    while !self.accept("}") {
                        self.expect("pub")?;
                        let safe = self.accept("safe");
                        self.expect("fn")?;
                        let name = self.identifier()?;
                        let signature = self.signature(true)?;
                        if safe && !signature.parameters.is_empty() {
                            let text = format!(
                                "безопасная функция `{}` принимает параметры: их \
                                 предусловия здесь не проверяются",
                                name.text
                            );
                            return error(name.line, text);
                        }
                        self.expect(";")?;
                        found.functions.push((name, signature));
                    }
                }
                "pub" => {
                    self.expect("pub")?;
                    match self.peek() {
                        "const" => self.constant("", &mut found)?,
                        "mod" => {
                            self.expect("mod")?;
                            let module = self.identifier()?.text;
                            self.expect("{")?;
                            while !self.accept("}") {
                                self.expect("pub")?;
                                self.constant(module, &mut found)?;
                            }
                        }
                        "type" => self.alias(&mut found)?,
                        other => {
                            let text = format!("объявление `pub {other}` не проверяется");
                            return error(start.line, text);
                        }
                    }
                }
                other => {
                    return error(start.line, format_args!("неизвестное объявление `{other}`"));
                }
            }
        }
        Ok(found)
    }

    fn constant(&mut self, module: &'a str, found: &mut Declarations<'a>) -> Result<()> {
        self.expect("const")?;
        let name = self.identifier()?;
        self.expect(":")?;
        let kind = self.next()?;
        // Коды перечислений C — int, пределы и маски — uint32_t.
        let expected = if matches!(module, "" | "ready") {
            "u32"
        } else {
            "i32"
        };
        if kind.text != expected {
            let text = format!("тип константы `{}`, нужен `{expected}`", kind.text);
            return error(kind.line, text);
        }
        self.expect("=")?;
        let value = self.number()?;
        self.expect(";")?;
        found.constants.push((module, name, value));
        Ok(())
    }

    fn alias(&mut self, found: &mut Declarations<'a>) -> Result<()> {
        self.expect("type")?;
        let name = self.type_name()?;
        self.expect("=")?;
        if self.peek() == "unsafe" {
            self.expect(r#"unsafe extern "C" fn"#)?;
            let signature = self.signature(false)?;
            found.callbacks.push((name, signature));
        } else {
            self.expect("i32")?;
            found.enums.push(name);
        }
        self.expect(";")
    }

    fn structure(&mut self, found: &mut Declarations<'a>) -> Result<()> {
        self.expect("# [ repr ( C ) ]")?;
        if self.accept("#") {
            self.expect("[ derive (")?;
            while !self.accept(")") {
                self.identifier()?;
                if !self.accept(",") && self.peek() != ")" {
                    return self.expect(")");
                }
            }
            self.expect("]")?;
        }
        self.expect("pub struct")?;
        let name = self.type_name()?;
        self.expect("{")?;
        if self.peek() == "_private" {
            self.expect(OPAQUE_BODY)?;
            found.opaque.push(name);
            return Ok(());
        }
        let mut fields = Vec::new();
        while !self.accept("}") {
            self.expect("pub")?;
            let name = self.identifier()?;
            self.expect(":")?;
            let kind = self.parse_type()?;
            fields.push(Field { name, kind });
            self.expect(",")?;
        }
        found.structs.insert(name.text, (name.line, fields));
        Ok(())
    }

    fn signature(&mut self, named: bool) -> Result<Signature<'a>> {
        let mut parameters = Vec::new();
        self.expect("(")?;
        while !self.accept(")") {
            if named {
                self.identifier()?;
                self.expect(":")?;
            }
            parameters.push(self.parse_type()?);
            if !self.accept(",") && self.peek() != ")" {
                self.expect(")")?;
            }
        }
        let result = if self.accept("->") {
            Some(self.parse_type()?)
        } else {
            None
        };
        Ok(Signature { parameters, result })
    }

    fn parse_type(&mut self) -> Result<Type<'a>> {
        if self.accept("*") {
            let constant = self.accept("const");
            if !constant {
                self.expect("mut")?;
            }
            let target = Box::new(self.parse_type()?);
            return Ok(Type::Pointer { constant, target });
        }
        if self.accept("[") {
            let item = self.identifier()?;
            self.expect(";")?;
            let length = usize::try_from(self.number()?).map_err(|e| e.to_string())?;
            self.expect("]")?;
            return Ok(Type::Array { item, length });
        }
        let name = self.identifier()?;
        if name.text == "Option" {
            self.expect("<")?;
            let target = self.type_name()?;
            self.expect(">")?;
            return Ok(Type::Optional(target));
        }
        Ok(Type::Name(name))
    }
}

/// Размер и выравнивание.
type Layout = (usize, usize);

/// Скаляры, допустимые по значению. Выравнивание равно размеру: в структурах
/// MSVC выравнивает `uint64_t` на 8 и на x86.
fn scalar(name: &str) -> Option<(&'static str, usize)> {
    Some(match name {
        "bool" => ("bool", 1),
        "u8" => ("uint8_t", 1),
        "u16" => ("uint16_t", 2),
        "u32" => ("uint32_t", 4),
        "u64" => ("uint64_t", 8),
        "i32" => ("int32_t", 4),
        _ => return None,
    })
}

/// `DispatchOptions` → `xipc_dispatch_options`. Два имени в Rust короче, чем в C.
fn c_name(rust: &str) -> String {
    match rust {
        "Dispatch" => return "xipc_dispatch_server".to_owned(),
        "Trust" => return "xipc_server_trust".to_owned(),
        _ => {}
    }
    let mut name = "xipc".to_owned();
    for symbol in rust.chars() {
        if symbol.is_ascii_uppercase() {
            name.push('_');
        }
        name.push(symbol.to_ascii_lowercase());
    }
    name
}

/// Имена констант C. Виды событий Multi и Dispatch — разные перечисления C.
fn c_constants(module: &str, name: &str) -> Option<Vec<String>> {
    Some(match module {
        "" => vec![format!("XIPC_{name}")],
        "status" if name == "OK" => vec!["XIPC_OK".to_owned()],
        "status" => vec![format!("XIPC_E_{name}")],
        "reason" => vec![format!("XIPC_DISC_{name}")],
        "security" => vec![format!("XIPC_SECURITY_{name}")],
        "ready" => vec![format!("XIPC_READY_{name}")],
        "trust" => vec![format!("XIPC_TRUST_{name}")],
        "when_full" => vec![format!("XIPC_WHEN_FULL_{name}")],
        "server_kind" => vec![format!("XIPC_SERVER_{name}")],
        // Общей приставки в C нет: XIPC_ADMIT_ERROR, но XIPC_ADMIT и XIPC_REJECT.
        "verdict" if name == "ERROR" => vec!["XIPC_ADMIT_ERROR".to_owned()],
        "verdict" => vec![format!("XIPC_{name}")],
        "event" => {
            let client = matches!(name, "CONNECT" | "DISCONNECT");
            let prefix = if client { "CLIENT_" } else { "" };
            vec![
                format!("XIPC_MEV_{name}"),
                format!("XIPC_DEV_{prefix}{name}"),
            ]
        }
        _ => return None,
    })
}

impl<'a> Declarations<'a> {
    fn is(list: &[Token<'_>], name: &str) -> bool {
        list.iter().any(|t| t.text == name)
    }

    fn is_callback(&self, name: &str) -> bool {
        self.callbacks.iter().any(|(t, _)| t.text == name)
    }

    /// Тип C. `pointee` — цель указателя: там допустимы и неполные типы.
    fn c_type(&self, kind: &Type<'a>, pointee: bool) -> Result<String> {
        match kind {
            Type::Pointer { constant, target } => {
                let target = self.c_type(target, true)?;
                let suffix = if *constant { " const*" } else { "*" };
                Ok(target + suffix)
            }
            Type::Name(name) => match name.text {
                "c_void" if pointee => Ok("void".to_owned()),
                "c_char" if pointee => Ok("char".to_owned()),
                text => {
                    if let Some((c, _)) = scalar(text) {
                        return Ok(c.to_owned());
                    }
                    let complete = self.structs.contains_key(text) || Self::is(&self.enums, text);
                    if complete || pointee && Self::is(&self.opaque, text) {
                        return Ok(c_name(text));
                    }
                    error(name.line, format_args!("тип `{text}` здесь не проверяется"))
                }
            },
            Type::Optional(name) if self.is_callback(name.text) => Ok(c_name(name.text)),
            Type::Optional(name) => error(
                name.line,
                format_args!("Option<{}> — не обратный вызов", name.text),
            ),
            Type::Array { item, .. } => error(item.line, "массив допустим только как поле"),
        }
    }

    fn c_signature(&self, signature: &Signature<'a>) -> Result<String> {
        let result = match &signature.result {
            Some(kind) => self.c_type(kind, false)?,
            None => "void".to_owned(),
        };
        let parameters: Vec<_> = signature
            .parameters
            .iter()
            .map(|kind| self.c_type(kind, false))
            .collect::<Result<_>>()?;
        let parameters = if parameters.is_empty() {
            "void".to_owned()
        } else {
            parameters.join(", ")
        };
        // Соглашение указано явно: /Gz или /Gr в CL меняют его в заголовках.
        Ok(format!("{result}(__cdecl*)({parameters})"))
    }

    fn layout(&self, kind: &Type<'a>, pointer: usize, depth: usize) -> Result<Layout> {
        let name = match kind {
            Type::Pointer { .. } | Type::Optional(_) => return Ok((pointer, pointer)),
            Type::Array { item, length } => {
                return match scalar(item.text) {
                    Some((_, size)) => Ok((size * length, size)),
                    None => error(item.line, format_args!("массив `{}`", item.text)),
                };
            }
            Type::Name(name) => name,
        };
        if let Some((_, size)) = scalar(name.text) {
            return Ok((size, size));
        }
        if Self::is(&self.enums, name.text) {
            return Ok((4, 4));
        }
        match self.structs.get(name.text) {
            Some(_) if depth == 0 => error(name.line, "слишком глубокая вложенность структур"),
            Some((_, fields)) => Ok(self.offsets(fields, pointer, depth - 1)?.1),
            None => error(
                name.line,
                format_args!("раскладка `{}` неизвестна", name.text),
            ),
        }
    }

    /// Размер без промежутков выравнивания, в том числе во вложенных структурах.
    fn packed_size(&self, kind: &Type<'a>, pointer: usize) -> Result<usize> {
        match kind {
            Type::Name(name) if self.structs.contains_key(name.text) => {
                let (_, fields) = &self.structs[name.text];
                fields
                    .iter()
                    .map(|f| self.packed_size(&f.kind, pointer))
                    .sum()
            }
            kind => Ok(self.layout(kind, pointer, 0)?.0),
        }
    }

    /// Смещения полей и раскладка структуры по правилам `repr(C)`.
    fn offsets(
        &self,
        fields: &[Field<'a>],
        pointer: usize,
        depth: usize,
    ) -> Result<(Vec<usize>, Layout)> {
        let (mut offsets, mut end, mut align) = (Vec::new(), 0_usize, 1);
        for field in fields {
            let (size, field_align) = self.layout(&field.kind, pointer, depth)?;
            let offset = end.next_multiple_of(field_align);
            offsets.push(offset);
            end = offset + size;
            align = align.max(field_align);
        }
        Ok((offsets, (end.next_multiple_of(align), align)))
    }
}

/// Создать проверки для указателей размером `pointer` байт.
///
/// Сообщения C только ASCII: вывод cl.exe идёт в кодовой странице системы.
pub fn generate(source: &str, pointer: usize) -> Result<Checks> {
    let parser = Parser {
        tokens: tokenize(source)?,
        position: 0,
    };
    let found = parser.declarations()?;
    if found.layout_includes != 1 {
        return Err("src/lib.rs: нужен ровно один include! файла abi_layout.rs".to_owned());
    }
    let mut c = String::from(
        "// Generated from src/lib.rs by build/abi.rs.\n\
         #define ABI_IS(object, type) _Generic(&(object), type: 1, default: 0)\n",
    );
    let mut packed = String::from("// Generated from src/lib.rs by build/abi.rs.\n");
    let mut rust = String::from(NO_AUTO_TRAIT);
    let mut check = |condition: String, line: usize, text: String| {
        // Запись в String не возвращает ошибок.
        let _ = writeln!(c, "_Static_assert({condition}, \"lib.rs:{line}: {text}\");");
    };

    for (module, name, value) in &found.constants {
        let Some(constants) = c_constants(module, name.text) else {
            return error(name.line, format_args!("модуль `{module}` не связан с C"));
        };
        for constant in constants {
            let text = format!("{constant} is not {value} in C");
            check(
                format!("(long long)({constant}) == {value}ll"),
                name.line,
                text,
            );
        }
    }
    for name in &found.enums {
        let c = c_name(name.text);
        let condition = format!("sizeof({c}) == 4 && ({c})-1 < 0");
        check(
            condition,
            name.line,
            format!("{c} is not a 32-bit signed enum"),
        );
    }
    for name in &found.opaque {
        let c = c_name(name.text);
        // Через указатель: Multi, Dispatch, Beacon и ServerWatch в C — неполные
        // типы, размера у них нет.
        check(
            format!("sizeof({c}*) == {pointer}"),
            name.line,
            format!("{c} is missing"),
        );
        for auto in ["Send", "Sync", "Unpin"] {
            let _ = writeln!(rust, "no_auto_trait!({}: {auto});", name.text);
        }
    }
    for (name, (line, fields)) in &found.structs {
        let c = c_name(name);
        let (offsets, (size, align)) = found.offsets(fields, pointer, 8)?;
        let condition = format!("sizeof({c}) == {size} && _Alignof({c}) == {align}");
        let text = format!("{c}: size is not {size} or alignment is not {align} in C");
        check(condition, *line, text);
        // Поле C, попавшее в промежуток, не меняет ни размера, ни смещений.
        let sizes = fields.iter().map(|f| found.packed_size(&f.kind, pointer));
        let bytes: usize = sizes.sum::<Result<_>>()?;
        let _ = writeln!(
            packed,
            "_Static_assert(sizeof({c}) == {bytes}, \"lib.rs:{line}: {c}: \
             fields do not take {bytes} bytes in C, a field was added or removed\");"
        );
        let _ = writeln!(
            rust,
            "const _: () = assert!(size_of::<{name}>() == {size} && align_of::<{name}>() == {align});"
        );
        for (field, offset) in fields.iter().zip(offsets) {
            let (field_name, line) = (field.name.text, field.name.line);
            let kind = match &field.kind {
                Type::Array { item, length } => {
                    let item = match scalar(item.text) {
                        _ if CHAR_ARRAYS.contains(&(name, field_name)) => "char",
                        Some((c, _)) => c,
                        None => return error(line, "неизвестный элемент массива"),
                    };
                    format!("{item}(*)[{length}]")
                }
                kind => found.c_type(kind, false)? + "*",
            };
            check(
                format!("offsetof({c}, {field_name}) == {offset}"),
                line,
                format!("{c}.{field_name}: offset is not {offset} in C"),
            );
            check(
                format!("ABI_IS((({c}*)0)->{field_name}, {kind})"),
                line,
                format!("{c}.{field_name}: type differs from C"),
            );
            let _ = writeln!(
                rust,
                "const _: () = assert!(std::mem::offset_of!({name}, {field_name}) == {offset});"
            );
        }
    }
    for (name, signature) in &found.callbacks {
        let c = c_name(name.text);
        let kind = found.c_signature(signature)?;
        let condition = format!("_Generic(({c})0, {kind}: 1, default: 0)");
        check(
            condition,
            name.line,
            format!("{c}: signature differs from C"),
        );
    }
    for (name, signature) in &found.functions {
        let kind = found.c_signature(signature)?;
        let text = format!("{}: signature differs from C", name.text);
        check(format!("ABI_IS({}, {kind})", name.text), name.line, text);
    }
    // Без default: новый код C обязан остановить сборку, а не дойти до Rust.
    c.push_str("#pragma warning(error: 4062)\n");
    for name in &found.enums {
        let codes = ENUM_CODES.iter().find(|codes| codes.0 == name.text);
        let Some(&(_, module, index)) = codes else {
            let text = format!("перечисление `{}` не связано с модулем кодов", name.text);
            return error(name.line, text);
        };
        let kind = c_name(name.text);
        let _ = writeln!(c, "int abi_known_{kind}({kind} code) {{ switch (code) {{");
        for (from, constant, _) in &found.constants {
            if *from == module {
                let names = c_constants(module, constant.text).unwrap_or_default();
                let _ = writeln!(c, "case {}:", names[index]);
            }
        }
        c.push_str("return 1; } return 0; }\n");
    }
    let counts = Counts {
        constants: found.constants.len(),
        enums: found.enums.len(),
        opaque: found.opaque.len(),
        structs: found.structs.len(),
        fields: found.structs.values().map(|(_, fields)| fields.len()).sum(),
        callbacks: found.callbacks.len(),
        functions: found.functions.len(),
    };
    Ok(Checks {
        c,
        packed,
        rust,
        counts,
    })
}

/// Сверить состав файла с закреплённым.
pub fn check_counts(found: Counts) -> Result<()> {
    if found == EXPECTED {
        return Ok(());
    }
    Err(format!(
        "состав src/lib.rs изменился: найдено {found:?}, закреплено {EXPECTED:?}. \
         Верните пропавшее объявление либо обновите EXPECTED в build/abi.rs"
    ))
}
