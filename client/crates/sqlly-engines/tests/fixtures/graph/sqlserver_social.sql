-- SQL Server graph demo database used by graph_tds_live.rs, the VM
-- screenshots and the docs. Idempotent: drops and recreates GraphDemo.
-- Run with: sqlcmd -S <host>,<port> -U sa -P <password> -C -i sqlserver_social.sql
USE master;
IF DB_ID('GraphDemo') IS NOT NULL
BEGIN
    ALTER DATABASE GraphDemo SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
    DROP DATABASE GraphDemo;
END;
CREATE DATABASE GraphDemo;
GO
USE GraphDemo;
GO
CREATE TABLE dbo.Person (id int NOT NULL PRIMARY KEY, name nvarchar(100) NOT NULL, age int NULL) AS NODE;
CREATE TABLE dbo.City (id int NOT NULL PRIMARY KEY, name nvarchar(100) NOT NULL, country nvarchar(60) NULL) AS NODE;
CREATE TABLE dbo.Company (id int NOT NULL PRIMARY KEY, name nvarchar(100) NOT NULL) AS NODE;
CREATE TABLE dbo.friendOf (since int NULL, CONSTRAINT EC_friendOf CONNECTION (dbo.Person TO dbo.Person)) AS EDGE;
CREATE TABLE dbo.livesIn (CONSTRAINT EC_livesIn CONNECTION (dbo.Person TO dbo.City)) AS EDGE;
CREATE TABLE dbo.worksAt (role nvarchar(60) NULL, CONSTRAINT EC_worksAt CONNECTION (dbo.Person TO dbo.Company)) AS EDGE;
CREATE TABLE dbo.locatedIn (CONSTRAINT EC_locatedIn CONNECTION (dbo.Company TO dbo.City)) AS EDGE;
GO
-- A relational schema with foreign keys, for "generate graph from FKs".
CREATE TABLE dbo.Customer (CustomerId int NOT NULL PRIMARY KEY, Name nvarchar(100) NOT NULL);
CREATE TABLE dbo.Product (ProductId int NOT NULL PRIMARY KEY, Title nvarchar(100) NOT NULL, Price decimal(10, 2) NULL);
CREATE TABLE dbo.Orders (OrderId int NOT NULL PRIMARY KEY, CustomerId int NOT NULL REFERENCES dbo.Customer (CustomerId), OrderedAt datetime2 NULL);
CREATE TABLE dbo.OrderLine (OrderId int NOT NULL REFERENCES dbo.Orders (OrderId), ProductId int NOT NULL REFERENCES dbo.Product (ProductId), Quantity int NOT NULL, PRIMARY KEY (OrderId, ProductId));
GO
INSERT dbo.Person (id, name, age) VALUES
 (1, N'Alice', 34), (2, N'Bob', 29), (3, N'Carol', 41), (4, N'Dan', 25),
 (5, N'Erin', 38), (6, N'Frank', 52), (7, N'Grace', 31), (8, N'Heidi', 27),
 (9, N'Ivan', 45), (10, N'Judy', 23), (11, N'Mallory', 36);
INSERT dbo.City (id, name, country) VALUES (1, N'Seattle', N'USA'), (2, N'Berlin', N'Germany'), (3, N'Lisbon', N'Portugal');
INSERT dbo.Company (id, name) VALUES (1, N'Contoso'), (2, N'Fabrikam'), (3, N'Northwind');
GO
-- friendOf edges: (from, to, since)
INSERT dbo.friendOf ($from_id, $to_id, since)
SELECT a.$node_id, b.$node_id, v.since
FROM (VALUES (1,2,2015),(1,3,2018),(2,4,2020),(3,4,2012),(4,5,2019),(5,6,2010),
             (6,7,2021),(7,8,2016),(2,7,2022),(8,9,2017),(9,10,2023),(3,9,2014),
             (1,5,2011),(10,1,2024)) v(f, t, since)
JOIN dbo.Person a ON a.id = v.f
JOIN dbo.Person b ON b.id = v.t;
INSERT dbo.livesIn ($from_id, $to_id)
SELECT p.$node_id, c.$node_id
FROM (VALUES (1,1),(2,1),(3,2),(4,2),(5,3),(6,1),(7,3),(8,2),(9,1),(10,3)) v(p, c)
JOIN dbo.Person p ON p.id = v.p
JOIN dbo.City c ON c.id = v.c;
INSERT dbo.worksAt ($from_id, $to_id, role)
SELECT p.$node_id, c.$node_id, v.role
FROM (VALUES (1,1,N'Engineer'),(2,1,N'Designer'),(3,2,N'Manager'),(4,3,N'Analyst'),
             (5,2,N'Engineer'),(6,3,N'Director'),(7,1,N'Engineer'),(9,2,N'Founder')) v(p, c, role)
JOIN dbo.Person p ON p.id = v.p
JOIN dbo.Company c ON c.id = v.c;
INSERT dbo.locatedIn ($from_id, $to_id)
SELECT co.$node_id, ci.$node_id
FROM (VALUES (1,1),(2,2),(3,3)) v(co, ci)
JOIN dbo.Company co ON co.id = v.co
JOIN dbo.City ci ON ci.id = v.ci;
GO
INSERT dbo.Customer VALUES (1, N'Ada'), (2, N'Linus'), (3, N'Grace');
INSERT dbo.Product VALUES (1, N'Keyboard', 49.00), (2, N'Mouse', 19.00), (3, N'Monitor', 199.00);
INSERT dbo.Orders VALUES (1, 1, '2026-11-01'), (2, 1, '2026-11-12'), (3, 2, '2026-11-20');
INSERT dbo.OrderLine VALUES (1, 1, 1), (1, 2, 2), (2, 3, 1), (3, 2, 1);
GO
