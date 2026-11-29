insert into notes :n::row(id int not null, body text not null, status enum('ready','done') not null) on duplicate key update status = if(notes.status = n.status, 'done', 'ready')
