-- Converted from an Apache AGE cypher() call by SQLly. Person -> person, FOLLOWS -> follows (graph social.network).
-- (me)-[:FOLLOWS]->(fof) has no GRAPH_TABLE form yet: it is checked with EXISTS against the edge table instead.
SELECT suggestion, mutuals
FROM (
  SELECT g.fof_name AS suggestion, count(DISTINCT g.friend_person_id) AS mutuals
  FROM GRAPH_TABLE (social.network
    MATCH (me IS person WHERE me.name = 'Ada')-[IS follows]->(friend IS person)-[IS follows]->(fof IS person)
    WHERE fof.person_id <> me.person_id
    COLUMNS (me.person_id AS me_person_id, fof.person_id AS fof_person_id, fof.name AS fof_name, friend.person_id AS friend_person_id)
  ) AS g
  WHERE NOT EXISTS (SELECT 1 FROM social.follows AS x WHERE x.follower_id = g.me_person_id AND x.followee_id = g.fof_person_id)
  GROUP BY g.fof_name
) AS w
ORDER BY mutuals DESC, suggestion
LIMIT 5;