-- describe.sql — split datapackage.json into one descriptor per published table.
--
-- The lake stores each table's own Frictionless descriptor, which holds exactly
-- one resource. Keep datapackage.json as the one place the package is described,
-- and write each table's descriptor from it: the package-level fields, with only
-- that table's resource.
COPY (
    WITH datapackage AS (SELECT content::JSON AS j FROM read_text('datapackage.json'))
    SELECT
        j -> 'name'        AS name,
        j -> 'title'       AS title,
        j -> 'description' AS description,
        j -> 'version'     AS version,
        j -> 'licenses'    AS licenses,
        j -> 'sources'     AS sources,
        json_array(r)      AS resources
    FROM datapackage, unnest(json_extract(j, '$.resources[*]')) AS t(r)
    WHERE r ->> 'name' = 'naics'
) TO 'dist/naics.datapackage.json' (FORMAT json);

COPY (
    WITH datapackage AS (SELECT content::JSON AS j FROM read_text('datapackage.json'))
    SELECT
        j -> 'name'        AS name,
        j -> 'title'       AS title,
        j -> 'description' AS description,
        j -> 'version'     AS version,
        j -> 'licenses'    AS licenses,
        j -> 'sources'     AS sources,
        json_array(r)      AS resources
    FROM datapackage, unnest(json_extract(j, '$.resources[*]')) AS t(r)
    WHERE r ->> 'name' = 'icd10cm'
) TO 'dist/icd10cm.datapackage.json' (FORMAT json);
