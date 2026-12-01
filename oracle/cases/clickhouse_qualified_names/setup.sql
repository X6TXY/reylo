-- A table named with its database holds what it holds named alone.
CREATE TABLE items (id UInt64, kind Enum8('a' = 1, 'b' = 2), note Nullable(String)) ENGINE = MergeTree ORDER BY id;
INSERT INTO items VALUES (1, 'a', 'x'), (2, 'b', NULL);
