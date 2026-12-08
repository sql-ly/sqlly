-- Converted from Cypher by SQLly. KNOWS -> Knows (graph social).
SELECT upper(g.a_name) AS who, 'Knows' AS rel, g.b_id AS bid, g.b_age + 1 AS next_age
FROM GRAPH_TABLE (social
  MATCH (a IS Person)-[k IS Knows]->(b IS Person)
  WHERE a.name LIKE 'A\_%' ESCAPE '\' AND b.name LIKE '%' || :frag || '%' AND k.since >= 2020 AND a.age IN (30, 40) AND b.age IS NOT NULL
  COLUMNS (a.name AS a_name, b.id AS b_id, b.age AS b_age)
) AS g
ORDER BY who
LIMIT 20
OFFSET 10;