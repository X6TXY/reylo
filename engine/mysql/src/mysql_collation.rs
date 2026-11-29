//! A reading of a JSON_TABLE's COLUMNS: the columns a value error may name (`errors.rs`).

#[derive(Debug, Clone, Copy, PartialEq)]
enum Tok {
    Word,
    Open,
    Close,
    Comma,
    /// A string or a quoted name, as the lexer reads them; a comment is no token.
    Opaque,
    Other,
}

#[derive(Debug, Clone, Copy)]
struct Token {
    tok: Tok,
    start: usize,
    end: usize,
}

fn tokens(sql: &str, opaque: &[(usize, usize)]) -> Vec<Token> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut next_opaque = opaque.iter().peekable();
    while i < b.len() {
        while next_opaque.peek().is_some_and(|&&(_, end)| end <= i) {
            next_opaque.next();
        }
        if let Some(&&(start, end)) = next_opaque.peek() {
            if start <= i {
                // A comment reads as a space.
                if !crate::lex::is_comment(&sql[start..]) {
                    out.push(Token { tok: Tok::Opaque, start, end });
                }
                i = end;
                continue;
            }
        }
        let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80;
        let (tok, end) = match b[i] {
            b'(' => (Tok::Open, i + 1),
            b')' => (Tok::Close, i + 1),
            b',' => (Tok::Comma, i + 1),
            c if c.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            c if word(c) => (Tok::Word, i + b[i..].iter().take_while(|c| word(**c)).count()),
            _ => (Tok::Other, i + 1),
        };
        out.push(Token { tok, start: i, end });
        i = end;
    }
    out
}

/// The names of the JSON_TABLE columns of `sql` with ERROR ON ERROR, nested ones included, as a
/// value error names one: MySQL types such a column by its declaration, and a value that does not
/// fit it fails the statement under the column's own name. `None` where a JSON_TABLE's COLUMNS
/// list, or the name of such a column, cannot be read.
pub fn erroring_columns(sql: &str, opaque: &[(usize, usize)]) -> Option<Vec<String>> {
    let t = tokens(sql, opaque);
    let mut out = Vec::new();
    let mut read = true;
    for list in lists(&t, sql) {
        let (k, _) = list?;
        items(&t, sql, k, &mut |from, to| {
            if !(from..to.saturating_sub(2)).any(|j| is(&t, sql, j, "error") && is(&t, sql, j + 1, "on") && is(&t, sql, j + 2, "error")) {
                return;
            }
            // A name the scan splits (`a$b`) runs into the token after it, where a type follows a
            // space.
            let spaced = t.get(from + 1).is_some_and(|x| x.start > t[from].end);
            match name(&t[from], sql).filter(|_| spaced) {
                Some(name) => out.push(name),
                None => read = false,
            }
        });
    }
    read.then_some(out)
}

/// A column's name as written: a word, or a name in backquotes (or double quotes, which
/// ANSI_QUOTES reads as a name), its quote doubled inside.
fn name(x: &Token, sql: &str) -> Option<String> {
    let s = &sql[x.start..x.end];
    match x.tok {
        Tok::Word => Some(s.to_string()),
        Tok::Opaque => {
            let q = s.chars().next().filter(|&q| q == '`' || q == '"')?;
            (s.len() >= 2 && s.ends_with(q)).then(|| s[1..s.len() - 1].replace(&format!("{q}{q}"), &q.to_string()))
        }
        _ => None,
    }
}

/// Each JSON_TABLE's COLUMNS list, in text order: the token of its parenthesis, and whether the
/// expansion of a `rows(…)` parameter wrote it (its names start with `reylo.`); `None` for one
/// whose list cannot be found.
fn lists(t: &[Token], sql: &str) -> Vec<Option<(usize, bool)>> {
    let mut out = Vec::new();
    for k in 0..t.len() {
        if !(is(t, sql, k, "json_table") && t.get(k + 1).is_some_and(|x| x.tok == Tok::Open)) {
            continue;
        }
        let Some(end) = close_of(t, k + 1) else {
            out.push(None);
            continue;
        };
        let expanded = t[k + 1..end].iter().any(|x| x.tok == Tok::Opaque && sql[x.start..x.end].starts_with("`reylo."));
        let mut depth = 0usize;
        let list = (k + 2..end).find(|&j| {
            match t[j].tok {
                Tok::Open => depth += 1,
                Tok::Close => depth -= 1,
                _ => {}
            }
            depth == 0 && is(t, sql, j, "columns") && t.get(j + 1).is_some_and(|x| x.tok == Tok::Open)
        });
        out.push(list.map(|j| (j + 1, expanded)));
    }
    out
}

fn is(t: &[Token], sql: &str, k: usize, w: &str) -> bool {
    t.get(k).is_some_and(|x| x.tok == Tok::Word && sql[x.start..x.end].eq_ignore_ascii_case(w))
}

/// The token that closes the parenthesis opening at `k`.
fn close_of(t: &[Token], k: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (j, x) in t.iter().enumerate().skip(k) {
        match x.tok {
            Tok::Open => depth += 1,
            Tok::Close => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

/// Each column of a COLUMNS list from its parenthesis at `k`, and each NESTED one's, as the
/// tokens `from..to` it spans.
fn items(t: &[Token], sql: &str, k: usize, f: &mut dyn FnMut(usize, usize)) {
    let Some(end) = close_of(t, k) else { return };
    let mut spans = Vec::new();
    let (mut from, mut depth) = (k + 1, 0usize);
    for j in k + 1..end {
        match t[j].tok {
            Tok::Open => depth += 1,
            Tok::Close => depth -= 1,
            Tok::Comma if depth == 0 => {
                spans.push((from, j));
                from = j + 1;
            }
            _ => {}
        }
    }
    spans.push((from, end));
    for (from, to) in spans {
        if from >= to {
            continue;
        }
        // `NESTED [PATH] '…' COLUMNS (…)`, where a column named `nested` has its type next.
        if is(t, sql, from, "nested") && (is(t, sql, from + 1, "path") || t.get(from + 1).is_some_and(|x| x.tok == Tok::Opaque && sql[x.start..].starts_with('\''))) {
            if let Some(j) = (from..to).find(|&j| is(t, sql, j, "columns") && t.get(j + 1).is_some_and(|x| x.tok == Tok::Open)) {
                items(t, sql, j + 1, f);
            }
            continue;
        }
        f(from, to);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::Dialect;
    use crate::lex;

    #[test]
    fn a_json_tables_columns_with_error_on_error_are_named_as_written() {
        let named = |sql: &str| erroring_columns(sql, &lex::lex(sql, Dialect::Mysql).unwrap().opaque);
        assert_eq!(
            named("select * from json_table(?, '$' columns (A varchar(2) path '$.a' error on error, n for ordinality, b int path '$.b' default '1' on error, nested path '$.c[*]' columns (\"c d\" date path '$' ERROR ON ERROR))) j, json_table(?, '$' columns (e int exists path '$.e')) k"),
            Some(vec!["A".to_string(), "c d".to_string()])
        );
        assert_eq!(named("select 'json_table(x, ''$'' columns (n int path ''$'' error on error))'"), Some(vec![]));
        // Comments, which read as spaces, and a column named `nested` beside NESTED clauses.
        assert_eq!(
            named("select * from json_table(?, '$' columns (a int path '$.a' error /* strict */ on -- here\n error, nested varchar(4) path '$.n' error on error, nested '$.m[*]' columns (m int path '$' error on error), nested /* kids */ path '$.k[*]' columns (k int path '$' error on error))) j, json_table /* c */ (?, '$' columns /* d */ (l int path '$' error on error)) l"),
            Some(vec!["a".to_string(), "nested".to_string(), "m".to_string(), "k".to_string(), "l".to_string()])
        );
        assert_eq!(named("select * from json_table(?, '$') j"), None);
    }
}
