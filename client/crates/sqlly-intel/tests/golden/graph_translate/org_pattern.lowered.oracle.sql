-- SQLly: graph org.chart pattern with {1,10} run as a recursive CTE.
WITH hop1 (start_1, end_1, depth) AS (
  SELECT s.emp_id, s.emp_id, 0
  FROM org.employee s
  WHERE s.name = 'Priya Nair'
  UNION ALL
  SELECT h.start_1, e.emp_id, h.depth + 1
  FROM hop1 h
  JOIN org.employee e ON e.manager_id = h.end_1
  WHERE h.depth < 10
)
SELECT name, title, dept
FROM (
  SELECT e.name AS name, e.title AS title, e.dept AS dept
  FROM org.employee boss
  JOIN hop1 h1 ON h1.start_1 = boss.emp_id
  JOIN org.employee e ON e.emp_id = h1.end_1
  WHERE boss.name = 'Priya Nair'
    AND h1.depth >= 1
) g
ORDER BY name;
