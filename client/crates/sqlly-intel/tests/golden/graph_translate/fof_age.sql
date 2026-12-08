SELECT * FROM cypher('social', $$
  MATCH (me:Person {name: 'Ada'})-[:FOLLOWS]->(friend:Person)-[:FOLLOWS]->(fof:Person)
  WHERE fof <> me AND NOT EXISTS((me)-[:FOLLOWS]->(fof))
  WITH fof.name AS suggestion, count(DISTINCT friend) AS mutuals
  RETURN suggestion, mutuals
  ORDER BY mutuals DESC, suggestion
  LIMIT 5
$$) AS (suggestion agtype, mutuals agtype);
