-- SQLly: graph graph pattern with {1,3} run as a recursive CTE.
WITH hop1 (start_1, end_1, depth) AS (
  SELECT GRAPH_ID_FROM_NODE_ID(s.$node_id), GRAPH_ID_FROM_NODE_ID(s.$node_id), 0
  FROM Person AS s
  WHERE s.name = 'Ann'
  UNION ALL
  SELECT h.start_1, GRAPH_ID_FROM_NODE_ID(e.$to_id), h.depth + 1
  FROM hop1 AS h
  JOIN Knows AS e ON GRAPH_ID_FROM_NODE_ID(e.$from_id) = h.end_1
  WHERE h.depth < 3 AND OBJECT_ID_FROM_NODE_ID(e.$from_id) = OBJECT_ID('Person') AND OBJECT_ID_FROM_NODE_ID(e.$to_id) = OBJECT_ID('Person')
)
SELECT * FROM (
  SELECT c.name AS name
  FROM Person AS a
  JOIN hop1 AS h1 ON h1.start_1 = GRAPH_ID_FROM_NODE_ID(a.$node_id)
  JOIN Person AS b ON GRAPH_ID_FROM_NODE_ID(b.$node_id) = h1.end_1
  JOIN Knows AS e2 ON e2.$from_id = b.$node_id
  JOIN Person AS c ON e2.$to_id = c.$node_id
  WHERE a.name = 'Ann'
    AND h1.depth >= 1
) AS g