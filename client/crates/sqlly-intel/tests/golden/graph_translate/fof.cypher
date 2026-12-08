MATCH (me:Person {name: 'Ada'})-[:FOLLOWS]->(friend:Person)-[:FOLLOWS]->(fof:Person)
WHERE fof <> me AND NOT (me)-[:FOLLOWS]->(fof)
RETURN fof.name AS suggestion, count(DISTINCT friend) AS mutuals
ORDER BY mutuals DESC, suggestion
LIMIT 5;
