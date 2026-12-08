CREATE TABLE social.person (
    person_id int PRIMARY KEY,
    name      text NOT NULL UNIQUE,
    city      text NOT NULL,
    joined    date NOT NULL
);
CREATE TABLE social.follows (
    follower_id int NOT NULL REFERENCES person (person_id),
    followee_id int NOT NULL REFERENCES person (person_id),
    since       date NOT NULL,
    PRIMARY KEY (follower_id, followee_id)
);
INSERT INTO social.person VALUES
(1,'Ada','London','2019-03-01'),(2,'Grace','Arlington','2019-04-11'),(3,'Linus','Portland','2019-06-30'),
(4,'Margaret','Boston','2020-01-15'),(5,'Alan','Manchester','2020-02-02'),(6,'Barbara','Boston','2020-05-20'),
(7,'Ken','Berkeley','2020-07-04'),(8,'Dennis','Murray Hill','2020-07-05'),(9,'Edsger','Austin','2021-01-09'),
(10,'Claude','Princeton','2021-03-14'),(11,'Katherine','Hampton','2021-08-26'),(12,'Tony','Cambridge','2022-01-11'),
(13,'Mary','Hampton','2022-04-18'),(14,'John','Princeton','2022-09-30'),(15,'Frances','Yorktown','2023-02-27'),
(16,'Radia','Seattle','2023-06-12'),(17,'Hedy','Vienna','2024-11-09');
INSERT INTO social.follows (follower_id, followee_id, since) VALUES
(1,2,'2021-01-01'),(1,3,'2021-01-02'),(1,4,'2021-01-03'),(1,5,'2021-01-04'),
(2,6,'2021-02-01'),(2,7,'2021-02-02'),(2,5,'2021-02-03'),(2,9,'2021-02-04'),
(3,7,'2021-03-01'),(3,8,'2021-03-02'),(3,6,'2021-03-03'),(3,1,'2021-03-04'),
(4,6,'2021-04-01'),(4,11,'2021-04-02'),(4,7,'2021-04-03'),
(5,9,'2021-05-01'),(5,10,'2021-05-02'),(5,7,'2021-05-03'),(5,2,'2021-05-04'),
(6,2,'2021-06-01'),(6,1,'2021-06-02'),
(7,8,'2021-07-01'),(7,3,'2021-07-02'),(8,7,'2021-08-01'),
(9,12,'2021-09-01'),(12,9,'2021-10-01'),(12,6,'2021-10-02'),
(11,4,'2021-11-01'),(11,13,'2021-11-02'),(13,11,'2021-12-01'),(13,1,'2021-12-02'),
(10,5,'2022-01-01'),(10,14,'2022-01-02'),(14,10,'2022-02-01'),(14,5,'2022-02-02'),
(15,16,'2023-07-01'),(16,15,'2023-07-02'),(17,16,'2024-12-01'),(16,17,'2024-12-02');
