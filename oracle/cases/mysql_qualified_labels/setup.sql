-- A table named with its schema holds what it holds named alone: an ENUM's and a SET's labels
-- read the same through `schema.t`, backquoted, under an alias, through a column named
-- `schema.t.c`, through `schema.t.*` and through a derived table. A table of another schema
-- holds its own labels, and a table of one name in two schemas is each one's own, named in a column, a wildcard or the server's origin of a result column.
drop database if exists reylo_oracle_labels_app;
create database reylo_oracle_labels_app;
create table reylo_oracle_labels_app.items (id int primary key, kind enum('p', 'q') not null, tags set('m', 'n'));
insert into reylo_oracle_labels_app.items values (1, 'p', 'm,n'), (2, 'q', '');
create table items (id int primary key, kind enum('a', 'b') not null, tags set('x', 'y'), note varchar(10));
insert into items values (1, 'a', 'x,y', 'n'), (2, 'b', '', null);
