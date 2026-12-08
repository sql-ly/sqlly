-- Queries for the graph result view on SQL/PGQ (PostgreSQL 19beta3,
-- sqlly-graph-pgq). Columns named a_*, b_*, c_* map to the pattern's
-- variables, so the graph view knows which columns belong to which vertex.
SELECT *
FROM GRAPH_TABLE (rv.social
  MATCH (a IS Person)-[k IS Knows]->(b IS Person)-[w IS WorksAt]->(c IS Company)
  COLUMNS (a.id AS a_id, a.name AS a_name, a.followers AS a_followers,
           k.since AS k_since,
           b.id AS b_id, b.name AS b_name, b.followers AS b_followers,
           w.role AS w_role,
           c.id AS c_id, c.name AS c_name));

-- Works on any engine: an edge list (source/target columns) draws too.
SELECT p.name AS source, q.name AS target, 'knows' AS label
FROM rv.knows k JOIN rv.person p ON p.id = k.person_id JOIN rv.person q ON q.id = k.other_person_id;
