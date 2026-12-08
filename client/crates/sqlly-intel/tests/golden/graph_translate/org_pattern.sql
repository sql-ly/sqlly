SELECT name, title, dept
FROM GRAPH_TABLE (org.chart
  MATCH (boss IS employee WHERE boss.name = 'Priya Nair')
        <-[IS reports_to]-{1,10}(e IS employee)
  COLUMNS (e.name, e.title, e.dept))
ORDER BY name;
