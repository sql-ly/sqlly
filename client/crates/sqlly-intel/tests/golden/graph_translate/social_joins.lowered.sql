-- SQLly: graph social pattern run as joins over its tables.
SELECT * FROM (
  SELECT b.name AS friend, k.since AS since, c.name AS company
  FROM person AS a
  JOIN knows AS k ON k.person_id = a.id
  JOIN person AS b ON k.other_person_id = b.id
  JOIN works_at AS e1 ON e1.person_id = b.id
  JOIN company AS c ON e1.company_id = c.id
  WHERE a.name = 'Ann'
) AS t