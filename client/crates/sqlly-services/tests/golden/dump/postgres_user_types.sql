-- SQLLY database dump
-- Version: <redacted>
-- Engine: Postgres
-- Database: appdb
-- Generated: <redacted>
-- Content: structure and data
-- Layout: single file
-- Drop if exists: false
-- Include views: true
-- Include routines: true
-- Include triggers: true
-- Include sequences: true
-- Batch size: 500
SET client_encoding = 'UTF8';
SET session_replication_role = replica;
CREATE SCHEMA IF NOT EXISTS "sales";
CREATE TYPE "sales"."order_status" AS ENUM ('new', 'paid', 'shipped');
CREATE DOMAIN "sales"."positive_money" AS numeric(12,2) CONSTRAINT positive_money_check CHECK ((VALUE > (0)::numeric));

-- SKIPPED: No definition available for sales.order_total. The object may be encrypted, dropped, or you may lack permission to read its source.

CREATE TABLE "public"."customers" (
    "id" integer NULL,
    "name" text NULL
);

-- SKIPPED: No metadata found for sales.ghost. The object may have been dropped or you may lack permission to read its catalog entries.

CREATE TABLE "sales"."orders" (
    "id" integer NULL,
    "customer_id" integer NULL,
    "status" sales.order_status NULL
);

INSERT INTO "public"."customers" ("id", "name") VALUES (1, 'Ann');

-- SKIPPED: sales.ghost data (no columns were found)

INSERT INTO "sales"."orders" ("id", "customer_id", "status") VALUES (10, 1, 'paid');

SET session_replication_role = DEFAULT;