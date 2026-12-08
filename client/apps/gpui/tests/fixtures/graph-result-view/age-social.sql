-- Graph result view (features 10-14) demo data for Apache AGE.
-- Load: docker exec -i sqlly-graph-age psql -U postgres -d graphs -v ON_ERROR_STOP=1 < age-social.sql
-- Re-runnable: drops and recreates the graph rv_social.
CREATE EXTENSION IF NOT EXISTS age;
LOAD 'age';
SET search_path = ag_catalog, "$user", public;
SELECT drop_graph('rv_social', true) FROM ag_graph WHERE name = 'rv_social';
SELECT create_graph('rv_social');
SELECT * FROM cypher('rv_social', $$
  CREATE (ann:Person {name: 'Ann', age: 34, followers: 1200}),
         (bob:Person {name: 'Bob', age: 29, followers: 80}),
         (cy:Person {name: 'Cy', age: 41, followers: 15}),
         (dee:Person {name: 'Dee', age: 23, followers: 640}),
         (eli:Person {name: 'Eli', age: 37, followers: 5}),
         (acme:Company {name: 'Acme'}),
         (globex:Company {name: 'Globex'}),
         (sea:City {name: 'Seattle'}),
         (ann)-[:KNOWS {since: 2015}]->(bob),
         (ann)-[:KNOWS {since: 2019}]->(cy),
         (bob)-[:KNOWS {since: 2020}]->(dee),
         (cy)-[:KNOWS {since: 2021}]->(dee),
         (dee)-[:KNOWS {since: 2022}]->(eli),
         (ann)-[:WORKS_AT {role: 'CTO'}]->(acme),
         (bob)-[:WORKS_AT {role: 'Engineer'}]->(acme),
         (cy)-[:WORKS_AT {role: 'Analyst'}]->(globex),
         (eli)-[:WORKS_AT {role: 'Intern'}]->(globex),
         (acme)-[:LOCATED_IN]->(sea),
         (globex)-[:LOCATED_IN]->(sea)
$$) AS (r agtype);
