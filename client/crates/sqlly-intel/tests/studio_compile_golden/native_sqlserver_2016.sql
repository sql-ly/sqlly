-- Studio compiler golden: SQL Server 2016 (no graph)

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
-- error: no relationship type connects these nodes in that direction (Invalid("no relationship type connects these nodes in that direction"))

-- ==== expand: incoming to two people
-- error: edge table `Knows` is not supported on this server: SQL Server graph tables need SQL Server 2017 or later (Unsupported("edge table `Knows`", "SQL Server graph tables need SQL Server 2017 or later"))

-- ==== pattern: native + relational in one MATCH
-- error: edge table `Knows` is not supported on this server: SQL Server graph tables need SQL Server 2017 or later (Unsupported("edge table `Knows`", "SQL Server graph tables need SQL Server 2017 or later"))

-- ==== pattern: undirected hop
-- error: edge table `Knows` is not supported on this server: SQL Server graph tables need SQL Server 2017 or later (Unsupported("edge table `Knows`", "SQL Server graph tables need SQL Server 2017 or later"))

-- ==== path: SHORTEST_PATH
-- error: edge table `Knows` is not supported on this server: SQL Server graph tables need SQL Server 2017 or later (Unsupported("edge table `Knows`", "SQL Server graph tables need SQL Server 2017 or later"))

-- ==== path: all simple paths over native + FK hops
-- statement 1 (probe Some(11))
WITH hops (src, dst, et) AS (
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
SELECT N'fk:Account.Owner' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Person] n0, [dbo].[Account] n1
WHERE n0.[PersonId] = n1.[OwnerPersonId]
  AND n0.[PersonId] = 4
-- param p1 = 4 (int)
