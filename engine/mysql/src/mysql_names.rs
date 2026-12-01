//! How a statement's name of a table, an alias, a derived table, a WITH query or a schema reaches
//! what it names. MySQL compares these by case where `lower_case_table_names` is 0, as on Linux,
//! and without regard to case where it is 1 or 2, as on Windows and macOS, and the engine does not
//! ask which: `t A join t a` is two FROM items on the first and refused on the others, and a
//! `from c` beside `with C as (…)` reads a table on the first and the WITH query on the others. A
//! name reaches an item here only where it does on both. A column's name is compared without regard
//! to case on every server, and stays folded where it is read.
//!
//! A server that folds names folds letters past ASCII too, comparing with `utf8mb3_tolower_ci`, so
//! `Ä` and `ä` are one name there ([`may_match`]).

/// A table as a FROM or a column reference names it: its schema where the name gives one (`app.users`), and its own name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TableName<'a> {
    pub(crate) schema: Option<&'a str>,
    pub(crate) table: &'a str,
}

impl<'a> TableName<'a> {
    /// The table a FROM item's name names: `t` or `schema.t`, and `None` for any other form.
    pub(crate) fn of(name: &'a syntax::mysql::ast::ObjectName) -> Option<TableName<'a>> {
        use syntax::mysql::ast::ObjectNamePart::Identifier;
        match name.0.as_slice() {
            [Identifier(t)] => Some(TableName { schema: None, table: &t.value }),
            [Identifier(s), Identifier(t)] => Some(TableName { schema: Some(&s.value), table: &t.value }),
            _ => None,
        }
    }

    /// Whether a qualifier that names this schema (`app.users.role`) reaches a FROM item that names the table so (`schema`): the same schema spelled alike, or one named without it, which a server that took the reference reads as the current schema's.
    pub(crate) fn schema_reaches(&self, schema: Option<&str>) -> bool {
        match (self.schema, schema) {
            (None, _) | (Some(_), None) => true,
            (Some(a), Some(b)) => a == b,
        }
    }
}

/// A column reference, as the table that qualifies it, with that table's schema where it gives one, and the column's name: `role`, `u.role`, `app.users.role`. `None` for anything else.
pub(crate) fn column_reference(e: &syntax::mysql::ast::Expr) -> Option<(Option<TableName<'_>>, &str)> {
    use syntax::mysql::ast::Expr;
    match e {
        Expr::Identifier(column) => Some((None, &column.value)),
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [t, c] => Some((Some(TableName { schema: None, table: &t.value }), &c.value)),
            [s, t, c] => Some((Some(TableName { schema: Some(&s.value), table: &t.value }), &c.value)),
            _ => None,
        },
        Expr::Nested(inner) => column_reference(inner),
        _ => None,
    }
}

/// Whether two names may be one on some server: equal without regard to ASCII case, or, where
/// either holds a letter past ASCII, as many characters long with each pair of characters one
/// that a server's folding may make equal: two past ASCII, or one past ASCII whose own lower or
/// upper case holds the other, as `İ` holds `i` and the Kelvin sign `k`.
pub(crate) fn may_match(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return false;
    }
    let folds = |x: char, y: char| match (x.is_ascii(), y.is_ascii()) {
        (true, true) => x.eq_ignore_ascii_case(&y),
        (false, false) => true,
        (true, false) => y.to_lowercase().chain(y.to_uppercase()).any(|c| c.eq_ignore_ascii_case(&x)),
        (false, true) => x.to_lowercase().chain(x.to_uppercase()).any(|c| c.eq_ignore_ascii_case(&y)),
    };
    a.chars().count() == b.chars().count() && a.chars().zip(b.chars()).all(|(x, y)| folds(x, y))
}

/// The position, among one scope's names as written, of the one `name` reaches: the only one it
/// may match ([`may_match`]). `None` where none does, and where two do: a server that keeps
/// case takes the one spelled the same, and one that folds names takes whichever has the column,
/// for a table's alias stands beside a derived table's, a WITH query's or a JSON_TABLE's that
/// differs from it in case alone, or not at all.
pub(crate) fn item<'a>(names: impl IntoIterator<Item = &'a str>, name: &str) -> Option<usize> {
    let mut matched = names.into_iter().enumerate().filter(|(_, n)| may_match(n, name)).map(|(i, _)| i);
    match (matched.next(), matched.next()) {
        (Some(i), None) => Some(i),
        _ => None,
    }
}

/// Per name the catalog was asked for, as written, the names the rows it answered came back
/// under. The catalog compares names as the server does, so a row under another case came back for
/// the name asked on a server that folds names, and on one that keeps case only the name itself
/// comes back.
#[derive(Debug, Default)]
pub(crate) struct Answers(pub(crate) std::collections::HashMap<String, Vec<String>>);

impl Answers {
    /// The server's name for the table a statement names `asked`: the one name its rows came back
    /// under. `None` where the catalog was not asked for it, or answered with no row, as for a
    /// TEMPORARY table, which `information_schema` does not list.
    pub(crate) fn name(&self, asked: &str) -> Option<&str> {
        match self.0.get(asked)?.as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }

    pub(crate) fn extend(&mut self, other: Answers) {
        self.0.extend(other.0);
    }
}

/// What a bare name in FROM reads, given the names of the WITH queries in scope, outermost first.
#[derive(Debug, PartialEq)]
pub(crate) enum Reads {
    /// The WITH query at this position.
    With(usize),
    /// A table, or a view, of that name.
    Table,
    /// Not known: the innermost WITH query the name may match ([`may_match`]) is what a
    /// server that folds names reads, and one that keeps case reads it only where it is spelled the
    /// same, else a WITH query further out or a table.
    Unknown,
}

/// What a bare name in FROM reads among the WITH queries `ctes` names ([`Reads`]).
pub(crate) fn with_query<'a>(ctes: impl IntoIterator<Item = &'a str>, name: &str) -> Reads {
    match ctes.into_iter().enumerate().filter(|(_, c)| may_match(c, name)).last() {
        Some((i, c)) if c == name => Reads::With(i),
        Some(_) => Reads::Unknown,
        None => Reads::Table,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_reaches_what_it_reaches_whether_the_server_keeps_case_or_folds_it() {
        assert_eq!(item(["A", "b"], "a"), Some(0));
        assert_eq!(item(["A", "b"], "A"), Some(0));
        assert_eq!(item(["A", "a"], "A"), None);
        assert_eq!(item(["d", "d"], "d"), None);
        assert_eq!(item(["A"], "c"), None);
        assert_eq!(with_query(["c", "C"], "C"), Reads::With(1));
        assert_eq!(with_query(["C", "c"], "C"), Reads::Unknown);
        assert_eq!(with_query(["C"], "c"), Reads::Unknown);
        assert_eq!(with_query(["C"], "d"), Reads::Table);
        // A server that folds names folds `Ä` to `ä`, and `İ` to `i`.
        assert_eq!(item(["Ä", "ä"], "ä"), None);
        assert_eq!(item(["Ä", "b"], "ä"), Some(0));
        assert_eq!(item(["İd", "id"], "id"), None);
        assert_eq!(item(["Äb", "ä"], "ä"), Some(1));
        assert_eq!(with_query(["Ä"], "ä"), Reads::Unknown);
        assert_eq!(with_query(["Ä"], "Ä"), Reads::With(0));
        assert!(may_match("straße", "STRAßE"));
        assert!(!may_match("ä", "äb"));
        assert!(may_match("\u{212A}ey", "key"));
        assert!(!may_match("ä", "a"));
        // A name takes the one name its own rows came back under, and none where it has none.
        let answers = Answers([("Users".to_string(), vec!["users".to_string()]), ("users".to_string(), vec!["users".to_string()]), ("t".to_string(), Vec::new())].into_iter().collect());
        assert_eq!(answers.name("Users"), Some("users"));
        assert_eq!(answers.name("users"), Some("users"));
        assert_eq!(answers.name("t"), None);
        assert_eq!(answers.name("USERS"), None);
    }
}
