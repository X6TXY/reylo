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
        let why = "the build holds no reading of it by Reylo's parser, so it can't tell that it stays in the shadow".to_string();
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

/// A project's files as a build holds them: the entries of its migrations directory in name order,
/// each `.sql` file with its text and any other entry by its name alone (deploy and status name it
/// as a stray), its lock and `schema.sql` where they are, the files read, and the facts of every text
/// it holds, as [`written`] writes them. `reylo::migrate!()` compiles it into the app.
#[cfg(feature = "parse")]
pub struct Held {
    pub files: Vec<(String, String)>,
    pub lock: Option<String>,
    pub schema: Option<String>,
    pub read: Vec<std::path::PathBuf>,
    pub facts: String,
}

/// The files of the project whose Reylo directory is `home` (`reylo/`), as a build holds them, with
/// the facts of each for each dialect named.
#[cfg(feature = "parse")]
pub fn held(home: &std::path::Path, dialects: &[Dialect]) -> Result<Held, String> {
    let text = |path: &std::path::Path| std::fs::read_to_string(path).map_err(|e| format!("{} can't be read: {e}", path.display()));
    let dir = home.join("migrations");
    let mut entries: Vec<(String, std::path::PathBuf)> = std::fs::read_dir(&dir).map_err(|e| format!("{} can't be read: {e}", dir.display()))?.filter_map(Result::ok).map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).filter(|(name, _)| !name.starts_with('.')).collect();
    entries.sort();
    let (mut files, mut read) = (Vec::new(), Vec::new());
    for (name, path) in entries {
        if name.ends_with(".sql") && path.is_file() {
            files.push((name, text(&path)?));
            read.push(path);
        } else {
            files.push((name, String::new()));
        }
    }
    let mut optional = |path: std::path::PathBuf| -> Result<Option<String>, String> {
        if !path.is_file() {
            return Ok(None);
        }
        let held = text(&path)?;
        read.push(path);
        Ok(Some(held))
    };
    let lock = optional(home.join(crate::lock::LOCK))?;
    let schema = optional(home.join("schema.sql"))?;
    let facts = written(files.iter().map(|(_, text)| text.as_str()).chain(schema.as_deref()), dialects);
    Ok(Held { files, lock, schema, read, facts })
}

/// What [`written`] wrote.
pub fn read(json: &str) -> Result<Vec<HeldFacts>, String> {
    serde_json::from_str(json).map_err(|e| format!("the migrations' facts this build holds don't read: {e}"))
}
