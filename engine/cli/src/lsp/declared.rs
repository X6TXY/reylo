//! A type as a SQL author writes it in a declaration, for the language server's hovers: the
//! database's own name for it, with the length, the precision and scale and the fractional seconds
//! a declaration of that name takes, `[]` for an array, and the shape of a JSON value the statement
//! built. What the type descriptor knows beyond that (an encoding, code points, bounds, a divisor,
//! uuid versions, a format, a media type, a CHECK's JSON Schema) a declaration never says, so it is
//! left out.
//!
//! A statement's hover renders the engine's types here; a ClickHouse result column, whose type the
//! server names, reads as the server names it, through [`clickhouse`], as a table's column does. A
//! table's hover reads the catalog's declaration, in the same names (`columns_query` in `mod.rs`),
//! and `engine/cli/tests/lsp.rs` holds the two to each other, type by type, in every dialect.

use reylo_engine_core::api::Column;
use reylo_engine_core::types::{ArrayType, Coordinates, GeometrySubtype, Kind, Size, SizeUnit, Slot, Type};
use syntax::Dialect;

/// The most values an enum with no name of its own lists; one with more reads as its base type.
const MAX_VALUES: usize = 6;

/// The most digits a ClickHouse `Decimal` takes.
const CLICKHOUSE_DIGITS: u32 = 76;

/// A slot's type as declared, then `?` where it may be null, around which a type of several words takes parentheses: `(int4 | text)?`, `(jsonb int4?)?`.
pub(crate) fn slot(dialect: Dialect, ty: &Type, nullable: bool) -> String {
    let r = Renderer { dialect, json: false };
    let written = r.ty(ty);
    match nullable {
        true if r.loose(ty) || written.ends_with('?') => format!("({written})?"),
        true => format!("{written}?"),
        false => written,
    }
}

/// A statement's result column: as the server names its type where it does, as ClickHouse does (`Decimal(10, 2)`, `DateTime64(3, 'UTC')`, `Enum16('a' = -300)`), else as [`slot`] writes the engine's.
pub(crate) fn column(dialect: Dialect, c: &Column) -> String {
    match c.described.as_deref().filter(|_| dialect == Dialect::ClickHouse) {
        Some(named) => format!("{}{}", clickhouse(named).0, if c.nullable { "?" } else { "" }),
        None => slot(dialect, &c.ty, c.nullable),
    }
}

/// A ClickHouse type's name, as `system.columns` and a result's header write it, without the `Nullable` that a hover writes as `?`, and whether it had one: `Nullable(String)` is `String` and nullable, `LowCardinality(Nullable(String))` is `LowCardinality(String)` and nullable.
pub(crate) fn clickhouse(named: &str) -> (String, bool) {
    let named = named.trim();
    if let Some(inner) = inside(named, "Nullable") {
        return (inner.to_string(), true);
    }
    if let Some(inner) = inside(named, "LowCardinality").and_then(|t| inside(t, "Nullable")) {
        return (format!("LowCardinality({inner})"), true);
    }
    (named.to_string(), false)
}

/// What a ClickHouse type's name holds inside `wrapper(…)`, where it is one.
fn inside<'t>(t: &'t str, wrapper: &str) -> Option<&'t str> {
    t.strip_prefix(wrapper)?.strip_prefix('(')?.strip_suffix(')').map(str::trim)
}

#[derive(Clone, Copy)]
struct Renderer {
    dialect: Dialect,
    /// Inside a JSON value, where an array is a JSON array and an object a JSON object, whatever the dialect.
    json: bool,
}

/// A label's own name, past its schema and its quotes: `public."_Role"` is `_Role`.
fn base(label: &str) -> &str {
    let mut quoted = false;
    let mut from = 0;
    for (at, c) in label.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => from = at + 1,
            _ => {}
        }
    }
    label[from..].trim_matches('"')
}

impl Renderer {
    fn ty(self, ty: &Type) -> String {
        let label = ty.label.as_deref();
        let name = || label.map_or_else(|| self.unnamed(ty), str::to_string);
        match &ty.kind {
            Kind::Integer(i) => {
                let name = name();
                // MySQL keeps UNSIGNED beside the label, which names the width alone.
                if self.dialect == Dialect::Mysql && i.unsigned && label.is_some() { format!("{name} unsigned") } else { name }
            }
            Kind::Decimal(d) => {
                let name = name();
                let (scale, fixed) = match (d.min_scale, d.max_scale) {
                    (Some(min), Some(max)) if min == max => (Some(min), true),
                    _ => (None, false),
                };
                match self.dialect {
                    Dialect::ClickHouse if !self.json => match (name.as_str(), d.precision, scale) {
                        // Decimal32(S) and its siblings name their scale alone.
                        ("Decimal32" | "Decimal64" | "Decimal128" | "Decimal256", _, Some(s)) => format!("{name}({s})"),
                        // A precision past what ClickHouse takes is a result's storage width, read as the widest it declares.
                        ("Decimal", Some(p), Some(s)) => format!("Decimal({}, {s})", p.min(CLICKHOUSE_DIGITS)),
                        _ => name,
                    },
                    Dialect::Postgres | Dialect::Mysql if !self.json && matches!(name.as_str(), "numeric" | "decimal") => match (d.precision, scale) {
                        (Some(p), Some(s)) if fixed => format!("{name}({p},{s})"),
                        (Some(p), None) => format!("{name}({p})"),
                        _ => name,
                    },
                    _ => name,
                }
            }
            Kind::Text(t) => {
                // A length counts code points; one in bytes is a length only where the type is declared in bytes, as ClickHouse's FixedString is, or names the type, as MySQL's TEXT capacities do.
                let length = t.size.as_ref().filter(|s| s.unit != Some(SizeUnit::Byte) || self.dialect == Dialect::ClickHouse || (self.dialect == Dialect::Mysql && label == Some("text")));
                self.sized(name(), label, length)
            }
            Kind::Bytes(b) => self.sized(name(), label, b.size.as_ref()),
            Kind::Time(t) => self.fraction(name(), label, Some(&t.tick)),
            Kind::DateTime(t) => self.fraction(name(), label, Some(&t.tick)),
            Kind::Instant(t) => self.fraction(name(), label, Some(&t.tick)),
            Kind::ZonedDateTime(t) => self.fraction(name(), label, Some(&t.tick)),
            // MySQL's TIME is a length of time.
            Kind::Duration(d) => self.fraction(name(), label, d.tick.as_deref()),
            Kind::Enum(e) => {
                let values: Vec<String> = e.values.iter().map(|v| if matches!(e.ty.kind, Kind::Text(_)) { self.quote(&v.value) } else { v.value.clone() }).collect();
                match label {
                    // A type whose declaration lists its values: MySQL's `enum('a','b')`, as its catalog writes it, and ClickHouse's `Enum8('a', 'b')`.
                    Some("enum") if self.dialect == Dialect::Mysql => format!("enum({})", values.join(",")),
                    Some(l) if l.starts_with("Enum") => format!("{l}({})", values.join(", ")),
                    Some(l) => l.to_string(),
                    // A list of values with no name of its own, as a CHECK makes: the values, while they are few.
                    None if values.len() <= MAX_VALUES => values.join(" | "),
                    None => self.ty(&e.ty),
                }
            }
            Kind::Array(a) => self.array(ty, a),
            Kind::Tuple(t) => {
                let mut items: Vec<String> = t.elements.iter().chain(&t.optional_elements).map(|s| self.inner(s)).collect();
                items.extend(t.rest.as_ref().map(|r| format!("...{}", self.inner(r))));
                match label {
                    Some(l) if !self.json => l.to_string(),
                    _ if self.clickhouse() => format!("Tuple({})", items.join(", ")),
                    _ => format!("({})", items.join(", ")),
                }
            }
            Kind::Struct(s) => match label {
                // A row type's name, where a column is declared of it; inside JSON, the object it is written as.
                Some(l) if !self.json => l.to_string(),
                None if self.clickhouse() => format!("Tuple({})", self.members(&s.fields)),
                _ => {
                    let mut fields: Vec<String> = s.fields.iter().map(|f| format!("{}{}: {}", key(&f.name), if f.optional { "?" } else { "" }, self.inner(&f.slot()))).collect();
                    fields.extend(s.extra.as_ref().map(|e| format!("*: {}", self.inner(e))));
                    if fields.is_empty() { "{}".into() } else { format!("{{ {} }}", fields.join(", ")) }
                }
            },
            Kind::Map(m) => match label {
                // A map type of its own, as Postgres's `hstore`, is its name; inside JSON, the object it is written as.
                Some(l) if !self.json => l.to_string(),
                _ if self.json => format!("{{ *: {} }}", self.inner(&m.value)),
                _ => format!("Map({}, {})", self.inner(&m.key), self.inner(&m.value)),
            },
            Kind::Table(t) => format!("{{ {} }}[]", t.columns.iter().map(|c| format!("{}: {}", key(&c.name), self.inner(&c.slot()))).collect::<Vec<_>>().join(", ")),
            // The shape of what the statement built, as a JSON value: a CHECK's JSON Schema is no part of a declaration.
            Kind::Json(j) => match &j.content {
                Some(content) => format!("{} {}", name(), Renderer { json: true, ..self }.inner(content)),
                None => name(),
            },
            Kind::Union(u) | Kind::Intersection(u) => match label {
                Some(l) => l.to_string(),
                None if self.clickhouse() && matches!(ty.kind, Kind::Union(_)) => format!("Variant({})", u.members.iter().map(|m| self.ty(m)).collect::<Vec<_>>().join(", ")),
                None => {
                    let mark = if matches!(ty.kind, Kind::Union(_)) { " | " } else { " & " };
                    u.members.iter().map(|m| self.ty(m)).collect::<Vec<_>>().join(mark)
                }
            },
            Kind::TaggedUnion(t) => label.map_or_else(|| t.alternatives.iter().map(|a| self.ty(&a.ty)).collect::<Vec<_>>().join(" | "), str::to_string),
            Kind::Range(r) | Kind::Multirange(r) => label.map_or_else(|| format!("{}({})", ty.kind.name(), self.ty(&r.subtype)), str::to_string),
            // PostGIS's `geometry(Point,4326)`: its subtype, with Z and M where its coordinates have them, and its SRID.
            Kind::Geometry(g) if self.dialect == Dialect::Postgres && label.is_some_and(|l| matches!(base(l), "geometry" | "geography")) && (g.subtype.is_some() || g.srid.is_some()) => {
                let subtype = match g.subtype {
                    Some(GeometrySubtype::Point) => "Point",
                    Some(GeometrySubtype::Linestring) => "LineString",
                    Some(GeometrySubtype::Polygon) => "Polygon",
                    Some(GeometrySubtype::Multipoint) => "MultiPoint",
                    Some(GeometrySubtype::Multilinestring) => "MultiLineString",
                    Some(GeometrySubtype::Multipolygon) => "MultiPolygon",
                    Some(GeometrySubtype::Geometrycollection) => "GeometryCollection",
                    None => "Geometry",
                };
                let dimensions = match g.coordinates {
                    Some(Coordinates::Xyz) => "Z",
                    Some(Coordinates::Xym) => "M",
                    Some(Coordinates::Xyzm) => "ZM",
                    _ => "",
                };
                let srid = g.srid.map(|s| format!(",{s}")).unwrap_or_default();
                format!("{}({subtype}{dimensions}{srid})", name())
            }
            _ => name(),
        }
    }

    fn clickhouse(self) -> bool {
        self.dialect == Dialect::ClickHouse && !self.json
    }

    /// A slot inside another type: an element, a field, a member. ClickHouse declares a nullable one `Nullable(T)`; elsewhere it takes `?`, as a column does.
    fn inner(self, s: &Slot) -> String {
        let ty = self.ty(&s.ty);
        let ty = if !self.clickhouse() && self.spaced(&s.ty) && s.nullable { format!("({ty})") } else { ty };
        match (s.nullable, self.clickhouse()) {
            (false, _) => ty,
            // A Variant holds NULL itself, and `Nothing` is the type of NULL.
            (true, true) if matches!(s.ty.kind, Kind::Union(_) | Kind::Null) => ty,
            (true, true) => format!("Nullable({ty})"),
            (true, false) => format!("{ty}?"),
        }
    }

    /// Whether the type reads as words an array's `[]` would bind to only the last of: [`Renderer::loose`], and MySQL's `int unsigned`.
    fn spaced(self, ty: &Type) -> bool {
        self.loose(ty) || matches!(&ty.kind, Kind::Integer(i) if self.dialect == Dialect::Mysql && i.unsigned)
    }

    /// Whether the type reads as words a `?` would bind to only the last of: a union, a list of values, a JSON value's shape.
    fn loose(self, ty: &Type) -> bool {
        match &ty.kind {
            Kind::Union(_) | Kind::Intersection(_) | Kind::TaggedUnion(_) => ty.label.is_none() && !self.clickhouse(),
            Kind::Enum(e) => ty.label.is_none() && e.values.len() > 1 && e.values.len() <= MAX_VALUES,
            Kind::Json(j) => j.content.is_some(),
            _ => false,
        }
    }

    /// A ClickHouse tuple's or Nested's members, each its name and type: ``a UInt8, `odd name` String``.
    fn members(self, fields: &[reylo_engine_core::types::Field]) -> String {
        let name = |n: &str| match plain(n) {
            true => n.to_string(),
            false => format!("`{}`", n.replace('\\', "\\\\").replace('`', "\\`")),
        };
        fields.iter().map(|f| format!("{} {}", name(&f.name), self.inner(&f.slot()))).collect::<Vec<_>>().join(", ")
    }

    fn array(self, ty: &Type, a: &ArrayType) -> String {
        let label = ty.label.as_deref();
        match label {
            // ClickHouse's Map, read as its pairs in order: `Map(K, V)`.
            Some("Map") if self.clickhouse() => {
                if let Kind::Struct(pair) = &a.element.ty.kind {
                    if let [key, value] = pair.fields.as_slice() {
                        return format!("Map({}, {})", self.inner(&key.slot()), self.inner(&value.slot()));
                    }
                }
                "Map".into()
            }
            // ClickHouse's Nested, an array of its members' tuples: `Nested(a T, b U)`.
            Some("Nested") if self.clickhouse() => match &a.element.ty.kind {
                Kind::Struct(s) => format!("Nested({})", self.members(&s.fields)),
                _ => "Nested".into(),
            },
            // MySQL's SET, which lists its members as an enum does.
            Some("set") if self.dialect == Dialect::Mysql => match &a.element.ty.kind {
                Kind::Enum(e) => format!("set({})", e.values.iter().map(|v| self.quote(&v.value)).collect::<Vec<_>>().join(",")),
                _ => "set".into(),
            },
            // A type of its own that holds elements, as `bit(7)`, `varbit(5)` and `vector(3)` do, with the length it is declared with.
            Some(l) if !self.json && !base(l).starts_with('_') => self.sized(l.to_string(), label, a.size.as_ref()),
            // An array of its elements; a Postgres array type's own name (`_int4`) says no more.
            _ if self.clickhouse() => format!("Array({})", self.inner(&a.element)),
            // A SQL array's element is declared with no word of whether it holds NULL, as a column's isn't; a JSON array's says.
            _ if !self.json => {
                let element = self.ty(&a.element.ty);
                if self.spaced(&a.element.ty) { format!("({element})[]") } else { format!("{element}[]") }
            }
            _ => {
                let element = self.inner(&a.element);
                let element = if !a.element.nullable && self.spaced(&a.element.ty) { format!("({element})") } else { element };
                format!("{element}[]")
            }
        }
    }

    /// A name with the length it is declared with, where its declaration takes one: `varchar(255)`, `bpchar(5)`, `FixedString(4)`. A domain's or any other type's own name takes none, whatever its size.
    fn sized(self, name: String, label: Option<&str>, size: Option<&Size>) -> String {
        let Some(label) = label else { return name };
        // MySQL declares a TEXT or a BLOB by its capacity's name, which the label leaves to the size.
        if self.dialect == Dialect::Mysql && matches!(label, "text" | "blob") {
            let prefix = match size.and_then(|s| s.max) {
                Some(255) => "tiny",
                Some(16_777_215) => "medium",
                Some(4_294_967_295) => "long",
                _ => "",
            };
            return format!("{prefix}{name}");
        }
        let takes = match self.dialect {
            Dialect::Postgres => matches!(label, "varchar" | "bpchar" | "bit" | "varbit") || matches!(base(label), "vector" | "halfvec" | "sparsevec"),
            Dialect::Mysql => matches!(label, "varchar" | "char" | "binary" | "varbinary" | "bit"),
            Dialect::ClickHouse => label == "FixedString",
            Dialect::Sqlite | Dialect::SqlServer => false,
        };
        match size.and_then(|s| s.exact.or(s.max)) {
            Some(n) if takes => format!("{name}({n})"),
            _ => name,
        }
    }

    /// A time with the fractional digits it is declared with, where they are not its type's default: `timestamp(3)`, `datetime(6)`, `DateTime64(3)`.
    fn fraction(self, name: String, label: Option<&str>, tick: Option<&str>) -> String {
        let Some(tick) = tick else { return name };
        let digits = match tick.strip_prefix("1/") {
            None if tick == "1" => 0,
            Some(d) if d.starts_with('1') && d[1..].bytes().all(|b| b == b'0') => d.len() - 1,
            _ => return name,
        };
        let declared = match (self.dialect, label) {
            (Dialect::Postgres, Some("time" | "timetz" | "timestamp" | "timestamptz")) => digits != 6,
            (Dialect::Mysql, Some("datetime" | "timestamp" | "time")) => digits != 0,
            (Dialect::ClickHouse, Some("DateTime64" | "Time64")) => true,
            _ => false,
        };
        if declared && !self.json { format!("{name}({digits})") } else { name }
    }

    /// A text value as the dialect quotes it, on one line.
    fn quote(self, v: &str) -> String {
        match self.dialect {
            // A backslash is literal in a standard string; a line break goes in an escape string, which doubles it.
            Dialect::Postgres | Dialect::SqlServer => match v.chars().any(char::is_control) {
                false => format!("'{}'", v.replace('\'', "''")),
                true => format!("E'{}'", escaped(v)),
            },
            // SQLite reads no escape, so a control character is spelled out.
            Dialect::Sqlite => {
                let mut parts = Vec::new();
                let mut run = String::new();
                for c in v.chars() {
                    if c.is_control() {
                        parts.push(format!("'{}'", run.replace('\'', "''")));
                        parts.push(format!("char({})", c as u32));
                        run.clear();
                    } else {
                        run.push(c);
                    }
                }
                parts.push(format!("'{}'", run.replace('\'', "''")));
                parts.retain(|p| p != "''");
                if parts.is_empty() { "''".into() } else { parts.join(" || ") }
            }
            // MySQL and ClickHouse read a backslash as an escape.
            Dialect::Mysql | Dialect::ClickHouse => format!("'{}'", escaped(v)),
        }
    }

    /// The name of a type the engine gave none, as the dialect calls a value of its kind.
    fn unnamed(self, ty: &Type) -> String {
        let pick = |postgres: &str, mysql: &str, sqlite: &str, clickhouse: &str| -> String {
            match self.dialect {
                Dialect::Mysql => mysql,
                Dialect::Sqlite => sqlite,
                Dialect::ClickHouse => clickhouse,
                Dialect::Postgres | Dialect::SqlServer => postgres,
            }
            .to_string()
        };
        match &ty.kind {
            Kind::Boolean(_) => pick("bool", "boolean", "BOOLEAN", "Bool"),
            Kind::Integer(i) => match self.dialect {
                Dialect::ClickHouse => format!("{}Int{}", if i.unsigned { "U" } else { "" }, i.bits),
                Dialect::Sqlite => "INTEGER".into(),
                Dialect::Mysql => {
                    let name = match i.bits {
                        0..=8 => "tinyint",
                        9..=16 => "smallint",
                        17..=24 => "mediumint",
                        25..=32 => "int",
                        _ => "bigint",
                    };
                    if i.unsigned { format!("{name} unsigned") } else { name.into() }
                }
                Dialect::Postgres | Dialect::SqlServer => match i.bits {
                    0..=16 => "int2".into(),
                    17..=32 => "int4".into(),
                    _ => "int8".into(),
                },
            },
            Kind::Float(f) => {
                let single = f.mantissa_bits <= 23;
                match self.dialect {
                    Dialect::Mysql => (if single { "float" } else { "double" }).into(),
                    Dialect::Sqlite => "REAL".into(),
                    Dialect::ClickHouse => (if single { "Float32" } else { "Float64" }).into(),
                    Dialect::Postgres | Dialect::SqlServer => (if single { "float4" } else { "float8" }).into(),
                }
            }
            Kind::Decimal(_) => pick("numeric", "decimal", "NUMERIC", "Decimal"),
            Kind::Text(_) => pick("text", "text", "TEXT", "String"),
            Kind::Bytes(_) => pick("bytea", "blob", "BLOB", "String"),
            Kind::Uuid(_) => pick("uuid", "uuid", "uuid", "UUID"),
            Kind::Date(_) => pick("date", "date", "date", "Date"),
            Kind::Time(t) => pick(if t.offset { "timetz" } else { "time" }, "time", "time", "Time"),
            Kind::DateTime(_) => pick("timestamp", "datetime", "datetime", "DateTime"),
            Kind::Instant(_) | Kind::ZonedDateTime(_) => pick("timestamptz", "timestamp", "datetime", "DateTime"),
            Kind::Duration(_) => pick("interval", "time", "interval", "IntervalSecond"),
            Kind::Json(_) => pick("json", "json", "json", "JSON"),
            Kind::Geometry(_) => pick("geometry", "geometry", "geometry", "Geometry"),
            Kind::Xml(_) => "xml".into(),
            Kind::Null => pick("null", "null", "NULL", "Nothing"),
            Kind::Unknown => pick("unknown", "unknown", "ANY", "unknown"),
            other => other.name().into(),
        }
    }
}

/// Whether a name is a plain identifier, written bare.
fn plain(n: &str) -> bool {
    n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A JSON object's key: bare where it is a plain identifier, else in JSON's quotes (`"odd key"`).
fn key(n: &str) -> String {
    if plain(n) { n.to_string() } else { serde_json::to_string(n).unwrap_or_else(|_| n.to_string()) }
}

/// A text value's characters for a string that reads backslash escapes: a quote doubled, a backslash doubled, and a control character escaped.
fn escaped(v: &str) -> String {
    let mut out = String::new();
    for c in v.chars() {
        match c {
            '\'' => out.push_str("''"),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use reylo_engine_core::types::{DecimalType, EnumType, EnumValue, Field, IntegerType, JsonType, TextType, TimeType, UnionType, UuidType};

    fn declared(dialect: Dialect, ty: &Type) -> String {
        Renderer { dialect, json: false }.ty(ty)
    }

    fn text(t: TextType) -> Type {
        Type::new(Kind::Text(t))
    }

    #[test]
    fn a_postgres_type_reads_as_its_declaration() {
        let pg = |ty: &Type| declared(Dialect::Postgres, ty);
        // Text holds no NUL on Postgres, which no declaration says.
        let no_nul = TextType { code_points: Some(vec![[1, 0x10FFFF]]), ..TextType::default() };
        assert_eq!(pg(&text(no_nul.clone()).named("text")), "text");
        assert_eq!(pg(&text(TextType { size: Some(Size::at_most(255)), ..no_nul.clone() }).named("varchar")), "varchar(255)");
        assert_eq!(pg(&text(TextType { size: Some(Size::exact(5)), ..no_nul.clone() }).named("bpchar")), "bpchar(5)");
        assert_eq!(pg(&Type::decimal(DecimalType { precision: Some(10), min_scale: Some(2), max_scale: Some(2), ..DecimalType::default() }).named("numeric")), "numeric(10,2)");
        assert_eq!(pg(&Type::decimal(DecimalType::default()).named("numeric")), "numeric");
        assert_eq!(pg(&Type::new(Kind::Integer(IntegerType { bits: 32, ..IntegerType::default() })).named("int4")), "int4");
        assert_eq!(pg(&Type::new(Kind::Uuid(UuidType { versions: Some(vec![4]) })).named("uuid")), "uuid");
        let at = |tick: &str| Type::new(Kind::Time(TimeType { tick: tick.into(), ..TimeType::default() })).named("time");
        assert_eq!(pg(&at("1/1000000")), "time");
        assert_eq!(pg(&at("1/1000")), "time(3)");
        assert_eq!(pg(&at("1")), "time(0)");
        let varchars = Type::array(Slot::nullable(text(TextType { size: Some(Size::at_most(8)), ..no_nul.clone() }).named("varchar"))).named("_varchar");
        assert_eq!(pg(&varchars), "varchar(8)[]");
        // A length only where the name takes one: a domain's and a fixed-size type's own name take none.
        assert_eq!(pg(&text(TextType { size: Some(Size::at_most(255)), ..no_nul.clone() }).named("public.email")), "public.email");
        assert_eq!(pg(&Type::array(Slot::nullable(text(TextType { size: Some(Size::at_most(255)), ..no_nul.clone() }).named("public.email"))).named("public._email")), "public.email[]");
        assert_eq!(pg(&Type::new(Kind::Bytes(reylo_engine_core::types::BytesType { size: Some(Size::exact(6)), media_type: None })).named("macaddr")), "macaddr");
        let role = Type::text_of(vec!["ADMIN".into(), "USER".into()]).named("public.\"Role\"");
        assert_eq!(pg(&Type::array(Slot::nullable(role.clone())).named("public.\"_Role\"")), "public.\"Role\"[]");
        let hstore = Type::new(Kind::Map(reylo_engine_core::types::MapType { key: Box::new(Slot::non_null(Type::text())), value: Box::new(Slot::nullable(Type::text())), size: None })).named("public.hstore");
        assert_eq!(pg(&hstore), "public.hstore");
        let point = Type::new(Kind::Geometry(reylo_engine_core::types::GeometryType { srid: Some(4326), subtype: Some(GeometrySubtype::Point), coordinates: Some(Coordinates::Xy), ..Default::default() })).named("public.geometry");
        assert_eq!(pg(&point), "public.geometry(Point,4326)");
        // A backslash is literal in a Postgres string.
        let slashed = Type::new(Kind::Enum(EnumType { ty: Box::new(text(no_nul.clone()).named("text")), values: vec![EnumValue::from("a\\b".to_string()), EnumValue::from("c".to_string())] }));
        assert_eq!(pg(&slashed), "'a\\b' | 'c'");
        let odd = Type::json_of(Slot::non_null(Type::structure(vec![Field::new("odd key", Type::integer(32).named("int4"), false)]))).named("json");
        assert_eq!(pg(&odd), "json { \"odd key\": int4 }");
        let mood = Type::new(Kind::Enum(EnumType { ty: Box::new(Type::text()), values: vec![EnumValue::from("sad".to_string()), EnumValue::from("ok".to_string())] })).named("public.mood");
        assert_eq!(pg(&mood), "public.mood");
        let checked = Type::new(Kind::Enum(EnumType { ty: Box::new(text(no_nul.clone()).named("text")), values: vec![EnumValue::from("active".to_string()), EnumValue::from("it's".to_string())] }));
        assert_eq!(pg(&checked), "'active' | 'it''s'");
        let many = Type::new(Kind::Enum(EnumType { ty: Box::new(text(no_nul.clone()).named("text")), values: (0..10).map(|n| EnumValue::from(n.to_string())).collect() }));
        assert_eq!(pg(&many), "text");
        let bits = Type::new(Kind::Array(ArrayType { size: Some(Size::exact(7)), ..ArrayType::of(Slot::non_null(Type::boolean())) })).named("bit");
        assert_eq!(pg(&bits), "bit(7)");
        // A JSON value the statement built keeps its shape; one a CHECK's schema describes doesn't.
        let posts = Type::array(Slot::non_null(Type::structure(vec![Field::new("title", text(no_nul.clone()).named("text"), false), Field::new("body", text(no_nul.clone()).named("text"), true)])));
        assert_eq!(pg(&Type::json_of(Slot::non_null(posts)).named("json")), "json { title: text, body: text? }[]");
        assert_eq!(pg(&Type::json_schema_of(serde_json::json!({ "type": "object" })).named("jsonb")), "jsonb");
        assert_eq!(slot(Dialect::Postgres, &Type::new(Kind::Json(JsonType::default())).named("jsonb"), true), "jsonb?");
        // A row type is its name where a column holds it, and its fields inside JSON.
        let address = Type::structure(vec![Field::new("street", text(no_nul.clone()).named("text"), true)]).named("public.address");
        assert_eq!(pg(&address), "public.address");
        assert_eq!(pg(&Type::json_of(Slot::non_null(Type::array(Slot::non_null(address)))).named("jsonb")), "jsonb { street: text? }[]");
        // A `?` binds to the whole of a type of several words.
        assert_eq!(slot(Dialect::Postgres, &Type::json_of(Slot::nullable(Type::integer(32).named("int4"))).named("jsonb"), true), "(jsonb int4?)?");
        assert_eq!(slot(Dialect::Postgres, &checked, true), "('active' | 'it''s')?");
    }

    #[test]
    fn a_sqlite_type_reads_as_declared_or_as_its_storage_class() {
        let lite = |ty: &Type| declared(Dialect::Sqlite, ty);
        let any_text = || text(TextType { encoding: Some("UTF-8".into()), ill_formed: true, ..TextType::default() });
        assert_eq!(lite(&any_text().named("TEXT")), "TEXT");
        assert_eq!(lite(&any_text()), "TEXT");
        assert_eq!(lite(&any_text().named("VARCHAR(255)")), "VARCHAR(255)");
        assert_eq!(lite(&Type::integer(64)), "INTEGER");
        assert_eq!(lite(&Type::union(vec![Type::integer(64), Type::double()])), "INTEGER | REAL");
        assert_eq!(lite(&Type::union(vec![Type::integer(64), Type::double(), any_text(), Type::bytes()]).named("INT")), "INT");
        assert_eq!(lite(&Type::unknown()), "ANY");
        let built = Type::array(Slot::non_null(Type::structure(vec![Field::new("id", Type::integer(64), true), Field::new("title", any_text(), true)])));
        assert_eq!(lite(&Type::json_of(Slot::non_null(built))), "json { id: INTEGER?, title: TEXT? }[]");
    }

    #[test]
    fn a_mysql_type_reads_as_its_declaration() {
        let my = |ty: &Type| declared(Dialect::Mysql, ty);
        let utf8 = |size: Size| text(TextType { size: Some(size), ..TextType::default() });
        assert_eq!(my(&utf8(Size::at_most(255)).named("varchar")), "varchar(255)");
        assert_eq!(my(&utf8(Size::bytes_at_most(65535)).named("text")), "text");
        assert_eq!(my(&utf8(Size::bytes_at_most(255)).named("text")), "tinytext");
        assert_eq!(my(&Type::new(Kind::Bytes(reylo_engine_core::types::BytesType { size: Some(Size::at_most(16_777_215)), media_type: None })).named("blob")), "mediumblob");
        assert_eq!(slot(Dialect::Mysql, &Type::new(Kind::Union(UnionType { members: vec![Type::integer(32).named("int"), Type::integer(64).named("bigint")] })), true), "(int | bigint)?");
        assert_eq!(slot(Dialect::Mysql, &Type::unsigned(32).named("int"), true), "int unsigned?");
        assert_eq!(my(&Type::decimal(DecimalType { precision: Some(10), min_scale: Some(2), max_scale: Some(2), ..DecimalType::default() }).named("decimal")), "decimal(10,2)");
        assert_eq!(my(&Type::unsigned(8).named("tinyint")), "tinyint unsigned");
        assert_eq!(my(&Type::integer(32)), "int");
        assert_eq!(my(&Type::text_of(vec!["a".into(), "b".into()]).named("enum")), "enum('a','b')");
        let at = |tick: &str, label: &str| Type::new(Kind::DateTime(reylo_engine_core::types::DateTimeType { tick: tick.into(), ..Default::default() })).named(label);
        assert_eq!(my(&at("1/1000", "datetime")), "datetime(3)");
        assert_eq!(my(&at("1", "datetime")), "datetime");
        let time = Type::new(Kind::Duration(reylo_engine_core::types::DurationType { max: "PT838H59M59S".into(), tick: Some("1/100000".into()), infinity: false })).named("time");
        assert_eq!(my(&time), "time(5)");
        let set = Type::new(Kind::Array(ArrayType { distinct: true, ..ArrayType::of(Slot::non_null(Type::text_of(vec!["x".into(), "y".into()]))) })).named("set");
        assert_eq!(my(&set), "set('x','y')");
        assert_eq!(my(&Type::new(Kind::Bytes(reylo_engine_core::types::BytesType { size: Some(Size::exact(3)), media_type: None })).named("binary")), "binary(3)");
    }

    #[test]
    fn a_clickhouse_type_reads_as_its_declaration() {
        let ch = |ty: &Type| declared(Dialect::ClickHouse, ty);
        let string = || text(TextType { encoding: Some("UTF-8".into()), ill_formed: true, ..TextType::default() }).named("String");
        assert_eq!(ch(&string()), "String");
        assert_eq!(ch(&text(TextType { encoding: Some("UTF-8".into()), ill_formed: true, size: Some(Size { unit: Some(SizeUnit::Byte), exact: Some(4), ..Size::default() }), ..TextType::default() }).named("FixedString")), "FixedString(4)");
        assert_eq!(ch(&Type::array(Slot::nullable(Type::integer(32).named("Int32")))), "Array(Nullable(Int32))");
        let pairs = Type::array(Slot::non_null(Type::structure(vec![Field::new("key", string(), false), Field::new("value", Type::unsigned(32).named("UInt32"), false)]))).named("Map");
        assert_eq!(ch(&pairs), "Map(String, UInt32)");
        assert_eq!(ch(&Type::text_of(vec!["admin".into(), "member".into()]).named("Enum8")), "Enum8('admin', 'member')");
        assert_eq!(ch(&Type::new(Kind::Instant(reylo_engine_core::types::InstantType { tick: "1/1000".into(), ..Default::default() })).named("DateTime64")), "DateTime64(3)");
        assert_eq!(ch(&Type::structure(vec![Field::new("x", Type::double().named("Float64"), false), Field::new("label", string(), true)])), "Tuple(x Float64, label Nullable(String))");
        assert_eq!(ch(&Type::structure(vec![Field::new("a.b", Type::unsigned(8).named("UInt8"), false), Field::new("c`d", string(), false)])), "Tuple(`a.b` UInt8, `c\\`d` String)");
        assert_eq!(ch(&Type::decimal(DecimalType { precision: Some(9), min_scale: Some(4), max_scale: Some(4), ..DecimalType::default() }).named("Decimal32")), "Decimal32(4)");
        assert_eq!(ch(&Type::decimal(DecimalType { precision: Some(18), min_scale: Some(6), max_scale: Some(6), ..DecimalType::default() }).named("Decimal")), "Decimal(18, 6)");
        assert_eq!(ch(&Type::decimal(DecimalType { precision: Some(77), min_scale: Some(6), max_scale: Some(6), ..DecimalType::default() }).named("Decimal")), "Decimal(76, 6)");
        assert_eq!(clickhouse("Nullable(Decimal(10, 2))"), ("Decimal(10, 2)".to_string(), true));
        assert_eq!(clickhouse("LowCardinality(Nullable(String))"), ("LowCardinality(String)".to_string(), true));
        assert_eq!(clickhouse("Enum16('a' = -300, 'b' = 300)"), ("Enum16('a' = -300, 'b' = 300)".to_string(), false));
        let described = Column { described: Some("Nullable(DateTime64(3, 'UTC'))".into()), ..Column::new("at", Type::unknown(), true) };
        assert_eq!(column(Dialect::ClickHouse, &described), "DateTime64(3, 'UTC')?");
        assert_eq!(slot(Dialect::ClickHouse, &Type::new(Kind::Union(UnionType { members: vec![Type::unsigned(8).named("UInt8"), string()] })), true), "Variant(UInt8, String)?");
        assert_eq!(ch(&Type::text_of(vec!["a\nb".into(), "o'p".into()]).named("Enum8")), "Enum8('a\\nb', 'o''p')");
    }
}
