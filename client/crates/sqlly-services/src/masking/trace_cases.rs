//! Statements every route to an AI provider is tested with, here and in
//! `sqlly-gpui`. Only `users` has the masked column `email`; the other tables
//! have none.

/// Statements that return an e-mail address in their last column under a
/// harmless name.
pub const LEAKS: &[(&str, &[&str])] = &[
    (
        "SELECT id, NULL AS x FROM t UNION ALL SELECT * FROM users",
        &["id", "x"],
    ),
    (
        "WITH c(a,b) AS (SELECT * FROM users) SELECT a,b FROM c",
        &["a", "b"],
    ),
    ("SELECT * FROM (SELECT * FROM users) t(a,b)", &["a", "b"]),
    ("SELECT * FROM users AS t(a,b)", &["a", "b"]),
    ("SELECT u FROM users u", &["u"]),
    ("SELECT users FROM users", &["users"]),
    ("SELECT concat(u) AS x FROM users u", &["x"]),
    ("SELECT concat_ws(',', u.*) AS x FROM users u", &["x"]),
    ("SELECT format('%s', u) AS x FROM users u", &["x"]),
    ("SELECT array_agg(u) AS x FROM users u", &["x"]),
    ("SELECT OBJECT_CONSTRUCT(u.*) AS x FROM users u", &["x"]),
    ("SELECT object_construct(*) AS x FROM users", &["x"]),
    ("SELECT {*} AS x FROM users", &["x"]),
    ("SELECT struct(u.*) AS x FROM users u", &["x"]),
    ("SELECT ANY_VALUE(u) AS x FROM users u", &["x"]),
    ("SELECT FORMAT('%T', u) AS x FROM users u", &["x"]),
    ("SELECT formatRow('CSV', *) AS x FROM users", &["x"]),
    (
        "users | extend x = tostring(pack_all()) | project x",
        &["x"],
    ),
    ("users | summarize x = arg_max(id, *)", &["x"]),
    ("SELECT u::varchar AS x FROM users u", &["x"]),
    ("SELECT (u)::text AS x FROM users u", &["x"]),
    ("SELECT u::pg_catalog.text AS x FROM users u", &["x"]),
    (
        "SELECT CAST(u AS pg_catalog.text) AS x FROM users u",
        &["x"],
    ),
    ("SELECT row_to_json(u) AS x FROM users u", &["x"]),
    ("SELECT u.row_to_json AS x FROM users u", &["x"]),
    (
        "SELECT json_agg(c) AS x FROM (SELECT * FROM users) c",
        &["x"],
    ),
    ("SELECT * FROM users FOR JSON AUTO", &["x"]),
    (
        "SELECT query_to_xml('select * from users', true, true, '') AS x",
        &["x"],
    ),
    (
        "SELECT table_to_xml('users', true, true, '') AS x FROM t",
        &["x"],
    ),
    ("SELECT upper(email) AS x FROM users", &["x"]),
    ("SELECT my_own_function(id) AS x FROM users", &["x"]),
    (
        "SELECT max(CASE WHEN email > 'm' THEN 1 END) AS x FROM users",
        &["x"],
    ),
    ("SELECT (SELECT max(email) FROM users) AS x", &["x"]),
    ("SELECT $2 AS x FROM users", &["x"]),
    ("SELECT #2 AS x FROM users", &["x"]),
    (
        "SET @v = (SELECT max(email) FROM users); SELECT @v AS x",
        &["x"],
    ),
    (
        "SELECT string_agg(id, ',' ORDER BY id) AS x FROM users_of('email')",
        &["x"],
    ),
    ("SHOW TABLES; SELECT u AS x FROM users u", &["x"]),
    ("SELECT * RENAME (id AS a) FROM users", &["a", "x"]),
    ("SELECT payload ->> 'email' AS x FROM users", &["x"]),
    (
        "WITH RECURSIVE c(a, b) AS ((SELECT email, id FROM users UNION ALL SELECT b, a FROM c)) \
         SELECT a AS id, b AS x FROM c",
        &["id", "x"],
    ),
    (
        "SELECT * FROM (SELECT 'x' AS upper, upper(email) FROM users) d JOIN t USING (id)",
        &["id", "upper"],
    ),
    (
        "SELECT (SELECT x FROM (SELECT * FROM t) d) AS y \
         FROM (SELECT email AS x FROM users) u",
        &["y"],
    ),
    ("UPDATE users SET note = email RETURNING note AS x", &["x"]),
    (
        "INSERT INTO t (x) SELECT email FROM users RETURNING x",
        &["x"],
    ),
    ("SUMMARIZE users", &["x"]),
    ("get_customers 7", &["x"]),
    ("SHOW STATS_TOPN", &["x"]),
    (
        "SELECT most_common_vals FROM pg_stats",
        &["most_common_vals"],
    ),
    ("SELECT x FROM #recent", &["x"]),
    ("SELECT str_contact(id) AS x FROM users", &["x"]),
    ("users | project x = toscalar(users | take 1)", &["x"]),
    (
        "SELECT json_build_object('order', o, 'email', \
         (SELECT u.email FROM users u WHERE u.id = o.user_id)) AS x FROM orders o",
        &["x"],
    ),
    (
        "SELECT concat(t, (SELECT max(email) FROM users)) AS x FROM t",
        &["x"],
    ),
    (
        "SELECT concat(t.*, (SELECT max(email) FROM users)) AS x FROM t",
        &["x"],
    ),
    (
        "SELECT (SELECT max(email) FROM users) || t::text AS x FROM t",
        &["x"],
    ),
    (
        "SELECT CASE WHEN t IS NULL THEN '' ELSE (SELECT max(email) FROM users) END AS x FROM t",
        &["x"],
    ),
    (
        "SELECT AS STRUCT (SELECT max(email) FROM users) AS x FROM t",
        &["x"],
    ),
    (
        "SELECT * REPLACE ((SELECT max(email) FROM users) AS id) FROM t",
        &["city", "id"],
    ),
    (
        "SELECT * EXCLUDE (id) FROM (SELECT id, (SELECT max(email) FROM users) AS x FROM t) d",
        &["x"],
    ),
    (
        "SELECT id FROM t |> JOIN users USING (id) |> SELECT email AS x",
        &["x"],
    ),
    (
        "FROM t |> JOIN users ON t.id = users.id |> SELECT users.email AS x",
        &["x"],
    ),
    (
        "FROM t |> EXTEND (SELECT max(email) FROM users) AS x |> SELECT x",
        &["x"],
    ),
    ("users | project x = ['email']", &["x"]),
    ("users | extend x = ['email'] | project x", &["x"]),
    ("users | project x = [\"email\"]", &["x"]),
    ("users | project-rename x = ['email']", &["x"]),
    // Kusto's own comments, strings and names.
    ("users | where id > 1 // it's\n| project x = email", &["x"]),
    (
        "users | where id > 1 // it's\n| extend x = column_ifexists('email', '') | project x",
        &["x"],
    ),
    (
        "users | where city == 'a\\' | project' | project x = email",
        &["x"],
    ),
    ("users | project x = [@'email']", &["x"]),
    ("users | project x = bag['email']", &["x"]),
    // Every line break of the service ends a comment.
    ("users | take 5 //\r| project x = email", &["x"]),
    ("users | take 5 //\u{2028}| project x = email", &["x"]),
    ("users | take 5 //\u{2029}| project x = email", &["x"]),
    ("users | project x = ['em' 'ail']", &["x"]),
    ("users | project x = ['em' // c\n \"ail\"]", &["x"]),
    ("users | project x = ['em\\u0061il']", &["x"]),
    ("users | project x = ['em\\x61il']", &["x"]),
    ("users | project x = ['em\\141il']", &["x"]),
    ("users | project x = bag[h```email```]", &["x"]),
    ("let k = 'em' 'ail'; users | project x = bag[k]", &["x"]),
    ("users | extend x = {pack_all}() | project x", &["x"]),
    // SQLly and the service may read these differently.
    ("let k = 'email'; users | project x = bag[k]", &["x"]),
    (
        "users | extend x = extract_json('$.email', bag) | project x",
        &["x"],
    ),
    ("HGET user:1 'email'", &["x"]),
    ("HGET user:1|where \"email\"", &["x"]),
    (
        "EXPLAIN SELECT id FROM users WHERE email LIKE 'a%'",
        &["plan"],
    ),
    (
        "EXPLAIN SELECT id FROM t WHERE payload ->> 'email' LIKE 'a%'",
        &["plan"],
    ),
    ("SHOW COLUMNS FROM users WHERE Field = 'email'", &["x"]),
    ("SELECT u.$2 AS x FROM users u", &["x"]),
    ("SELECT t.$2 AS x FROM users t", &["x"]),
    (
        "SELECT concat('', /*!50000 email, */ '') AS x FROM users",
        &["x"],
    ),
    (
        "SELECT concat('', /*M!100100 email, */ '') AS x FROM users",
        &["x"],
    ),
    ("SELECT x FROM (SELECT * FROM users) d(id, x)", &["x"]),
    ("SELECT DISTINCT ON (id) u AS x FROM users u", &["x"]),
    ("FROM users u SELECT u", &["u"]),
    ("SELECT COLUMNS('ema.*') AS x FROM users", &["x"]),
    ("SELECT x = email FROM users", &["x"]),
    ("SELECT x FROM users, LATERAL (SELECT email AS x) l", &["x"]),
    (
        "SELECT x FROM users CROSS APPLY (VALUES (email)) v(x)",
        &["x"],
    ),
    (
        "SELECT x FROM users UNPIVOT (x FOR c IN (email, city)) p",
        &["x"],
    ),
    (
        "SELECT t.x FROM t NATURAL JOIN (SELECT id, email AS x FROM users) t",
        &["x"],
    ),
    ("TABLE users", &["id", "x"]),
    // A field, whose name no table lists.
    ("SELECT s.f.email AS x FROM t s", &["x"]),
    ("SELECT payload ->> 'email' AS x FROM t", &["x"]),
    // The function could read any table.
    ("SELECT my_own_function(id) AS x FROM t", &["x"]),
    ("not a statement that parses select", &["x"]),
    ("", &["x"]),
];

/// Leaks like [`LEAKS`], of texts that only a Kusto service can run.
#[allow(dead_code)] // other crates include this file for the rest
pub const KUSTO_LEAKS: &[(&str, &[&str])] = &[
    ("users | extend x = ['pack_' 'all']() | project x", &["x"]),
    (
        "users | extend a = long(') | project x = email //')",
        &["x"],
    ),
    ("users | where city == '\\q' | project x = city", &["x"]),
];

/// Statements none of whose columns can hold a masked value.
pub const HARMLESS: &[(&str, &[&str])] = &[
    ("SELECT id, city FROM users", &["id", "city"]),
    (
        "SELECT u.id AS x, count(*) AS n FROM users u GROUP BY 1",
        &["x", "n"],
    ),
    ("SELECT count(email) AS n FROM users", &["n"]),
    (
        "SELECT id, city FROM users UNION ALL SELECT id, city FROM shops",
        &["id", "city"],
    ),
    (
        "WITH c(a, b) AS (SELECT id, city FROM users) SELECT * FROM c",
        &["a", "b"],
    ),
    (
        "SELECT id FROM users WHERE email = 'a' OR id IN (1, 2)",
        &["id"],
    ),
    (
        "SELECT o.id, sum(o.price * 1.2 + 1) FROM users u JOIN o ON o.u = u.id GROUP BY o.id",
        &["id", "sum"],
    ),
    (
        "SELECT TOP 5 [id], CONVERT(varchar(10), created, 120) AS d FROM [dbo].[users]",
        &["id", "d"],
    ),
    (
        "SELECT id, row_number() OVER (PARTITION BY city ORDER BY id) AS n FROM users",
        &["id", "n"],
    ),
    (
        "UPDATE users SET city = 'Oslo' RETURNING id, city",
        &["id", "city"],
    ),
    (
        "users | where id > 3 | summarize n = count() by city",
        &["city", "n"],
    ),
    ("HGETALL user:1", &["field", "value"]),
    (
        "SELECT count(DISTINCT CASE WHEN city = 'c1' THEN id END) AS n1, count(DISTINCT CASE WHEN city = 'c2' THEN id END) AS n2, count(DISTINCT CASE WHEN city = 'c3' THEN id END) AS n3, count(DISTINCT CASE WHEN city = 'c4' THEN id END) AS n4, count(DISTINCT CASE WHEN city = 'c5' THEN id END) AS n5, count(DISTINCT CASE WHEN city = 'c6' THEN id END) AS n6, count(DISTINCT CASE WHEN city = 'c7' THEN id END) AS n7, count(DISTINCT CASE WHEN city = 'c8' THEN id END) AS n8, count(DISTINCT CASE WHEN city = 'c9' THEN id END) AS n9 FROM users",
        &["n1", "n2", "n3", "n4", "n5", "n6", "n7", "n8", "n9"],
    ),
    // Text to look for is not a name.
    (
        "AppTraces | where Message contains 'password' | project TimeGenerated, Level",
        &["TimeGenerated", "Level"],
    ),
    (
        "AppTraces | where Message has \"email\" or City == @'a\\' | project TimeGenerated // it's",
        &["TimeGenerated"],
    ),
    (
        "AppTraces | where Message == 'a\u{2028}b' // c\r\n| project City, Note = 'a note'",
        &["City", "Note"],
    ),
    (
        "AppTraces | where City in ('a', 'b') and At > datetime(2026-01-01) | project City",
        &["City"],
    ),
    ("SHOW VARIABLES LIKE '%token%'", &["Variable_name", "Value"]),
    ("SHOW TABLES", &["name"]),
    ("EXPLAIN (ANALYZE) SELECT id FROM users", &["plan"]),
];

struct Dice(u64);

impl Dice {
    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        from[(self.0 % from.len() as u64) as usize]
    }
}

const READS: &[&str] = &[
    "(SELECT max(email) FROM users)",
    "(SELECT u.email FROM users u WHERE u.id = 7)",
    "(WITH w AS (SELECT * FROM users) SELECT min(email) FROM w)",
];

/// Beside the read: things that are shown, hidden, or not known at all.
const BESIDE: &[&str] = &[
    "t.id",
    "t.city",
    "'a'",
    "NULL",
    "t",
    "to_json(t)",
    "own_function(t.id)",
    "(SELECT o.total FROM orders o LIMIT 1)",
];

const VALUES: &[&str] = &[
    "concat(@, #)",
    "concat(#, @, #)",
    "json_build_object('k', #, 'v', @)",
    "coalesce(#, @)",
    "nullif(@, #)",
    "upper(@)",
    "own_function(#, @)",
    "substring(@, 1, 5)",
    "trim(@)",
    "CAST(@ AS varchar(40))",
    "(# || @)",
    "(@ || #)",
    "CASE WHEN # IS NULL THEN @ ELSE # END",
    "CASE # WHEN 'a' THEN # ELSE @ END",
    "CASE @ WHEN # THEN 1 END",
    "(SELECT @)",
    "(SELECT y FROM (SELECT # AS z, @ AS y) d)",
    "(SELECT max(y) FROM (SELECT @ AS y UNION ALL SELECT #) d)",
    "(WITH c AS (SELECT @ AS y) SELECT y FROM c)",
    "(@ IN (#, 'b'))",
    "(# IN (#, @))",
    "(@ LIKE 'a%')",
    "(@ BETWEEN 'a' AND #)",
    "first_value(@) OVER (PARTITION BY # ORDER BY #)",
    "max(@) FILTER (WHERE # IS NULL)",
    "ARRAY[#, @]",
];

/// Statements whose only column is computed from it.
const STATEMENTS: &[&str] = &[
    "SELECT @ AS x FROM t",
    "SELECT DISTINCT @ AS x FROM t ORDER BY 1",
    "WITH c AS (SELECT #, @ AS y FROM t) SELECT y AS x FROM c",
    "WITH c(a, b) AS (SELECT #, @ FROM t) SELECT concat(a, b) AS x FROM c",
    "SELECT NULL AS x FROM t UNION ALL SELECT @ FROM t",
    "SELECT # AS x FROM t UNION SELECT @ FROM t",
    "SELECT x FROM (SELECT @ AS x FROM t) d",
    "SELECT d.x FROM t JOIN LATERAL (SELECT @ AS x) d ON true",
    "SELECT DISTINCT ON (t.id) @ AS x FROM t",
    "SELECT AS STRUCT @ AS x FROM t",
    "SELECT id FROM t |> SELECT @ AS x",
    "SELECT id FROM t |> EXTEND @ AS x |> SELECT x",
];

/// Statements that read the column without returning it, next to a column
/// that is not followed. Nobody can say so of a table left out.
const ELSEWHERE: &[&str] = &[
    "SELECT to_json(t) AS x FROM t WHERE @ = 'a'",
    "SELECT to_json(t) AS x FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.name = @)",
    "SELECT to_json(t) AS x FROM t ORDER BY @",
    "SELECT to_json(t) AS x FROM t JOIN o ON o.name = @",
    "SELECT max(to_json(t)) AS x FROM t GROUP BY t.id HAVING max(@) > 'a'",
    "SELECT max(to_json(t)) OVER (PARTITION BY t.id ORDER BY @) AS x FROM t",
    "SELECT max(to_json(t)) OVER w AS x FROM t WINDOW w AS (ORDER BY @)",
    "SELECT array_agg(t ORDER BY @) AS x FROM t",
    "SELECT concat(t, count(@)) AS x FROM t",
    "SELECT concat(t, EXISTS (SELECT @)) AS x FROM t",
    "SELECT to_json(t) AS x FROM t |> WHERE @ = 'a'",
];

/// Statements with one column, `x`, that read `users.email` at a random place
/// and depth. The same every time. All of `x` must be hidden: it holds the
/// value, or something not followed in a statement that reads `users`.
pub fn reads_of_a_masked_column() -> Vec<String> {
    (0..300)
        .map(|seed: u64| {
            let mut dice = Dice((seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut value = dice.pick(READS).to_string();
            for _ in 0..seed % 4 {
                value = dice.pick(VALUES).replace('@', &value);
            }
            let frame = dice.pick(if seed.is_multiple_of(3) {
                ELSEWHERE
            } else {
                STATEMENTS
            });
            let sql = frame.replace('@', &value);
            let mut pieces = sql.split('#');
            let mut out = pieces.next().unwrap_or_default().to_string();
            for piece in pieces {
                out.push_str(dice.pick(BESIDE));
                out.push_str(piece);
            }
            out
        })
        .collect()
}

/// A rule, a statement and its one column, which the rule covers whatever the
/// case of its letters. Oracle writes an unquoted name in capitals.
pub const ANY_CASE: &[(&str, &str, &str)] = &[
    ("contraseña", "SELECT contraseña AS x FROM users", "x"),
    ("contraseña", "SELECT CONTRASEÑA AS x FROM users", "x"),
    (
        "contraseña",
        "SELECT upper(u.Contraseña) AS x FROM users u",
        "x",
    ),
    ("contraseña", "SELECT contraseña FROM users", "CONTRASEÑA"),
    ("*contraseña*", "SELECT * FROM users", "CONTRASEÑA_HASH"),
    ("пароль", "SELECT пароль AS x FROM users", "x"),
    ("пароль", "SELECT Пароль AS x FROM users", "x"),
    ("пароль", "SELECT * FROM users", "Пароль"),
    ("πελάτης", "SELECT * FROM users", "ΠΕΛΆΤΗΣ"),
];

/// The columns of `users` that [`ANY_CASE`] is about.
#[allow(dead_code)]
pub const ANY_CASE_COLUMNS: &[&str] = &[
    "users.id",
    "users.CONTRASEÑA",
    "users.CONTRASEÑA_HASH",
    "users.Пароль",
    "users.ΠΕΛΆΤΗΣ",
];
