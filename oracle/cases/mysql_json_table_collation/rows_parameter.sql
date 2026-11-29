select u.id from users u join :names::rows(name varchar(40) not null) as r on r.name = u.name
