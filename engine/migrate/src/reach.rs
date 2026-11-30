//! What a migration reaches past the database it runs in, read from the dialect's parse. A shadow
//! is a scratch database on the target's own server, so a statement that changes the server itself
//! (a role, a database, a tablespace, a server setting) or, on MySQL, names another database runs
//! against the real one: `create role` in a shadow makes the role the target's migration then fails
//! to create, and `drop table app.users` drops the table of `app`.

use crate::facts::{Instead, Unreplayable};
use crate::Dialect;
use syntax::postgres::protobuf::{node::Node as N, ObjectType};
use syntax::{NodeId, Tree, ERROR_KIND};

/// The first statement of `sql` a shadow can't replay, with why, however a server reads it.
pub fn unreplayable(sql: &str, d: Dialect) -> Option<Unreplayable> {
    match d {
        Dialect::Postgres => postgres(sql),
        Dialect::Mysql => mysql(sql),
        Dialect::Sqlite => sqlite(sql),
    }
}

/// The first statement of `sql` the dialect's parser can't read, every way a server reads it:
/// what [`unreplayable`] refuses as unread, whatever else it refuses.
pub fn unread(sql: &str, d: Dialect) -> Option<Unreplayable> {
    match d {
        Dialect::Mysql => mysql_readings(sql).1,
        Dialect::Postgres => postgres(sql).filter(|u| u.instead == Some(Instead::Rewrite)),
        Dialect::Sqlite => None,
    }
}

/// The same, as one line: the statement, then why.
pub fn shadow_problem(sql: &str, d: Dialect) -> Option<String> {
    unreplayable(sql, d).map(|u| format!("{}: {}", u.statement, u.why))
}

fn refused(statement: &str, d: Dialect, why: impl Into<String>, instead: Option<Instead>) -> Unreplayable {
    Unreplayable { statement: crate::sql::shown(statement, d), why: why.into(), instead }
}

/// Postgres has no name of another database (`db.schema.table` is refused, as not implemented), so
/// what reaches past a shadow is a statement on what the server keeps for all its databases: a role,
/// a database, a tablespace, a subscription, a setting of the server. A file is sent whole, and the
/// parser is Postgres's own grammar, but a text it can't read is refused all the same, since the
/// server may read it otherwise (`standard_conforming_strings` off, say). Code inside a `do` block or
/// a function's body is text to the parse, and is not checked.
fn postgres(sql: &str) -> Option<Unreplayable> {
    syntax::postgres::on_deep_stack(|| match syntax::postgres::parse(sql, 0) {
        Ok(parsed) => parsed.protobuf.stmts.iter().find_map(|raw| {
            let (why, instead) = postgres_reach(raw.stmt.as_ref()?.node.as_ref()?)?;
            let at = (raw.stmt_location.max(0) as usize).min(sql.len());
            let end = if raw.stmt_len > 0 { (at + raw.stmt_len as usize).min(sql.len()) } else { sql.len() };
            Some(refused(&sql[at..end], Dialect::Postgres, why, Some(instead)))
        }),
        Err(e) => {
            // The statement shown is the one the first error falls in, as the lossless tree places it.
            let tree = syntax::postgres::parse_tree(sql);
            let spans = syntax::statements(syntax::Dialect::Postgres, &tree);
            let at = tree.errors.first().map(|e| e.start);
            let piece = spans.iter().rev().find(|(start, _)| at.is_some_and(|at| *start <= at)).or(spans.first()).map_or(sql, |(start, end)| &sql[*start as usize..*end as usize]);
            let why = match e {
                syntax::postgres::Error::TooDeep => "it nests too deeply".to_string(),
                _ => at.map_or("a syntax error".to_string(), |at| syntax_error(sql, at as usize)),
            };
            Some(unreadable(piece, Dialect::Postgres, &why))
        }
    })
}

/// The refusal of a statement the parser can't read. It says where, and never what the parser met
/// there: its message quotes the text, a password's string included, and a refusal is printed,
/// logged and compiled into an app.
fn unreadable(statement: &str, d: Dialect, why: &str) -> Unreplayable {
    let language = if d == Dialect::Mysql { "MySQL" } else { "Postgres" };
    refused(statement, d, format!("Reylo can't read it as {language} ({why}), so it can't tell that it stays in the shadow"), Some(Instead::Rewrite))
}

fn syntax_error(sql: &str, at: usize) -> String {
    let before = &sql.as_bytes()[..at.min(sql.len())];
    let line = before.iter().rposition(|b| *b == b'\n').map_or(0, |k| k + 1);
    let column = String::from_utf8_lossy(&before[line..]).chars().count() + 1;
    format!("a syntax error at line {}, column {column}", before.iter().filter(|b| **b == b'\n').count() + 1)
}

/// The objects every database of a Postgres server shares, which the shared catalogs hold.
fn server_object(object: i32) -> bool {
    [ObjectType::ObjectRole, ObjectType::ObjectDatabase, ObjectType::ObjectTablespace, ObjectType::ObjectSubscription, ObjectType::ObjectParameterAcl].iter().any(|o| object == *o as i32)
}

fn postgres_reach(node: &N) -> Option<(&'static str, Instead)> {
    const ROLE: &str = "it changes a role, which belongs to the server";
    const SERVER: &str = "it changes the server itself (a database, a tablespace, a subscription or a server setting)";
    let role = |object: i32| object == ObjectType::ObjectRole as i32;
    Some(match node {
        N::CreateRoleStmt(_) | N::AlterRoleStmt(_) | N::AlterRoleSetStmt(_) | N::DropRoleStmt(_) => (ROLE, Instead::Role),
        N::RenameStmt(r) if role(r.rename_type) => (ROLE, Instead::Role),
        N::RenameStmt(r) if server_object(r.rename_type) => (SERVER, Instead::Server),
        N::AlterOwnerStmt(a) if server_object(a.object_type) => (SERVER, Instead::Server),
        N::CreatedbStmt(_)
        | N::AlterDatabaseStmt(_)
        | N::AlterDatabaseSetStmt(_)
        | N::AlterDatabaseRefreshCollStmt(_)
        | N::DropdbStmt(_)
        | N::CreateTableSpaceStmt(_)
        | N::AlterTableSpaceOptionsStmt(_)
        | N::DropTableSpaceStmt(_)
        | N::CreateSubscriptionStmt(_)
        | N::AlterSubscriptionStmt(_)
        | N::DropSubscriptionStmt(_)
        | N::AlterSystemStmt(_) => (SERVER, Instead::Server),
        N::ReassignOwnedStmt(_) | N::DropOwnedStmt(_) => ("it acts on everything a role owns", Instead::Server),
        N::CommentStmt(c) if server_object(c.objtype) => ("it labels a role, a database, a tablespace or a subscription, which belong to the server", Instead::Role),
        N::SecLabelStmt(s) if server_object(s.objtype) => ("it labels a role, a database, a tablespace or a subscription, which belong to the server", Instead::Role),
        N::GrantRoleStmt(_) => ("it grants or revokes a role, which belongs to the server", Instead::Role),
        N::GrantStmt(g) if server_object(g.objtype) => ("it grants or revokes a privilege on a database, a tablespace or a setting, which belong to the server", Instead::Role),
        // A schema's own statements, made with it.
        N::CreateSchemaStmt(c) => return c.schema_elts.iter().find_map(|e| postgres_reach(e.node.as_ref()?)),
        _ => return None,
    })
}

/// MySQL names another database as the first of a dotted object name's parts (`app.users`,
/// `app.p()`, `app.*`) or of a column's three (`app.users.id`), and reaches the server through
/// its accounts, its databases, tablespaces and plugins, its settings, and the statements that
/// act on the server or take the session to another database. The body of a routine, a trigger
/// or an event is read with its statement, since a shadow runs it too when it calls or fires it;
/// the text a `prepare` runs is a value, and is not checked.
///
/// The statements checked are what runs, as Migrate sends a MySQL file: one piece at a time, where
/// [`crate::sql::split_statements`] ends each. Each piece is read every way a server can read it,
/// since its version and its `sql_mode` aren't known here: as a server of each version its
/// executable comments name ([`crate::sql::mysql_versions`]), and under each mode that changes what
/// its tokens are (`ANSI_QUOTES`, `NO_BACKSLASH_ESCAPES`, `IGNORE_SPACE`). A statement that reaches
/// past the shadow in any reading is refused.
///
/// The grammar is TiDB's, with the MySQL it lacks added, so it is not the server's own: a statement
/// it can't read may still run. Where it reads one only by repairing it (taking a token out, or one
/// in), the repair is a guess at what was meant, which may be some other statement (`start replica`
/// reads as `start transaction`). So a statement read with an error is not read, and a piece no
/// mode reads whole, for some version, is refused too.
fn mysql(sql: &str) -> Option<Unreplayable> {
    let (reach, unread) = mysql_readings(sql);
    reach.or(unread)
}

/// The first statement of a MySQL file that reaches past the shadow in any reading, and the first
/// piece that a server of some version reads in no mode.
fn mysql_readings(sql: &str) -> (Option<Unreplayable>, Option<Unreplayable>) {
    let pieces = crate::sql::split_statements(sql, Dialect::Mysql);
    // The piece, and where its reading fails in the file.
    let mut unread_somewhere = None;
    for piece in &pieces {
        for version in crate::sql::mysql_versions(&piece.text) {
            let (mut whole, mut failed) = (false, None);
            for tree in mysql_trees(&piece.text, version) {
                match tree.errors.first() {
                    Some(e) => failed = failed.or(Some(piece.start + e.start as usize)),
                    None => whole = true,
                }
                for id in mysql_statements(&tree) {
                    if let Some((why, instead)) = mysql_reach(&tree, id) {
                        return (Some(refused(tree.slice(id), Dialect::Mysql, why, instead)), None);
                    }
                }
            }
            if !whole {
                unread_somewhere = unread_somewhere.or(failed.map(|at| (piece, at)));
            }
        }
    }
    (None, unread_somewhere.map(|(piece, at)| unreadable(&piece.text, Dialect::Mysql, &syntax_error(sql, at))))
}

/// `text` as a server of `version` reads it, under each mode that changes what its tokens are.
fn mysql_trees(text: &str, version: u32) -> impl Iterator<Item = Tree<'_>> {
    (0..8u8).map(move |bits| syntax::mysql::parse_tree_with(text, syntax::mysql::Options { version, ansi_quotes: bits & 1 != 0, backslash_escapes: bits & 2 == 0, ignore_space: bits & 4 != 0, ..Default::default() }))
}

/// The statements the tree holds read with no error. An error is the statement's it falls in, which
/// holds the tokens a repair took out, or the one before it: an error at the end of the text is the
/// last one's. A statement with none is read, whatever its neighbours hold.
fn mysql_statements(tree: &Tree<'_>) -> Vec<NodeId> {
    let spans = syntax::statements(syntax::Dialect::Mysql, tree);
    let owner = |at: u32| spans.partition_point(|(start, _)| *start <= at).saturating_sub(1);
    let broken: Vec<usize> = tree.errors.iter().map(|e| owner(e.start)).collect();
    outermost(tree, syntax::Dialect::Mysql, "Statement").into_iter().filter(|id| !broken.contains(&owner(tree.node(*id).start))).collect()
}

/// Whether the MySQL file grants or revokes a privilege on one of the database's objects, which a
/// shadow replays, in any reading.
pub fn grants_on_objects(sql: &str) -> bool {
    let grants = |tree: &Tree<'_>, id: NodeId| tree.children(id).first().is_some_and(|c| matches!(syntax::mysql::kind_name(tree.node(*c).kind), "GrantStmt" | "RevokeStmt")) && mysql_reach(tree, id).is_none();
    crate::sql::split_statements(sql, Dialect::Mysql).iter().any(|piece| crate::sql::mysql_versions(&piece.text).into_iter().any(|version| mysql_trees(&piece.text, version).any(|tree| mysql_statements(&tree).into_iter().any(|id| grants(&tree, id)))))
}

fn mysql_reach(tree: &Tree<'_>, statement: NodeId) -> Option<(String, Option<Instead>)> {
    let name = |id: NodeId| syntax::mysql::kind_name(tree.node(id).kind);
    let leaf = |id: NodeId| tree.node(id).leaf;
    let mut stack = vec![statement];
    while let Some(id) = stack.pop() {
        let children = tree.children(id);
        let reach: Option<(&str, Option<Instead>)> = match name(id) {
            "CreateUserStmt" | "AlterUserStmt" | "DropUserStmt" | "RenameUserStmt" | "CreateRoleStmt" | "DropRoleStmt" | "SetDefaultRoleStmt" => Some(("it changes an account, which belongs to the server", Some(Instead::Server))),
            "GrantRoleStmt" | "RevokeRoleStmt" => Some(("it grants or revokes a role, which belongs to the server", Some(Instead::Server))),
            "GrantProxyStmt" => Some(("it grants or revokes a proxy, which belongs to the server", Some(Instead::Server))),
            // A loadable function belongs to no database, and a database named is one other than the
            // session's: `alter database character set …` alone is the shadow's own.
            "CreateFunctionStmt" if children.iter().any(|c| leaf(*c) && name(*c) == "\"SONAME\"") => Some(("it installs a loadable function, which belongs to the server", Some(Instead::Server))),
            "AlterDatabaseStmt" if children.iter().any(|c| name(*c) == "DBName") => Some(("it changes the server itself", Some(Instead::Server))),
            "CreateDatabaseStmt" | "DropDatabaseStmt" | "CreateTablespaceStmt" | "AlterTablespaceStmt" | "DropTablespaceStmt" | "CreateResourceGroupStmt" | "AlterResourceGroupStmt" | "DropResourceGroupStmt" | "AlterInstanceStmt" | "LockInstanceStmt" | "UnlockInstanceStmt" | "ComponentStmt" | "ResetPersistStmt" | "ResetLogsStmt" | "BinlogStmt" => Some(("it changes the server itself", Some(Instead::Server))),
            "UseStmt" | "FlushStmt" | "KillStmt" | "ShutdownStmt" | "RestartStmt" => Some(("it acts on the server or another database", Some(Instead::Server))),
            // `set password`, the account's own or another's, and `set global transaction …`.
            "SetStmt" if children.iter().any(|c| leaf(*c) && name(*c) == "\"PASSWORD\"") => Some(("it changes an account, which belongs to the server", Some(Instead::Server))),
            "SetStmt" if children.iter().any(|c| leaf(*c) && name(*c) == "\"GLOBAL\"") => Some(("it changes a server setting", Some(Instead::Server))),
            "VariableAssignment" if children.first().is_some_and(|c| server_scope(tree, *c)) => Some(("it changes a server setting", Some(Instead::Server))),
            // `on *` is the whole database, no object it holds, and `on *.*` and `on app.*` more.
            "PrivLevel" if children.iter().any(|c| name(*c) == "'*'") => Some(("it grants or revokes a privilege on a whole database or the server, which belong to the server: grant on a table, a column or a routine", None)),
            _ => None,
        };
        if let Some((why, instead)) = reach {
            return Some((why.to_string(), instead));
        }
        if let Some(database) = database_named(tree, id) {
            return Some((format!("it names the database {database}: in a shadow it would reach that database itself, so leave names unqualified"), None));
        }
        stack.extend(children.iter().rev().filter(|c| !leaf(**c)));
    }
    None
}

/// Whether the first part of a variable's assignment, `global` or `@@global.x`, gives it a scope of
/// the server's: `GLOBAL` the running server's, `PERSIST` those and its `mysqld-auto.cnf`,
/// `PERSIST_ONLY` the file alone. A `@@` variable's scope is the part of its name before the dot.
fn server_scope(tree: &Tree<'_>, id: NodeId) -> bool {
    const SCOPES: [&str; 3] = ["global", "persist", "persist_only"];
    let n = tree.node(id);
    if !n.leaf {
        return false;
    }
    match syntax::mysql::kind_name(n.kind) {
        "\"GLOBAL\"" | "\"PERSIST\"" | "\"PERSIST_ONLY\"" => true,
        "\"identifier with double leading at\"" => tree.slice(id)[2..].split_once('.').is_some_and(|(scope, _)| SCOPES.iter().any(|s| scope.eq_ignore_ascii_case(s))),
        _ => false,
    }
}

/// The database a dotted name names, as written, where it names one: the first of its parts,
/// unless the name is a column's or a select list's field with fewer than three (`t.c`, `t.*`,
/// whose first part is a table) or a system variable's (`validate_password.length`, whose first
/// part is a component). Every other dotted name in MySQL's grammar is an object's, which a
/// database qualifies.
fn database_named(tree: &Tree<'_>, id: NodeId) -> Option<String> {
    let children = tree.children(id);
    let dot = |c: &NodeId| syntax::mysql::kind_name(tree.node(*c).kind) == "'.'";
    // A dot that follows a part: `.*` alone is `OptWild`, which follows a name of its own.
    if !children.iter().skip(1).any(dot) || children.first().is_none_or(dot) {
        return None;
    }
    let parts = 1 + children.iter().filter(|c| dot(c)).count();
    let qualifies = match syntax::mysql::kind_name(tree.node(id).kind) {
        "ColumnName" | "SimpleIdent" | "Field" => parts >= 3,
        "VariableName" => false,
        _ => true,
    };
    qualifies.then(|| tree.slice(children[0]).to_string())
}

/// SQLite reaches another file only through one it attaches; `main` and `temp` are the
/// connection's own. Each statement is read on its own, as SQLite runs them one at a time, so one
/// its grammar can't read, which Turso's engine may still run (`create index … using fts`), hides
/// none after it.
fn sqlite(sql: &str) -> Option<Unreplayable> {
    crate::sql::split_statements(sql, Dialect::Sqlite).into_iter().find_map(|piece| {
        let tree = syntax::sqlite::parse_tree(&piece.text);
        outermost(&tree, syntax::Dialect::Sqlite, "cmd").into_iter().find_map(|id| {
            let first = tree.leaves_of(id).next().map(|l| syntax::sqlite::kind_name(tree.node(l).kind))?;
            matches!(first, "ATTACH" | "DETACH").then(|| refused(tree.slice(id), Dialect::Sqlite, "it attaches another database file", Some(Instead::Attach)))
        })
    })
}

/// The outermost nodes of `kind` in `tree`, in order.
fn outermost(tree: &Tree<'_>, dialect: syntax::Dialect, kind: &str) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack = vec![tree.root];
    while let Some(id) = stack.pop() {
        let n = tree.node(id);
        if n.leaf {
            continue;
        }
        if n.kind != ERROR_KIND && syntax::kind_name(dialect, n.kind) == kind {
            out.push(id);
        } else {
            stack.extend(tree.children(id).iter().rev());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::{atomicity_problem, split_statements};

    fn names(sql: &str, d: Dialect) -> Option<String> {
        shadow_problem(sql, d).and_then(|why| why.split_once("names the database ").map(|(_, rest)| rest.split(':').next().unwrap().to_string()))
    }

    #[test]
    fn refuses_what_reaches_past_a_shadow() {
        let (p, m) = (Dialect::Postgres, Dialect::Mysql);
        assert!(shadow_problem("create role app", p).is_some());
        assert!(shadow_problem("grant app to bob", p).is_some());
        // The statement whole, on one line, with what to do instead.
        let grant = unreplayable("grant app\n  to bob;", p).unwrap();
        assert_eq!(grant.statement, "grant app to bob");
        assert_eq!(grant.instead, Some(Instead::Role));
        assert_eq!(unreplayable("create database app", p).unwrap().instead, Some(Instead::Server));
        assert_eq!(unreplayable("create table app.t (id int)", m).unwrap().instead, None);
        // Never a string, which may hold a password, and never past a long statement's first 16 tokens.
        assert_eq!(shadow_problem("create role app login password 'secret'", p).unwrap(), "create role app login password …: it changes a role, which belongs to the server");
        assert_eq!(unreplayable("alter subscription s connection 'host=db password=secret'", p).unwrap().statement, "alter subscription s connection …");
        // Nor what follows the word a password comes after, however a string is quoted.
        assert_eq!(unreplayable(r"create role app password E'a\'b secret'", p).unwrap().statement, "create role app password …");
        assert_eq!(unreplayable("create role app password $é$secret$é$ login", p).unwrap().statement, "create role app password …");
        assert_eq!(split_statements("create role app password $é$sec;ret$é$; select 1", p).len(), 2);
        assert_eq!(unreplayable("create user 'r'@'%' identified by 'secret'", m).unwrap().statement, "create user '…'@'…' identified …");
        assert_eq!(unreplayable("grant app_role to 'r'@'%'", m).unwrap().statement, "grant app_role to '…'@'…'");
        assert_eq!(unreplayable("create table app.t (a int, b int, c int, d int)", m).unwrap().statement, "create table app.t (a int, b int, c int, d …");
        assert!(shadow_problem("create user bob", p).is_some());
        assert_eq!(shadow_problem("create user mapping for current_user server s options (user 'u'); alter user mapping for public server s options (set user 'v'); drop user mapping for public server s", p), None);
        assert_eq!(shadow_problem("grant select on a to app", p), None);
        assert!(shadow_problem("create user 'reader'@'%'", m).is_some());
        assert!(shadow_problem("set password for 'reader'@'%' = 'x'", m).is_some());
        assert!(shadow_problem("set default role app_role to 'reader'@'%'", m).is_some());
        assert!(shadow_problem("grant app_role to 'reader'@'%'", m).is_some());
        assert!(shadow_problem("grant proxy on 'admin'@'%' to 'reader'@'%'", m).is_some());
        for whole in ["grant select on *.* to 'reader'@'%'", "grant select on * to 'reader'@'%'", "grant select on app.* to 'reader'@'%'", "revoke select on 123app.* from 'reader'@'%'"] {
            assert!(shadow_problem(whole, m).is_some_and(|why| why.contains("a whole database or the server")), "{whole}");
        }
        assert_eq!(names("grant select on app.users to 'reader'@'%'", m).as_deref(), Some("app"));
        assert_eq!(names("revoke execute on procedure app.p from 'reader'@'%'", m).as_deref(), Some("app"));
        assert_eq!(names("grant insert on 123app.users to 'reader'@'%'", m).as_deref(), Some("123app"));
        assert_eq!(names("create table 123app.users (id int)", m).as_deref(), Some("123app"));
        assert_eq!(names("grant insert on 123é.users to 'reader'@'%'", m).as_deref(), Some("123é"));
        assert_eq!(names("grant insert on 123é . users to 'reader'@'%'", m).as_deref(), Some("123é"));
        assert_eq!(names("grant insert on 123app . users to 'reader'@'%'", m).as_deref(), Some("123app"));
        assert_eq!(names("create table 123é . t (id int)", m).as_deref(), Some("123é"));
        assert_eq!(names("grant insert on `app`.`users` to 'reader'@'%'", m).as_deref(), Some("`app`"));
        assert_eq!(names("insert into 123é.t values (1)", m).as_deref(), Some("123é"));
        assert_eq!(shadow_problem("grant select on 123users to 'reader'@'%'; grant select on `a.b` to 'reader'@'%'; select 1.5e3, 2.5 from t; insert into t(a) values (1.5); call p(1.5)", m), None);
        assert_eq!(shadow_problem("grant select, update (email) on users to 'reader'@'%' with grant option; grant execute on procedure p to reader; revoke select on table `users` from 'reader'@'%'", m), None);
        assert!(grants_on_objects("create table t (id int); grant select on t to 'reader'@'%'"));
        assert!(!grants_on_objects("create table grants (id int); insert into grants values (1)"));
        assert!(!grants_on_objects("grant select on app.t to 'reader'@'%'"));
        // As any server reads it, under any mode.
        assert!(grants_on_objects("/*!90000 grant select on t to 'reader'@'%' */"));
        assert!(grants_on_objects(r"set sql_mode = 'NO_BACKSLASH_ESCAPES'; select '\'; grant select on t to r; select '"));
        assert_eq!(names("create table app.users (id int)", m).as_deref(), Some("app"));
        assert_eq!(shadow_problem("create table users (id int)", m), None);
        // A `from` that takes a value, not a table.
        assert_eq!(shadow_problem("update events as e set y = extract(year from e.at), s = trim(leading 'x' from e.name), t = substring(e.name from 2) where e.id in (select id from events)", m), None);
        assert_eq!(names("update events set y = (select max(x) from app.t)", m).as_deref(), Some("app"));
        for sql in ["insert into trim (select id from sample.source)", "insert into trim ((select id from sample.source))", "insert into trim ((select 1) union all select id from sample.source)", "insert trim ((select 1) union all select id from sample.source)", "insert ignore trim (select id from sample.source)", "replace low_priority trim (select id from sample.source)"] {
            assert_eq!(names(sql, m).as_deref(), Some("sample"), "{sql}");
        }
        assert_eq!(names("insert into app.trim (select id from source)", m).as_deref(), Some("app"));
        assert_eq!(shadow_problem("update events as e set c = trim(leading 'x' from trim(leading 'y' from e.name))", m), None);
        assert_eq!(shadow_problem("create view v as select u.email from users u left join posts p on p.user_id = u.id where u.name like p.title", m), None);
        for sql in ["create index i on app.users (email)", "create trigger t before insert on app.users for each row set new.x = 1", "create table t like app.users", "insert app.t values (1)", "insert low_priority ignore app.t values (1)", "replace app.t values (1)", "truncate app.t", "rename table x to app.y", "rename table x to y, z to app.w", "rename table x to y, app.z to w", "alter table x rename to app.y", "call app.p()", "/*!50001 create table app.t (id int) */"] {
            assert_eq!(names(sql, m).as_deref(), Some("app"), "{sql}");
        }
        assert!(shadow_problem("attach 'x.db' as x", Dialect::Sqlite).is_some());
        assert!(shadow_problem("detach x", Dialect::Sqlite).is_some());
        assert_eq!(shadow_problem("create table attach (detach int); insert into attach values (1)", Dialect::Sqlite), None);
        assert_eq!(shadow_problem("insert t values (1); replace into t values (2); truncate t; rename table x to y, z to w; call p(); select replace(a.b, 'x', 'y') from a", m), None);
        // A setting of the server, in each scope and spelling, first or after another assignment.
        for set in ["set global max_connections = 10", "set persist max_connections = 10", "set persist_only max_connections = 10", "set @@global.max_connections = 10", "SET @@PERSIST_ONLY.max_connections = 10", "set sql_mode = '', global max_connections = 10", "set @a = 1, @@persist.max_connections = 10", "set global transaction isolation level read committed"] {
            assert!(shadow_problem(set, m).is_some_and(|why| why.ends_with("it changes a server setting")), "{set}");
            assert!(atomicity_problem(&format!("{set}; insert into a values (1)"), m).is_some() || set.contains("transaction"), "{set}");
        }
        // The session's own, a user variable of a scope's name, and a value that reads the server's.
        for set in ["set session sql_mode = ''", "set @@session.sql_mode = ''", "set @global = 1", "set @a = @@global.max_connections", "set @a = if(@b, 1, 2), @c = 3", "set names utf8mb4", "set transaction isolation level read committed"] {
            assert_eq!(shadow_problem(set, m), None, "{set}");
        }
        // A server's database, tablespace or parameter, whose privileges belong to the server.
        assert!(shadow_problem("grant connect on database app to reporting", p).is_some());
        assert!(shadow_problem("revoke create on tablespace fast from app", p).is_some());
        assert!(shadow_problem("grant set on parameter work_mem to app", p).is_some());
        assert_eq!(shadow_problem("grant select on all tables in schema public to app", p), None);
    }

    #[test]
    fn reads_every_name_mysql_qualifies_with_a_database() {
        let m = Dialect::Mysql;
        // After a comma, in a list of tables: each one is a name the statement acts on.
        for sql in [
            "drop table if exists old_a, app.old_b",
            "update orders o, app.customers c set c.total = 1",
            "alter table t rename as app.t",
            "alter table t rename app.t",
            "delete t1 from app.t1 join t2 on t2.id = t1.id",
            "delete app.t1.* from t1",
            "delete t1.*, app.t2 from t1, app.t2",
            "lock tables a write, app.b read",
            "alter table t add foreign key (a) references app.u (id)",
            "create table t (a int, b int references app.u (id))",
            "load data infile 'x' into table app.t",
            "insert into t select * from a, app.b",
            "with x as (select 1) select * from x, app.y",
            "select app.f(1)",
            "select app.t.c from t",
            "create view v as select * from app.t",
            "grant select (a) on app.t to r",
            "grant execute on function app.f to r",
            // A routine's, a trigger's and an event's body run in the shadow when it calls or fires them.
            "create procedure p() begin insert into app.t values (1); end",
            "create trigger t before insert on u for each row insert into app.log values (1)",
            "create event e on schedule every 1 day do delete from app.t",
        ] {
            assert_eq!(names(sql, m).as_deref(), Some("app"), "{sql}");
        }
        // A column's table, a select list's table and a component's variable are no database.
        assert_eq!(shadow_problem("select t.a, t.*, validate_password.length from t; select `a.b`.c from `a.b`; delete t1.* from t1", m), None);
        // Each statement of the file, and each way a server reads its executable comments.
        assert_eq!(names("create table a (id int); drop table b, app.c", m).as_deref(), Some("app"));
        assert!(shadow_problem("/*!99999 SELECT */ USE app; DELETE FROM t;", m).unwrap().contains("another database"));
        assert!(shadow_problem("/*!50001 USE app */", m).is_some());
        assert!(shadow_problem("/*!90000 SELECT */ /*!50001 USE app */", m).is_some());
        // No server runs a newer comment's text without an older one's, so USE app is never read
        // alone: a server that runs both reads `SELECT USE app`, which is no statement.
        assert_eq!(unreplayable("/*!50001 SELECT */ /*!90000 USE app */", m).and_then(|u| u.instead), Some(Instead::Rewrite));
        assert_eq!(shadow_problem("/*!50001 SELECT 1 */ /*!90000 , 2 */", m), None);
        // Migrate sends a file's statements as a server that runs every executable comment ends them,
        // so where a `#` or a `-- ` in one comments out the rest of its line, it sends nothing.
        assert_eq!(crate::sql::split_statements("/*!99999 # */ USE app;", m).len(), 0);
        assert_eq!(shadow_problem("/*!99999 # */ USE app;", m), None);
        assert_eq!(shadow_problem("/*!99999 -- */ USE app;", m), None);
        assert!(shadow_problem("/*!99999 # */\nUSE app;", m).is_some());
        assert!(shadow_problem("/*!80000 drop table a, */ app.b", m).is_some());
    }

    #[test]
    fn mysql_statements_of_the_server_are_refused() {
        for sql in ["use app", "create database app", "drop schema app", "flush tables", "kill 1", "shutdown", "restart", "install plugin x soname 'y'", "uninstall component 'file://x'", "create tablespace ts add datafile 'x.ibd'", "reset master", "lock instance for backup", "rename user a to b", "create role r", "drop role r", "alter user r account lock"] {
            let u = unreplayable(sql, Dialect::Mysql).unwrap_or_else(|| panic!("{sql}"));
            assert_eq!(u.instead, Some(Instead::Server), "{sql}");
        }
    }

    #[test]
    fn a_mysql_statement_it_cant_read_whole_is_refused() {
        // Neither a statement the grammar has no rule for, nor one it reads only by repairing it:
        // the repair of `start replica` reads `start transaction`.
        for sql in ["change replication source to source_host = 'x'", "start replica", "create server s foreign data wrapper mysql options (host 'x')", "selec 1"] {
            let u = unreplayable(sql, Dialect::Mysql).unwrap_or_else(|| panic!("{sql}"));
            assert!(u.why.starts_with("Reylo can't read it as MySQL (a syntax error at line 1, column "), "{sql}: {}", u.why);
            assert_eq!(u.instead, Some(Instead::Rewrite), "{sql}");
        }
        // The statement it can't read, among those it can.
        assert_eq!(unreplayable("create table a (id int); start replica; insert into a values (1)", Dialect::Mysql).unwrap().statement, "start replica");
    }

    #[test]
    fn a_refusal_says_where_it_cant_read_and_never_what_is_there() {
        // A parser's message quotes the text it met, which may be a password or a connection string.
        for (sql, d, place) in [
            ("create table t (id int);\n\ncreate rol app\n  'hunter2' login", Dialect::Postgres, "line 3, column 8"),
            ("create role app password hunter2", Dialect::Postgres, "line 1, column 26"),
            ("select 'hunter2", Dialect::Postgres, "line 1, column 8"),
            ("create subscription é connection hunter2", Dialect::Postgres, "line 1, column 34"),
            ("create table t (id int);\ncreate user r identified by password hunter2", Dialect::Mysql, "line 2, column 38"),
            ("create server s foreign data wrapper mysql options (password 'hunter2')", Dialect::Mysql, "line 1, column 8"),
            ("start replica user = 'r' password = 'hunter2'", Dialect::Mysql, "line 1, column 7"),
        ] {
            let u = unreplayable(sql, d).unwrap_or_else(|| panic!("{sql}"));
            assert!(u.why.contains(&format!("(a syntax error at {place})")), "{sql}: {}", u.why);
            assert!(!format!("{u:?}").contains("hunter2"), "{sql}: {u:?}");
        }
        let deep = format!("select 1{}", " + 1".repeat(20_000));
        assert!(unreplayable(&deep, Dialect::Postgres).unwrap().why.contains("(it nests too deeply)"));
    }

    #[test]
    fn what_is_checked_is_what_runs() {
        let m = Dialect::Mysql;
        // Migrate sends a MySQL file a piece at a time, and `--` before DEL ends a piece but begins no comment there.
        assert!(shadow_problem("SELECT 1 --\u{7f}; DROP DATABASE app", m).is_some_and(|why| why.starts_with("DROP DATABASE app: it changes the server itself")));
        // A piece one mode can't read is refused, whatever another mode makes of the file as a whole.
        for sql in ["SELECT '\\' # '; PURGE BINARY LOGS BEFORE NOW();", "SELECT \"\\\" # \"; CHANGE REPLICATION SOURCE TO SOURCE_HOST = 'x';"] {
            assert!(unreplayable(sql, m).is_some_and(|u| u.instead == Some(Instead::Rewrite) && !u.statement.starts_with("SELECT")), "{sql}");
        }
        // A statement a reading can read is checked, whatever a neighbour it can't read holds.
        assert!(shadow_problem("SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES';\nSELECT 'x\\'; DROP DATABASE app; SELECT '", m).is_some_and(|why| why.contains("DROP DATABASE app: it changes the server itself")));
        assert!(shadow_problem("CREATE TABLE event (begin INT) COMMENT '\\' # '; DROP DATABASE app; SELECT 1 2", m).is_some_and(|why| why.contains("DROP DATABASE app: it changes the server itself")));
        // Postgres reads a file whole, as its server does, and a text it can't read is refused at the statement that doesn't read.
        let u = unreplayable("create table t (id int); selec 1; create role x", Dialect::Postgres).unwrap();
        assert_eq!((u.statement.as_str(), u.instead), ("selec 1", Some(Instead::Rewrite)));
        let rule = unreplayable("create rule r as on insert to t do also (insert into a values (1); insert into b values (2)); create table u (id int); selec 2", Dialect::Postgres).unwrap();
        assert_eq!(rule.statement, "selec 2");
        assert_eq!(u.why, "Reylo can't read it as Postgres (a syntax error at line 1, column 26), so it can't tell that it stays in the shadow");
        // A schema's own statements are read with it.
        assert!(shadow_problem("create schema s grant create on database app to bob", Dialect::Postgres).is_some());
        // SQLite runs each statement on its own, so one it can't read hides none after it.
        assert!(shadow_problem("create index docs_fts on docs using fts (body); attach 'x.db' as x", Dialect::Sqlite).is_some());
    }

    #[test]
    fn mysql_names_the_server_keeps() {
        let m = Dialect::Mysql;
        for sql in ["create function metaphon returns string soname 'udf_example.so'", "create aggregate function avgcost returns real soname 'udf_example.so'", "alter database app character set utf8mb4"] {
            assert!(unreplayable(sql, m).is_some_and(|u| u.instead == Some(Instead::Server)), "{sql}");
        }
        // A stored function is the database's, and a database unnamed the session's own.
        assert_eq!(shadow_problem("create function f() returns int deterministic return 1; alter database character set utf8mb4; alter schema collate utf8mb4_bin", m), None);
    }

    #[test]
    fn postgres_labels_only_what_the_server_keeps() {
        let p = Dialect::Postgres;
        // A string that reads like the words is a string.
        assert_eq!(shadow_problem("comment on table t is 'Granted ON DATABASE level'; grant select on \"ON DATABASE\" to app", p), None);
        for sql in ["comment on database app is 'x'", "comment on role app is 'x'", "security label on role app is 'x'", "comment on subscription s is 'x'", "alter role app rename to b", "alter database app owner to bob", "alter database app rename to b", "alter role app set search_path to x", "drop owned by app", "reassign owned by a to b", "alter system set work_mem = '1MB'"] {
            assert!(shadow_problem(sql, p).is_some(), "{sql}");
        }
        // A function's body and a `do` block's code are not read.
        assert_eq!(shadow_problem("create function f() returns void language sql as $$ create role x $$; do $$ begin execute 'create role y'; end $$", p), None);
    }

    #[test]
    fn reylo_reads_whole_the_mysql_it_writes() {
        // Reylo never refuses SQL it wrote itself: a shadow refuses no plan the MySQL diff's cases
        // keep, nor a schema or the rows one builds, and reads each oracle case's schema whole.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        for case in std::fs::read_dir(root.join("tests/diff/mysql")).unwrap() {
            let case = case.unwrap().path();
            files.extend(["plan.sql", "v1.sql", "v2.sql", "seed.sql"].iter().map(|f| case.join(f)).filter(|f| f.exists()));
        }
        for case in std::fs::read_dir(root.join("../../oracle/cases")).unwrap() {
            let case = case.unwrap().path();
            if std::fs::read_to_string(case.join("dialect")).is_ok_and(|d| d.trim() == "mysql") {
                files.push(case.join("setup.sql"));
            }
        }
        assert!(files.len() > 300, "{}", files.len());
        let diff = root.join("tests/diff/mysql");
        let refused: Vec<String> = files
            .iter()
            .filter_map(|f| {
                let (reach, unread) = mysql_readings(&std::fs::read_to_string(f).unwrap());
                // An oracle case may make another database on purpose; a plan of Migrate's never names one.
                reach.filter(|_| f.starts_with(&diff)).or(unread).map(|u| format!("{}: {}: {}", f.display(), u.statement, u.why))
            })
            .collect();
        assert!(refused.is_empty(), "{}", refused.join("\n"));
        // MySQL's own forms TiDB's grammar lacks: an expression default, a column `select *` leaves
        // out and its engine's attribute, a size in bytes, a table made from a query in parentheses.
        for sql in ["create table t (a int, b int default (a * a), c text default (cast('x' as char charset ascii)), d json default (json_array()))", "create table t (id int not null invisible auto_increment primary key, e int visible engine_attribute = '{}')", "alter table t alter column e set invisible, alter column e set default (1 + 1)", "create table t (id int) autoextend_size = 4194304", "create table copy (select id from a)", "create table copy ((select id from a) union (select id from b))"] {
            assert_eq!(shadow_problem(sql, Dialect::Mysql), None, "{sql}");
        }
    }

    #[test]
    fn the_build_holds_what_the_parser_read() {
        let texts = ["create table a (id int)", "create table app.b (id int)"];
        let held = crate::Embedded { facts: crate::facts::read(&crate::facts::written(texts, &[Dialect::Mysql, Dialect::Postgres])).unwrap(), ..Default::default() };
        assert_eq!(held.facts_of(texts[0], Dialect::Mysql), Some(crate::facts::Facts::default()));
        assert_eq!(held.facts_of(texts[1], Dialect::Mysql).and_then(|f| f.unreplayable).map(|u| u.statement), Some("create table app.b (id int)".to_string()));
        assert_eq!(held.facts_of(texts[1], Dialect::Postgres), Some(crate::facts::Facts::default()));
        assert_eq!(held.facts_of(texts[1], Dialect::Sqlite), None);
        assert_eq!(held.facts_of("select 1", Dialect::Mysql), None);
        // A build reads what it holds, and refuses what it holds no reading of, parser or not.
        let options = |embedded: crate::Embedded| crate::Options { url: String::new(), shadow_url: None, dir: Default::default(), schema: Default::default(), lock: Default::default(), cache: Default::default(), root: Default::default(), embedded: Some(std::sync::Arc::new(embedded)) };
        let held = options(held);
        assert!(held.facts(texts[1], Dialect::Mysql).unreplayable.is_some());
        assert!(held.facts("select 1", Dialect::Mysql).unreplayable.is_some_and(|u| u.why.starts_with("the build holds no reading of it")));
        assert_eq!(options(crate::Embedded { facts: vec![crate::facts::HeldFacts { sum: crate::facts::sum("select 1"), dialect: "mysql".into(), facts: Default::default() }], ..Default::default() }).facts("select 1", Dialect::Mysql), crate::facts::Facts::default());
    }
}
