CREATE TABLE users (
  id INT AUTO_INCREMENT NOT NULL,
  email VARCHAR(190) NOT NULL,
  role ENUM('admin', 'member') DEFAULT 'member' NOT NULL,
  balance DECIMAL(12,2) DEFAULT 0.00 NOT NULL,
  PRIMARY KEY(id),
  UNIQUE(email)
) ENGINE=InnoDB default charset=utf8mb4 COMMENT 'user accounts';
CREATE TABLE posts (
  id INT AUTO_INCREMENT NOT NULL,
  author_id INT NOT NULL,
  title VARCHAR(200) NOT NULL,
  PRIMARY KEY(id),
  CONSTRAINT posts_author_fk FOREIGN KEY(author_id) REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB;
CREATE INDEX users_role_idx ON users (role);
