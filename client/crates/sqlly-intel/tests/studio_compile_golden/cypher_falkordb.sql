-- Studio compiler golden: cypher_falkordb

-- ==== search: filter
-- statement 1 (probe Some(26))
GRAPH.RO_QUERY "social" "MATCH (n0:person) WHERE ((toLower(n0.name) STARTS WITH 'a') OR (NOT (n0.nick IS NULL))) RETURN id(n0) AS n0_k0, n0.person_id AS n0_p0, n0.name AS n0_p1, n0.nick AS n0_p2 ORDER BY id(n0) LIMIT 26"
-- param p1 = "a" (cypher)

-- ==== search: key
-- statement 1 (probe Some(26))
GRAPH.RO_QUERY "social" "MATCH (n0:person) WHERE id(n0) = 844424930131969 RETURN id(n0) AS n0_k0, n0.person_id AS n0_p0, n0.name AS n0_p1, n0.nick AS n0_p2 ORDER BY id(n0) LIMIT 26"
-- param p1 = 844424930131969 (graph id)

-- ==== fetch
-- statement 1 (probe None)
GRAPH.RO_QUERY "social" "MATCH (n0:person) WHERE id(n0) IN [844424930131969, 844424930131971] RETURN id(n0) AS n0_k0, n0.person_id AS n0_p0, n0.name AS n0_p1, n0.nick AS n0_p2 ORDER BY id(n0)"
-- param p1 = 844424930131969 (graph id)
-- param p2 = 844424930131971 (graph id)

-- ==== expand: outgoing knows
-- statement 1 (probe Some(51))
GRAPH.RO_QUERY "social" "MATCH (n0:person)-[e0:knows]->(n1) WHERE id(n0) = 844424930131969 RETURN id(n0) AS n0_k0, id(n1) AS n1_k0, labels(n1)[0] AS n1_t, properties(n1) AS n1_props, CASE labels(n1)[0] WHEN 'person' THEN n1.name WHEN 'tag' THEN n1.tag_name END AS n1_c, id(e0) AS e0_k0, e0.knows_id AS e0_p0, e0.since_year AS e0_p1 ORDER BY id(n1), id(e0) LIMIT 51"
-- param p1 = 844424930131969 (graph id)
-- note: At most 50 neighbours per node; one more is requested to detect truncation.

-- ==== expand: both, two roots, all edge types
-- statement 1 (probe Some(6))
GRAPH.RO_QUERY "social" "MATCH (n0:person)-[e0]->(n1) WHERE id(n0) = 844424930131969 RETURN id(n0) AS n0_k0, id(n1) AS n1_k0, labels(n1)[0] AS n1_t, properties(n1) AS n1_props, CASE labels(n1)[0] WHEN 'person' THEN n1.name WHEN 'tag' THEN n1.tag_name END AS n1_c, id(e0) AS e0_k0, type(e0) AS e0_t, properties(e0) AS e0_props ORDER BY id(n1), id(e0) LIMIT 6"
-- param p1 = 844424930131969 (graph id)
-- note: At most 5 neighbours per node; one more is requested to detect truncation.
-- statement 2 (probe Some(6))
GRAPH.RO_QUERY "social" "MATCH (n0:person)<-[e0]-(n1) WHERE id(n0) = 844424930131969 RETURN id(n0) AS n0_k0, id(n1) AS n1_k0, labels(n1)[0] AS n1_t, properties(n1) AS n1_props, CASE labels(n1)[0] WHEN 'person' THEN n1.name WHEN 'tag' THEN n1.tag_name END AS n1_c, id(e0) AS e0_k0, type(e0) AS e0_t, properties(e0) AS e0_props ORDER BY id(n1), id(e0) LIMIT 6"
-- param p1 = 844424930131969 (graph id)
-- note: At most 5 neighbours per node; one more is requested to detect truncation.
-- statement 3 (probe Some(6))
GRAPH.RO_QUERY "social" "MATCH (n0:person)-[e0]->(n1) WHERE id(n0) = 844424930131971 RETURN id(n0) AS n0_k0, id(n1) AS n1_k0, labels(n1)[0] AS n1_t, properties(n1) AS n1_props, CASE labels(n1)[0] WHEN 'person' THEN n1.name WHEN 'tag' THEN n1.tag_name END AS n1_c, id(e0) AS e0_k0, type(e0) AS e0_t, properties(e0) AS e0_props ORDER BY id(n1), id(e0) LIMIT 6"
-- param p1 = 844424930131971 (graph id)
-- note: At most 5 neighbours per node; one more is requested to detect truncation.
-- statement 4 (probe Some(6))
GRAPH.RO_QUERY "social" "MATCH (n0:person)<-[e0]-(n1) WHERE id(n0) = 844424930131971 RETURN id(n0) AS n0_k0, id(n1) AS n1_k0, labels(n1)[0] AS n1_t, properties(n1) AS n1_props, CASE labels(n1)[0] WHEN 'person' THEN n1.name WHEN 'tag' THEN n1.tag_name END AS n1_c, id(e0) AS e0_k0, type(e0) AS e0_t, properties(e0) AS e0_props ORDER BY id(n1), id(e0) LIMIT 6"
-- param p1 = 844424930131971 (graph id)
-- note: At most 5 neighbours per node; one more is requested to detect truncation.

-- ==== pattern: chain with filter
-- statement 1 (probe Some(101))
GRAPH.RO_QUERY "social" "MATCH (n0:person)-[e0:knows]->(n1:person), (n1:person)-[e1:likes]->(n2:tag) WHERE id(n0) = 844424930131969 AND NOT (n1.name = 'Bob') RETURN id(n0) AS n0_k0, n0.person_id AS n0_p0, n0.name AS n0_p1, n0.nick AS n0_p2, id(n1) AS n1_k0, n1.person_id AS n1_p0, n1.name AS n1_p1, n1.nick AS n1_p2, id(n2) AS n2_k0, n2.tag_id AS n2_p0, n2.tag_name AS n2_p1, id(e0) AS e0_k0, e0.knows_id AS e0_p0, e0.since_year AS e0_p1, id(e1) AS e1_k0, e1.likes_id AS e1_p0, e1.weight AS e1_p1 ORDER BY id(n0), id(n1), id(n2), id(e0), id(e1) LIMIT 101"
-- param p1 = 844424930131969 (graph id)
-- param p2 = "Bob" (cypher)
-- note: Cypher never matches the same relationship twice in one pattern (SQL joins may).

-- ==== pattern: branching (star)
-- statement 1 (probe Some(101))
GRAPH.RO_QUERY "social" "MATCH (n0:person)-[e0:knows]->(n1:person), (n0:person)-[e1:knows]->(n2:person), (n0:person)-[e2:likes]->(n3:tag) RETURN id(n0) AS n0_k0, n0.name AS n0_p0, id(n1) AS n1_k0, id(n2) AS n2_k0, id(n3) AS n3_k0, id(e0) AS e0_k0, id(e1) AS e1_k0, id(e2) AS e2_k0 ORDER BY id(n0), id(n1), id(n2), id(n3), id(e0), id(e1), id(e2) LIMIT 101"
-- note: Cypher never matches the same relationship twice in one pattern (SQL joins may).

-- ==== path: shortest
-- statement 1 (probe None)
GRAPH.RO_QUERY "social" "MATCH (s:person), (t:person) WHERE id(s) = 844424930131969 AND id(t) = 844424930131971 WITH shortestPath((s)-[:knows*1..4]->(t)) AS p WHERE p IS NOT NULL RETURN [x IN nodes(p) | id(x)] AS path_nodes, [r IN relationships(p) | id(r)] AS path_edges, [x IN nodes(p) | labels(x)[0]] AS path_node_types, [r IN relationships(p) | type(r)] AS path_edge_types, [r IN relationships(p) | id(startNode(r))] AS path_edge_starts, length(p) AS hops LIMIT 1"
-- param p1 = 844424930131969 (graph id)
-- param p2 = 844424930131971 (graph id)
-- note: shortestPath returns one path when several are equally short.
-- note: Paths up to 4 hops; no node is visited twice.

-- ==== path: all simple paths
-- statement 1 (probe Some(11))
GRAPH.RO_QUERY "social" "MATCH p = (s:person)-[:knows*1..3]-(t:person) WHERE id(s) = 844424930131969 AND id(t) = 844424930131971 AND size([i IN range(0, size(nodes(p)) - 2) WHERE nodes(p)[i] IN nodes(p)[i + 1..]]) = 0 RETURN [x IN nodes(p) | id(x)] AS path_nodes, [r IN relationships(p) | id(r)] AS path_edges, [x IN nodes(p) | labels(x)[0]] AS path_node_types, [r IN relationships(p) | type(r)] AS path_edge_types, [r IN relationships(p) | id(startNode(r))] AS path_edge_starts, length(p) AS hops ORDER BY length(p) LIMIT 11"
-- param p1 = 844424930131969 (graph id)
-- param p2 = 844424930131971 (graph id)
-- note: Paths up to 3 hops; no node is visited twice.

-- ==== count neighbours
-- statement 1 (probe None)
GRAPH.RO_QUERY "social" "MATCH (n0:person)-[e0]-(n1) WHERE id(n0) = 844424930131969 RETURN type(e0) AS edge_type, count(e0) AS cnt"
-- param p1 = 844424930131969 (graph id)
