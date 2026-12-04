SELECT name, m.value, p.prev FROM measures m JOIN (
  SELECT name, last(value ORDER BY run_at, run_id) AS prev FROM measure_history GROUP BY name
) p USING (name)
WHERE name = 'size.codes' AND m.value < p.prev * 0.5;
