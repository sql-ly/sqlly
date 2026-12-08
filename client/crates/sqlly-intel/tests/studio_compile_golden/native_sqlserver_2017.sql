-- Studio compiler golden: SQL Server 2017 graph

-- ==== search: person by name prefix
-- statement 1 (probe Some(26))
SELECT TOP (26) n0.[PersonId] AS n0_k0,
       n0.[PersonId] AS n0_p0,
       n0.[Name] AS n0_p1,
       n0.[Nick] AS n0_p2
FROM [dbo].[Person] n0
WHERE n0.[Name] LIKE N'Al%' ESCAPE '!'
ORDER BY n0.[PersonId]
-- param p1 = "Al%" (text)

-- ==== search: keyless node table by graph id
-- statement 1 (probe Some(26))
SELECT TOP (26) GRAPH_ID_FROM_NODE_ID(n0.$node_id) AS n0_k0,
       n0.[TagName] AS n0_p0
FROM [dbo].[Tag] n0
WHERE n0.$node_id = NODE_ID_FROM_PARTS(OBJECT_ID(N'[dbo].[Tag]'), 2)
ORDER BY GRAPH_ID_FROM_NODE_ID(n0.$node_id)
-- param p1 = 2 (graph id)

-- ==== fetch
-- statement 1 (probe None)
SELECT n0.[PersonId] AS n0_k0,
       n0.[PersonId] AS n0_p0,
       n0.[Name] AS n0_p1,
       n0.[Nick] AS n0_p2
FROM [dbo].[Person] n0
WHERE n0.[PersonId] IN (1, 2)
ORDER BY n0.[PersonId]
-- param p1 = 1 (int)
-- param p2 = 2 (int)

-- ==== expand: outgoing (constrained MATCH, unconstrained probe, hybrid FK)
-- statement 1 (probe Some(51))
SELECT TOP (51) n0.[PersonId] AS n0_k0,
       n0.[Name] AS n0_c,
       n1.[PersonId] AS n1_k0,
       n1.[PersonId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n1.[Nick] AS n1_p2,
       GRAPH_ID_FROM_EDGE_ID(e0.$edge_id) AS e0_k0,
       e0.[SinceYear] AS e0_p0
FROM [dbo].[Person] n0, [dbo].[Knows] e0, [dbo].[Person] n1
WHERE MATCH(n0-(e0)->n1)
  AND n0.[PersonId] = 1
ORDER BY n1.[PersonId], GRAPH_ID_FROM_EDGE_ID(e0.$edge_id)
-- param p1 = 1 (int)
-- note: At most 50 neighbours per node through `Knows`; one more is requested to detect truncation.
-- statement 2 (probe Some(51))
SELECT TOP (51) n0.[PersonId] AS n0_k0,
       n0.[Name] AS n0_c,
       n1.[PersonId] AS n1_k0,
       n1.[PersonId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n1.[Nick] AS n1_p2,
       GRAPH_ID_FROM_NODE_ID(n2.$node_id) AS n2_k0,
       n2.[TagName] AS n2_p0,
       GRAPH_ID_FROM_EDGE_ID(e0.$edge_id) AS e0_k0,
       e0.[Weight] AS e0_p0
FROM [dbo].[Person] n0
JOIN [dbo].[Likes] e0 ON e0.$from_id = n0.$node_id
LEFT JOIN [dbo].[Person] n1 ON n1.$node_id = e0.$to_id
LEFT JOIN [dbo].[Tag] n2 ON n2.$node_id = e0.$to_id
WHERE n0.[PersonId] = 1
ORDER BY n1.[PersonId], GRAPH_ID_FROM_NODE_ID(n2.$node_id), GRAPH_ID_FROM_EDGE_ID(e0.$edge_id)
-- param p1 = 1 (int)
-- note: `Likes` has no edge constraint, so every node table is checked; endpoints found in none of them are listed as unresolved.
-- note: At most 50 neighbours per node through `Likes`; one more is requested to detect truncation.

-- ==== expand: incoming to two people
-- statement 1 (probe Some(11))
SELECT q.*
FROM (
  SELECT n0.[PersonId] AS n0_k0,
         n0.[Name] AS n0_c,
         n1.[PersonId] AS n1_k0,
         n1.[PersonId] AS n1_p0,
         n1.[Name] AS n1_p1,
         n1.[Nick] AS n1_p2,
         GRAPH_ID_FROM_EDGE_ID(e0.$edge_id) AS e0_k0,
         e0.[SinceYear] AS e0_p0,
         ROW_NUMBER() OVER (PARTITION BY n0.[PersonId] ORDER BY n1.[PersonId], GRAPH_ID_FROM_EDGE_ID(e0.$edge_id)) AS rn
  FROM [dbo].[Person] n0, [dbo].[Knows] e0, [dbo].[Person] n1
  WHERE MATCH(n1-(e0)->n0)
    AND n0.[PersonId] IN (1, 3)
    AND n1.[Nick] IS NULL
) q
WHERE q.rn <= 11
ORDER BY q.n0_k0, q.n1_k0, q.e0_k0
-- param p1 = 1 (int)
-- param p2 = 3 (int)
-- note: At most 10 neighbours per node through `Knows`; one more is requested to detect truncation.

-- ==== pattern: native + relational in one MATCH
-- statement 1 (probe Some(101))
SELECT TOP (101) n0.[PersonId] AS n0_k0,
       n0.[PersonId] AS n0_p0,
       n0.[Name] AS n0_p1,
       n0.[Nick] AS n0_p2,
       n1.[PersonId] AS n1_k0,
       n1.[PersonId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n1.[Nick] AS n1_p2,
       n2.[AccountId] AS n2_k0,
       n2.[AccountId] AS n2_p0,
       n2.[OwnerPersonId] AS n2_p1,
       GRAPH_ID_FROM_EDGE_ID(e0.$edge_id) AS e0_k0,
       e0.[SinceYear] AS e0_p0
FROM [dbo].[Person] n0, [dbo].[Person] n1, [dbo].[Account] n2, [dbo].[Knows] e0
WHERE MATCH(n0-(e0)->n1)
  AND n1.[PersonId] = n2.[OwnerPersonId]
  AND n0.[PersonId] = 1
  AND e0.[SinceYear] > 2000
ORDER BY n0.[PersonId], n1.[PersonId], n2.[AccountId], GRAPH_ID_FROM_EDGE_ID(e0.$edge_id)
-- param p1 = 1 (int)
-- param p2 = 2000 (int)

-- ==== pattern: undirected hop
-- statement 1 (probe Some(101))
SELECT TOP (101) n0.[PersonId] AS n0_k0,
       n0.[PersonId] AS n0_p0,
       n0.[Name] AS n0_p1,
       n0.[Nick] AS n0_p2,
       n1.[PersonId] AS n1_k0,
       n1.[PersonId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n1.[Nick] AS n1_p2,
       GRAPH_ID_FROM_EDGE_ID(e0.$edge_id) AS e0_k0,
       e0.[SinceYear] AS e0_p0
FROM [dbo].[Person] n0, [dbo].[Person] n1, [dbo].[Knows] e0
WHERE MATCH(n0-(e0)->n1)
  AND n0.[PersonId] = 4
ORDER BY n0.[PersonId], n1.[PersonId], GRAPH_ID_FROM_EDGE_ID(e0.$edge_id)
-- param p1 = 4 (int)
-- note: Undirected hops run as one statement per direction; the row limit applies to each.
-- statement 2 (probe Some(101))
SELECT TOP (101) n0.[PersonId] AS n0_k0,
       n0.[PersonId] AS n0_p0,
       n0.[Name] AS n0_p1,
       n0.[Nick] AS n0_p2,
       n1.[PersonId] AS n1_k0,
       n1.[PersonId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n1.[Nick] AS n1_p2,
       GRAPH_ID_FROM_EDGE_ID(e0.$edge_id) AS e0_k0,
       e0.[SinceYear] AS e0_p0
FROM [dbo].[Person] n0, [dbo].[Person] n1, [dbo].[Knows] e0
WHERE MATCH(n1-(e0)->n0)
  AND n0.[PersonId] = 4
ORDER BY n0.[PersonId], n1.[PersonId], GRAPH_ID_FROM_EDGE_ID(e0.$edge_id)
-- param p1 = 4 (int)
-- note: Undirected hops run as one statement per direction; the row limit applies to each.

-- ==== path: SHORTEST_PATH
-- statement 1 (probe None)
WITH hops (src, dst, et) AS (
  SELECT CAST(CONCAT(N'dbo.Person=i:', CAST(a.[PersonId] AS nvarchar(4000))) AS nvarchar(4000)) AS src, CAST(CONCAT(N'dbo.Person=i:', CAST(b.[PersonId] AS nvarchar(4000))) AS nvarchar(4000)) AS dst, CAST(CONCAT(N'>dbo.Knows=x:', CAST(GRAPH_ID_FROM_EDGE_ID(e.$edge_id) AS nvarchar(4000))) AS nvarchar(4000)) AS et
  FROM [dbo].[Person] a, [dbo].[Knows] e, [dbo].[Person] b
  WHERE MATCH(a-(e)->b)
),
walk (node, depth, pn, pe) AS (
  SELECT CAST(N'dbo.Person=i:1' AS nvarchar(4000)), 0, CAST(N'dbo.Person=i:1' AS nvarchar(4000)), CAST(N'' AS nvarchar(4000))
  UNION ALL
  SELECT CAST(h.dst AS nvarchar(4000)), w.depth + 1, CAST(CONCAT(w.pn, N';', h.dst) AS nvarchar(4000)), CAST(CASE WHEN w.depth = 0 THEN h.et ELSE CONCAT(w.pe, N';', h.et) END AS nvarchar(4000))
  FROM walk w, hops h
  WHERE h.src = w.node
    AND w.depth < 4
    AND (w.depth = 0 OR w.node <> N'dbo.Person=i:3')
    AND CHARINDEX(CONCAT(N';', h.dst, N';'), CONCAT(N';', w.pn, N';')) = 0
)
SELECT TOP (1) w.pn AS path_nodes,
       w.pe AS path_edges,
       w.depth AS hops
FROM walk w
WHERE w.node = N'dbo.Person=i:3'
  AND w.depth >= 1
ORDER BY w.depth, w.pn, w.pe
-- param p1 = "dbo.Person=i:1" (path token)
-- param p2 = "dbo.Person=i:3" (path token)
-- note: Paths are searched with a recursive query up to 4 hops and never revisit a node.
-- note: The search reads every row of each relationship table at each hop; keep the hop limit small on large tables.
-- note: Shortest by hop count; ties go to the lowest key sequence.
-- note: SHORTEST_PATH needs SQL Server 2019 or later; this server gets a bounded recursive search instead.

-- ==== path: all simple paths over native + FK hops
-- statement 1 (probe Some(11))
WITH hops (src, dst, et) AS (
  SELECT CAST(CONCAT(N'dbo.Person=i:', CAST(a.[PersonId] AS nvarchar(4000))) AS nvarchar(4000)) AS src, CAST(CONCAT(N'dbo.Person=i:', CAST(b.[PersonId] AS nvarchar(4000))) AS nvarchar(4000)) AS dst, CAST(CONCAT(N'>dbo.Knows=x:', CAST(GRAPH_ID_FROM_EDGE_ID(e.$edge_id) AS nvarchar(4000))) AS nvarchar(4000)) AS et
  FROM [dbo].[Person] a, [dbo].[Knows] e, [dbo].[Person] b
  WHERE MATCH(a-(e)->b)
  UNION ALL
  SELECT CAST(COALESCE(CONCAT(N'dbo.Person=i:', CAST(a0.[PersonId] AS nvarchar(4000))), CONCAT(N'dbo.Tag=x:', CAST(GRAPH_ID_FROM_NODE_ID(a1.$node_id) AS nvarchar(4000)))) AS nvarchar(4000)) AS src, CAST(COALESCE(CONCAT(N'dbo.Person=i:', CAST(b0.[PersonId] AS nvarchar(4000))), CONCAT(N'dbo.Tag=x:', CAST(GRAPH_ID_FROM_NODE_ID(b1.$node_id) AS nvarchar(4000)))) AS nvarchar(4000)) AS dst, CAST(CONCAT(N'>dbo.Likes=x:', CAST(GRAPH_ID_FROM_EDGE_ID(e.$edge_id) AS nvarchar(4000))) AS nvarchar(4000)) AS et
  FROM [dbo].[Likes] e
  LEFT JOIN [dbo].[Person] a0 ON a0.$node_id = e.$from_id
  LEFT JOIN [dbo].[Person] b0 ON b0.$node_id = e.$to_id
  LEFT JOIN [dbo].[Tag] a1 ON a1.$node_id = e.$from_id
  LEFT JOIN [dbo].[Tag] b1 ON b1.$node_id = e.$to_id
  UNION ALL
  SELECT CAST(CONCAT(N'dbo.Account=i:', CAST(a.[AccountId] AS nvarchar(4000))) AS nvarchar(4000)) AS src, CAST(CONCAT(N'dbo.Person=i:', CAST(b.[PersonId] AS nvarchar(4000))) AS nvarchar(4000)) AS dst, CAST(N'>fk:Account.Owner=' AS nvarchar(4000)) AS et
  FROM [dbo].[Account] a, [dbo].[Person] b
  WHERE b.[PersonId] = a.[OwnerPersonId]
),
walk (node, depth, pn, pe) AS (
  SELECT CAST(N'dbo.Person=i:1' AS nvarchar(4000)), 0, CAST(N'dbo.Person=i:1' AS nvarchar(4000)), CAST(N'' AS nvarchar(4000))
  UNION ALL
  SELECT CAST(h.dst AS nvarchar(4000)), w.depth + 1, CAST(CONCAT(w.pn, N';', h.dst) AS nvarchar(4000)), CAST(CASE WHEN w.depth = 0 THEN h.et ELSE CONCAT(w.pe, N';', h.et) END AS nvarchar(4000))
  FROM walk w, hops h
  WHERE h.src = w.node
    AND w.depth < 3
    AND (w.depth = 0 OR w.node <> N'dbo.Person=i:3')
    AND CHARINDEX(CONCAT(N';', h.dst, N';'), CONCAT(N';', w.pn, N';')) = 0
)
SELECT TOP (11) w.pn AS path_nodes,
       w.pe AS path_edges,
       w.depth AS hops
FROM walk w
WHERE w.node = N'dbo.Person=i:3'
  AND w.depth >= 1
ORDER BY w.depth, w.pn, w.pe
-- param p1 = "dbo.Person=i:1" (path token)
-- param p2 = "dbo.Person=i:3" (path token)
-- note: Paths are searched with a recursive query up to 3 hops and never revisit a node.
-- note: The search reads every row of each relationship table at each hop; keep the hop limit small on large tables.

-- ==== count neighbours
-- statement 1 (probe None)
SELECT N'dbo.Knows' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Person] n0, [dbo].[Knows] e0
WHERE e0.$from_id = n0.$node_id
  AND n0.[PersonId] = 4
UNION ALL
SELECT N'dbo.Knows' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Person] n0, [dbo].[Knows] e0
WHERE e0.$to_id = n0.$node_id
  AND n0.[PersonId] = 4
  AND e0.$from_id <> e0.$to_id
UNION ALL
SELECT N'dbo.Likes' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Person] n0, [dbo].[Likes] e0
WHERE e0.$from_id = n0.$node_id
  AND n0.[PersonId] = 4
UNION ALL
SELECT N'dbo.Likes' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Person] n0, [dbo].[Likes] e0
WHERE e0.$to_id = n0.$node_id
  AND n0.[PersonId] = 4
  AND e0.$from_id <> e0.$to_id
UNION ALL
SELECT N'fk:Account.Owner' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Person] n0, [dbo].[Account] n1
WHERE n0.[PersonId] = n1.[OwnerPersonId]
  AND n0.[PersonId] = 4
-- param p1 = 4 (int)
-- param p2 = 4 (int)
-- param p3 = 4 (int)
-- param p4 = 4 (int)
-- param p5 = 4 (int)
