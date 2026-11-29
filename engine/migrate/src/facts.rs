//! What the commands need to know of a migration's text that only the dialect's parser can say,
//! as one value, which [`of`] reads from the parse (the `parse` feature, which `cli` turns on). A
//! Rust app's deploy, built without the parser, reads what `reylo::migrate!()` read with the same
//! function when it compiled the migrations in ([`crate::Embedded`]), so both answer alike.

use crate::Dialect;
use serde::{Deserialize, Serialize};

/// What a migration's text is, for one dialect.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    /// Its first statement a shadow can't replay, where it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreplayable: Option<Unreplayable>,
}

/// A statement a shadow can't replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unreplayable {
    /// The statement on one line, as [`crate::sql::quoted`] shows it.
    pub statement: String,
    /// Why it would reach past the shadow, as a clause: "it grants or revokes a role, …".
    pub why: String,
    /// What to do instead, where why doesn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instead: Option<Instead>,
}

/// What to do with a statement a shadow can't replay, where why it can't doesn't say.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Instead {
    /// A statement of the server's setup: a role, a database, a server setting.
    Server,
    /// A Postgres role, or a grant of one, which a `do` block could still make.
    Role,
    /// A SQLite database file attached.
    Attach,
    /// A statement Reylo's parser doesn't read.
    Rewrite,
}

impl Instead {
    pub fn text(self) -> &'static str {
        match self {
            Instead::Server => "Run it outside the migrations, with the server's setup.",
            // A `do` block's code isn't checked, but runs in every shadow, on the target's own server
            // unless `shadow_url` names another, so a dry run would change the target's roles.
            Instead::Role => "Run it outside the migrations, with the server's setup. Reylo doesn't check inside a do block, but every shadow runs one on its server, the database's own unless shadow_url names another.",
            Instead::Attach => "Attach it on the connection that reads it, outside the migrations.",
            Instead::Rewrite => "If your database runs it as written, Reylo's parser lacks it: report it at https://github.com/reylosql/reylo/issues, and write the statement another way until then.",
        }
    }
}

impl Facts {
    /// What a build that holds no reading of `sql` takes it to be: a text nothing vouches for, which
    /// a shadow can't be trusted to replay.
    pub fn unread(sql: &str, d: Dialect) -> Facts {
        let why = "this build of the app holds no reading of it, so it can't tell that it stays in the shadow: build the app again".to_string();
        Facts { unreplayable: Some(Unreplayable { statement: crate::sql::shown(sql, d), why, instead: None }) }
    }
}

/// The facts of one text a build holds, for one dialect, as `reylo::migrate!()` writes them: the
/// text by its checksum ([`sum`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldFacts {
    pub sum: String,
    pub dialect: String,
    pub facts: Facts,
}

/// The checksum a text's facts are held under.
pub fn sum(sql: &str) -> String {
    crate::cache::hex(&crate::cache::Sha256::new().part(sql.as_bytes()).finish())
}

/// The facts of `sql`, read from its parse.
#[cfg(feature = "parse")]
pub fn of(sql: &str, d: Dialect) -> Facts {
    Facts { unreplayable: crate::reach::unreplayable(sql, d) }
}

/// The facts of each text a build holds (its migrations and `schema.sql`), for each dialect it can
/// run on, as `reylo::migrate!()` compiles them into the app: JSON, which [`read`] reads back.
#[cfg(feature = "parse")]
pub fn written<'a>(texts: impl IntoIterator<Item = &'a str>, dialects: &[Dialect]) -> String {
    let mut all: Vec<HeldFacts> = Vec::new();
    for sql in texts {
        let sum = sum(sql);
        for d in dialects {
            if !all.iter().any(|h| h.sum == sum && h.dialect == d.name()) {
                all.push(HeldFacts { sum: sum.clone(), dialect: d.name().to_string(), facts: of(sql, *d) });
            }
        }
    }
    serde_json::to_string(&all).expect("facts serialize")
}

/// What [`written`] wrote.
pub fn read(json: &str) -> Result<Vec<HeldFacts>, String> {
    serde_json::from_str(json).map_err(|e| format!("the migrations' facts this build holds don't read: {e}"))
}
