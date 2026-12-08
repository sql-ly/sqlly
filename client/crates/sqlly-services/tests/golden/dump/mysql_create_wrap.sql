-- SQLLY database dump
-- Version: <redacted>
-- Engine: MySql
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
SET FOREIGN_KEY_CHECKS=0;
SET NAMES utf8mb4;
DROP DATABASE IF EXISTS `appdb`;
CREATE DATABASE IF NOT EXISTS `appdb`;
USE `appdb`;

DROP TABLE IF EXISTS `dbo`.`audit`;

id;

DROP TABLE IF EXISTS `dbo`.`customers`;

id;

DROP TABLE IF EXISTS `dbo`.`orders`;

id;

INSERT INTO `dbo`.`audit` (`id`, `note`) VALUES (1, 'seed'), (2, 'audit');

INSERT INTO `dbo`.`customers` (`id`, `name`) VALUES (1, 'seed'), (2, 'audit');

INSERT INTO `dbo`.`orders` (`id`, `customer_id`) VALUES (1, 'seed'), (2, 'audit');

SET FOREIGN_KEY_CHECKS=1;