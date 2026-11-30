-- JSON_TABLE gives a column of a character type that names no character set or collation the
-- connection's collation, with the coercibility of a table's column. The session is mysql2's,
-- utf8mb4_unicode_ci, and a database MySQL 8 makes is utf8mb4_0900_ai_ci, so comparing such a column
-- with a table's column of the database's collation is refused with "Illegal mix of collations"
-- (1267), and the refusal says how to name a collation (`names_in`). The statement runs as written:
-- one that names the collation types (`names_in_collated`, and `key_and_list`, which keeps its row
-- count), and so does one that compares nothing (`shape`), one whose column meets a column of the
-- connection's collation (`legacy`) or a _bin one, which wins (`code`), a type that names its own
-- character set, and a number. A `::rows(…)` parameter's text is read in the database's collation,
-- and a one-row insert's columns name it, so an upsert compares them (`row_upsert`, which is only
-- prepared: no generated value is a row). A mix in a UNION is refused with the hint (`union_names`).
create table users (id int primary key, name varchar(40) not null, tag varchar(20), code varchar(20) collate utf8mb4_bin, legacy varchar(20) collate utf8mb4_unicode_ci);
create table posts (id int primary key, title text not null);
create table notes (id int primary key, body text not null);
