-- Studio compiler golden: pgq_oracle

-- ==== search: filter
-- statement 1 (probe Some(26))
SELECT *
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person")
  WHERE ((LOWER(n0."name") LIKE 'a%' ESCAPE '!') OR (NOT (n0."nick" IS NULL)))
  COLUMNS (n0."person_id" AS n0_k0,
           n0."person_id" AS n0_p0,
           n0."name" AS n0_p1,
           n0."nick" AS n0_p2)
) gt
ORDER BY n0_k0
FETCH FIRST 26 ROWS ONLY
-- param p1 = "a%" (text)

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
FETCH FIRST 26 ROWS ONLY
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
FETCH FIRST 51 ROWS ONLY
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
FETCH FIRST 101 ROWS ONLY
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
FETCH FIRST 101 ROWS ONLY

-- ==== path: shortest
-- statement 1 (probe None)
SELECT 'pgq:social.person=i:1;' || gt.tail AS path_nodes,
       gt.path_edges,
       gt.hops
FROM GRAPH_TABLE ("social"
  MATCH (n0 IS "person") (-[e IS "knows"]->(x IS "person")){1,4} (n1 IS "person")
  WHERE n0."person_id" = 1
    AND n1."person_id" = 3
  COLUMNS (LISTAGG('pgq:social.person=i:' || CAST(x."person_id" AS VARCHAR2(4000)), ';') AS tail,
           LISTAGG('>pgq:social.knows=i:' || CAST(e."knows_id" AS VARCHAR2(4000)), ';') AS path_edges,
           COUNT(x."person_id") AS hops)
) gt
ORDER BY gt.hops, gt.tail
FETCH FIRST 1 ROWS ONLY
-- param p1 = 1 (integer)
-- param p2 = 3 (integer)
-- param p3 = "pgq:social.person=i:1" (path token)
-- note: Shortest by hop count, from a bounded quantified pattern; ties go to the lowest key sequence.

-- ==== path: all simple paths
-- statement 1 (probe Some(11))
WITH hops (src, dst, et) AS (
  SELECT CAST('pgq:social.person=i:' || CAST(gt.a_k0 AS VARCHAR2(4000)) AS VARCHAR2(4000)) AS src, CAST('pgq:social.person=i:' || CAST(gt.b_k0 AS VARCHAR2(4000)) AS VARCHAR2(4000)) AS dst, CAST('>pgq:social.knows=i:' || CAST(gt.e_k0 AS VARCHAR2(4000)) AS VARCHAR2(4000)) AS et
  FROM GRAPH_TABLE ("social"
    MATCH (a IS "person")-[e IS "knows"]->(b IS "person")
    COLUMNS (a."person_id" AS a_k0,
             b."person_id" AS b_k0,
             e."knows_id" AS e_k0)
  ) gt
  UNION ALL
  SELECT CAST('pgq:social.person=i:' || CAST(gt.b_k0 AS VARCHAR2(4000)) AS VARCHAR2(4000)) AS src, CAST('pgq:social.person=i:' || CAST(gt.a_k0 AS VARCHAR2(4000)) AS VARCHAR2(4000)) AS dst, CAST('<pgq:social.knows=i:' || CAST(gt.e_k0 AS VARCHAR2(4000)) AS VARCHAR2(4000)) AS et
  FROM GRAPH_TABLE ("social"
    MATCH (a IS "person")-[e IS "knows"]->(b IS "person")
    COLUMNS (a."person_id" AS a_k0,
             b."person_id" AS b_k0,
             e."knows_id" AS e_k0)
  ) gt
),
walk (node, depth, pn, pe) AS (
  SELECT CAST('pgq:social.person=i:1' AS VARCHAR2(4000)), 0, CAST('pgq:social.person=i:1' AS VARCHAR2(4000)), CAST('' AS VARCHAR2(4000)) FROM DUAL
  UNION ALL
  SELECT CAST(h.dst AS VARCHAR2(4000)), w.depth + 1, CAST(w.pn || ';' || h.dst AS VARCHAR2(4000)), CAST(CASE WHEN w.depth = 0 THEN h.et ELSE w.pe || ';' || h.et END AS VARCHAR2(4000))
  FROM walk w, hops h
  WHERE h.src = w.node
    AND w.depth < 3
    AND (w.depth = 0 OR w.node <> 'pgq:social.person=i:3')
    AND INSTR(';' || w.pn || ';', ';' || h.dst || ';') = 0
)
SELECT w.pn AS path_nodes,
       w.pe AS path_edges,
       w.depth AS hops
FROM walk w
WHERE w.node = 'pgq:social.person=i:3'
  AND w.depth >= 1
ORDER BY w.depth, w.pn, w.pe
FETCH FIRST 11 ROWS ONLY
-- param p1 = "pgq:social.person=i:1" (path token)
-- param p2 = "pgq:social.person=i:3" (path token)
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
