-- generated: join-tables on orders, customers
-- operation: {"arguments":{"using":["customer_id"]},"on":"orders","operation":"join-tables","reads":{"other":"customers"}}
CREATE OR REPLACE TABLE "joined" AS
SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), COLUMNS(customers.* EXCLUDE (customer_id)) AS 'customers_\0'
FROM orders
LEFT JOIN customers USING (customer_id);
