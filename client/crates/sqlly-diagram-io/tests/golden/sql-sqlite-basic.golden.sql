CREATE TABLE users (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  email TEXT NOT NULL,
  UNIQUE(email)
);
CREATE TABLE posts (
  id INTEGER,
  user_id INTEGER NOT NULL,
  title TEXT NOT NULL,
  PRIMARY KEY(id),
  FOREIGN KEY(user_id) REFERENCES users (id) ON DELETE CASCADE
);
CREATE INDEX ix_posts_user ON posts (user_id) WHERE user_id > 0;
