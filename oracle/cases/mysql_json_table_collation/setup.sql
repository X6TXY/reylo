-- MySQL gives a JSON_TABLE column of a character type that names no collation the connection's
-- collation, which each driver sets its own way, so wherever the statement compares, sorts, groups
-- or deduplicates its value, or matches an ENUM's labels, the result would depend on the
-- connection. The type check refuses those places, naming the column (`names_in`,
-- `connection_collation`, `other_collation`, `own_charset`, `union_names`, `distinct_names`,
-- `status_labels`), and passes the value through where it reads the same on every connection: a
-- column of the statement's rows, a value it inserts, a value inside JSON (`shape`, `insert_names`).
-- A column that names its collation types (`names_in_collated`, `key_and_list`, `nested_tags`,
-- `join_like`, and `connection_collation_named`, whose column meets one of another collation than
-- the database's), and so does a number. A `::rows(…)` or `::row(…)` parameter's text names the
-- database's collation itself (`rows_parameter`, `row_upsert`, which is only prepared: no generated
-- value is a row).
create table users (id int primary key, name varchar(40) not null, tag varchar(20), code varchar(20) collate utf8mb4_bin, legacy varchar(20) collate utf8mb4_unicode_ci);
create table posts (id int primary key, title text not null);
create table notes (id int primary key, body text not null);
