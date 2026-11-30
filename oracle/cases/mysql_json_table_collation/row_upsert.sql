insert into notes :n::row(id int not null, body text not null) on duplicate key update body = if(notes.body = n.body, 'same', n.body)
