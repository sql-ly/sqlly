-- Graph result view (features 10-14) demo data for SQL/PGQ (PostgreSQL 19beta3).
-- Load: docker exec -i sqlly-graph-pgq psql -U postgres -v ON_ERROR_STOP=1 < pgq-social.sql
-- Re-runnable: drops and recreates schema rv.
DROP SCHEMA IF EXISTS rv CASCADE;
CREATE SCHEMA rv;
CREATE TABLE rv.person (id int PRIMARY KEY, name text NOT NULL, age int, followers int);
CREATE TABLE rv.company (id int PRIMARY KEY, name text NOT NULL);
CREATE TABLE rv.knows (id int PRIMARY KEY, person_id int REFERENCES rv.person, other_person_id int REFERENCES rv.person, since int);
CREATE TABLE rv.works_at (id int PRIMARY KEY, person_id int REFERENCES rv.person, company_id int REFERENCES rv.company, role text);
INSERT INTO rv.person VALUES (1,'Ann',34,1200),(2,'Bob',29,80),(3,'Cy',41,15),(4,'Dee',23,640),(5,'Eli',37,5);
INSERT INTO rv.company VALUES (10,'Acme'),(11,'Globex');
INSERT INTO rv.knows VALUES (1,1,2,2015),(2,1,3,2019),(3,2,4,2020),(4,3,4,2021),(5,4,5,2022);
INSERT INTO rv.works_at VALUES (1,1,10,'CTO'),(2,2,10,'Engineer'),(3,3,11,'Analyst'),(4,5,11,'Intern');
CREATE PROPERTY GRAPH rv.social
  VERTEX TABLES (
    rv.person KEY (id) LABEL Person PROPERTIES (id, name, age, followers),
    rv.company KEY (id) LABEL Company PROPERTIES (id, name)
  )
  EDGE TABLES (
    rv.knows KEY (id)
      SOURCE KEY (person_id) REFERENCES person (id)
      DESTINATION KEY (other_person_id) REFERENCES person (id)
      LABEL Knows PROPERTIES (since),
    rv.works_at KEY (id)
      SOURCE KEY (person_id) REFERENCES person (id)
      DESTINATION KEY (company_id) REFERENCES company (id)
      LABEL WorksAt PROPERTIES (role)
  );
