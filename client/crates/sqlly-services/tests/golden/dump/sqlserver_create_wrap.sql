-- SQLLY database dump
-- Version: <redacted>
-- Engine: SqlServer
-- Database: appdb
-- Generated: <redacted>
-- Content: structure and data
-- Layout: single file
-- Drop if exists: true
-- Include views: true
-- Include routines: true
-- Include triggers: true
-- Include sequences: true
-- Batch size: 500
-- Create database: true
-- Wrap in transaction: true
SET NOCOUNT ON;
USE [master];
GO
IF DB_ID(N'appdb') IS NOT NULL DROP DATABASE [appdb];
GO
IF DB_ID(N'appdb') IS NULL CREATE DATABASE [appdb];
GO
USE [appdb];
GO
SET XACT_ABORT ON;
BEGIN TRANSACTION;
GO
DROP TABLE IF EXISTS [dbo].[audit];
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
CREATE TABLE [dbo].[audit] (
    [id] int IDENTITY(1,1) NULL,
    [note] int NULL
);

-- Indexes
id
note

-- Foreign Keys
id
note

-- Triggers
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
int
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
int
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
DROP TABLE IF EXISTS [dbo].[customers];
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
CREATE TABLE [dbo].[customers] (
    [id] int IDENTITY(1,1) NULL,
    [name] int NULL
);

-- Indexes
id
name

-- Foreign Keys
id
name

-- Triggers
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
int
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
int
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
DROP TABLE IF EXISTS [dbo].[orders];
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
CREATE TABLE [dbo].[orders] (
    [id] int IDENTITY(1,1) NULL,
    [customer_id] int NULL
);

-- Indexes
id
customer_id

-- Foreign Keys
id
customer_id

-- Triggers
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
int
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
int
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
SET IDENTITY_INSERT [dbo].[audit] ON;
INSERT INTO [dbo].[audit] ([id], [note]) VALUES (1, N'seed'), (2, N'audit');
SET IDENTITY_INSERT [dbo].[audit] OFF;
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
SET IDENTITY_INSERT [dbo].[customers] ON;
INSERT INTO [dbo].[customers] ([id], [name]) VALUES (1, N'Ann'), (2, N'Bob');
SET IDENTITY_INSERT [dbo].[customers] OFF;
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
SET IDENTITY_INSERT [dbo].[orders] ON;
INSERT INTO [dbo].[orders] ([id], [customer_id]) VALUES (10, 1), (11, 2);
SET IDENTITY_INSERT [dbo].[orders] OFF;
GO
IF @@ERROR <> 0 OR XACT_STATE() <> 1 SET NOEXEC ON;
GO
COMMIT TRANSACTION;
GO
DECLARE @dump_committed bit;
SET @dump_committed = 1;
SET NOEXEC OFF;
IF @dump_committed IS NULL
BEGIN
    IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;
    RAISERROR(N'The dump stopped at an error and every change it made was rolled back.', 16, 1);
END
GO