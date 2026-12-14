CREATE TABLE users (
  id uuid DEFAULT gen_random_uuid() NOT NULL,
  email character varying(255) NOT NULL,
  region character varying(50) NOT NULL,
  CONSTRAINT users_pkey PRIMARY KEY(id)
);
