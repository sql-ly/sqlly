CREATE PROPERTY GRAPH social.network
  VERTEX TABLES (
    social.person KEY (person_id) LABEL person PROPERTIES (person_id, name, city, joined)
  )
  EDGE TABLES (
    social.follows KEY (follower_id, followee_id)
      SOURCE KEY (follower_id) REFERENCES person (person_id)
      DESTINATION KEY (followee_id) REFERENCES person (person_id)
      LABEL follows PROPERTIES (since)
  );
