insert into notes :n::row(id int not null, body text not null) on duplicate key update body = concat(notes.body, n.body)
