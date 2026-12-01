select j.status from json_table(:statuses::json('{"type": "array", "items": {"type": "string"}}'), '$[*]' columns (status enum('ready', 'done') path '$')) as j
