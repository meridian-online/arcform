-- licence_gate.sql — GREEN-list licence gate, run as a check before any load.
--
-- Returns every source in datapackage.json that is not proven GREEN: its
-- x-spdx-license must be on x-meridian-license-gate.green.spdx AND its
-- x-redistribution on x-meridian-license-gate.green.redistribution. The policy
-- is default-RED, so a source missing either value is returned too. Any row
-- returned fails the check, and the run stops before a byte is loaded.
WITH dp AS (
    SELECT content::JSON AS j FROM read_text('datapackage.json')
),
policy AS (
    SELECT
        json_extract_string(j, '$."x-meridian-license-gate".green.spdx[*]')           AS green_spdx,
        json_extract_string(j, '$."x-meridian-license-gate".green.redistribution[*]') AS green_redist,
        unnest(json_extract(j, '$.sources[*]'))                                       AS source
    FROM dp
)
SELECT
    source ->> 'title'              AS source,
    source ->> 'x-spdx-license'     AS spdx,
    source ->> 'x-redistribution'   AS redistribution
FROM policy
WHERE NOT coalesce(list_contains(green_spdx,   source ->> 'x-spdx-license'),   false)
   OR NOT coalesce(list_contains(green_redist, source ->> 'x-redistribution'), false);
