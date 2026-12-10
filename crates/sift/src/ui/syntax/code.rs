//! Layer 2: shared table-driven zero-dependency O(N) byte scanner covering
//! major code languages (SQL, C#, TypeScript/JavaScript, Python, Java, Rust,
//! Go, Bash/Shell, PowerShell).

use super::{TokenBuf, TokenKind, next_char_boundary};

#[derive(Clone, Copy)]
pub(super) enum SingleQuoteMode {
    /// Full single-quoted string with `\` escapes (TS/JS, Python).
    EscapedString,
    /// Literal single-quoted string with no escapes (POSIX/Bash shell).
    LiteralString,
    /// Single-quoted string with doubled `''` escape (SQL, PowerShell).
    DoubledString,
    /// Character literal `'a'`, `'\n'` (C#, Java, Go).
    CharLiteral,
    /// Rust character literal `'a'` or lifetime `'static` / `'a`.
    RustCharOrLifetime,
}

pub(super) struct CodeLangSpec {
    pub case_insensitive: bool,
    pub line_comment: &'static [u8],
    pub block_comment: Option<(&'static [u8], &'static [u8])>,
    pub nested_block_comments: bool,
    pub double_quote: bool,
    pub single_quote: SingleQuoteMode,
    pub backtick_string: bool,
    pub backtick_escapes: bool,
    pub triple_quotes: bool,
    pub rust_raw_strings: bool,
    pub csharp_prefixed_strings: bool,
    pub python_string_prefixes: bool,
    pub sql_features: bool,
    pub hash_directives: bool,
    pub at_annotations: bool,
    pub dollar_vars: bool,
    pub powershell_features: bool,
    pub pascal_case_types: bool,
    pub rust_macros: bool,
    /// Sorted ascending (uppercase when `case_insensitive` is true).
    pub keywords: &'static [&'static str],
    /// Sorted ascending (uppercase when `case_insensitive` is true).
    pub types: &'static [&'static str],
    /// Sorted ascending (uppercase when `case_insensitive` is true).
    pub booleans: &'static [&'static str],
    /// Sorted ascending (uppercase when `case_insensitive` is true).
    pub nulls: &'static [&'static str],
}

pub(super) const SQL_SPEC: CodeLangSpec = CodeLangSpec {
    case_insensitive: true,
    line_comment: b"--",
    block_comment: Some((b"/*", b"*/")),
    nested_block_comments: false,
    double_quote: true,
    single_quote: SingleQuoteMode::DoubledString,
    backtick_string: false,
    backtick_escapes: false,
    triple_quotes: false,
    rust_raw_strings: false,
    csharp_prefixed_strings: false,
    python_string_prefixes: false,
    sql_features: true,
    hash_directives: false,
    at_annotations: true,
    dollar_vars: false,
    powershell_features: false,
    pascal_case_types: false,
    rust_macros: false,
    keywords: &[
        "ALL",
        "ALTER",
        "AND",
        "AS",
        "ASC",
        "AVG",
        "BEGIN",
        "BETWEEN",
        "BY",
        "CASE",
        "CAST",
        "COALESCE",
        "COMMIT",
        "CONVERT",
        "COUNT",
        "CREATE",
        "DECLARE",
        "DELETE",
        "DESC",
        "DISTINCT",
        "DROP",
        "ELSE",
        "END",
        "ESCAPE",
        "EXEC",
        "EXECUTE",
        "EXISTS",
        "FROM",
        "GROUP",
        "HAVING",
        "IF",
        "IN",
        "INDEX",
        "INNER",
        "INSERT",
        "INTO",
        "IS",
        "ISNULL",
        "JOIN",
        "LEFT",
        "LIKE",
        "LIMIT",
        "MAX",
        "MIN",
        "NEWID",
        "NOT",
        "OFFSET",
        "ON",
        "OR",
        "ORDER",
        "OUTER",
        "OVER",
        "PARTITION",
        "REMOVE",
        "RETURN",
        "RIGHT",
        "ROLLBACK",
        "SELECT",
        "SET",
        "SUM",
        "TABLE",
        "THEN",
        "TOP",
        "UNION",
        "UPDATE",
        "VALUES",
        "VIEW",
        "WHEN",
        "WHERE",
        "WITH",
    ],
    types: &[
        "BIGINT",
        "BIT",
        "CHAR",
        "DATE",
        "DATETIME",
        "DATETIME2",
        "DECIMAL",
        "FLOAT",
        "INT",
        "NCHAR",
        "NUMERIC",
        "NVARCHAR",
        "SMALLINT",
        "TEXT",
        "UNIQUEIDENTIFIER",
        "VARBINARY",
        "VARCHAR",
    ],
    booleans: &["FALSE", "TRUE"],
    nulls: &["NULL"],
};

pub(super) const CSHARP_SPEC: CodeLangSpec = CodeLangSpec {
    case_insensitive: false,
    line_comment: b"//",
    block_comment: Some((b"/*", b"*/")),
    nested_block_comments: false,
    double_quote: true,
    single_quote: SingleQuoteMode::CharLiteral,
    backtick_string: false,
    backtick_escapes: false,
    triple_quotes: true,
    rust_raw_strings: false,
    csharp_prefixed_strings: true,
    python_string_prefixes: false,
    sql_features: false,
    hash_directives: true,
    at_annotations: false,
    dollar_vars: false,
    powershell_features: false,
    pascal_case_types: true,
    rust_macros: false,
    keywords: &[
        "abstract",
        "as",
        "async",
        "await",
        "base",
        "break",
        "case",
        "catch",
        "checked",
        "class",
        "const",
        "continue",
        "default",
        "delegate",
        "do",
        "else",
        "enum",
        "event",
        "explicit",
        "extern",
        "finally",
        "fixed",
        "for",
        "foreach",
        "from",
        "get",
        "goto",
        "if",
        "implicit",
        "in",
        "init",
        "interface",
        "internal",
        "is",
        "lock",
        "nameof",
        "namespace",
        "new",
        "not",
        "operator",
        "or",
        "out",
        "override",
        "params",
        "partial",
        "private",
        "protected",
        "public",
        "readonly",
        "record",
        "ref",
        "required",
        "return",
        "sealed",
        "select",
        "set",
        "sizeof",
        "stackalloc",
        "static",
        "struct",
        "switch",
        "this",
        "throw",
        "try",
        "typeof",
        "unchecked",
        "unsafe",
        "using",
        "var",
        "virtual",
        "when",
        "where",
        "while",
        "with",
        "yield",
    ],
    types: &[
        "bool", "byte", "char", "decimal", "double", "dynamic", "float", "int", "long", "nint",
        "nuint", "object", "sbyte", "short", "string", "uint", "ulong", "ushort", "void",
    ],
    booleans: &["false", "true"],
    nulls: &["null"],
};

pub(super) const TYPESCRIPT_SPEC: CodeLangSpec = CodeLangSpec {
    case_insensitive: false,
    line_comment: b"//",
    block_comment: Some((b"/*", b"*/")),
    nested_block_comments: false,
    double_quote: true,
    single_quote: SingleQuoteMode::EscapedString,
    backtick_string: true,
    backtick_escapes: true,
    triple_quotes: false,
    rust_raw_strings: false,
    csharp_prefixed_strings: false,
    python_string_prefixes: false,
    sql_features: false,
    hash_directives: false,
    at_annotations: true,
    dollar_vars: false,
    powershell_features: false,
    pascal_case_types: true,
    rust_macros: false,
    keywords: &[
        "abstract",
        "as",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "declare",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "finally",
        "for",
        "from",
        "function",
        "get",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "is",
        "keyof",
        "let",
        "module",
        "namespace",
        "new",
        "of",
        "override",
        "private",
        "protected",
        "public",
        "readonly",
        "return",
        "satisfies",
        "set",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "try",
        "type",
        "typeof",
        "var",
        "void",
        "while",
        "yield",
    ],
    types: &[
        "any", "bigint", "boolean", "never", "number", "object", "string", "symbol", "unknown",
    ],
    booleans: &["false", "true"],
    nulls: &["NaN", "null", "undefined"],
};

pub(super) const PYTHON_SPEC: CodeLangSpec = CodeLangSpec {
    case_insensitive: false,
    line_comment: b"#",
    block_comment: None,
    nested_block_comments: false,
    double_quote: true,
    single_quote: SingleQuoteMode::EscapedString,
    backtick_string: false,
    backtick_escapes: false,
    triple_quotes: true,
    rust_raw_strings: false,
    csharp_prefixed_strings: false,
    python_string_prefixes: true,
    sql_features: false,
    hash_directives: false,
    at_annotations: true,
    dollar_vars: false,
    powershell_features: false,
    pascal_case_types: true,
    rust_macros: false,
    keywords: &[
        "and", "as", "assert", "async", "await", "break", "case", "class", "continue", "def",
        "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
        "is", "lambda", "match", "nonlocal", "not", "or", "pass", "raise", "return", "try",
        "while", "with", "yield",
    ],
    types: &[
        "bool",
        "bytes",
        "cls",
        "dict",
        "float",
        "frozenset",
        "int",
        "list",
        "object",
        "self",
        "set",
        "str",
        "tuple",
    ],
    booleans: &["False", "True"],
    nulls: &["None"],
};

pub(super) const JAVA_SPEC: CodeLangSpec = CodeLangSpec {
    case_insensitive: false,
    line_comment: b"//",
    block_comment: Some((b"/*", b"*/")),
    nested_block_comments: false,
    double_quote: true,
    single_quote: SingleQuoteMode::CharLiteral,
    backtick_string: false,
    backtick_escapes: false,
    triple_quotes: true,
    rust_raw_strings: false,
    csharp_prefixed_strings: false,
    python_string_prefixes: false,
    sql_features: false,
    hash_directives: false,
    at_annotations: true,
    dollar_vars: false,
    powershell_features: false,
    pascal_case_types: true,
    rust_macros: false,
    keywords: &[
        "abstract",
        "assert",
        "break",
        "case",
        "catch",
        "class",
        "continue",
        "default",
        "do",
        "else",
        "enum",
        "extends",
        "final",
        "finally",
        "for",
        "if",
        "implements",
        "import",
        "instanceof",
        "interface",
        "native",
        "new",
        "package",
        "permits",
        "private",
        "protected",
        "public",
        "record",
        "return",
        "sealed",
        "static",
        "super",
        "switch",
        "synchronized",
        "this",
        "throw",
        "throws",
        "transient",
        "try",
        "var",
        "volatile",
        "while",
        "yield",
    ],
    types: &[
        "boolean", "byte", "char", "double", "float", "int", "long", "short", "void",
    ],
    booleans: &["false", "true"],
    nulls: &["null"],
};

pub(super) const RUST_SPEC: CodeLangSpec = CodeLangSpec {
    case_insensitive: false,
    line_comment: b"//",
    block_comment: Some((b"/*", b"*/")),
    nested_block_comments: true,
    double_quote: true,
    single_quote: SingleQuoteMode::RustCharOrLifetime,
    backtick_string: false,
    backtick_escapes: false,
    triple_quotes: false,
    rust_raw_strings: true,
    csharp_prefixed_strings: false,
    python_string_prefixes: false,
    sql_features: false,
    hash_directives: true,
    at_annotations: false,
    dollar_vars: false,
    powershell_features: false,
    pascal_case_types: true,
    rust_macros: true,
    keywords: &[
        "as",
        "async",
        "await",
        "break",
        "const",
        "continue",
        "crate",
        "dyn",
        "else",
        "enum",
        "extern",
        "fn",
        "for",
        "if",
        "impl",
        "in",
        "let",
        "loop",
        "macro_rules",
        "match",
        "mod",
        "move",
        "mut",
        "pub",
        "ref",
        "return",
        "self",
        "static",
        "struct",
        "super",
        "trait",
        "type",
        "unsafe",
        "use",
        "where",
        "while",
    ],
    types: &[
        "Self", "bool", "char", "f32", "f64", "i128", "i16", "i32", "i64", "i8", "isize", "str",
        "u128", "u16", "u32", "u64", "u8", "usize",
    ],
    booleans: &["false", "true"],
    nulls: &["None"],
};

pub(super) const GO_SPEC: CodeLangSpec = CodeLangSpec {
    case_insensitive: false,
    line_comment: b"//",
    block_comment: Some((b"/*", b"*/")),
    nested_block_comments: false,
    double_quote: true,
    single_quote: SingleQuoteMode::CharLiteral,
    backtick_string: true,
    backtick_escapes: false,
    triple_quotes: false,
    rust_raw_strings: false,
    csharp_prefixed_strings: false,
    python_string_prefixes: false,
    sql_features: false,
    hash_directives: false,
    at_annotations: false,
    dollar_vars: false,
    powershell_features: false,
    pascal_case_types: true,
    rust_macros: false,
    keywords: &[
        "break",
        "case",
        "chan",
        "const",
        "continue",
        "default",
        "defer",
        "else",
        "fallthrough",
        "for",
        "func",
        "go",
        "goto",
        "if",
        "import",
        "interface",
        "map",
        "package",
        "range",
        "return",
        "select",
        "struct",
        "switch",
        "type",
        "var",
    ],
    types: &[
        "any",
        "bool",
        "byte",
        "comparable",
        "complex128",
        "complex64",
        "error",
        "float32",
        "float64",
        "int",
        "int16",
        "int32",
        "int64",
        "int8",
        "rune",
        "string",
        "uint",
        "uint16",
        "uint32",
        "uint64",
        "uint8",
        "uintptr",
    ],
    booleans: &["false", "true"],
    nulls: &["iota", "nil"],
};

pub(super) const SHELL_SPEC: CodeLangSpec = CodeLangSpec {
    case_insensitive: false,
    line_comment: b"#",
    block_comment: None,
    nested_block_comments: false,
    double_quote: true,
    single_quote: SingleQuoteMode::LiteralString,
    backtick_string: true,
    backtick_escapes: true,
    triple_quotes: false,
    rust_raw_strings: false,
    csharp_prefixed_strings: false,
    python_string_prefixes: false,
    sql_features: false,
    hash_directives: true,
    at_annotations: false,
    dollar_vars: true,
    powershell_features: false,
    pascal_case_types: false,
    rust_macros: false,
    keywords: &[
        "case", "declare", "do", "done", "elif", "else", "esac", "eval", "exec", "exit", "export",
        "fi", "for", "function", "if", "in", "local", "readonly", "return", "select", "set",
        "shift", "source", "then", "time", "trap", "typeset", "unset", "until", "while",
    ],
    types: &[],
    booleans: &["false", "true"],
    nulls: &[],
};

pub(super) const POWERSHELL_SPEC: CodeLangSpec = CodeLangSpec {
    case_insensitive: true,
    line_comment: b"#",
    block_comment: Some((b"<#", b"#>")),
    nested_block_comments: false,
    double_quote: true,
    single_quote: SingleQuoteMode::DoubledString,
    backtick_string: false,
    backtick_escapes: false,
    triple_quotes: false,
    rust_raw_strings: false,
    csharp_prefixed_strings: false,
    python_string_prefixes: false,
    sql_features: false,
    hash_directives: false,
    at_annotations: false,
    dollar_vars: true,
    powershell_features: true,
    pascal_case_types: false,
    rust_macros: false,
    keywords: &[
        "BEGIN", "BREAK", "CATCH", "CLASS", "CONTINUE", "DATA", "DO", "ELSE", "ELSEIF", "END",
        "ENUM", "EXIT", "FILTER", "FINALLY", "FOR", "FOREACH", "FUNCTION", "IF", "IN", "PARAM",
        "PROCESS", "RETURN", "SWITCH", "THROW", "TRAP", "TRY", "UNTIL", "USING", "WHILE",
        "WORKFLOW",
    ],
    types: &[
        "BOOL",
        "DATETIME",
        "DECIMAL",
        "DOUBLE",
        "HASHTABLE",
        "INT",
        "LONG",
        "OBJECT",
        "STRING",
        "VOID",
    ],
    booleans: &["FALSE", "TRUE"],
    nulls: &["NULL"],
};

pub(super) const POWERSHELL_OPS: &[&str] = &[
    "AND",
    "AS",
    "BAND",
    "BNOT",
    "BOR",
    "BXOR",
    "CCONTAINS",
    "CEQ",
    "CGE",
    "CGT",
    "CLE",
    "CLIKE",
    "CLT",
    "CMATCH",
    "CNE",
    "CONTAINS",
    "CREPLACE",
    "CSPLIT",
    "EQ",
    "GE",
    "GT",
    "IN",
    "IS",
    "ISNOT",
    "JOIN",
    "LE",
    "LIKE",
    "LT",
    "MATCH",
    "NE",
    "NOT",
    "NOTCONTAINS",
    "NOTIN",
    "NOTLIKE",
    "NOTMATCH",
    "OR",
    "REPLACE",
    "SHL",
    "SHR",
    "SPLIT",
    "XOR",
];

#[cfg(test)]
pub(super) const ALL_SPECS: [&CodeLangSpec; 9] = [
    &SQL_SPEC,
    &CSHARP_SPEC,
    &TYPESCRIPT_SPEC,
    &PYTHON_SPEC,
    &JAVA_SPEC,
    &RUST_SPEC,
    &GO_SPEC,
    &SHELL_SPEC,
    &POWERSHELL_SPEC,
];

#[allow(clippy::too_many_lines)]
pub(super) fn lex_code(text: &str, spec: &CodeLangSpec, out: &mut TokenBuf) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut sql_no_close_bracket_until = 0_usize;

    while i < len && !out.overflowed() {
        let b = bytes[i];

        // 1. Whitespace
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
            continue;
        }

        // 2. Block comments (check before line comments and operators, e.g. `<#` before `<`)
        if let Some((open, close)) = spec.block_comment
            && bytes[i..].starts_with(open)
        {
            let start = i;
            i = scan_block_comment(bytes, i, open, close, spec.nested_block_comments);
            out.push(start, i, TokenKind::Comment);
            continue;
        }

        // 3. Hash directives / shebang / Rust attributes (before `#` line comments)
        if spec.hash_directives && b == b'#' {
            if i == 0
                && bytes[i..].starts_with(b"#!")
                && !(spec.rust_macros && bytes[i..].starts_with(b"#!["))
            {
                let start = i;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                out.push(start, i, TokenKind::Directive);
                continue;
            }
            if spec.rust_macros && (bytes[i..].starts_with(b"#[") || bytes[i..].starts_with(b"#!["))
            {
                let start = i;
                i = scan_balanced_brackets(bytes, i);
                out.push(start, i, TokenKind::Attribute);
                continue;
            }
            if spec.line_comment != b"#" {
                let start = i;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                out.push(start, i, TokenKind::Directive);
                continue;
            }
        }

        // 4. Line comments
        if !spec.line_comment.is_empty() && bytes[i..].starts_with(spec.line_comment) {
            let start = i;
            i += spec.line_comment.len();
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(start, i, TokenKind::Comment);
            continue;
        }

        // 5. Prefixed strings (Rust `r#"..."#` / `b"..."`, C# `@"..."` / `$"..."`, Python `f"..."`, SQL `N'...'`, PowerShell `@"..."@`)
        if let Some(end) = try_scan_prefixed_string(bytes, i, spec) {
            out.push(i, end, TokenKind::String);
            i = end;
            continue;
        }

        // 6. Double-quoted strings (including triple quotes)
        if spec.double_quote && b == b'"' {
            let start = i;
            i = if spec.triple_quotes && bytes[i..].starts_with(b"\"\"\"") {
                scan_triple_quoted(bytes, i, *b"\"\"\"")
            } else if spec.sql_features {
                // SQL double-quoted identifiers
                let end = scan_delimited(bytes, i, b'"', false, true);
                out.push(start, end, TokenKind::Attribute);
                i = end;
                continue;
            } else {
                scan_delimited(bytes, i, b'"', true, false)
            };
            out.push(start, i, TokenKind::String);
            continue;
        }

        // 7. Single-quoted strings / char literals / Rust lifetimes
        if b == b'\'' {
            let start = i;
            match spec.single_quote {
                SingleQuoteMode::EscapedString => {
                    i = if spec.triple_quotes && bytes[i..].starts_with(b"'''") {
                        scan_triple_quoted(bytes, i, *b"'''")
                    } else {
                        scan_delimited(bytes, i, b'\'', true, false)
                    };
                    out.push(start, i, TokenKind::String);
                }
                SingleQuoteMode::LiteralString => {
                    i = scan_delimited(bytes, i, b'\'', false, false);
                    out.push(start, i, TokenKind::String);
                }
                SingleQuoteMode::DoubledString => {
                    i = scan_delimited(bytes, i, b'\'', false, true);
                    out.push(start, i, TokenKind::String);
                }
                SingleQuoteMode::CharLiteral => {
                    i = scan_char_literal(bytes, i);
                    out.push(start, i, TokenKind::String);
                }
                SingleQuoteMode::RustCharOrLifetime => {
                    if let Some(end) = try_scan_rust_char(bytes, i) {
                        out.push(start, end, TokenKind::String);
                        i = end;
                    } else if i + 1 < len && is_ident_start(bytes[i + 1]) {
                        i += 2;
                        while i < len && is_ident_continue(bytes[i]) {
                            i += 1;
                        }
                        out.push(start, i, TokenKind::Attribute);
                    } else {
                        out.push(start, start + 1, TokenKind::Punctuation);
                        i += 1;
                    }
                }
            }
            continue;
        }

        // 8. Backtick template / raw strings (TS/JS, Go, Shell)
        if spec.backtick_string && b == b'`' {
            let start = i;
            i = scan_delimited(bytes, i, b'`', spec.backtick_escapes, false);
            out.push(start, i, TokenKind::String);
            continue;
        }

        // 9. SQL `[bracketed]` identifiers (monotonic guard guarantees O(N))
        if spec.sql_features && b == b'[' && i >= sql_no_close_bracket_until {
            let start = i;
            let mut j = i + 1;
            while j < len && bytes[j] != b']' && bytes[j] != b'\n' {
                j = next_char_boundary(bytes, j);
            }
            if j < len && bytes[j] == b']' {
                out.push(start, j + 1, TokenKind::Attribute);
                i = j + 1;
                continue;
            }
            sql_no_close_bracket_until = j;
        }

        // 10. `@decorator` / `@Annotation` / SQL `@param`
        if spec.at_annotations && b == b'@' && i + 1 < len && is_ident_start(bytes[i + 1]) {
            let start = i;
            i += 2;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            out.push(start, i, TokenKind::Attribute);
            continue;
        }

        // 11. `$var` / `${VAR}` (Shell, PowerShell)
        if spec.dollar_vars && b == b'$' {
            let start = i;
            if i + 1 < len && bytes[i + 1] == b'{' {
                i += 2;
                while i < len && bytes[i] != b'}' && bytes[i] != b'\n' {
                    i = next_char_boundary(bytes, i);
                }
                if i < len && bytes[i] == b'}' {
                    i += 1;
                }
                out.push(start, i, TokenKind::Attribute);
                continue;
            }
            if i + 1 < len
                && (is_ident_start(bytes[i + 1])
                    || matches!(bytes[i + 1], b'?' | b'@' | b'#' | b'*' | b'$' | b'0'..=b'9'))
            {
                i += 2;
                while i < len && (is_ident_continue(bytes[i]) || bytes[i] == b':') {
                    i += 1;
                }
                let word = &text[start + 1..i];
                let kind = if spec.powershell_features {
                    if lookup_sorted(spec.booleans, word, true) {
                        TokenKind::Boolean
                    } else if lookup_sorted(spec.nulls, word, true) {
                        TokenKind::Null
                    } else {
                        TokenKind::Attribute
                    }
                } else {
                    TokenKind::Attribute
                };
                out.push(start, i, kind);
                continue;
            }
        }

        // 12. PowerShell `-eq` / `-Path` parameters and operators
        if spec.powershell_features
            && b == b'-'
            && i + 1 < len
            && bytes[i + 1].is_ascii_alphabetic()
            && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'(' | b'\n'))
        {
            let start = i;
            i += 2;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let name = &text[start + 1..i];
            let kind = if lookup_sorted(POWERSHELL_OPS, name, true) {
                TokenKind::Keyword
            } else {
                TokenKind::Attribute
            };
            out.push(start, i, kind);
            continue;
        }

        // 13. Numbers
        if b.is_ascii_digit() {
            let start = i;
            i = scan_code_number(bytes, i);
            out.push(start, i, TokenKind::Number);
            continue;
        }

        // 14. Identifiers, keywords, types, SQL `sys.`/`user.`, Rust macros, PowerShell cmdlets
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }

            // SQL Service Bus property prefixes `sys.Label`, `user.priority`
            if spec.sql_features && i < len && bytes[i] == b'.' {
                let prefix = &text[start..i];
                if prefix.eq_ignore_ascii_case("sys") || prefix.eq_ignore_ascii_case("user") {
                    out.push(start, i, TokenKind::Attribute);
                    out.push(i, i + 1, TokenKind::Punctuation);
                    i += 1;
                    let prop_start = i;
                    while i < len && is_ident_continue(bytes[i]) {
                        i += 1;
                    }
                    out.push(prop_start, i, TokenKind::Key);
                    continue;
                }
            }

            // PowerShell `Verb-Noun` cmdlets (e.g. `Get-AzServiceBusQueue`)
            if spec.powershell_features
                && i < len
                && bytes[i] == b'-'
                && i + 1 < len
                && bytes[i + 1].is_ascii_alphabetic()
            {
                i += 1;
                while i < len && (is_ident_continue(bytes[i]) || bytes[i] == b'-') {
                    i += 1;
                }
                out.push(start, i, TokenKind::Tag);
                continue;
            }

            // Rust macro invocation `println!`, `vec!`
            if spec.rust_macros && i < len && bytes[i] == b'!' {
                out.push(start, i + 1, TokenKind::Directive);
                i += 1;
                continue;
            }

            let word = &text[start..i];
            let kind = classify_ident(word, spec);
            out.push(start, i, kind);
            continue;
        }

        // 15. Operators & punctuation
        if b.is_ascii_punctuation() {
            out.push(i, i + 1, TokenKind::Punctuation);
            i += 1;
            continue;
        }

        // 16. Any non-ASCII Unicode scalar
        let start = i;
        i = next_char_boundary(bytes, i);
        out.push(start, i, TokenKind::Plain);
    }
}

fn classify_ident(word: &str, spec: &CodeLangSpec) -> TokenKind {
    if lookup_sorted(spec.keywords, word, spec.case_insensitive) {
        return TokenKind::Keyword;
    }
    if lookup_sorted(spec.booleans, word, spec.case_insensitive) {
        return TokenKind::Boolean;
    }
    if lookup_sorted(spec.nulls, word, spec.case_insensitive) {
        return TokenKind::Null;
    }
    if lookup_sorted(spec.types, word, spec.case_insensitive) {
        return TokenKind::Type;
    }
    if spec.pascal_case_types && is_pascal_case_type(word) {
        return TokenKind::Type;
    }
    TokenKind::Plain
}

fn is_pascal_case_type(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_uppercase()
        && bytes[1..].iter().any(u8::is_ascii_lowercase)
}

fn lookup_sorted(table: &[&str], word: &str, case_insensitive: bool) -> bool {
    if table.is_empty() {
        return false;
    }
    if !case_insensitive {
        return table.binary_search(&word).is_ok();
    }
    if word.len() > 32 || !word.is_ascii() {
        return false;
    }
    let mut upper = [0_u8; 32];
    for (dst, &src) in upper.iter_mut().zip(word.as_bytes()) {
        *dst = src.to_ascii_uppercase();
    }
    let Ok(needle) = std::str::from_utf8(&upper[..word.len()]) else {
        return false;
    };
    table.binary_search(&needle).is_ok()
}

fn try_scan_prefixed_string(bytes: &[u8], i: usize, spec: &CodeLangSpec) -> Option<usize> {
    let len = bytes.len();

    // SQL Unicode string `N'...'`
    if spec.sql_features && matches!(bytes[i], b'N' | b'n') && i + 1 < len && bytes[i + 1] == b'\''
    {
        return Some(scan_delimited(bytes, i + 1, b'\'', false, true));
    }

    // PowerShell here-strings `@" ... "@` or `@' ... '@`
    if spec.powershell_features
        && bytes[i] == b'@'
        && i + 1 < len
        && matches!(bytes[i + 1], b'"' | b'\'')
    {
        let quote = bytes[i + 1];
        let close = [quote, b'@'];
        let mut j = i + 2;
        while j + 1 < len {
            if bytes[j] == close[0] && bytes[j + 1] == close[1] {
                return Some(j + 2);
            }
            j = next_char_boundary(bytes, j);
        }
        return Some(len);
    }

    // C# verbatim / interpolated strings `@"..."`, `$"..."`, `$@"..."`, `@$"..."`
    if spec.csharp_prefixed_strings && matches!(bytes[i], b'@' | b'$') {
        let mut j = i;
        let mut verbatim = false;
        while j < len && j < i + 2 && matches!(bytes[j], b'@' | b'$') {
            if bytes[j] == b'@' {
                verbatim = true;
            }
            j += 1;
        }
        if j < len && bytes[j] == b'"' {
            if bytes[j..].starts_with(b"\"\"\"") {
                return Some(scan_triple_quoted(bytes, j, *b"\"\"\""));
            }
            return Some(scan_delimited(bytes, j, b'"', !verbatim, verbatim));
        }
    }

    // Python prefixed strings `f"..."`, `r'...'`, `b"..."`, `fr"""..."""`
    if spec.python_string_prefixes
        && matches!(
            bytes[i],
            b'f' | b'F' | b'r' | b'R' | b'b' | b'B' | b'u' | b'U'
        )
    {
        let mut j = i + 1;
        if j < len
            && matches!(
                bytes[j],
                b'f' | b'F' | b'r' | b'R' | b'b' | b'B' | b'u' | b'U'
            )
        {
            j += 1;
        }
        if j < len && matches!(bytes[j], b'"' | b'\'') {
            let quote = bytes[j];
            let triple = [quote; 3];
            if bytes[j..].starts_with(&triple) {
                return Some(scan_triple_quoted(bytes, j, triple));
            }
            return Some(scan_delimited(bytes, j, quote, true, false));
        }
    }

    // Rust raw/byte strings `r"..."`, `r#"..."#`, `b"..."`, `br#"..."#`
    if spec.rust_raw_strings && matches!(bytes[i], b'r' | b'b' | b'c') {
        let mut j = i;
        let mut raw = false;
        if bytes[j] == b'b' || bytes[j] == b'c' {
            j += 1;
        }
        if j < len && bytes[j] == b'r' {
            raw = true;
            j += 1;
        }
        if raw {
            let mut hashes = 0_usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                return Some(scan_rust_raw_string(bytes, j + 1, hashes));
            }
        } else if j > i && j < len && bytes[j] == b'"' {
            return Some(scan_delimited(bytes, j, b'"', true, false));
        }
    }

    None
}

fn scan_rust_raw_string(bytes: &[u8], mut i: usize, hashes: usize) -> usize {
    let len = bytes.len();
    while i < len {
        if bytes[i] == b'"' {
            let mut matched = 0;
            while matched < hashes && i + 1 + matched < len && bytes[i + 1 + matched] == b'#' {
                matched += 1;
            }
            if matched == hashes {
                return i + 1 + hashes;
            }
        }
        i = next_char_boundary(bytes, i);
    }
    len
}

fn scan_block_comment(
    bytes: &[u8],
    start: usize,
    open: &[u8],
    close: &[u8],
    nested: bool,
) -> usize {
    let len = bytes.len();
    let mut i = start + open.len();
    let mut depth = 1_usize;
    while i < len && depth > 0 {
        if nested && bytes[i..].starts_with(open) {
            depth += 1;
            i += open.len();
        } else if bytes[i..].starts_with(close) {
            depth -= 1;
            i += close.len();
        } else {
            i = next_char_boundary(bytes, i);
        }
    }
    i
}

fn scan_balanced_brackets(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start;
    let mut depth = 0_usize;
    while i < len {
        match bytes[i] {
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            b'"' => {
                i = scan_delimited(bytes, i, b'"', true, false);
            }
            b'\n' if depth == 0 => return i,
            _ => {
                i = next_char_boundary(bytes, i);
            }
        }
    }
    len
}

fn scan_triple_quoted(bytes: &[u8], start: usize, delim: [u8; 3]) -> usize {
    let len = bytes.len();
    let mut i = start + 3;
    while i < len {
        if bytes[i] == b'\\' {
            i += 1;
            if i < len {
                i = next_char_boundary(bytes, i);
            }
            continue;
        }
        if bytes[i..].starts_with(&delim) {
            return i + 3;
        }
        i = next_char_boundary(bytes, i);
    }
    len
}

fn scan_delimited(
    bytes: &[u8],
    start: usize,
    quote: u8,
    backslash_escape: bool,
    doubled_escape: bool,
) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    while i < len {
        let b = bytes[i];
        if backslash_escape && b == b'\\' {
            i += 1;
            if i < len {
                i = next_char_boundary(bytes, i);
            }
            continue;
        }
        if b == quote {
            if doubled_escape && i + 1 < len && bytes[i + 1] == quote {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i = next_char_boundary(bytes, i);
    }
    len
}

fn scan_char_literal(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    if i < len && bytes[i] == b'\\' {
        i += 1;
        if i < len && bytes[i] != b'\n' {
            i = next_char_boundary(bytes, i);
        }
        while i < len && bytes[i] != b'\'' && bytes[i] != b'\n' && i < start + 12 {
            i = next_char_boundary(bytes, i);
        }
    } else if i < len && bytes[i] != b'\n' {
        i = next_char_boundary(bytes, i);
    }
    if i < len && bytes[i] == b'\'' {
        i + 1
    } else {
        (start + 1).min(len)
    }
}

fn try_scan_rust_char(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 2 >= len {
        return None;
    }
    let mut i = start + 1;
    if bytes[i] == b'\\' {
        i += 1;
        if i < len && bytes[i] != b'\n' {
            i = next_char_boundary(bytes, i);
        }
        while i < len && i < start + 12 && bytes[i] != b'\'' && bytes[i] != b'\n' {
            i = next_char_boundary(bytes, i);
        }
    } else if bytes[i] != b'\'' && bytes[i] != b'\n' {
        i = next_char_boundary(bytes, i);
    } else {
        return None;
    }
    (i < len && bytes[i] == b'\'').then_some(i + 1)
}

fn scan_code_number(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    if bytes[i] == b'0' && i + 1 < len {
        match bytes[i + 1] {
            b'x' | b'X' => {
                i += 2;
                while i < len && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
                    i += 1;
                }
                return scan_number_suffix(bytes, i);
            }
            b'b' | b'B' => {
                i += 2;
                while i < len && matches!(bytes[i], b'0' | b'1' | b'_') {
                    i += 1;
                }
                return scan_number_suffix(bytes, i);
            }
            b'o' | b'O' => {
                i += 2;
                while i < len && ((b'0'..=b'7').contains(&bytes[i]) || bytes[i] == b'_') {
                    i += 1;
                }
                return scan_number_suffix(bytes, i);
            }
            _ => {}
        }
    }
    while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if i < len && bytes[i] == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if i < len && matches!(bytes[i], b'e' | b'E') {
        let exp = i;
        i += 1;
        if i < len && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let digits = i;
        while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
        if i == digits {
            i = exp;
        }
    }
    scan_number_suffix(bytes, i)
}

fn scan_number_suffix(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    // Optional numeric type suffix (e.g. `42u64`, `1.5f32`, `100m`, `5UL`)
    if i < len && bytes[i].is_ascii_alphabetic() {
        while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
    }
    i
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
