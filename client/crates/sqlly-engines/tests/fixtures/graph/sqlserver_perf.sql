-- Larger SQL Server graph for the "which hop is slow" take: 200,000 accounts,
-- 1,000,000 sent edges, deterministic (no RAND). Idempotent: recreates GraphPerf.

SET NOCOUNT ON;
USE master;
IF DB_ID('GraphPerf') IS NOT NULL BEGIN ALTER DATABASE GraphPerf SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE GraphPerf; END;
CREATE DATABASE GraphPerf;
GO
USE GraphPerf;
GO
CREATE TABLE dbo.Account (id int NOT NULL PRIMARY KEY, holder nvarchar(40) NOT NULL) AS NODE;
CREATE TABLE dbo.sent (amount int NOT NULL, CONSTRAINT EC_sent CONNECTION (dbo.Account TO dbo.Account)) AS EDGE;
GO
WITH n AS (SELECT TOP (200000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS i FROM sys.all_objects a CROSS JOIN sys.all_objects b)
INSERT dbo.Account (id, holder) SELECT i, CONCAT(N'holder ', i) FROM n;
GO
WITH n AS (SELECT TOP (1000000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS i FROM sys.all_objects a CROSS JOIN sys.all_objects b)
INSERT dbo.sent ($from_id, $to_id, amount)
SELECT a.$node_id, b.$node_id, 5 + n.i % 995
FROM n
JOIN dbo.Account a ON a.id = (n.i * 7919) % 200000 + 1
JOIN dbo.Account b ON b.id = (n.i * 104729) % 200000 + 1;
GO
