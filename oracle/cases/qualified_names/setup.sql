-- A table named with its schema holds what it holds named alone.
create type mood as enum ('sad', 'ok');
create table items (id int primary key, kind mood not null, note varchar(10));
