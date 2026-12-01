//! Where a JSON_TABLE column's collation would decide a statement's result.
//!
//! MySQL gives a JSON_TABLE column of a character type the connection's collation unless its
//! definition names one, and every driver opens its own: mysql2 `utf8mb4_unicode_ci`, Rust's sqlx
//! 0.9 the server's, go-sql-driver `utf8mb4_general_ci`. Wherever the column's value is compared,
//! sorted, grouped, deduplicated, searched or turned into another text, the result follows that
//! collation, so the same statement returns other rows on another connection, or fails with
//! "Illegal mix of collations". A value passed through as it is reads the same on every connection:
//! a column of the statement's own rows, a value it inserts or assigns, a value inside a JSON
//! document, and a null test.
//!
//! So a column that names no collation may appear only in those places. Any other place is refused,
//! read off the parser's tree of the statement: every reference that could name the column is found,
//! whatever expression holds it, and a place this list does not know is refused, so the check never
//! lets a session-dependent statement through, at the cost of refusing a few that are safe, whose fix
//! is the same `collate`. An ENUM or a SET column that names none matches a value to its labels in the
//! connection's collation, so it is refused where it is defined. A column that names only the
//! character set `utf8mb4` takes the session's `default_collation_for_utf8mb4`, so it counts as naming
//! none.

use syntax::mysql::kind_name;
use syntax::{NodeId, Tree};

/// A place the statement depends on a JSON_TABLE column's collation, as offsets of the text the tree
/// was read from.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub start: usize,
    pub end: usize,
    /// The column, as it is written in its JSON_TABLE.
    pub column: String,
    /// Refused where it is defined: an ENUM or a SET, whose labels a value matches.
    pub labels: bool,
    /// The statement does not read as a tree, so where its JSON_TABLE's columns go can't be told:
    /// noted, not refused, since the server may read what the engine's grammar does not.
    pub unread: bool,
}

/// What a JSON_TABLE column's definition leaves to the connection.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Needs {
    /// Its value's collation.
    Collation,
    /// The collation its labels are matched in.
    Labels,
}

struct Column {
    /// The JSON_TABLE, which a NATURAL join compares the columns of where it is one of its sides.
    table: NodeId,
    /// The SELECT whose FROM holds the JSON_TABLE, which a bare `*` of that SELECT reads.
    select: Option<NodeId>,
    /// The JSON_TABLE's alias, unquoted.
    alias: Option<String>,
    name: String,
    needs: Needs,
}

/// Each place in `tree` the result depends on the collation of a JSON_TABLE column that names none,
/// in text order. `written` says whether an offset is text a structured parameter's expansion wrote,
/// whose JSON_TABLEs are Reylo's own and compile as they always have. A statement that does not read
/// as a tree gives one `unread` entry, at its first JSON_TABLE the author wrote, since nothing in it
/// can be placed.
pub fn refusals(tree: &Tree, written: &dyn Fn(usize) -> bool) -> Vec<Refusal> {
    if !tree.errors.is_empty() {
        return (0..tree.nodes.len() as NodeId)
            .filter(|&id| tree.node(id).leaf && kind(tree, id) == "\"JSON_TABLE\"" && !written(tree.node(id).start as usize))
            .take(1)
            .map(|id| Refusal { start: tree.node(id).start as usize, end: tree.node(id).end as usize, column: String::new(), labels: false, unread: true })
            .collect();
    }
    let parents = parents(tree);
    let mut columns = Vec::new();
    let mut out = Vec::new();
    for id in 0..tree.nodes.len() as NodeId {
        if kind(tree, id) == "JsonTable" && !written(tree.node(id).start as usize) {
            let alias = alias(tree, id);
            let select = std::iter::successors(Some(id), |&n| parents[n as usize]).find(|&n| kind(tree, n) == "SelectStmt");
            json_columns(tree, id, id, select, &alias, &mut columns, &mut out);
        }
    }
    if columns.is_empty() {
        return out;
    }
    let matches = |qualifier: Option<&str>, name: &str| columns.iter().filter(move |c| c.needs == Needs::Collation && same(&c.name, name) && qualifier.is_none_or(|q| c.alias.as_deref().is_some_and(|a| same(a, q)))).collect::<Vec<_>>();
    for id in 0..tree.nodes.len() as NodeId {
        let node = tree.node(id);
        if written(node.start as usize) && kind(tree, id) != "JoinTable" {
            continue;
        }
        let refuse = |column: &str| Refusal { start: node.start as usize, end: node.end as usize, column: column.to_string(), labels: false, unread: false };
        match kind(tree, id) {
            "SimpleIdent" => {
                let parts: Vec<String> = tree.children(id).iter().filter(|&&c| kind(tree, c) == "Identifier").map(|&c| unquote(tree.slice(c))).collect();
                // `name`, `alias.name` or `schema.alias.name`.
                let (qualifier, name) = match parts.as_slice() {
                    [name] => (None, name),
                    [.., qualifier, name] => (Some(qualifier.as_str()), name),
                    [] => continue,
                };
                if let Some(c) = matches(qualifier, name).first() {
                    if !passes_through(tree, &parents, id) {
                        out.push(refuse(&c.name));
                    }
                }
            }
            // A column a USING list joins on is compared, where the join's sides hold its JSON_TABLE:
            // one reached through a derived table or a WITH query is refused where that query reads it.
            "ColumnName" if parents[id as usize].is_some_and(|p| kind(tree, p) == "ColumnNameList" && under(tree, &parents, p, "JoinTable")) => {
                let name = tree.children(id).iter().filter(|&&c| kind(tree, c) == "Identifier").map(|&c| unquote(tree.slice(c))).last().unwrap_or_default();
                let join = std::iter::successors(Some(id), |&n| parents[n as usize]).find(|&n| kind(tree, n) == "JoinTable").expect("under a JoinTable");
                let roots = operands(tree, &parents, join);
                if let Some(c) = matches(None, &name).into_iter().find(|c| joins(tree, &parents, &roots, c)) {
                    out.push(refuse(&c.name));
                }
            }
            // A natural join compares every column its two sides share, a JSON_TABLE's among them.
            // Judged by its NATURAL, which a join beside an expansion's text may hold where the join
            // itself starts in that text.
            "JoinTable" if tree.children(id).iter().any(|&c| kind(tree, c) == "\"NATURAL\"" && !written(tree.node(c).start as usize)) => {
                let roots = operands(tree, &parents, id);
                if let Some(c) = columns.iter().find(|c| c.needs == Needs::Collation && joins(tree, &parents, &roots, c)) {
                    out.push(refuse(&c.name));
                }
            }
            // A `*` passes every column through, where a column of the statement's rows would.
            "Field" if tree.children(id).iter().any(|&c| kind(tree, c) == "'*'") => {
                let qualifier = match tree.children(id) {
                    [q, _, _] => Some(unquote(tree.slice(*q))),
                    _ => None,
                };
                // `t.*` reads the table its qualifier names; a bare `*` the tables of its own SELECT.
                let select = std::iter::successors(Some(id), |&n| parents[n as usize]).find(|&n| kind(tree, n) == "SelectStmt");
                let reads = |c: &&Column| match qualifier.as_deref() {
                    Some(q) => c.alias.as_deref().is_some_and(|a| same(a, q)),
                    None => c.select == select,
                };
                if let Some(c) = columns.iter().filter(|c| c.needs == Needs::Collation).find(reads) {
                    if !projected(tree, &parents, id) {
                        out.push(refuse(&c.name));
                    }
                }
            }
            _ => {}
        }
    }
    out.sort_by_key(|r| r.start);
    out
}

fn kind(tree: &Tree, id: NodeId) -> &'static str {
    kind_name(tree.node(id).kind)
}

fn parents(tree: &Tree) -> Vec<Option<NodeId>> {
    let mut parents = vec![None; tree.nodes.len()];
    for id in 0..tree.nodes.len() as NodeId {
        for &c in tree.children(id) {
            parents[c as usize] = Some(id);
        }
    }
    parents
}

fn under(tree: &Tree, parents: &[Option<NodeId>], id: NodeId, wanted: &str) -> bool {
    std::iter::successors(Some(id), |&n| parents[n as usize]).any(|n| kind(tree, n) == wanted)
}

/// Whether two names may be one to MySQL, which compares names by utf8mb3_general_ci's case
/// mapping. Folding every letter's case, beyond ASCII, makes names one where MySQL does: `Ä` names
/// `ä`, and the Kelvin sign names `k`. Unicode lowers `İ` to `i` and a combining dot, where MySQL
/// lowers it to `i`, so the dot is dropped. MySQL also writes a character past the Basic
/// Multilingual Plane as `?` in a name, so `x😀` and `x?` are one. Where the two foldings differ
/// otherwise, this one makes more names one than MySQL, which only refuses more.
fn same(a: &str, b: &str) -> bool {
    let fold = |s: &str| s.chars().map(|c| if c > '\u{FFFF}' { '?' } else { c }).flat_map(char::to_uppercase).flat_map(char::to_lowercase).filter(|&c| c != '\u{0307}').collect::<String>();
    fold(a) == fold(b)
}

/// A name or a character set's name as MySQL reads it: in backquotes, in double quotes under
/// ANSI_QUOTES, or in single quotes, its quote doubled inside.
fn unquote(text: &str) -> String {
    for q in ['`', '"', '\''] {
        if let Some(inner) = text.strip_prefix(q).and_then(|t| t.strip_suffix(q)).filter(|_| text.len() > 1) {
            return inner.replace(&format!("{q}{q}"), &q.to_string());
        }
    }
    text.to_string()
}

/// A JSON_TABLE's alias, which its own `AS` part holds.
fn alias(tree: &Tree, json_table: NodeId) -> Option<String> {
    let mut found = None;
    let mut stack: Vec<NodeId> = tree.children(json_table).iter().copied().filter(|&c| kind(tree, c) == "TableAsNameOpt").collect();
    while let Some(n) = stack.pop() {
        if kind(tree, n) == "Identifier" {
            found = Some(unquote(tree.slice(n)));
        } else {
            stack.extend(tree.children(n).iter().copied());
        }
    }
    found
}

/// The columns of a JSON_TABLE's COLUMNS list that leave their collation to the connection, nested
/// ones included; each ENUM or SET among them is refused where it is defined.
fn json_columns(tree: &Tree, table: NodeId, id: NodeId, select: Option<NodeId>, alias: &Option<String>, columns: &mut Vec<Column>, out: &mut Vec<Refusal>) {
    for &c in tree.children(id) {
        match kind(tree, c) {
            "JsonTableColumn" => {
                let kids = tree.children(c);
                let named = kids.first().is_some_and(|&n| kind(tree, n) == "Identifier") && kids.get(1).is_some_and(|&t| kind(tree, t) == "RoutineType");
                if named {
                    let name = unquote(tree.slice(kids[0]));
                    if let Some(needs) = needs(tree, kids[1]) {
                        if needs == Needs::Labels {
                            let n = tree.node(c);
                            out.push(Refusal { start: n.start as usize, end: n.end as usize, column: name.clone(), labels: true, unread: false });
                        }
                        columns.push(Column { table, select, alias: alias.clone(), name, needs });
                    }
                }
                json_columns(tree, table, c, select, alias, columns, out);
            }
            _ => json_columns(tree, table, c, select, alias, columns, out),
        }
    }
}

/// What a column's type leaves to the connection. Only a binary string, a number, a date or a time,
/// JSON, a spatial type, a national character type (utf8mb3, with one default collation) and a type
/// that names a character set other than utf8mb4 have no collation of the connection's; any other
/// type has, so a type this does not know counts as one that has. `BINARY` after a type names no
/// collation in a JSON_TABLE column: MySQL keeps the connection's.
fn needs(tree: &Tree, routine: NodeId) -> Option<Needs> {
    let kids = tree.children(routine);
    // `type COLLATE name`: the collation is named.
    if kids.len() > 1 || kids.iter().any(|&k| kind(tree, k) == "\"COLLATE\"") {
        return None;
    }
    let field = *kids.first()?;
    let ty = tree.children(field).first().copied().unwrap_or(field);
    if kind(tree, ty) != "StringType" {
        return None;
    }
    let first = tree.children(ty).first().map(|&s| kind(tree, s)).unwrap_or_default();
    if matches!(first, "\"BINARY\"" | "\"VARBINARY\"" | "BlobType" | "\"JSON\"" | "NChar" | "NVarchar") {
        return None;
    }
    for n in descendants(tree, ty) {
        match kind(tree, n) {
            // A quoted name's backslash escapes read as the character after them, so a name that is
            // utf8mb4 once they are dropped may be it.
            "CharsetName" if !unquote(tree.slice(n).trim()).replace('\\', "").eq_ignore_ascii_case("utf8mb4") => return None,
            // ASCII, UNICODE and BYTE name latin1, ucs2 and binary.
            "\"ASCII\"" | "\"UNICODE\"" | "\"BYTE\"" => return None,
            _ => {}
        }
    }
    Some(if matches!(first, "\"ENUM\"" | "\"SET\"") { Needs::Labels } else { Needs::Collation })
}

fn collect_leaves(tree: &Tree, id: NodeId, out: &mut Vec<NodeId>) {
    if tree.node(id).leaf {
        out.push(id);
    }
    for &c in tree.children(id) {
        collect_leaves(tree, c, out);
    }
}

/// Whether the reference at `id` passes the value through as it is: up through nodes that only wrap
/// it, to a column of the statement's own rows, an assigned value, a JSON constructor's argument or a
/// null test, or under an explicit COLLATE or BINARY.
fn passes_through(tree: &Tree, parents: &[Option<NodeId>], id: NodeId) -> bool {
    let mut cur = id;
    while let Some(p) = parents[cur as usize] {
        let kids = tree.children(p);
        match kind(tree, p) {
            "SimpleExpr" | "BitExpr" | "PredicateExpr" | "BoolPri" | "Expression" if kids.len() == 1 => cur = p,
            // `(x)` is x.
            "SimpleExpr" if kids.len() == 3 && kind(tree, kids[0]) == "'('" && kids[1] == cur && kind(tree, kids[2]) == "')'" => cur = p,
            // `x IS [NOT] NULL`.
            "BoolPri" if kids.len() == 3 && kind(tree, kids[2]) == "\"NULL\"" && kind(tree, kids[1]) == "IsOrNotOp" => return true,
            // `BINARY x`: the value is a binary string, which has no collation.
            "SimpleExpr" if kids.len() == 2 && kind(tree, kids[0]) == "\"BINARY\"" && kids[1] == cur => return true,
            // `x COLLATE name`: the value's collation is the one named.
            "SimpleExpr" if kids.get(1).is_some_and(|&k| kind(tree, k) == "\"COLLATE\"") && kids[0] == cur => return true,
            "Field" => return projected(tree, parents, p),
            "ExprOrDefault" => return parents[p as usize].is_some_and(|a| kind(tree, a) == "Assignment"),
            "SumExpr" => {
                let mut leaves = Vec::new();
                for &k in kids.iter().filter(|&&k| k != cur) {
                    collect_leaves(tree, k, &mut leaves);
                }
                let distinct = leaves.iter().any(|&l| matches!(kind(tree, l), "\"DISTINCT\"" | "\"DISTINCTROW\""));
                // A JSON aggregate's strings compare as JSON's own; a COUNT counts the values there are.
                return kids.first().is_some_and(|&k| matches!(kind(tree, k), "\"JSON_ARRAYAGG\"" | "\"JSON_OBJECTAGG\"" | "builtinCount")) && !distinct;
            }
            "ExpressionList" | "ExpressionListOpt" => {
                let mut list = p;
                while let Some(up) = parents[list as usize].filter(|&u| matches!(kind(tree, u), "ExpressionList" | "ExpressionListOpt")) {
                    list = up;
                }
                return parents[list as usize].is_some_and(|f| kind(tree, f) == "FunctionCallGeneric" && tree.children(f).first().is_some_and(|&n| matches!(tree.slice(n).to_ascii_lowercase().as_str(), "json_object" | "json_array")));
            }
            _ => return false,
        }
    }
    false
}

/// Whether a select-list field passes its value through as a column of the statement's own rows: a
/// field of the statement's SELECT, or of the SELECT an INSERT or a REPLACE writes, that no DISTINCT,
/// GROUP BY, HAVING, window, QUALIFY or set operation compares, and whose ORDER BY, if any, sorts only
/// by qualified columns.
fn projected(tree: &Tree, parents: &[Option<NodeId>], field: NodeId) -> bool {
    // The name the field's column goes by, which a bare ORDER BY name may mean: its alias, else the
    // name it reads. A `*`, or a name this can't read as MySQL does, goes by every name.
    let output = {
        let kids = tree.children(field);
        let mut leaves = Vec::new();
        if let Some(&as_name) = kids.get(1) {
            collect_leaves(tree, as_name, &mut leaves);
        }
        if leaves.is_empty() {
            if let Some(&expr) = kids.first().filter(|&&e| kind(tree, e) != "'*'" && kids.len() <= 2) {
                let inner = collapse(tree, expr);
                if kind(tree, inner) == "SimpleIdent" {
                    collect_leaves(tree, inner, &mut leaves);
                }
            }
        }
        // MySQL reads a quoted alias's escapes, drops its leading space and keeps its first 256 bytes,
        // and names a field with no alias that reads no name, as `(j.v)`, by its text,
        // so only a plain name, no longer than a column's 64 characters, is one whose every spelling
        // this can tell apart.
        leaves.last().map(|&l| tree.slice(l)).filter(|text| !text.starts_with(['\'', '"'])).map(unquote).filter(|name| !name.is_empty() && name.chars().count() <= 64 && name.chars().all(|c| !c.is_whitespace() && !c.is_control() && c != '\\'))
    };
    let Some(select) = std::iter::successors(Some(field), |&n| parents[n as usize]).find(|&n| kind(tree, n) == "SelectStmt") else { return false };
    // The SELECT is the statement's, past a WITH clause, or the rows an INSERT or a REPLACE writes.
    let mut up = select;
    if let Some(p) = parents[up as usize].filter(|&p| kind(tree, p) == "SelectStmtWithClause" && tree.children(p).last() == Some(&up)) {
        up = p;
    }
    let ok = match parents[up as usize].map(|p| kind(tree, p)) {
        Some("Statement") => true,
        Some("InsertValues") => parents[parents[up as usize].unwrap() as usize].is_some_and(|w| matches!(kind(tree, w), "InsertIntoStmt" | "ReplaceIntoStmt")),
        _ => false,
    };
    if !ok {
        return false;
    }
    let mut parts = Vec::new();
    let mut stack = vec![select];
    while let Some(n) = stack.pop() {
        match kind(tree, n) {
            "SelectStmtOpts" | "SelectStmtGroup" | "HavingClause" | "WindowClauseOptional" | "QualifyClause" | "OrderByOptional" => parts.push(n),
            // Another SELECT's clauses are its own.
            "SubSelect" | "SetOprStmt" => {}
            _ => stack.extend(tree.children(n).iter().copied()),
        }
    }
    for part in parts {
        let mut leaves = Vec::new();
        collect_leaves(tree, part, &mut leaves);
        match kind(tree, part) {
            "SelectStmtOpts" if leaves.iter().any(|&l| matches!(kind(tree, l), "\"DISTINCT\"" | "\"DISTINCTROW\"")) => return false,
            "SelectStmtGroup" | "HavingClause" | "WindowClauseOptional" | "QualifyClause" if !leaves.is_empty() => return false,
            // Beside a column passed through, an ORDER BY may sort only by a column: a qualified one,
            // or a bare name that can't be the field's. A position or any other expression may sort
            // by the field.
            "OrderByOptional" => {
                for item in descendants(tree, part).filter(|&n| kind(tree, n) == "ByItem") {
                    let Some(&expr) = tree.children(item).first() else { continue };
                    let inner = collapse(tree, expr);
                    let parts: Vec<NodeId> = tree.children(inner).iter().copied().filter(|&c| kind(tree, c) == "Identifier").collect();
                    let column = kind(tree, inner) == "SimpleIdent"
                        && match parts.as_slice() {
                            [name] => output.as_deref().is_some_and(|out| !same(&unquote(tree.slice(*name)), out)),
                            _ => true,
                        };
                    if !column {
                        return false;
                    }
                }
            }
            _ => {}
        }
    }
    true
}

/// The node `id` only wraps, down a chain of nodes with one child each.
/// The subtrees holding the tables a join's USING or NATURAL compares: the join's own, and the left
/// operand of each join MySQL reads it under. The grammar nests the joins after a join with no ON or
/// USING of its own in its right operand, `a JOIN (b JOIN c USING (v) JOIN d USING (x))`, which MySQL
/// reads as `((a JOIN b) JOIN c USING (v)) JOIN d USING (x)`, so `a` is an operand of `USING (v)` and
/// `d` is not.
fn operands(tree: &Tree, parents: &[Option<NodeId>], join: NodeId) -> Vec<NodeId> {
    let (mut roots, mut at) = (vec![join], join);
    while let Some((r, outer)) = parents[at as usize].filter(|&r| kind(tree, r) == "TableRef").and_then(|r| parents[r as usize].filter(|&o| kind(tree, o) == "JoinTable").map(|o| (r, o))) {
        match tree.children(outer) {
            // The left operand of a later join, whose own operands are no part of this one.
            [left, ..] if *left == r => at = outer,
            [left, op, right] if *right == r && matches!(kind(tree, *op), "CrossOpt" | "\"STRAIGHT_JOIN\"") => {
                roots.push(*left);
                at = outer;
            }
            _ => break,
        }
    }
    roots
}

/// Whether a JSON_TABLE's columns are among those a join's tables give it: the JSON_TABLE is one of
/// its tables, not one a derived table or a subquery in them reads.
fn joins(tree: &Tree, parents: &[Option<NodeId>], roots: &[NodeId], c: &Column) -> bool {
    let select = std::iter::successors(Some(roots[0]), |&n| parents[n as usize]).find(|&n| kind(tree, n) == "SelectStmt");
    c.select == select && roots.iter().any(|&root| descendants(tree, root).any(|n| n == c.table))
}

fn collapse(tree: &Tree, id: NodeId) -> NodeId {
    let mut n = id;
    while let [only] = tree.children(n) {
        if kind(tree, n) == "SimpleIdent" {
            break;
        }
        n = *only;
    }
    n
}

fn descendants<'t>(tree: &'t Tree, id: NodeId) -> impl Iterator<Item = NodeId> + 't {
    let mut stack = vec![id];
    std::iter::from_fn(move || {
        let n = stack.pop()?;
        stack.extend(tree.children(n).iter().rev().copied());
        Some(n)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const JT: &str = "json_table(?, '$[*]' columns (v varchar(9) path '$', n int path '$.n', k varchar(9) collate utf8mb4_bin path '$.k', l varchar(9) character set latin1 path '$.l'))";

    /// The columns each statement is refused for, `#` standing for the JSON_TABLE above.
    fn refused(sql: &str) -> Vec<String> {
        let sql = sql.replace('#', JT);
        let tree = syntax::mysql::parse_tree(&sql);
        assert!(tree.errors.is_empty(), "{sql}: {:?}", tree.errors);
        refusals(&tree, &|_| false).into_iter().map(|r| format!("{}{}", r.column, if r.labels { " (labels)" } else { "" })).collect()
    }

    #[test]
    fn a_value_passed_through_as_it_is_needs_no_collation() {
        for sql in [
            "select j.v, v, j.n from # j",
            "select j.v as name from # j order by j.n desc, attack.j.n",
            "select j.v, u.id from u, # j order by id, n",
            "select count(j.v) from # j",
            "select j.n from # j where binary j.v = binary 'a'",
            "select j.n from json_table(?, '$' columns (v varchar(9) character set 'latin1' path '$', w nvarchar(9) path '$.w', x national varchar(9) path '$.x')) j where j.v = 'a' and j.w = 'a' and j.x = 'a'",
            "select * from # j",
            "select j.* from # j limit 3",
            "insert into t (a, b) select j.v, j.n from # j",
            "insert into t (a) with x as (select 1) select j.v from # j",
            "with x as (select 1) select j.v from # j",
            "insert into t (a) select j.n from # j on duplicate key update a = j.v",
            "update t join # j on t.id = j.n set t.a = j.v",
            "select json_object('v', j.v), json_array(j.v, 1), json_arrayagg(j.v), json_objectagg(j.v, j.n) from # j",
            "select j.n from # j where j.v is not null and j.v is null",
            "select j.n from # j where j.v collate utf8mb4_bin = 'a'",
            "with x as (select * from u) select x.id, j.n from x, # j",
            "select j.n from # j where j.k = 'a' and j.l = 'a' group by j.k order by j.l",
            "select distinct j.n from # j",
            "select u.v from u join # j on u.id = j.n where u.v = 'a'",
            "select (j.v) as v, ((j.v)) from # j",
            "insert into t (a) select (j.v) from # j",
            "select j.n from # j, u join w using (v)",
        ] {
            assert_eq!(refused(sql), Vec::<String>::new(), "{sql}");
        }
    }

    #[test]
    fn a_value_compared_sorted_grouped_or_turned_into_other_text_is_refused() {
        for sql in [
            "select j.n from # j where j.v = 'a'",
            "select j.n from # j where v in ('a', 'b')",
            "select j.n from # j where j.v like 'a%'",
            "select j.n from # j join u on u.v = j.v",
            "select j.n from # j join u using (v)",
            "select j.n from # j natural join u",
            "select distinct j.v from # j",
            "select distinct * from # j",
            "select r.n from (select * from # j) r",
            "select j.n from # j where j.`V` = 'a'",
            "select j.n from # j where db.j.v = 'a'",
            "select j.v as x from # j order by (x)",
            "select j.v as 'x' from # j order by x",
            "select j.v as `Ä` from # j order by ä",
            "select j.v as ' x' from # j order by x",
            "select j.v as `x\u{1F600}` from # j order by `x?`",
            "select j.v as `\\x` from # j order by x",
            "select j.v as \"x\" from # j order by y",
            "select * from # j order by n",
            "select j.v from # j order by +1",
            "select j.v from # j order by (1)",
            "select j.v, j.n from # j order by 2",
            "select count(distinct j.v) from # j",
            "select j.v from # j group by j.v",
            "select j.v as x from # j order by x",
            "select j.v from # j order by 1",
            "select j.v from # j order by j.v",
            "select j.v from # j union all select v from u",
            "select max(j.v) from # j",
            "select count(*) over (partition by j.v) from # j",
            "select upper(j.v), concat(j.v, '!') from # j",
            "select case j.v when 'a' then 1 end from # j",
            "select (select j.v from # j limit 1)",
            "select r.v from (select j.v from # j) r",
            "with r as (select j.v from # j) select r.n from r",
            "select n from u where u.v in (select j.v from # j)",
            "update t join # j on t.a = j.v set t.b = 1",
            "delete t from t join # j on t.a = j.v",
            "insert into t (a) select j.n from # j on duplicate key update a = if(j.v = 'a', 1, 0)",
            "select j.n from # j where json_extract(j.v, '$') = 1",
            "select cast(j.v as char) from # j",
        ] {
            assert!(!refused(sql).is_empty(), "{sql}");
            assert!(refused(sql).iter().all(|c| c == "v"), "{sql}: {:?}", refused(sql));
        }
    }

    #[test]
    fn a_statement_that_does_not_read_is_refused_at_its_json_table_and_an_expansion_is_judged_by_its_own_text() {
        let tree = syntax::mysql::parse_tree("select j.v from json_table(?, '$' columns (v varchar(9) path '$')) j where j.v = = 'a'");
        assert!(!tree.errors.is_empty());
        let refused = refusals(&tree, &|_| false);
        assert!(refused.len() == 1 && refused[0].unread, "{refused:?}");
        assert!(refusals(&tree, &|_| true).is_empty());
        // A NATURAL join the expansion's text starts is the author's where its NATURAL is.
        let sql = "select r.x from (select 1 as x) r natural join json_table(?, '$' columns (v varchar(9) path '$')) j";
        let tree = syntax::mysql::parse_tree(sql);
        let natural = sql.find("natural").unwrap();
        assert_eq!(refusals(&tree, &|at| at < natural - 4).len(), 1);
        // A NATURAL join of other tables compares none of the JSON_TABLE's columns.
        let tree = syntax::mysql::parse_tree("select j.v from json_table(?, '$' columns (v varchar(9) path '$')) j, (users natural join profiles)");
        assert!(refusals(&tree, &|_| false).is_empty());
    }

    #[test]
    fn a_name_matches_as_mysql_folds_its_case_beyond_ascii() {
        let tree = syntax::mysql::parse_tree("select j.n from json_table(?, '$' columns (`ä` varchar(9) path '$', k varchar(9) path '$.k', title varchar(9) path '$.t', n int path '$.n')) j where j.`Ä` = 'a' or j.`\u{212A}` = 'a' or j.`t\u{130}tle` = 'a'");
        assert!(tree.errors.is_empty(), "{:?}", tree.errors);
        assert_eq!(refusals(&tree, &|_| false).iter().map(|r| r.column.as_str()).collect::<Vec<_>>(), ["ä", "k", "title"]);
        let tree = syntax::mysql::parse_tree("select j.n from json_table(?, '$' columns (`x\u{1F600}` varchar(9) path '$', n int path '$.n')) j where j.`x\u{1F389}` = 'a' or j.`x?` = 'a'");
        assert_eq!(refusals(&tree, &|_| false).len(), 2);
        let long = "a".repeat(300);
        let sql = format!("select j.v as `{long}` from json_table(?, '$' columns (v varchar(9) path '$')) j order by `{}`", &long[..256]);
        let tree = syntax::mysql::parse_tree(&sql);
        assert_eq!(refusals(&tree, &|_| false).len(), 1);
    }

    #[test]
    fn a_type_that_names_no_collation_of_its_own_needs_one_however_it_is_spelled() {
        for column in ["v long character varying", "v varchar(9) binary", "v char(9) binary", "v text binary", "v varchar(9) character set 'utf8mb4'", "v varchar(9) charset utf8mb4", "v varchar(9) character set 'utf8\\mb4'"] {
            let sql = format!("select j.n from json_table(?, '$' columns ({column} path '$', n int path '$.n')) j where j.v = 'a'");
            let tree = syntax::mysql::parse_tree(&sql);
            assert!(tree.errors.is_empty(), "{sql}: {:?}", tree.errors);
            assert_eq!(refusals(&tree, &|_| false).len(), 1, "{column}");
        }
    }

    #[test]
    fn an_enum_or_a_set_is_refused_where_it_is_defined_and_a_utf8mb4_column_needs_its_collation() {
        let tree = syntax::mysql::parse_tree("select j.e, j.s from json_table(?, '$' columns (e enum('a', 'b') path '$.e', s set('a') path '$.s', f enum('a') collate utf8mb4_bin path '$.f')) j");
        assert_eq!(refusals(&tree, &|_| false).iter().map(|r| (r.column.as_str(), r.labels)).collect::<Vec<_>>(), [("e", true), ("s", true)]);
        let tree = syntax::mysql::parse_tree("select j.n from json_table(?, '$' columns (c varchar(9) character set utf8mb4 path '$', n int path '$.n')) j where j.c = 'a'");
        assert_eq!(refusals(&tree, &|_| false).iter().map(|r| r.column.as_str()).collect::<Vec<_>>(), ["c"]);
    }

    #[test]
    fn a_column_a_nested_path_defines_counts_and_text_an_expansion_wrote_does_not() {
        let sql = "select t.n from json_table(?, '$' columns (nested path '$.t[*]' columns (tag varchar(9) path '$'), n int path '$.n')) t where t.tag = 'a'";
        assert_eq!(refused(sql), ["tag"]);
        let tree = syntax::mysql::parse_tree(sql);
        assert!(refusals(&tree, &|_| true).is_empty());
    }

    #[test]
    fn a_name_of_another_table_or_scope_is_not_the_columns() {
        assert_eq!(refused("select u.v from u, # j where u.v = 'a' and j.n = 1"), Vec::<String>::new());
        assert_eq!(refused("select `J`.`V` from # j where `j`.`v` = 'a'"), ["v"]);
        // An unqualified name may be the column, so it counts.
        assert_eq!(refused("select n from u, # j where v = 'a'"), ["v"]);
        // A USING list joins the columns of its own sides.
        assert_eq!(refused("select j.n from u join # j using (v)"), ["v"]);
        assert_eq!(refused("select j.n from # j join u using (v)"), ["v"]);
        // MySQL reads `j JOIN u JOIN w USING (v)` as `(j JOIN u) JOIN w USING (v)`, so it may compare `j.v`.
        assert_eq!(refused("select j.n from # j join u join w using (v)"), ["v"]);
        assert_eq!(refused("select j.n from # j join u natural join w"), ["v"]);
        assert_eq!(refused("select j.n from # j join u join w using (v) join z using (x)"), ["v"]);
        // A derived table's JSON_TABLE gives the join only the columns its query passes out, which
        // are judged in that query.
        assert_eq!(refused("select 1 from (select 1 as id from # j) as d join u join w using (v)"), Vec::<String>::new());
        assert_eq!(refused("select 1 from (select j.n from # j) as d natural join u"), Vec::<String>::new());
        // A later join's tables are no operands of an earlier USING or NATURAL.
        assert_eq!(refused("select 1 from a join b join c using (v) join # j on true"), Vec::<String>::new());
        assert_eq!(refused("select 1 from a join b natural join c join # j on true"), Vec::<String>::new());
        // A field that reads no name goes by its text, which a bare ORDER BY name may mean.
        assert_eq!(refused("select (j.v) from # j order by x"), ["v"]);
        assert_eq!(refused("select (j.v) = 'a' from # j"), ["v"]);
    }
}
