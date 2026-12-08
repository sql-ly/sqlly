-- Studio compiler golden: relational_access

-- ==== search: key lookup
-- statement 1 (probe Some(26))
SELECT TOP (26) n0.[CustomerId] AS n0_k0,
       n0.[CustomerId] AS n0_p0,
       n0.[Name] AS n0_p1
FROM [dbo].[Customer] n0
WHERE n0.[CustomerId] = 42
ORDER BY n0.[CustomerId]
-- param p1 = 42 (int)

-- ==== search: AND/OR/NOT filter with prefix and contains
-- statement 1 (probe Some(26))
SELECT TOP (26) n0.[CustomerId] AS n0_k0,
       n0.[CustomerId] AS n0_p0,
       n0.[Name] AS n0_p1
FROM [dbo].[Customer] n0
WHERE ((((n0.[Name] LIKE 'O''Brien!_50!%%' ESCAPE '!') OR (n0.[Name] LIKE '%x\y%' ESCAPE '!'))) AND (NOT (n0.[CustomerId] >= 100)))
ORDER BY n0.[CustomerId]
-- param p1 = "O'Brien!_50!%%" (text)
-- param p2 = "%x\\y%" (text)
-- param p3 = 100 (int)
-- note: A “contains” filter cannot use an index and scans the column.

-- ==== search: quoted identifiers
-- statement 1 (probe Some(11))
SELECT TOP (11) n0.[Id ]]x] AS n0_k0,
       n0.[Id ]]x] AS n0_p0,
       n0.[Col "q"] AS n0_p1
FROM [dbo].[we]]ird "T"] n0
WHERE n0.[Col "q"] = '''; DROP TABLE x; --'
ORDER BY n0.[Id ]]x]
-- param p1 = "'; DROP TABLE x; --" (varchar)

-- ==== fetch: composite keys, wide
-- statement 1 (probe None)
SELECT n0.[RegionCode] AS n0_k0,
       n0.[CountryCode] AS n0_k1,
       n0.[RegionCode] AS n0_p0,
       n0.[CountryCode] AS n0_p1,
       n0.[Name] AS n0_p2
FROM [dbo].[Region] n0
WHERE ((n0.[RegionCode] = 'WA' AND n0.[CountryCode] = 'US') OR (n0.[RegionCode] = 'BC' AND n0.[CountryCode] = 'CA'))
ORDER BY n0.[RegionCode], n0.[CountryCode]
-- param p1 = "WA" (varchar)
-- param p2 = "US" (varchar)
-- param p3 = "BC" (varchar)
-- param p4 = "CA" (varchar)

-- ==== expand: outgoing from an order (nullable FK, untrusted composite FK, junction)
-- statement 1 (probe Some(51))
SELECT TOP (51) n0.[OrderId] AS n0_k0,
       n1.[CustomerId] AS n1_k0,
       n1.[CustomerId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n0.[CustomerId] AS e0_r0
FROM [dbo].[Order] n0, [dbo].[Customer] n1
WHERE n1.[CustomerId] = n0.[CustomerId]
  AND n0.[OrderId] = 7
ORDER BY n1.[CustomerId]
-- param p1 = 7 (int)
-- note: At most 50 neighbours per node through `fk:Order.Customer`; one more is requested to detect truncation.
-- statement 2 (probe Some(51))
SELECT TOP (51) n0.[OrderId] AS n0_k0,
       n1.[RegionCode] AS n1_k0,
       n1.[CountryCode] AS n1_k1,
       n1.[RegionCode] AS n1_p0,
       n1.[CountryCode] AS n1_p1,
       n1.[Name] AS n1_p2,
       n0.[ShipRegion] AS e0_r0,
       n0.[ShipCountry] AS e0_r1
FROM [dbo].[Order] n0
LEFT JOIN [dbo].[Region] n1 ON n1.[RegionCode] = n0.[ShipRegion] AND n1.[CountryCode] = n0.[ShipCountry]
WHERE n0.[OrderId] = 7
  AND n0.[ShipRegion] IS NOT NULL
  AND n0.[ShipCountry] IS NOT NULL
ORDER BY n1.[RegionCode], n1.[CountryCode]
-- param p1 = 7 (int)
-- note: `fk:Order.Region` is not enforced (disabled or untrusted), so references to missing rows are listed as unresolved.
-- note: At most 50 neighbours per node through `fk:Order.Region`; one more is requested to detect truncation.
-- statement 3 (probe Some(51))
SELECT TOP (51) n0.[OrderId] AS n0_k0,
       n1.[ProductId] AS n1_k0,
       n1.[ProductId] AS n1_p0,
       n1.[Name] AS n1_p1,
       e0.[LineId] AS e0_k0,
       e0.[LineId] AS e0_p0,
       e0.[Qty] AS e0_p1
FROM [dbo].[Order] n0, [dbo].[OrderLine] e0, [dbo].[Product] n1
WHERE e0.[OrderId] = n0.[OrderId]
  AND n1.[ProductId] = e0.[ProductId]
  AND n0.[OrderId] = 7
ORDER BY n1.[ProductId], e0.[LineId]
-- param p1 = 7 (int)
-- note: At most 50 neighbours per node through `OrderLine`; one more is requested to detect truncation.

-- ==== expand: incoming to two customers, filtered
-- error: expanding several nodes at once is not supported on this server: this engine has no window functions; expand one node at a time (Unsupported("expanding several nodes at once", "this engine has no window functions; expand one node at a time"))

-- ==== expand: both directions over two FKs between the same tables
-- statement 1 (probe Some(21))
SELECT TOP (21) n0.[EmpId] AS n0_k0,
       n0.[Name] AS n0_c,
       n1.[EmpId] AS n1_k0,
       n1.[EmpId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n1.[ManagerId] AS n1_p2,
       n1.[MentorId] AS n1_p3,
       n0.[ManagerId] AS e0_r0
FROM [dbo].[Employee] n0, [dbo].[Employee] n1
WHERE n1.[EmpId] = n0.[ManagerId]
  AND n0.[EmpId] = 3
ORDER BY n1.[EmpId]
-- param p1 = 3 (int)
-- note: At most 20 neighbours per node through `fk:Employee.Manager`; one more is requested to detect truncation.
-- statement 2 (probe Some(21))
SELECT TOP (21) n0.[EmpId] AS n0_k0,
       n0.[Name] AS n0_c,
       n1.[EmpId] AS n1_k0,
       n1.[EmpId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n1.[ManagerId] AS n1_p2,
       n1.[MentorId] AS n1_p3,
       n1.[ManagerId] AS e0_r0
FROM [dbo].[Employee] n0, [dbo].[Employee] n1
WHERE n0.[EmpId] = n1.[ManagerId]
  AND n0.[EmpId] = 3
ORDER BY n1.[EmpId]
-- param p1 = 3 (int)
-- note: At most 20 neighbours per node through `fk:Employee.Manager`; one more is requested to detect truncation.
-- statement 3 (probe Some(21))
SELECT TOP (21) n0.[EmpId] AS n0_k0,
       n0.[Name] AS n0_c,
       n1.[EmpId] AS n1_k0,
       n1.[EmpId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n1.[ManagerId] AS n1_p2,
       n1.[MentorId] AS n1_p3,
       n0.[MentorId] AS e0_r0
FROM [dbo].[Employee] n0, [dbo].[Employee] n1
WHERE n1.[EmpId] = n0.[MentorId]
  AND n0.[EmpId] = 3
ORDER BY n1.[EmpId]
-- param p1 = 3 (int)
-- note: At most 20 neighbours per node through `fk:Employee.Mentor`; one more is requested to detect truncation.
-- statement 4 (probe Some(21))
SELECT TOP (21) n0.[EmpId] AS n0_k0,
       n0.[Name] AS n0_c,
       n1.[EmpId] AS n1_k0,
       n1.[EmpId] AS n1_p0,
       n1.[Name] AS n1_p1,
       n1.[ManagerId] AS n1_p2,
       n1.[MentorId] AS n1_p3,
       n1.[MentorId] AS e0_r0
FROM [dbo].[Employee] n0, [dbo].[Employee] n1
WHERE n0.[EmpId] = n1.[MentorId]
  AND n0.[EmpId] = 3
ORDER BY n1.[EmpId]
-- param p1 = 3 (int)
-- note: At most 20 neighbours per node through `fk:Employee.Mentor`; one more is requested to detect truncation.

-- ==== pattern: customer <- order -> product, filtered, projected
-- statement 1 (probe Some(101))
SELECT TOP (101) n0.[CustomerId] AS n0_k0,
       n0.[Name] AS n0_p0,
       n1.[OrderId] AS n1_k0,
       n2.[ProductId] AS n2_k0,
       n2.[Name] AS n2_p0,
       e1.[LineId] AS e1_k0,
       e1.[Qty] AS e1_p0
FROM [dbo].[Customer] n0, [dbo].[Order] n1, [dbo].[Product] n2, [dbo].[OrderLine] e1
WHERE n0.[CustomerId] = n1.[CustomerId]
  AND e1.[OrderId] = n1.[OrderId]
  AND n2.[ProductId] = e1.[ProductId]
  AND n0.[CustomerId] = 42
  AND ((e1.[Qty] > 5) OR (n2.[Name] = 'Widget'))
ORDER BY n0.[CustomerId], n1.[OrderId], n2.[ProductId], e1.[LineId]
-- param p1 = 42 (int)
-- param p2 = 5 (int)
-- param p3 = "Widget" (varchar)

-- ==== path: shortest management chain
-- error: path search is not supported on this server: this engine has no usable recursive queries (Unsupported("path search", "this engine has no usable recursive queries"))

-- ==== path: all simple paths over every relationship, either direction
-- error: path search is not supported on this server: this engine has no usable recursive queries (Unsupported("path search", "this engine has no usable recursive queries"))

-- ==== count neighbours
-- statement 1 (probe None)
SELECT 'fk:Employee.Manager' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Employee] n0, [dbo].[Employee] n1
WHERE n1.[EmpId] = n0.[ManagerId]
  AND n0.[EmpId] = 3
UNION ALL
SELECT 'fk:Employee.Manager' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Employee] n0, [dbo].[Employee] n1
WHERE n0.[EmpId] = n1.[ManagerId]
  AND n0.[EmpId] = 3
  AND NOT (n0.[EmpId] = n1.[EmpId])
UNION ALL
SELECT 'fk:Employee.Mentor' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Employee] n0, [dbo].[Employee] n1
WHERE n1.[EmpId] = n0.[MentorId]
  AND n0.[EmpId] = 3
UNION ALL
SELECT 'fk:Employee.Mentor' AS edge_type,
       COUNT(*) AS cnt
FROM [dbo].[Employee] n0, [dbo].[Employee] n1
WHERE n0.[EmpId] = n1.[MentorId]
  AND n0.[EmpId] = 3
  AND NOT (n0.[EmpId] = n1.[EmpId])
-- param p1 = 3 (int)
-- param p2 = 3 (int)
-- param p3 = 3 (int)
-- param p4 = 3 (int)
