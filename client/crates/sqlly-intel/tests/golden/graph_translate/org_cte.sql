WITH RECURSIVE chain AS (
    SELECT e.emp_id,
           e.name,
           e.title,
           e.dept,
           e.manager_id,
           1 AS depth,
           ARRAY[e.manager_id, e.emp_id] AS path
    FROM org.employee AS e
    JOIN org.employee AS boss ON boss.emp_id = e.manager_id
    WHERE boss.name = 'Priya Nair'
    UNION ALL
    SELECT e.emp_id,
           e.name,
           e.title,
           e.dept,
           e.manager_id,
           c.depth + 1,
           c.path || e.emp_id
    FROM org.employee AS e
    JOIN chain AS c ON e.manager_id = c.emp_id
    WHERE c.depth < 10
      AND NOT e.emp_id = ANY (c.path)
)
SELECT name, title, dept FROM chain ORDER BY name;
