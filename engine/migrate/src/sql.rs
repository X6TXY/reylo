//! The statements of a migration file, and what each one is. `reylo migrate` runs every file
//! atomically, so it has to know where one statement ends and whether a statement can run inside a
//! transaction at all. A statement ends at a `;` outside strings, quoted names, comments and dollar
//! quotes; the body of a trigger, routine or event (`begin … end`, Postgres's `begin atomic … end`)
//! holds `;`s of its own and ends at its closing `end`.

use crate::Dialect;
use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Word,
    Quoted,
    Str,
    Number,
    Symbol,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub text: String,
    /// Its byte range in the text it was read from.
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// The word uppercased, or "" for any other token.
    pub fn upper(&self) -> String {
        if self.kind == TokenKind::Word {
            self.text.to_ascii_uppercase()
        } else {
            String::new()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    /// The statement's text as written, without its `;`.
    pub text: String,
    /// Where it starts in the text it was split from.
    pub start: usize,
    /// Its tokens, comments and whitespace left out.
    pub tokens: Vec<Token>,
}

/// Whether `sql` holds nothing but whitespace and comments.
pub fn is_blank(sql: &str, dialect: Dialect) -> bool {
    tokenize(sql, dialect).is_empty()
}

/// The tokens of `sql`: words (keywords and bare names), quoted names, string literals, numbers and
/// symbols, with comments and whitespace dropped. A `;` is a symbol. The lexing follows each
/// dialect's default reading, by its rules (`reylo_engine_core::lexical`): its whitespace, MySQL's
/// backslash escapes, `#` comments and executable comments, Postgres's nested block comments, dollar
/// quotes and E'' strings, SQLite's `[name]` and backtick names. Every delimiter is ASCII, so the
/// text is scanned byte by byte, and a byte of a character outside ASCII is part of a word.
pub fn tokenize(sql: &str, dialect: Dialect) -> Vec<Token> {
    lex(sql, dialect).0
}

/// The opening of each of MySQL's executable comments in `sql`, `/*!` with its version as written
/// (`/*!50001`), in order: the server runs a comment's text only from that version on, so a change
/// to one changes what runs.
pub fn gates(sql: &str, dialect: Dialect) -> Vec<String> {
    lex(sql, dialect).1.into_iter().map(|(start, end)| sql[start..end].to_string()).collect()
}

/// The tokens of `sql` as a server that runs every executable comment reads it, and the byte range
/// of each such comment's opening. MySQL runs the text of `/*! … */`, and of `/*!50001 … */` on a
/// server of that version or later (mysqldump writes views, triggers and routines that way, one
/// statement often over several such comments), so its text is read as code. What decides whether
/// a statement is safe holds it to every way a server can read it ([`read_every_way`]).
fn lex(sql: &str, dialect: Dialect) -> (Vec<Token>, Vec<(usize, usize)>) {
    lex_on(sql, dialect, None)
}

/// The version an executable comment opened at `at` asks for, as MySQL reads it: six digits, or
/// five, after `/*!`; fewer are no version, and are code. With where its text starts.
fn version_at(b: &[u8], at: usize) -> (Option<u64>, usize) {
    let digits = b[at + 3..].iter().take(6).take_while(|c| c.is_ascii_digit()).count();
    match digits {
        5 | 6 => (std::str::from_utf8(&b[at + 3..at + 3 + digits]).ok().and_then(|v| v.parse().ok()), at + 3 + digits),
        _ => (None, at + 3),
    }
}

/// Where a comment a server skips ends, from `from`, as MySQL ends it: at its `*/`, reading nothing
/// in it, but a `/*` in it opens one more comment, whose own `*/` it ends at first.
fn skipped_to(b: &[u8], from: usize, nest: bool) -> usize {
    let mut j = from;
    while j < b.len() {
        if nest && b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
            j = skipped_to(b, j + 2, false);
            continue;
        }
        if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
            return j + 2;
        }
        j += 1;
    }
    b.len()
}

/// The tokens of `sql` as a MySQL server of version `server` reads it (every executable comment
/// run, for None): a comment that asks for a later version is skipped as that server skips it,
/// unread, and every other one's text is read as code, with what follows it in the state its text
/// leaves, as the server reads it.
fn lex_on(sql: &str, dialect: Dialect, server: Option<u64>) -> (Vec<Token>, Vec<(usize, usize)>) {
    let b = sql.as_bytes();
    let n = b.len();
    let mysql = dialect == Dialect::Mysql;
    let rules = dialect.rules();
    let mut out = Vec::new();
    let mut openings = Vec::new();
    let mut executable = false;
    let mut i = 0;
    let push = |kind: TokenKind, start: usize, end: usize, out: &mut Vec<Token>| out.push(Token { kind, text: sql[start..end].to_string(), start, end });
    while i < n {
        let ch = b[i];
        let next = b.get(i + 1).copied();
        let space = rules.space_at(b, i);
        if space > 0 {
            i += space;
            continue;
        }
        if executable && ch == b'*' && next == Some(b'/') {
            executable = false;
            i += 2;
            continue;
        }
        if mysql && !executable && ch == b'/' && next == Some(b'*') && b.get(i + 2) == Some(&b'!') {
            let (version, text) = version_at(b, i);
            if version.zip(server).is_some_and(|(v, s)| v > s) {
                i = skipped_to(b, i + 3, true);
                continue;
            }
            openings.push((i, text));
            executable = true;
            i = text;
            continue;
        }
        // Comments, as the dialect reads them: MySQL's `--` is one only before whitespace or a control
        // character, its `#` always is, Postgres ends one at a carriage return as at a line feed, and
        // nests block comments. MySQL's `--` before DEL is a comment to the server too, but it splits
        // here as two minus signs still: reading it as a comment would split a migration that already
        // ran into other statements, under a lock checksum that doesn't tell the two readings apart.
        let dashes_before_delete = mysql && b[i..].starts_with(b"--\x7f");
        if (ch == b'-' || ch == b'#') && rules.line_comment_at(b, i) && !dashes_before_delete {
            i = (rules.line_comment_end(b, i) + 1).min(n);
            continue;
        }
        if ch == b'/' && next == Some(b'*') {
            i = rules.block_comment_end(b, i).unwrap_or(n);
            continue;
        }
        let start = i;
        // Postgres dollar quotes: $$ … $$ and $tag$ … $tag$, whose tag may hold any letter, as an
        // identifier may (a byte past ASCII is part of one).
        if let Some(tag_end) = rules.dollar_tag_end(b, i) {
            i = rules.dollar_quote_end(b, i, tag_end).unwrap_or(n);
            push(TokenKind::Str, start, i, &mut out);
            continue;
        }
        // String literals: '…' with '' (and on MySQL, or in Postgres's E'', a backslash) escaping.
        let escaped = rules.escape_strings && (ch == b'E' || ch == b'e') && next == Some(b'\'');
        if ch == b'\'' || escaped || (rules.double_quoted_strings && ch == b'"') {
            let quote = if escaped { b'\'' } else { ch };
            let mut j = if escaped { i + 2 } else { i + 1 };
            while j < n {
                if (rules.backslash_in_strings || escaped) && b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if b[j] == quote {
                    if b.get(j + 1) == Some(&quote) {
                        j += 2;
                        continue;
                    }
                    j += 1;
                    break;
                }
                j += 1;
            }
            i = j.min(n);
            push(TokenKind::Str, start, i, &mut out);
            continue;
        }
        // Quoted names.
        if ch == b'"' || ch == b'`' || (ch == b'[' && rules.bracketed_names) {
            let close = if ch == b'[' { b']' } else { ch };
            let mut j = i + 1;
            while j < n {
                if b[j] == close {
                    if close != b']' && b.get(j + 1) == Some(&close) {
                        j += 2;
                        continue;
                    }
                    j += 1;
                    break;
                }
                j += 1;
            }
            i = j.min(n);
            push(TokenKind::Quoted, start, i, &mut out);
            continue;
        }
        if ch.is_ascii_digit() || (ch == b'.' && next.is_some_and(|c| c.is_ascii_digit())) {
            let mut j = i + 1;
            while j < n && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'.') {
                j += 1;
            }
            i = j;
            push(TokenKind::Number, start, i, &mut out);
            continue;
        }
        if rules.name_start(ch) {
            i = rules.name_end(b, i);
            push(TokenKind::Word, start, i, &mut out);
            continue;
        }
        // Two-character operators read as one symbol, so `::` and `||` stay whole.
        if i + 1 < n && matches!(&b[i..i + 2], b"::" | b"||" | b"<=" | b">=" | b"<>" | b"!=" | b"->" | b"=>") {
            i += 2;
            push(TokenKind::Symbol, start, i, &mut out);
            continue;
        }
        // One character, whole even where it is not ASCII.
        let width = sql[i..].chars().next().map_or(1, char::len_utf8);
        i += width;
        push(TokenKind::Symbol, start, i, &mut out);
    }
    (out, openings)
}

fn upper(t: Option<&Token>) -> String {
    t.map(Token::upper).unwrap_or_default()
}

/// Whether a BEGIN read at this point opens a body: the statement creates a trigger (SQLite: `create
/// trigger` or `create temp trigger`, since elsewhere `trigger` is a name, as in `create table
/// trigger`), a trigger, routine or event (MySQL), or a Postgres function or procedure whose body is
/// `begin atomic`.
fn opens_body(tokens: &[Token], dialect: Dialect, next: Option<&Token>) -> bool {
    if upper(tokens.first()) != "CREATE" {
        return false;
    }
    let words: Vec<String> = tokens.iter().take(12).map(Token::upper).collect();
    let has = |w: &str| words.iter().any(|x| x == w);
    match dialect {
        Dialect::Postgres => (has("FUNCTION") || has("PROCEDURE")) && upper(next) == "ATOMIC",
        Dialect::Sqlite => words.get(1).is_some_and(|w| w == "TRIGGER") || (words.get(2).is_some_and(|w| w == "TRIGGER") && words.get(1).is_some_and(|w| w == "TEMP" || w == "TEMPORARY")),
        Dialect::Mysql => ["TRIGGER", "PROCEDURE", "FUNCTION", "EVENT"].iter().any(|w| has(w)),
    }
}

/// The statements of `sql`, in order; blank statements (`;;`) are dropped. A statement's text starts
/// at the executable comment its first token is written in, so that it is sent as written.
pub fn split_statements(sql: &str, dialect: Dialect) -> Vec<Statement> {
    let (tokens, openings) = lex(sql, dialect);
    split(sql, dialect, &tokens, &openings)
}

/// The versions of MySQL server that read `sql` differently: one that runs every executable
/// comment (None), then one just older than each version a comment asks for. Which comments open is
/// itself a matter of the reading (an opening inside a comment a server skips opens nothing), so the
/// versions are taken from every `/*!` and its digits in the text: a reading more than needed, never
/// one less. A server's version reads `sql` as one of them does.
fn servers(sql: &str, dialect: Dialect) -> Vec<Option<u64>> {
    let b = sql.as_bytes();
    let mut versions: Vec<u64> = if dialect == Dialect::Mysql { sql.match_indices("/*!").filter_map(|(at, _)| version_at(b, at).0).collect() } else { vec![] };
    versions.sort_unstable_by(|a, b| b.cmp(a));
    versions.dedup();
    std::iter::once(None).chain(versions.into_iter().map(|v| Some(v.saturating_sub(1)))).collect()
}

/// The statements of `sql` as each server that reads it differently reads them ([`servers`]), each
/// lexed as that server lexes it, which every check of what is safe holds it to: the text sent stays
/// the text as written.
fn read_every_way(sql: &str, dialect: Dialect) -> Vec<Vec<Statement>> {
    servers(sql, dialect)
        .into_iter()
        .map(|server| {
            let (tokens, openings) = lex_on(sql, dialect, server);
            split(sql, dialect, &tokens, &openings)
        })
        .collect()
}

/// On MySQL these statements are what a migration runs, one at a time, while the lock's checksum
/// covers the text as `canonical` reads it, not where it is split: a change to where a statement
/// ends here changes what a migration a database already ran runs on a fresh one, with its lock
/// entry still matching. So the reading here only ever moves where the server would refuse the old
/// one, as `--` before DEL stays two minus signs.
fn split(sql: &str, dialect: Dialect, tokens: &[Token], openings: &[(usize, usize)]) -> Vec<Statement> {
    let mut statements = Vec::new();
    let mut from = 0;
    let mut depth = 0usize;
    let mut current: Vec<Token> = Vec::new();
    let flush = |current: &mut Vec<Token>, from: usize, end: usize, statements: &mut Vec<Statement>| {
        if !current.is_empty() {
            let text = sql[from..end].trim_ascii_start();
            statements.push(Statement { text: text.trim_ascii_end().to_string(), start: end - text.len(), tokens: std::mem::take(current) });
        }
    };
    for k in 0..tokens.len() {
        let t = &tokens[k];
        if current.is_empty() {
            let after = if k == 0 { 0 } else { tokens[k - 1].end };
            from = openings.iter().map(|&(start, _)| start).find(|&start| start >= after && start < t.start).unwrap_or(t.start);
            depth = 0;
        }
        if t.kind == TokenKind::Symbol && t.text == ";" && depth == 0 {
            flush(&mut current, from, t.start, &mut statements);
            continue;
        }
        current.push(t.clone());
        // A body opens at BEGIN (and inside it, at a nested BEGIN or a CASE); END closes one, but for
        // END IF, END LOOP, END WHILE and END REPEAT, which close constructs never counted. A word
        // after a dot is a name (`new.end`), never one of these.
        let symbol_before = |text: &str| k > 0 && tokens[k - 1].kind == TokenKind::Symbol && tokens[k - 1].text == text;
        let w = if symbol_before(".") { String::new() } else { t.upper() };
        let after = upper(tokens.get(k + 1));
        if dialect == Dialect::Sqlite && depth > 0 {
            // A SQLite trigger's body closes at an END right after one of its statements' `;`, as
            // `sqlite3_complete` reads one: a CASE's END, or a column named `end`, closes nothing.
            if w == "END" && symbol_before(";") {
                depth = 0;
            }
        } else if w == "BEGIN" && (depth > 0 || opens_body(&current, dialect, tokens.get(k + 1))) {
            depth += 1;
        } else if w == "CASE" && depth > 0 {
            depth += 1;
        } else if w == "END" && depth > 0 && !matches!(after.as_str(), "IF" | "LOOP" | "WHILE" | "REPEAT") {
            depth -= 1;
        }
    }
    flush(&mut current, from, sql.len(), &mut statements);
    statements
}

/// The statement's first words, uppercased, for matching its kind.
pub fn head(statement: &Statement, count: usize) -> String {
    head_of(&statement.tokens, count)
}

/// Whether a MySQL statement is an `alter table`, which copies the values a table keeps into its
/// columns as they are after it.
pub fn alters_table(statement: &Statement) -> bool {
    head(statement, 2) == "ALTER TABLE"
}

fn head_of(tokens: &[Token], count: usize) -> String {
    tokens.iter().take(count).map(|t| if t.kind == TokenKind::Word { t.text.to_ascii_uppercase() } else { t.text.clone() }).collect::<Vec<_>>().join(" ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Runs inside the migration's transaction.
    Transactional,
    /// Cannot run inside a transaction, and so must be the only statement of its file.
    Alone,
    /// Opens, ends or marks a transaction: Reylo owns the file's transaction.
    TransactionControl,
    /// MySQL: commits the transaction around it, as every DDL statement does.
    Commits,
}

macro_rules! re {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect("a valid pattern"));
    };
}

re!(TRANSACTION_CONTROL, r"^(BEGIN|START TRANSACTION|COMMIT|END|ROLLBACK|SAVEPOINT|RELEASE|ABORT|SET TRANSACTION)\b");
re!(PG_ALONE, r"^(CREATE (UNIQUE )?INDEX CONCURRENTLY|DROP INDEX CONCURRENTLY|REINDEX\b.*\bCONCURRENTLY|VACUUM|ALTER SYSTEM|CREATE DATABASE|DROP DATABASE|CREATE TABLESPACE|DROP TABLESPACE|REINDEX (SYSTEM|DATABASE))");
re!(SQLITE_ALONE, r"^(VACUUM|ATTACH|DETACH)\b");
re!(PG_DETACH, r"^ALTER TABLE\b.*\bDETACH PARTITION\b.*\bCONCURRENTLY\b");
re!(PG_BUILDS_INDEX, r"^CREATE (UNIQUE )?INDEX CONCURRENTLY\b");
re!(MYSQL_DATA, r"^(INSERT|UPDATE|DELETE|REPLACE|SELECT|WITH|DO|TABLE|VALUES|CALL|SET)\b");
re!(MYSQL_LOCK, r"^LOCK TABLES?$");
re!(MYSQL_UNLOCK, r"^UNLOCK TABLES?$");
re!(MYSQL_SET_COMMITS, r"^SET (PASSWORD|DEFAULT ROLE)\b|^SET\b.*\bAUTOCOMMIT\b");

/// The scopes of a MySQL `SET` that write the server's own settings: `GLOBAL` the running server's,
/// `PERSIST` those and its `mysqld-auto.cnf`, `PERSIST_ONLY` the file alone.
const MYSQL_SERVER_SCOPES: &[&str] = &["GLOBAL", "PERSIST", "PERSIST_ONLY"];

/// Whether a MySQL `SET` assigns a setting of the server: a target of one of those scopes, as a
/// keyword (`set global x`) or a prefix (`set @@global.x`), first or after a comma. A value that
/// reads `@@global.x` assigns nothing.
fn sets_server(statement: &Statement) -> bool {
    let t = &statement.tokens;
    if t.first().map(Token::upper).as_deref() != Some("SET") {
        return false;
    }
    let scoped = |k: usize| t.get(k).is_some_and(|w| MYSQL_SERVER_SCOPES.contains(&w.upper().as_str()));
    let symbol = |k: usize, text: &str| t.get(k).is_some_and(|s| s.kind == TokenKind::Symbol && s.text == text);
    let (mut depth, mut target) = (0usize, true);
    for k in 1..t.len() {
        if symbol(k, "(") {
            depth += 1;
        } else if symbol(k, ")") {
            depth = depth.saturating_sub(1);
        } else if symbol(k, ",") && depth == 0 {
            target = true;
            continue;
        }
        if target {
            if scoped(k) || (symbol(k, "@") && symbol(k + 1, "@") && scoped(k + 2) && symbol(k + 3, ".")) {
                return true;
            }
            target = false;
        }
    }
    false
}

/// Whether a Postgres CLUSTER or REPACK refuses a transaction block: one of every table, with no
/// table named, or one whose last CONCURRENTLY or ANALYZE turns it on, as `defGetBoolean` reads the
/// value. One of a partitioned table refuses it too, which the statement's text doesn't say.
fn reorders_alone(tokens: &[Token]) -> bool {
    let word = |i: usize| tokens.get(i).map(Token::upper).unwrap_or_default();
    if !matches!(word(0).as_str(), "CLUSTER" | "REPACK") {
        return false;
    }
    let mut i = 1;
    let (mut concurrently, mut analyze) = (false, false);
    if tokens.get(1).is_some_and(|t| t.text == "(") {
        i = 2;
        while i < tokens.len() && tokens[i].text != ")" {
            // A name as Postgres folds it: a word lowercased, a quoted one as written.
            let name = match tokens[i].kind {
                TokenKind::Quoted => tokens[i].text.trim_matches('"').replace("\"\"", "\""),
                _ => tokens[i].text.to_ascii_lowercase(),
            };
            i += 1;
            let start = i;
            while i < tokens.len() && tokens[i].text != "," && tokens[i].text != ")" {
                i += 1;
            }
            let value: String = tokens[start..i]
                .iter()
                .filter(|t| t.text != "+")
                .map(|t| t.text.strip_prefix(['E', 'e']).filter(|_| t.kind == TokenKind::Str).unwrap_or(&t.text).trim_matches(['\'', '"']).to_ascii_lowercase())
                .collect();
            let enabled = !matches!(value.as_str(), "f" | "fa" | "fal" | "fals" | "false" | "n" | "no" | "of" | "off" | "0");
            match name.as_str() {
                "concurrently" => concurrently = enabled,
                "analyze" | "analyse" => analyze = enabled,
                _ => {}
            }
            if tokens.get(i).is_some_and(|t| t.text == ",") {
                i += 1;
            }
        }
        i += 1;
    } else if word(1) == "VERBOSE" {
        i = 2;
    }
    concurrently || analyze || tokens.get(i).is_none_or(|t| t.upper() == "USING")
}

/// How the statement runs on the dialect: inside the file's transaction, or not.
pub fn kind_of(statement: &Statement, dialect: Dialect) -> Kind {
    let h = head(statement, 6);
    if TRANSACTION_CONTROL.is_match(&h) {
        return Kind::TransactionControl;
    }
    match dialect {
        Dialect::Postgres => {
            if PG_ALONE.is_match(&h) || PG_DETACH.is_match(&head(statement, statement.tokens.len())) || reorders_alone(&statement.tokens) {
                Kind::Alone
            } else {
                Kind::Transactional
            }
        }
        Dialect::Sqlite => {
            if SQLITE_ALONE.is_match(&h) {
                Kind::Alone
            } else {
                Kind::Transactional
            }
        }
        // MySQL: the statements that change data, a procedure's call and a session's SET run in a
        // transaction; every other one (DDL, account and table maintenance statements, and the SET
        // of a password, a server setting or autocommit) commits the transaction around it.
        Dialect::Mysql => {
            if MYSQL_DATA.is_match(&h) && !MYSQL_SET_COMMITS.is_match(&h) && !sets_server(statement) {
                Kind::Transactional
            } else {
                Kind::Commits
            }
        }
    }
}

/// Whether `sql` is one statement that builds an index outside a transaction on Postgres: one that
/// fails leaves nothing behind but the invalid index it was building, which can be dropped. A
/// `reindex` isn't one: a database's or a table's may finish some indexes before it fails.
pub fn builds_index_alone(sql: &str, dialect: Dialect) -> bool {
    dialect == Dialect::Postgres && matches!(split_statements(sql, dialect).as_slice(), [one] if PG_BUILDS_INDEX.is_match(&head(one, 6)))
}

/// Why `sql` cannot run as one atomic migration on the dialect, or None when it can. A file runs in
/// one transaction with its history row; so a statement that cannot run in a transaction must be
/// its file's only statement, the file must not manage the transaction itself, and on MySQL, where
/// every DDL statement commits the transaction around it, a file is one DDL statement or
/// statements that change data only. It must be so however the server reads it ([`read_every_way`]),
/// and one that a server runs alone must be one statement however any server reads it.
pub fn atomicity_problem(sql: &str, dialect: Dialect) -> Option<String> {
    let readings = read_every_way(sql, dialect);
    if let Some(problem) = readings.iter().find_map(|statements| atomicity_of(statements, dialect)) {
        return Some(problem);
    }
    if readings.iter().any(|statements| alone(statements, dialect)) && readings.iter().any(|statements| statements.len() > 1 && !locked(statements, dialect)) {
        return Some("Its executable comments leave a statement that runs alone on some versions of MySQL and several statements on others, so give each statement a file of its own.".into());
    }
    None
}

fn atomicity_of(statements: &[Statement], dialect: Dialect) -> Option<String> {
    if statements.is_empty() || locked(statements, dialect) {
        return None;
    }
    let kinds: Vec<Kind> = statements.iter().map(|s| kind_of(s, dialect)).collect();
    if let Some(k) = kinds.iter().position(|k| *k == Kind::TransactionControl) {
        return Some(format!(
            "It has its own {}: Reylo runs each migration in a transaction of its own, so take it out.",
            head(&statements[k], 2).to_lowercase()
        ));
    }
    if let Some(k) = kinds.iter().position(|k| *k == Kind::Alone) {
        if statements.len() > 1 {
            return Some(format!("Its {} can't run in a transaction, so it needs a file of its own.", head(&statements[k], 4).to_lowercase()));
        }
    }
    let commits: Vec<&Statement> = statements.iter().zip(&kinds).filter(|(_, k)| **k == Kind::Commits).map(|(s, _)| s).collect();
    if dialect == Dialect::Mysql && !commits.is_empty() && statements.len() > 1 {
        return Some(if commits.len() > 1 {
            format!(
                "It has {} DDL statements, and MySQL commits each on its own: give each a file, or merge changes to one table into one alter table.",
                commits.len()
            )
        } else {
            format!("MySQL commits a DDL statement on its own, so its {} needs a file of its own.", head(commits[0], 3).to_lowercase())
        });
    }
    None
}

/// Whether the file runs outside a transaction: one statement that cannot run in one, or MySQL's
/// DDL, however a server reads it.
pub fn runs_alone(sql: &str, dialect: Dialect) -> bool {
    read_every_way(sql, dialect).iter().any(|statements| alone(statements, dialect))
}

fn alone(statements: &[Statement], dialect: Dialect) -> bool {
    (statements.len() == 1 && matches!(kind_of(&statements[0], dialect), Kind::Alone | Kind::Commits)) || locked(statements, dialect)
}

/// Whether MySQL statements are one change under `lock tables`: the lock first, `unlock tables`
/// last, and DDL alone between them, which commits as each statement runs while the session keeps
/// the lock. No write to the tables locked runs between its statements, so Migrate writes a trigger
/// dropped and made again so, MySQL having no `create or replace trigger`. It runs outside a
/// transaction, as MySQL's DDL does, and a failure may leave its first statements in place.
fn locked(statements: &[Statement], dialect: Dialect) -> bool {
    let [first, between @ .., last] = statements else { return false };
    dialect == Dialect::Mysql && !between.is_empty() && locks_tables(first) && unlocks_tables(last) && between.iter().all(|s| kind_of(s, dialect) == Kind::Commits && !locks_tables(s) && !unlocks_tables(s))
}

/// Whether a MySQL statement is a `lock tables`.
pub fn locks_tables(statement: &Statement) -> bool {
    MYSQL_LOCK.is_match(&head(statement, 2))
}

/// Whether a MySQL statement is an `unlock tables`.
pub fn unlocks_tables(statement: &Statement) -> bool {
    MYSQL_UNLOCK.is_match(&head(statement, 2))
}

/// The versions of MySQL server that read `sql` differently, as the parser takes a server's
/// version: one that runs every executable comment, then one just older than each version a
/// comment asks for ([`servers`]). A comment's version is read both as five digits and as six,
/// MySQL's two readings of it, so that no reading is left out.
pub(crate) fn mysql_versions(sql: &str) -> Vec<u32> {
    let b = sql.as_bytes();
    let mut versions: Vec<u32> = Vec::new();
    for (at, _) in sql.match_indices("/*!") {
        let digits: Vec<u32> = b[at + 3..].iter().take(6).take_while(|c| c.is_ascii_digit()).map(|c| u32::from(c - b'0')).collect();
        for n in [5, 6].into_iter().filter(|n| digits.len() >= *n) {
            versions.push(digits[..n].iter().fold(0, |v, d| v * 10 + d).saturating_sub(1));
        }
    }
    versions.sort_unstable_by(|a, b| b.cmp(a));
    versions.dedup();
    std::iter::once(u32::MAX).chain(versions).collect()
}

/// A statement's text on one line, as [`quoted`] shows it.
pub fn shown(text: &str, dialect: Dialect) -> String {
    quoted(&Statement { text: text.to_string(), start: 0, tokens: tokenize(text, dialect) })
}

/// The statement on one line, as written but for its spacing, its first 16 tokens of a long one,
/// and every string as `'…'`: a string may hold a password (`password 'x'`, a subscription's
/// connection string), and a refusal is printed and logged. It stops at the word that brings one in,
/// too, since a string the lexer reads otherwise than the server (Postgres with
/// `standard_conforming_strings` off) would show what follows.
pub fn quoted(statement: &Statement) -> String {
    const SHOWN: usize = 16;
    let t = &statement.tokens;
    let secret = t.iter().position(|x| matches!(x.upper().as_str(), "PASSWORD" | "IDENTIFIED" | "CONNECTION" | "OPTIONS")).map_or(t.len(), |k| k + 1);
    let end = t.len().min(SHOWN).min(secret);
    let mut out = String::new();
    for k in 0..end {
        if k > 0 && t[k - 1].end != t[k].start {
            out.push(' ');
        }
        out.push_str(if t[k].kind == TokenKind::Str { "'…'" } else { &t[k].text });
    }
    if end < t.len() {
        out.push_str(" …");
    }
    out
}

re!(DATA, r"^(INSERT|UPDATE|DELETE|MERGE|COPY|CALL|DO|SELECT|WITH|TRUNCATE|REPLACE|LOAD)\b");

/// Whether the statement changes data rather than schema, however a server reads it: what no
/// shadow can see happened.
pub fn changes_data(statement: &Statement, dialect: Dialect) -> bool {
    read_every_way(&statement.text, dialect).iter().flatten().any(|s| DATA.is_match(&head(s, 1)))
}

/// A dotted name's last part, as written, quotes and all: `"Accounts"` of `public."Accounts"`.
pub fn last_written(name: &str) -> String {
    let mut quote: Option<char> = None;
    let mut at = 0;
    for (k, ch) in name.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '`' => quote = Some(ch),
            None if ch == '.' => at = k + 1,
            None => {}
        }
    }
    name[at..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_and_comments_are_the_dialects() {
        let p = Dialect::Postgres;
        // A vertical tab is whitespace to Postgres and MySQL, so the words around one are read.
        assert!(builds_index_alone("create\u{b}index\u{b}concurrently users_h on users (handle)", p));
        assert!(runs_alone("create\u{b}index concurrently users_h on users (handle)", p));
        // MySQL's `--` before a control character is a comment; before DEL it splits as it always
        // has, which a migration that already ran was split by. A `$` is a character of its names.
        assert_eq!(texts("select 1 --\u{1} ; drop table t\n; select 2", Dialect::Mysql), ["select 1 --\u{1} ; drop table t", "select 2"]);
        assert_eq!(texts("select 1 --\u{7f} ; select 2", Dialect::Mysql), ["select 1 --\u{7f}", "select 2"]);
        assert_eq!(tokenize("select $a, b$c", Dialect::Mysql).iter().filter(|t| t.kind == TokenKind::Word).map(|t| t.text.as_str()).collect::<Vec<_>>(), ["select", "$a", "b$c"]);
    }

    #[test]
    fn the_corpus_strings_are_strings_and_its_comments_hold_no_token() {
        let Some(corpus) = reylo_engine_core::lexical::Corpus::beside(env!("CARGO_MANIFEST_DIR")) else { return };
        for dialect in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
            for case in &corpus.cases {
                let Some(reading) = case.readings.get(dialect.name()).filter(|r| r.error.is_none()) else { continue };
                // MySQL's `--` before DEL splits as two minus signs here ([`lex_on`]).
                if dialect == Dialect::Mysql && case.text.contains("--\u{7f}") {
                    continue;
                }
                let at = format!("{dialect:?}, {}: {:?}", case.about, case.text);
                let tokens = tokenize(&case.text, dialect);
                // An E'' string's token starts at its `E`, as the lexer's span does.
                let strings: Vec<&str> = tokens.iter().filter(|t| matches!(t.kind, TokenKind::Str | TokenKind::Quoted)).map(|t| t.text.as_str()).collect();
                assert_eq!(strings, reading.strings, "{at}");
                let mut from = 0;
                for comment in &reading.comments {
                    let start = from + case.text[from..].find(comment.as_str()).expect("the comment is in the text");
                    let end = start + comment.len();
                    assert!(!tokens.iter().any(|t| t.start < end && t.end > start), "{at}: a token inside {comment:?}");
                    from = end;
                }
            }
        }
    }

    #[test]
    fn only_a_concurrent_index_build_leaves_nothing_when_it_fails() {
        let p = Dialect::Postgres;
        assert!(builds_index_alone("-- by handle\ncreate unique index concurrently users_h on users (handle);", p));
        assert!(builds_index_alone("CREATE INDEX CONCURRENTLY IF NOT EXISTS users_h ON users (handle)", p));
        // A reindex may finish some indexes before it fails, and a detach may be left pending.
        for sql in ["reindex database concurrently app", "reindex index concurrently users_h", "alter table t detach partition t1 concurrently", "drop index concurrently users_h"] {
            assert!(!builds_index_alone(sql, p), "{sql}");
        }
        assert!(!builds_index_alone("create index users_h on users (handle)", Dialect::Mysql));
    }

    #[test]
    fn what_postgres_runs_only_outside_a_transaction_runs_alone() {
        let kind = |sql: &str| kind_of(&split_statements(sql, Dialect::Postgres)[0], Dialect::Postgres);
        // Postgres 19's REPACK of every table, or with CONCURRENTLY or ANALYZE, refuses a transaction block, as CLUSTER of every table does.
        for sql in ["repack", "repack (verbose)", "repack using index", "repack (verbose) using index", "repack (concurrently) t", "repack (analyze, verbose) t using index", "repack (analyse) t", "repack (verbose, analyze on) t", "repack (\"analyze\") t", "repack (analyze false, analyse) t", "cluster", "cluster (verbose)", "cluster verbose", "vacuum t"] {
            assert_eq!(kind(sql), Kind::Alone, "{sql}");
        }
        for sql in ["repack t", "repack (verbose) t using index t_pkey", "repack (analyze false) t", "repack (concurrently off, verbose) t", "repack (analyze \"off\") t", "repack (analyze E'false') t", "repack (analyze +0) t", "repack (analyze true, analyse false) t", "cluster t using t_pkey", "cluster (verbose) t", "cluster verbose t", "cluster t_pkey on t", "repack \"Orders\""] {
            assert_eq!(kind(sql), Kind::Transactional, "{sql}");
        }
    }

    fn texts(sql: &str, d: Dialect) -> Vec<String> {
        split_statements(sql, d).into_iter().map(|s| s.text).collect()
    }

    #[test]
    fn splits_at_semicolons_outside_strings_comments_and_bodies() {
        assert_eq!(texts("create table a (x text default ';'); -- ; here\ninsert into a values ('a;b');;", Dialect::Postgres), ["create table a (x text default ';')", "insert into a values ('a;b')"]);
        assert_eq!(texts("create function f() returns int as $$ select 1; $$ language sql; select 2", Dialect::Postgres).len(), 2);
        assert_eq!(texts("create function f() returns int begin atomic select 1; select 2; end; select 3", Dialect::Postgres).len(), 2);
        assert_eq!(texts("create trigger t after insert on a begin update a set x = 1; select case when 1 then 2 end; end; select 1", Dialect::Sqlite).len(), 2);
        assert_eq!(texts("create procedure p() begin if 1 then select 1; end if; select 2; end; select 3", Dialect::Mysql).len(), 2);
        assert_eq!(texts("/* a /* nested */ ; */ select 1", Dialect::Postgres), ["select 1"]);
        assert_eq!(texts("select 'it''s'; # comment ;\nselect \"a;b\"", Dialect::Mysql), ["select 'it''s'", "select \"a;b\""]);
        assert!(is_blank("-- nothing\n/* at all */", Dialect::Sqlite));
        // Postgres ends a `--` comment at a carriage return as at a line feed, so a file written with
        // carriage returns alone holds its statements there; MySQL and SQLite read on to the line feed.
        let cr = "select 1; -- one\rselect 2;\nselect 3";
        assert_eq!(texts(cr, Dialect::Postgres), ["select 1", "select 2", "select 3"]);
        assert_eq!(texts(cr, Dialect::Mysql), ["select 1", "select 3"]);
        assert_eq!(texts(cr, Dialect::Sqlite), ["select 1", "select 3"]);
        assert!(runs_alone("-- by handle\rcreate index concurrently users_h on users (handle);\r", Dialect::Postgres));
        assert_eq!(texts("select 1; -- one\r\nselect 2", Dialect::Postgres), ["select 1", "select 2"]);
    }

    #[test]
    fn reads_mysqls_executable_comments_as_code() {
        // mysqldump's view: one statement over three comments, sent whole as written.
        let view = "/*!50001 CREATE ALGORITHM=UNDEFINED */\n/*!50013 SQL SECURITY INVOKER */\n/*!50001 VIEW `v` AS select `t`.`id` AS `id` from `t` */";
        let statements = split_statements(&format!("{view};\n/*!40101 SET NAMES utf8mb4 */;"), Dialect::Mysql);
        assert_eq!(statements.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(), [view, "/*!40101 SET NAMES utf8mb4 */"]);
        assert_eq!(head(&statements[0], 4), "CREATE ALGORITHM = UNDEFINED");
        assert_eq!(kind_of(&statements[0], Dialect::Mysql), Kind::Commits);
        assert!(!is_blank("/*!99999 select 1 */", Dialect::Mysql));
        assert_eq!(texts("select 1 /*!50100 , 2 */ ; select 3", Dialect::Mysql), ["select 1 /*!50100 , 2 */", "select 3"]);
        assert_eq!(texts("select '*/' /*! , '*/' */", Dialect::Mysql), ["select '*/' /*! , '*/' */"]);
        assert_eq!(gates("/*!50001 a */ /*! b */ /* c */", Dialect::Mysql), ["/*!50001", "/*!"]);
        // Elsewhere it is a comment.
        assert!(is_blank("/*!50001 select 1 */", Dialect::Postgres));
        assert!(is_blank("/*!50001 select 1 */", Dialect::Sqlite));
    }

    #[test]
    fn holds_a_statement_to_every_way_a_server_reads_its_versions() {
        let m = Dialect::Mysql;
        // A server older than 99999 skips the comment and runs COMMIT; one that new, SELECT COMMIT.
        assert!(atomicity_problem("insert into t values (1); /*!99999 SELECT */ COMMIT; insert into t values (2)", m).unwrap().contains("its own commit"));
        assert!(atomicity_problem("/*!99999 SELECT */ COMMIT", m).unwrap().contains("its own commit"));
        // Older servers run USE app, which leaves the shadow and commits nothing it ran after.
        let used = "/*!99999 SELECT */ USE app; DELETE FROM t;";
        assert!(atomicity_problem(used, m).is_some());
        // A version every server reaches is still held to both readings, with it and without it.
        assert!(atomicity_problem("/*!50001 COMMIT */", m).is_some());
        assert!(atomicity_problem("/*!50001 CREATE TABLE t (id int) */; INSERT INTO t VALUES (1)", m).is_some());
        assert_eq!(atomicity_problem("/*!50001 CREATE ALGORITHM=UNDEFINED */ /*!50001 VIEW v AS select 1 */", m), None);
        assert!(runs_alone("/*!50001 CREATE ALGORITHM=UNDEFINED */ /*!50001 VIEW v AS select 1 */", m));
        // An empty reading runs nothing, and is no problem.
        assert_eq!(atomicity_problem("/*!99999 select 1 */", m), None);
        assert!(!runs_alone("/*!99999 select 1 */", m));
        // Two versions: a server between them runs the middle reading, COMMIT alone.
        assert!(atomicity_problem("/*!90000 SELECT 1, */ /*!50001 COMMIT */", m).unwrap().contains("its own commit"));
        // A procedure's body on new servers, two inserts on older ones: alone on one, several on the other.
        let body = "/*!90000 CREATE PROCEDURE p() BEGIN */ INSERT INTO b VALUES (1); INSERT INTO b VALUES (2) /*!90000 ; END */";
        assert!(atomicity_problem(body, m).unwrap().contains("several statements on others"));
        // A statement that changes data on any server is data.
        assert!(changes_data(&split_statements("/*!99999 CREATE TABLE x (id int) */ DELETE FROM t", m)[0], m));
    }

    #[test]
    fn mysql_reads_dash_dash_before_a_space_beyond_ascii_as_code() {
        let m = Dialect::Mysql;
        assert_eq!(texts("select 1 --\u{3000}; drop table users;", m), ["select 1 --\u{3000}", "drop table users"]);
        // A U+3000 is part of a name there, so a statement keeps one at its end.
        assert_eq!(texts("create view v as select 1 as x\u{3000};", m), ["create view v as select 1 as x\u{3000}"]);
    }

    #[test]
    fn a_comment_a_server_skips_ends_where_that_server_ends_it() {
        let m = Dialect::Mysql;
        let commit = |sql: &str| atomicity_problem(sql, m).is_some_and(|p| p.contains("its own commit"));
        // A server older than 99999 skips each comment to its `*/` without reading a `#`, a `-- ` or
        // a quote inside it, and runs what follows.
        assert!(commit("SELECT 1 /*!99999 # */; COMMIT;\nSELECT 2;"));
        assert!(commit("SELECT 1 /*!99999 ' */; COMMIT; -- '\nSELECT 2;"));
        let five = "/*!99999 # */ USE app;\nSELECT 1 /*!99999 # */; COMMIT;\nSELECT 2;\nSELECT 1 /*!99999 ' */; COMMIT; -- '\nSELECT 2;";
        assert!(atomicity_problem(five, m).is_some());
        assert!(commit("SELECT 1 /*!99999 -- */; COMMIT;\nSELECT 2;"));
        assert!(commit("SELECT 1 /*!99999 -- ' */; COMMIT; -- '\nSELECT 2;"));
        assert!(commit("SELECT 1 /*!99999 `*/; COMMIT; -- `\nSELECT 2"));
        // It nests one `/* … */` of its own, so it ends at the `*/` after that one's.
        assert!(commit("SELECT 1 /*!99999 /* */ ' */; COMMIT; -- '\nSELECT 2"));
        assert_eq!(atomicity_problem("SELECT 1 /*!99999 /* ; COMMIT; */ */ ; SELECT 3", m), None);
        // A COMMIT that only a server of 99999 or later runs is refused as that server reads it.
        assert!(commit("SELECT 1 /*!99999 /* */ ; COMMIT; */ ; SELECT 3"));
        // A server that runs the comment reads a `#` in it to the end of the line, past its `*/`.
        assert!(commit("SELECT 1 /*!50001 , 2 # */\n */; COMMIT"));
        // Fewer than five digits are no version: the comment always runs, the digits with it.
        assert_eq!(tokenize("SELECT 1 /*!9 , 2 */", m).iter().map(|t| t.text.as_str()).collect::<Vec<_>>(), ["SELECT", "1", "9", ",", "2"]);
        assert_eq!(gates("/*!9 , 2 */ /*!800001 , 3 */", m), ["/*!", "/*!800001"]);
    }

    #[test]
    fn knows_what_cannot_run_in_a_transaction() {
        assert_eq!(atomicity_problem("create index concurrently i on a (x)", Dialect::Postgres), None);
        assert!(atomicity_problem("create index concurrently i on a (x); select 1", Dialect::Postgres).unwrap().contains("needs a file of its own"));
        assert!(atomicity_problem("begin; create table a (x int); commit", Dialect::Postgres).unwrap().contains("It has its own begin"));
        assert!(atomicity_problem("create table a (x int); create table b (x int)", Dialect::Mysql).unwrap().contains("2 DDL statements"));
        assert!(atomicity_problem("create table a (x int); insert into a values (1)", Dialect::Mysql).unwrap().contains("a file of its own"));
        assert_eq!(atomicity_problem("insert into a values (1); update a set x = 2", Dialect::Mysql), None);
        assert!(runs_alone("alter table a add column y int", Dialect::Mysql));
        assert!(!runs_alone("alter table a add column y int", Dialect::Postgres));
        // Postgres refuses a concurrent detach in a transaction.
        assert!(atomicity_problem("alter table p detach partition c concurrently; select 1", Dialect::Postgres).unwrap().contains("needs a file of its own"));
        assert!(atomicity_problem("alter table only public.p detach partition public.c concurrently; select 1", Dialect::Postgres).unwrap().contains("needs a file of its own"));
        assert_eq!(atomicity_problem("alter table p detach partition c; select 1", Dialect::Postgres), None);
        // MySQL's SET of a session variable and CALL commit nothing.
        assert_eq!(atomicity_problem("set foreign_key_checks = 0; delete from a; set foreign_key_checks = 1", Dialect::Mysql), None);
        assert_eq!(atomicity_problem("set session sql_mode = ''; update a set x = 1", Dialect::Mysql), None);
        assert_eq!(atomicity_problem("call refresh_totals(); insert into a values (1)", Dialect::Mysql), None);
        assert!(atomicity_problem("set autocommit = 1; insert into a values (1)", Dialect::Mysql).unwrap().contains("a file of its own"));
        assert!(atomicity_problem("set password = 'x'; insert into a values (1)", Dialect::Mysql).unwrap().contains("a file of its own"));
        // DDL under `lock tables` is one change, run outside a transaction; anything else beside the
        // lock is not.
        let swap = "lock tables users write;\ndrop trigger t;\ncreate trigger t before update on users for each row begin set new.n = 1; set new.m = 2; end;\nunlock tables;";
        assert_eq!(atomicity_problem(swap, Dialect::Mysql), None);
        assert!(runs_alone(swap, Dialect::Mysql));
        assert!(atomicity_problem("lock tables users write;\ndrop trigger t;\ncreate trigger t before update on users for each row set new.n = 1;", Dialect::Mysql).is_some());
        assert!(atomicity_problem("lock tables users write;\nupdate users set n = 1;\nunlock tables;", Dialect::Mysql).is_some());
        assert!(atomicity_problem("lock tables users write;\ndrop trigger t;\nunlock tables;\ncreate table b (x int);", Dialect::Mysql).is_some());
        assert!(atomicity_problem("lock tables users write;\nunlock tables;", Dialect::Mysql).is_some());
    }

}
