-- Studio compiler golden: relational_mariadb

-- ==== search: key lookup
-- statement 1 (probe Some(26))
SELECT n0.`CustomerId` AS n0_k0,
       n0.`CustomerId` AS n0_p0,
       n0.`Name` AS n0_p1
FROM `sales`.`Customer` n0
WHERE n0.`CustomerId` = 42
ORDER BY n0.`CustomerId`
LIMIT 26
-- param p1 = 42 (int)

-- ==== search: AND/OR/NOT filter with prefix and contains
-- statement 1 (probe Some(26))
SELECT n0.`CustomerId` AS n0_k0,
       n0.`CustomerId` AS n0_p0,
       n0.`Name` AS n0_p1
FROM `sales`.`Customer` n0
WHERE ((((n0.`Name` LIKE 'O''Brien!_50!%%' ESCAPE '!') OR (n0.`Name` LIKE _utf8mb4 X'25785C7925' ESCAPE '!'))) AND (NOT (n0.`CustomerId` >= 100)))
ORDER BY n0.`CustomerId`
LIMIT 26 OFFSET 50
-- param p1 = "O'Brien!_50!%%" (text)
-- param p2 = "%x\\y%" (text)
-- param p3 = 100 (int)
-- note: A “contains” filter cannot use an index and scans the column.

-- ==== search: quoted identifiers
-- statement 1 (probe Some(11))
SELECT n0.`Id ]x` AS n0_k0,
       n0.`Id ]x` AS n0_p0,
       n0.`Col "q"` AS n0_p1
FROM `sales`.`we]ird "T"` n0
WHERE n0.`Col "q"` = '''; DROP TABLE x; --'
ORDER BY n0.`Id ]x`
LIMIT 11
-- param p1 = "'; DROP TABLE x; --" (varchar)

-- ==== fetch: composite keys, wide
-- statement 1 (probe None)
SELECT n0.`RegionCode` AS n0_k0,
       n0.`CountryCode` AS n0_k1,
       n0.`RegionCode` AS n0_p0,
       n0.`CountryCode` AS n0_p1,
       n0.`Name` AS n0_p2
FROM `sales`.`Region` n0
WHERE ((n0.`RegionCode` = 'WA' AND n0.`CountryCode` = 'US') OR (n0.`RegionCode` = 'BC' AND n0.`CountryCode` = 'CA'))
ORDER BY n0.`RegionCode`, n0.`CountryCode`
-- param p1 = "WA" (varchar)
-- param p2 = "US" (varchar)
-- param p3 = "BC" (varchar)
-- param p4 = "CA" (varchar)

-- ==== expand: outgoing from an order (nullable FK, untrusted composite FK, junction)
-- statement 1 (probe Some(51))
SELECT n0.`OrderId` AS n0_k0,
       n1.`CustomerId` AS n1_k0,
       n1.`CustomerId` AS n1_p0,
       n1.`Name` AS n1_p1,
       n0.`CustomerId` AS e0_r0
FROM `sales`.`Order` n0, `sales`.`Customer` n1
WHERE n1.`CustomerId` = n0.`CustomerId`
  AND n0.`OrderId` = 7
ORDER BY n1.`CustomerId`
LIMIT 51
-- param p1 = 7 (int)
-- note: At most 50 neighbours per node through `fk:Order.Customer`; one more is requested to detect truncation.
-- statement 2 (probe Some(51))
SELECT n0.`OrderId` AS n0_k0,
       n1.`RegionCode` AS n1_k0,
       n1.`CountryCode` AS n1_k1,
       n1.`RegionCode` AS n1_p0,
       n1.`CountryCode` AS n1_p1,
       n1.`Name` AS n1_p2,
       n0.`ShipRegion` AS e0_r0,
       n0.`ShipCountry` AS e0_r1
FROM `sales`.`Order` n0
LEFT JOIN `sales`.`Region` n1 ON n1.`RegionCode` = n0.`ShipRegion` AND n1.`CountryCode` = n0.`ShipCountry`
WHERE n0.`OrderId` = 7
  AND n0.`ShipRegion` IS NOT NULL
  AND n0.`ShipCountry` IS NOT NULL
ORDER BY n1.`RegionCode`, n1.`CountryCode`
LIMIT 51
-- param p1 = 7 (int)
-- note: `fk:Order.Region` is not enforced (disabled or untrusted), so references to missing rows are listed as unresolved.
-- note: At most 50 neighbours per node through `fk:Order.Region`; one more is requested to detect truncation.
-- statement 3 (probe Some(51))
SELECT n0.`OrderId` AS n0_k0,
       n1.`ProductId` AS n1_k0,
       n1.`ProductId` AS n1_p0,
       n1.`Name` AS n1_p1,
       e0.`LineId` AS e0_k0,
       e0.`LineId` AS e0_p0,
       e0.`Qty` AS e0_p1
FROM `sales`.`Order` n0, `sales`.`OrderLine` e0, `sales`.`Product` n1
WHERE e0.`OrderId` = n0.`OrderId`
  AND n1.`ProductId` = e0.`ProductId`
  AND n0.`OrderId` = 7
ORDER BY n1.`ProductId`, e0.`LineId`
LIMIT 51
-- param p1 = 7 (int)
-- note: At most 50 neighbours per node through `OrderLine`; one more is requested to detect truncation.

-- ==== expand: incoming to two customers, filtered
-- statement 1 (probe Some(51))
SELECT q.*
FROM (
  SELECT n0.`CustomerId` AS n0_k0,
         n0.`Name` AS n0_c,
         n1.`OrderId` AS n1_k0,
         n1.`OrderId` AS n1_p0,
         n1.`CustomerId` AS n1_p1,
         n1.`ShipRegion` AS n1_p2,
         n1.`ShipCountry` AS n1_p3,
         n1.`CustomerId` AS e0_r0,
         ROW_NUMBER() OVER (PARTITION BY n0.`CustomerId` ORDER BY n1.`OrderId`) AS rn
  FROM `sales`.`Customer` n0, `sales`.`Order` n1
  WHERE n0.`CustomerId` = n1.`CustomerId`
    AND n0.`CustomerId` IN (1, 2)
    AND n1.`ShipCountry` IS NOT NULL
) q
WHERE q.rn <= 51
ORDER BY q.n0_k0, q.n1_k0
-- param p1 = 1 (int)
-- param p2 = 2 (int)
-- note: At most 50 neighbours per node through `fk:Order.Customer`; one more is requested to detect truncation.

-- ==== expand: both directions over two FKs between the same tables
-- statement 1 (probe Some(21))
SELECT n0.`EmpId` AS n0_k0,
       n0.`Name` AS n0_c,
       n1.`EmpId` AS n1_k0,
       n1.`EmpId` AS n1_p0,
       n1.`Name` AS n1_p1,
       n1.`ManagerId` AS n1_p2,
       n1.`MentorId` AS n1_p3,
       n0.`ManagerId` AS e0_r0
FROM `sales`.`Employee` n0, `sales`.`Employee` n1
WHERE n1.`EmpId` = n0.`ManagerId`
  AND n0.`EmpId` = 3
ORDER BY n1.`EmpId`
LIMIT 21
-- param p1 = 3 (int)
-- note: At most 20 neighbours per node through `fk:Employee.Manager`; one more is requested to detect truncation.
-- statement 2 (probe Some(21))
SELECT n0.`EmpId` AS n0_k0,
       n0.`Name` AS n0_c,
       n1.`EmpId` AS n1_k0,
       n1.`EmpId` AS n1_p0,
       n1.`Name` AS n1_p1,
       n1.`ManagerId` AS n1_p2,
       n1.`MentorId` AS n1_p3,
       n1.`ManagerId` AS e0_r0
FROM `sales`.`Employee` n0, `sales`.`Employee` n1
WHERE n0.`EmpId` = n1.`ManagerId`
  AND n0.`EmpId` = 3
ORDER BY n1.`EmpId`
LIMIT 21
-- param p1 = 3 (int)
-- note: At most 20 neighbours per node through `fk:Employee.Manager`; one more is requested to detect truncation.
-- statement 3 (probe Some(21))
SELECT n0.`EmpId` AS n0_k0,
       n0.`Name` AS n0_c,
       n1.`EmpId` AS n1_k0,
       n1.`EmpId` AS n1_p0,
       n1.`Name` AS n1_p1,
       n1.`ManagerId` AS n1_p2,
       n1.`MentorId` AS n1_p3,
       n0.`MentorId` AS e0_r0
FROM `sales`.`Employee` n0, `sales`.`Employee` n1
WHERE n1.`EmpId` = n0.`MentorId`
  AND n0.`EmpId` = 3
ORDER BY n1.`EmpId`
LIMIT 21
-- param p1 = 3 (int)
-- note: At most 20 neighbours per node through `fk:Employee.Mentor`; one more is requested to detect truncation.
-- statement 4 (probe Some(21))
SELECT n0.`EmpId` AS n0_k0,
       n0.`Name` AS n0_c,
       n1.`EmpId` AS n1_k0,
       n1.`EmpId` AS n1_p0,
       n1.`Name` AS n1_p1,
       n1.`ManagerId` AS n1_p2,
       n1.`MentorId` AS n1_p3,
       n1.`MentorId` AS e0_r0
FROM `sales`.`Employee` n0, `sales`.`Employee` n1
WHERE n0.`EmpId` = n1.`MentorId`
  AND n0.`EmpId` = 3
ORDER BY n1.`EmpId`
LIMIT 21
-- param p1 = 3 (int)
-- note: At most 20 neighbours per node through `fk:Employee.Mentor`; one more is requested to detect truncation.

-- ==== pattern: customer <- order -> product, filtered, projected
-- statement 1 (probe Some(101))
SELECT n0.`CustomerId` AS n0_k0,
       n0.`Name` AS n0_p0,
       n1.`OrderId` AS n1_k0,
       n2.`ProductId` AS n2_k0,
       n2.`Name` AS n2_p0,
       e1.`LineId` AS e1_k0,
       e1.`Qty` AS e1_p0
FROM `sales`.`Customer` n0, `sales`.`Order` n1, `sales`.`Product` n2, `sales`.`OrderLine` e1
WHERE n0.`CustomerId` = n1.`CustomerId`
  AND e1.`OrderId` = n1.`OrderId`
  AND n2.`ProductId` = e1.`ProductId`
  AND n0.`CustomerId` = 42
  AND ((e1.`Qty` > 5) OR (n2.`Name` = 'Widget'))
ORDER BY n0.`CustomerId`, n1.`OrderId`, n2.`ProductId`, e1.`LineId`
LIMIT 101
-- param p1 = 42 (int)
-- param p2 = 5 (int)
-- param p3 = "Widget" (varchar)

-- ==== path: shortest management chain
-- statement 1 (probe None)
WITH RECURSIVE hops (src, dst, et) AS (
  SELECT CAST(CONCAT('sales.Employee=i:', CAST(a.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Employee=i:', CAST(b.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST('>fk:Employee.Manager=' AS CHAR(4000)) AS et
  FROM `sales`.`Employee` a, `sales`.`Employee` b
  WHERE b.`EmpId` = a.`ManagerId`
),
walk (node, depth, pn, pe) AS (
  SELECT CAST('sales.Employee=i:9' AS CHAR(4000)), 0, CAST('sales.Employee=i:9' AS CHAR(4000)), CAST('' AS CHAR(4000))
  UNION ALL
  SELECT CAST(h.dst AS CHAR(4000)), w.depth + 1, CAST(CONCAT(w.pn, ';', h.dst) AS CHAR(4000)), CAST(CASE WHEN w.depth = 0 THEN h.et ELSE CONCAT(w.pe, ';', h.et) END AS CHAR(4000))
  FROM walk w, hops h
  WHERE h.src = w.node
    AND w.depth < 6
    AND (w.depth = 0 OR w.node <> 'sales.Employee=i:1')
    AND INSTR(CONCAT(';', w.pn, ';'), CONCAT(';', h.dst, ';')) = 0
)
SELECT w.pn AS path_nodes,
       w.pe AS path_edges,
       w.depth AS hops
FROM walk w
WHERE w.node = 'sales.Employee=i:1'
  AND w.depth >= 1
ORDER BY w.depth, w.pn, w.pe
LIMIT 1
-- param p1 = "sales.Employee=i:9" (path token)
-- param p2 = "sales.Employee=i:1" (path token)
-- note: Paths are searched with a recursive query up to 6 hops and never revisit a node.
-- note: The search reads every row of each relationship table at each hop; keep the hop limit small on large tables.
-- note: Shortest by hop count; ties go to the lowest key sequence.

-- ==== path: all simple paths over every relationship, either direction
-- statement 1 (probe Some(11))
WITH RECURSIVE hops (src, dst, et) AS (
  SELECT CAST(CONCAT('sales.Order=i:', CAST(a.`OrderId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Customer=i:', CAST(b.`CustomerId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST('>fk:Order.Customer=' AS CHAR(4000)) AS et
  FROM `sales`.`Order` a, `sales`.`Customer` b
  WHERE b.`CustomerId` = a.`CustomerId`
  UNION ALL
  SELECT CAST(CONCAT('sales.Customer=i:', CAST(b.`CustomerId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Order=i:', CAST(a.`OrderId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST('<fk:Order.Customer=' AS CHAR(4000)) AS et
  FROM `sales`.`Order` a, `sales`.`Customer` b
  WHERE b.`CustomerId` = a.`CustomerId`
  UNION ALL
  SELECT CAST(CONCAT('sales.Order=i:', CAST(a.`OrderId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Region=s:', REPLACE(REPLACE(REPLACE(CAST(b.`RegionCode` AS CHAR(4000)), '%', '%25'), ';', '%3B'), '|', '%7C'), '|s:', REPLACE(REPLACE(REPLACE(CAST(b.`CountryCode` AS CHAR(4000)), '%', '%25'), ';', '%3B'), '|', '%7C')) AS CHAR(4000)) AS dst, CAST('>fk:Order.Region=' AS CHAR(4000)) AS et
  FROM `sales`.`Order` a, `sales`.`Region` b
  WHERE b.`RegionCode` = a.`ShipRegion` AND b.`CountryCode` = a.`ShipCountry`
  UNION ALL
  SELECT CAST(CONCAT('sales.Region=s:', REPLACE(REPLACE(REPLACE(CAST(b.`RegionCode` AS CHAR(4000)), '%', '%25'), ';', '%3B'), '|', '%7C'), '|s:', REPLACE(REPLACE(REPLACE(CAST(b.`CountryCode` AS CHAR(4000)), '%', '%25'), ';', '%3B'), '|', '%7C')) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Order=i:', CAST(a.`OrderId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST('<fk:Order.Region=' AS CHAR(4000)) AS et
  FROM `sales`.`Order` a, `sales`.`Region` b
  WHERE b.`RegionCode` = a.`ShipRegion` AND b.`CountryCode` = a.`ShipCountry`
  UNION ALL
  SELECT CAST(CONCAT('sales.Employee=i:', CAST(a.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Employee=i:', CAST(b.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST('>fk:Employee.Manager=' AS CHAR(4000)) AS et
  FROM `sales`.`Employee` a, `sales`.`Employee` b
  WHERE b.`EmpId` = a.`ManagerId`
  UNION ALL
  SELECT CAST(CONCAT('sales.Employee=i:', CAST(b.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Employee=i:', CAST(a.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST('<fk:Employee.Manager=' AS CHAR(4000)) AS et
  FROM `sales`.`Employee` a, `sales`.`Employee` b
  WHERE b.`EmpId` = a.`ManagerId`
  UNION ALL
  SELECT CAST(CONCAT('sales.Employee=i:', CAST(a.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Employee=i:', CAST(b.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST('>fk:Employee.Mentor=' AS CHAR(4000)) AS et
  FROM `sales`.`Employee` a, `sales`.`Employee` b
  WHERE b.`EmpId` = a.`MentorId`
  UNION ALL
  SELECT CAST(CONCAT('sales.Employee=i:', CAST(b.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Employee=i:', CAST(a.`EmpId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST('<fk:Employee.Mentor=' AS CHAR(4000)) AS et
  FROM `sales`.`Employee` a, `sales`.`Employee` b
  WHERE b.`EmpId` = a.`MentorId`
  UNION ALL
  SELECT CAST(CONCAT('sales.Order=i:', CAST(a.`OrderId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Product=i:', CAST(b.`ProductId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST(CONCAT('>jn:OrderLine=i:', CAST(e.`LineId` AS CHAR(4000))) AS CHAR(4000)) AS et
  FROM `sales`.`Order` a, `sales`.`OrderLine` e, `sales`.`Product` b
  WHERE e.`OrderId` = a.`OrderId` AND b.`ProductId` = e.`ProductId`
  UNION ALL
  SELECT CAST(CONCAT('sales.Product=i:', CAST(b.`ProductId` AS CHAR(4000))) AS CHAR(4000)) AS src, CAST(CONCAT('sales.Order=i:', CAST(a.`OrderId` AS CHAR(4000))) AS CHAR(4000)) AS dst, CAST(CONCAT('<jn:OrderLine=i:', CAST(e.`LineId` AS CHAR(4000))) AS CHAR(4000)) AS et
  FROM `sales`.`Order` a, `sales`.`OrderLine` e, `sales`.`Product` b
  WHERE e.`OrderId` = a.`OrderId` AND b.`ProductId` = e.`ProductId`
),
walk (node, depth, pn, pe) AS (
  SELECT CAST('sales.Customer=i:1' AS CHAR(4000)), 0, CAST('sales.Customer=i:1' AS CHAR(4000)), CAST('' AS CHAR(4000))
  UNION ALL
  SELECT CAST(h.dst AS CHAR(4000)), w.depth + 1, CAST(CONCAT(w.pn, ';', h.dst) AS CHAR(4000)), CAST(CASE WHEN w.depth = 0 THEN h.et ELSE CONCAT(w.pe, ';', h.et) END AS CHAR(4000))
  FROM walk w, hops h
  WHERE h.src = w.node
    AND w.depth < 4
    AND (w.depth = 0 OR w.node <> 'sales.Product=i:5')
    AND INSTR(CONCAT(';', w.pn, ';'), CONCAT(';', h.dst, ';')) = 0
)
SELECT w.pn AS path_nodes,
       w.pe AS path_edges,
       w.depth AS hops
FROM walk w
WHERE w.node = 'sales.Product=i:5'
  AND w.depth >= 1
ORDER BY w.depth, w.pn, w.pe
LIMIT 11
-- param p1 = "sales.Customer=i:1" (path token)
-- param p2 = "sales.Product=i:5" (path token)
-- note: Paths are searched with a recursive query up to 4 hops and never revisit a node.
-- note: The search reads every row of each relationship table at each hop; keep the hop limit small on large tables.

-- ==== count neighbours
-- statement 1 (probe None)
SELECT 'fk:Employee.Manager' AS edge_type,
       COUNT(*) AS cnt
FROM `sales`.`Employee` n0, `sales`.`Employee` n1
WHERE n1.`EmpId` = n0.`ManagerId`
  AND n0.`EmpId` = 3
UNION ALL
SELECT 'fk:Employee.Manager' AS edge_type,
       COUNT(*) AS cnt
FROM `sales`.`Employee` n0, `sales`.`Employee` n1
WHERE n0.`EmpId` = n1.`ManagerId`
  AND n0.`EmpId` = 3
  AND NOT (n0.`EmpId` = n1.`EmpId`)
UNION ALL
SELECT 'fk:Employee.Mentor' AS edge_type,
       COUNT(*) AS cnt
FROM `sales`.`Employee` n0, `sales`.`Employee` n1
WHERE n1.`EmpId` = n0.`MentorId`
  AND n0.`EmpId` = 3
UNION ALL
SELECT 'fk:Employee.Mentor' AS edge_type,
       COUNT(*) AS cnt
FROM `sales`.`Employee` n0, `sales`.`Employee` n1
WHERE n0.`EmpId` = n1.`MentorId`
  AND n0.`EmpId` = 3
  AND NOT (n0.`EmpId` = n1.`EmpId`)
-- param p1 = 3 (int)
-- param p2 = 3 (int)
-- param p3 = 3 (int)
-- param p4 = 3 (int)
