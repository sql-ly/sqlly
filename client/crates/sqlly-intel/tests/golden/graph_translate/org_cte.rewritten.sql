-- Rewritten from a recursive CTE by SQLly: Depth, path, and cycle guard dropped (not used by the final query).
-- The cycle guard is not needed: the bounded quantifier always stops. On data with cycles the pattern can return a row more than once where the CTE did not.
SELECT name, title, dept
FROM GRAPH_TABLE (org.chart
  MATCH (boss IS employee WHERE boss.name = 'Priya Nair')
        <-[IS reports_to]-{1,10}(e IS employee)
  COLUMNS (e.name, e.title, e.dept))
ORDER BY name;