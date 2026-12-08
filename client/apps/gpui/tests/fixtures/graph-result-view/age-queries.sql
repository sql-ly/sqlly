-- Queries for the graph result view on Apache AGE (run in SQLly against
-- the sqlly-graph-age connection, database graphs). Each returns whole
-- vertices, edges or paths, which the graph view reads directly.

-- 1. Who Ann knows, and where they work (graph view, style by label).
LOAD 'age';
SET search_path = ag_catalog, "$user", public;
SELECT * FROM cypher('rv_social', $$
  MATCH (a:Person {name: 'Ann'})-[k:KNOWS]->(b:Person)-[w:WORKS_AT]->(c:Company)
  RETURN a, k, b, w, c
$$) AS (a agtype, k agtype, b agtype, w agtype, c agtype);

-- 2. Paths from Ann to Eli (path view).
SELECT * FROM cypher('rv_social', $$
  MATCH p = (a:Person {name: 'Ann'})-[:KNOWS*1..4]->(e:Person {name: 'Eli'})
  RETURN p
$$) AS (p agtype);
