select r.name from users u join :names::rows(name varchar(40) character set latin1 not null) as r on r.name = u.name
