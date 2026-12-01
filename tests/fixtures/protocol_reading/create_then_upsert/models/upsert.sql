INSERT INTO orders (id, amount) VALUES (1, 20) ON CONFLICT (id) DO UPDATE SET amount = excluded.amount;
