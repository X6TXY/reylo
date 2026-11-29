select u.id from users u join json_table(:doc::json('{"type": "object"}'), '$' columns (nested path '$.tags[*]' columns (tag varchar(20) collate utf8mb4_0900_ai_ci path '$'))) as t on u.tag = t.tag
