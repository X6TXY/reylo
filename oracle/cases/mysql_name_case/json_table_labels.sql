select d.x from E D, json_table('["zz"]', '$[*]' columns (x enum('small1', 'zz') collate utf8mb4_0900_ai_ci path '$')) d
