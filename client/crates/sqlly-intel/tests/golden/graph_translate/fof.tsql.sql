-- Converted from Cypher by SQLly.
-- (me)-[:FOLLOWS]->(fof) has no GRAPH_TABLE form yet: it is checked with EXISTS against the edge table instead.
SELECT TOP (5) fof.name AS suggestion, count(DISTINCT friend.$node_id) AS mutuals
FROM Person AS me, FOLLOWS AS e1, Person AS friend, FOLLOWS AS e2, Person AS fof
WHERE MATCH(me-(e1)->friend-(e2)->fof)
  AND me.name = 'Ada'
  AND fof.$node_id <> me.$node_id
  AND NOT EXISTS (SELECT 1 FROM FOLLOWS AS x WHERE x.$from_id = me.$node_id AND x.$to_id = fof.$node_id)
GROUP BY fof.name
ORDER BY mutuals DESC, suggestion;