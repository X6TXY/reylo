select name from users union select j.name from json_table(:names::json('{"type": "array", "items": {"type": "string"}}'), '$[*]' columns (name varchar(40) path '$')) as j
