-- Studio compiler golden: pgq_postgres19

-- ==== search: filter
-- statement 1 (probe Some(26))
SELECT *
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")
  WHERE ((n0."name" ILIKE 'A%' ESCAPE '!') OR (NOT (n0."nick" IS NULL)))
  COLUMNS (n0."person_id" AS n0_k0,
           n0."person_id" AS n0_p0,
           n0."name" AS n0_p1,
           n0."nick" AS n0_p2)
) gt
ORDER BY n0_k0
LIMIT 26
-- param p1 = "A%" (text)

-- ==== search: key
-- statement 1 (probe Some(26))
SELECT *
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")
  WHERE n0."person_id" = 1
  COLUMNS (n0."person_id" AS n0_k0,
           n0."person_id" AS n0_p0,
           n0."name" AS n0_p1,
           n0."nick" AS n0_p2)
) gt
ORDER BY n0_k0
LIMIT 26
-- param p1 = 1 (integer)

-- ==== fetch
-- statement 1 (probe None)
SELECT *
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")
  WHERE ((n0."person_id" = 1) OR (n0."person_id" = 3))
  COLUMNS (n0."person_id" AS n0_k0,
           n0."person_id" AS n0_p0,
           n0."name" AS n0_p1,
           n0."nick" AS n0_p2)
) gt
ORDER BY n0_k0
-- param p1 = 1 (integer)
-- param p2 = 3 (integer)

-- ==== expand: outgoing knows
-- statement 1 (probe Some(51))
SELECT gt.*
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")-[e0 IS "knows"]->(n1 IS "person")
  WHERE n0."person_id" = 1
  COLUMNS (n0."person_id" AS n0_k0,
           n1."person_id" AS n1_k0,
           n1."person_id" AS n1_p0,
           n1."name" AS n1_p1,
           n1."nick" AS n1_p2,
           e0."knows_id" AS e0_k0,
           e0."knows_id" AS e0_p0,
           e0."since_year" AS e0_p1)
) gt
ORDER BY n1_k0, e0_k0
LIMIT 51
-- param p1 = 1 (integer)
-- note: At most 50 neighbours per node through `knows`; one more is requested to detect truncation.

-- ==== expand: both, two roots, all edge types
-- statement 1 (probe Some(6))
SELECT q.*
FROM (
  SELECT gt.*,
         ROW_NUMBER() OVER (PARTITION BY n0_k0 ORDER BY n1_k0, e0_k0) AS rn
  FROM GRAPH_TABLE ("social"
    MATCH (n0 IS "person")-[e0 IS "knows"]->(n1 IS "person")
    WHERE ((n0."person_id" = 1) OR (n0."person_id" = 3))
    COLUMNS (n0."person_id" AS n0_k0,
             n1."person_id" AS n1_k0,
             n1."person_id" AS n1_p0,
             n1."name" AS n1_p1,
             n1."nick" AS n1_p2,
             e0."knows_id" AS e0_k0,
             e0."knows_id" AS e0_p0,
             e0."since_year" AS e0_p1)
  ) gt
) q
WHERE q.rn <= 6
ORDER BY q.n0_k0, q.n1_k0, q.e0_k0
-- param p1 = 1 (integer)
-- param p2 = 3 (integer)
-- note: At most 5 neighbours per node through `knows`; one more is requested to detect truncation.
-- statement 2 (probe Some(6))
SELECT q.*
FROM (
  SELECT gt.*,
         ROW_NUMBER() OVER (PARTITION BY n0_k0 ORDER BY n1_k0, e0_k0) AS rn
  FROM GRAPH_TABLE ("social"
    MATCH (n0 IS "person")<-[e0 IS "knows"]-(n1 IS "person")
    WHERE ((n0."person_id" = 1) OR (n0."person_id" = 3))
    COLUMNS (n0."person_id" AS n0_k0,
             n1."person_id" AS n1_k0,
             n1."person_id" AS n1_p0,
             n1."name" AS n1_p1,
             n1."nick" AS n1_p2,
             e0."knows_id" AS e0_k0,
             e0."knows_id" AS e0_p0,
             e0."since_year" AS e0_p1)
  ) gt
) q
WHERE q.rn <= 6
ORDER BY q.n0_k0, q.n1_k0, q.e0_k0
-- param p1 = 1 (integer)
-- param p2 = 3 (integer)
-- note: At most 5 neighbours per node through `knows`; one more is requested to detect truncation.
-- statement 3 (probe Some(6))
SELECT q.*
FROM (
  SELECT gt.*,
         ROW_NUMBER() OVER (PARTITION BY n0_k0 ORDER BY n1_k0, e0_k0) AS rn
  FROM GRAPH_TABLE ("social"
    MATCH (n0 IS "person")-[e0 IS "likes"]->(n1 IS "tag")
    WHERE ((n0."person_id" = 1) OR (n0."person_id" = 3))
    COLUMNS (n0."person_id" AS n0_k0,
             n1."tag_id" AS n1_k0,
             n1."tag_id" AS n1_p0,
             n1."tag_name" AS n1_p1,
             e0."likes_id" AS e0_k0,
             e0."likes_id" AS e0_p0,
             e0."weight" AS e0_p1)
  ) gt
) q
WHERE q.rn <= 6
ORDER BY q.n0_k0, q.n1_k0, q.e0_k0
-- param p1 = 1 (integer)
-- param p2 = 3 (integer)
-- note: At most 5 neighbours per node through `likes`; one more is requested to detect truncation.

-- ==== pattern: chain with filter
-- statement 1 (probe Some(101))
SELECT *
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")-[e0 IS "knows"]->(n1 IS "person")-[e1 IS "likes"]->(n2 IS "tag")
  WHERE n0."person_id" = 1
    AND NOT (n1."name" = 'Bob')
  COLUMNS (n0."person_id" AS n0_k0,
           n0."person_id" AS n0_p0,
           n0."name" AS n0_p1,
           n0."nick" AS n0_p2,
           n1."person_id" AS n1_k0,
           n1."person_id" AS n1_p0,
           n1."name" AS n1_p1,
           n1."nick" AS n1_p2,
           n2."tag_id" AS n2_k0,
           n2."tag_id" AS n2_p0,
           n2."tag_name" AS n2_p1,
           e0."knows_id" AS e0_k0,
           e0."knows_id" AS e0_p0,
           e0."since_year" AS e0_p1,
           e1."likes_id" AS e1_k0,
           e1."likes_id" AS e1_p0,
           e1."weight" AS e1_p1)
) gt
ORDER BY n0_k0, n1_k0, n2_k0, e0_k0, e1_k0
LIMIT 101
-- param p1 = 1 (integer)
-- param p2 = "Bob" (text)

-- ==== pattern: branching (star)
-- statement 1 (probe Some(101))
SELECT g0.n0_k0,
       g0.n0_p0,
       g0.n1_k0,
       g1.n2_k0,
       g2.n3_k0,
       g0.e0_k0,
       g1.e1_k0,
       g2.e2_k0
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")-[e0 IS "knows"]->(n1 IS "person")
  COLUMNS (n0."person_id" AS n0_k0,
           n0."name" AS n0_p0,
           n1."person_id" AS n1_k0,
           e0."knows_id" AS e0_k0)
) g0,
     GRAPH_TABLE ("social"
  MATCH (n0 IS "person")-[e1 IS "knows"]->(n2 IS "person")
  COLUMNS (n0."person_id" AS n0_k0,
           n0."name" AS n0_p0,
           n2."person_id" AS n2_k0,
           e1."knows_id" AS e1_k0)
) g1,
     GRAPH_TABLE ("social"
  MATCH (n0 IS "person")-[e2 IS "likes"]->(n3 IS "tag")
  COLUMNS (n0."person_id" AS n0_k0,
           n0."name" AS n0_p0,
           n3."tag_id" AS n3_k0,
           e2."likes_id" AS e2_k0)
) g2
WHERE g1.n0_k0 = g0.n0_k0
  AND g2.n0_k0 = g0.n0_k0
ORDER BY g0.n0_k0, g0.n1_k0, g1.n2_k0, g2.n3_k0, g0.e0_k0, g1.e1_k0, g2.e2_k0
LIMIT 101

-- ==== path: shortest
-- statement 1 (probe None)
WITH RECURSIVE hops (src, dst, et) AS (
  SELECT CAST('pgq:social.person=i:' || CAST(gt.a_k0 AS TEXT) AS TEXT) AS src, CAST('pgq:social.person=i:' || CAST(gt.b_k0 AS TEXT) AS TEXT) AS dst, CAST('>pgq:social.knows=i:' || CAST(gt.e_k0 AS TEXT) AS TEXT) AS et
  FROM GRAPH_TABLE ("social"
    MATCH (a IS "person")-[e IS "knows"]->(b IS "person")
    COLUMNS (a."person_id" AS a_k0,
             b."person_id" AS b_k0,
             e."knows_id" AS e_k0)
  ) gt
),
walk (node, depth, pn, pe) AS (
  SELECT CAST('pgq:social.person=i:1' AS TEXT), 0, CAST('pgq:social.person=i:1' AS TEXT), CAST('' AS TEXT)
  UNION ALL
  SELECT CAST(h.dst AS TEXT), w.depth + 1, CAST(w.pn || ';' || h.dst AS TEXT), CAST(CASE WHEN w.depth = 0 THEN h.et ELSE w.pe || ';' || h.et END AS TEXT)
  FROM walk w, hops h
  WHERE h.src = w.node
    AND w.depth < 4
    AND (w.depth = 0 OR w.node <> 'pgq:social.person=i:3')
    AND POSITION(';' || h.dst || ';' IN ';' || w.pn || ';') = 0
)
SELECT w.pn AS path_nodes,
       w.pe AS path_edges,
       w.depth AS hops
FROM walk w
WHERE w.node = 'pgq:social.person=i:3'
  AND w.depth >= 1
ORDER BY w.depth, w.pn, w.pe
LIMIT 1
-- param p1 = "pgq:social.person=i:1" (path token)
-- param p2 = "pgq:social.person=i:3" (path token)
-- note: PostgreSQL 19 rejects SQL/PGQ path quantifiers, so paths walk one-hop GRAPH_TABLE queries recursively.
-- note: Paths are searched with a recursive query up to 4 hops and never revisit a node.
-- note: The search reads every row of each relationship table at each hop; keep the hop limit small on large tables.
-- note: Shortest by hop count; ties go to the lowest key sequence.

-- ==== path: all simple paths
-- statement 1 (probe Some(11))
WITH RECURSIVE hops (src, dst, et) AS (
  SELECT CAST('pgq:social.person=i:' || CAST(gt.a_k0 AS TEXT) AS TEXT) AS src, CAST('pgq:social.person=i:' || CAST(gt.b_k0 AS TEXT) AS TEXT) AS dst, CAST('>pgq:social.knows=i:' || CAST(gt.e_k0 AS TEXT) AS TEXT) AS et
  FROM GRAPH_TABLE ("social"
    MATCH (a IS "person")-[e IS "knows"]->(b IS "person")
    COLUMNS (a."person_id" AS a_k0,
             b."person_id" AS b_k0,
             e."knows_id" AS e_k0)
  ) gt
  UNION ALL
  SELECT CAST('pgq:social.person=i:' || CAST(gt.b_k0 AS TEXT) AS TEXT) AS src, CAST('pgq:social.person=i:' || CAST(gt.a_k0 AS TEXT) AS TEXT) AS dst, CAST('<pgq:social.knows=i:' || CAST(gt.e_k0 AS TEXT) AS TEXT) AS et
  FROM GRAPH_TABLE ("social"
    MATCH (a IS "person")-[e IS "knows"]->(b IS "person")
    COLUMNS (a."person_id" AS a_k0,
             b."person_id" AS b_k0,
             e."knows_id" AS e_k0)
  ) gt
),
walk (node, depth, pn, pe) AS (
  SELECT CAST('pgq:social.person=i:1' AS TEXT), 0, CAST('pgq:social.person=i:1' AS TEXT), CAST('' AS TEXT)
  UNION ALL
  SELECT CAST(h.dst AS TEXT), w.depth + 1, CAST(w.pn || ';' || h.dst AS TEXT), CAST(CASE WHEN w.depth = 0 THEN h.et ELSE w.pe || ';' || h.et END AS TEXT)
  FROM walk w, hops h
  WHERE h.src = w.node
    AND w.depth < 3
    AND (w.depth = 0 OR w.node <> 'pgq:social.person=i:3')
    AND POSITION(';' || h.dst || ';' IN ';' || w.pn || ';') = 0
)
SELECT w.pn AS path_nodes,
       w.pe AS path_edges,
       w.depth AS hops
FROM walk w
WHERE w.node = 'pgq:social.person=i:3'
  AND w.depth >= 1
ORDER BY w.depth, w.pn, w.pe
LIMIT 11
-- param p1 = "pgq:social.person=i:1" (path token)
-- param p2 = "pgq:social.person=i:3" (path token)
-- note: PostgreSQL 19 rejects SQL/PGQ path quantifiers, so paths walk one-hop GRAPH_TABLE queries recursively.
-- note: Paths are searched with a recursive query up to 3 hops and never revisit a node.
-- note: The search reads every row of each relationship table at each hop; keep the hop limit small on large tables.

-- ==== count neighbours
-- statement 1 (probe None)
SELECT 'pgq:social.knows' AS edge_type, COUNT(*) AS cnt
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")-[e0 IS "knows"]->(n1 IS "person")
  WHERE n0."person_id" = 1
  COLUMNS (n1."person_id" AS n1_k0)
) gt
UNION ALL
SELECT 'pgq:social.knows' AS edge_type, COUNT(*) AS cnt
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")<-[e0 IS "knows"]-(n1 IS "person")
  WHERE n0."person_id" = 1
    AND NOT (n0."person_id" = n1."person_id")
  COLUMNS (n1."person_id" AS n1_k0)
) gt
UNION ALL
SELECT 'pgq:social.likes' AS edge_type, COUNT(*) AS cnt
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")-[e0 IS "likes"]->(n1 IS "tag")
  WHERE n0."person_id" = 1
  COLUMNS (n1."tag_id" AS n1_k0)
) gt
-- param p1 = 1 (integer)
-- param p2 = 1 (integer)
-- param p3 = 1 (integer)
