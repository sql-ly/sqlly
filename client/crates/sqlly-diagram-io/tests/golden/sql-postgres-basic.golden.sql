CREATE TYPE order_status AS ENUM ('draft', 'paid', 'shipped');
CREATE TABLE customers (
  id bigint GENERATED ALWAYS AS IDENTITY NOT NULL,
  name character varying(120) NOT NULL,
  email character varying(255) NOT NULL,
  balance numeric(12,2) DEFAULT 0,
  metadata jsonb,
  created_at timestamp with time zone DEFAULT now(),
  CONSTRAINT customers_pkey PRIMARY KEY(id),
  CONSTRAINT customers_email_key UNIQUE(email)
);
CREATE TABLE orders (
  id bigint GENERATED ALWAYS AS IDENTITY NOT NULL,
  customer_id bigint NOT NULL,
  status order_status DEFAULT 'draft',
  total numeric(12,2) NOT NULL,
  CONSTRAINT orders_pkey PRIMARY KEY(id)
);
ALTER TABLE orders ADD CONSTRAINT orders_customer_fk FOREIGN KEY(customer_id) REFERENCES customers (id) ON DELETE CASCADE;
CREATE INDEX orders_customer_idx ON orders (customer_id);
CREATE UNIQUE INDEX orders_total_idx ON orders (total) WHERE total > 0;
CREATE VIEW big_orders AS SELECT id, total FROM orders WHERE total > 1000;
COMMENT ON TABLE customers IS 'Customer accounts';
COMMENT ON COLUMN customers.email IS 'Login email';
