-- Count legacy shapes only. Never select text, subject identifiers or event bodies.
BEGIN READ ONLY;
WITH copies(location, body) AS (
    SELECT 'session_events', payload FROM session_events WHERE event_type = 'analysis.ocr'
    UNION ALL
    SELECT 'outbox', payload->'payload' FROM outbox WHERE payload->>'kind' = 'analysis.ocr'
    UNION ALL
    SELECT 'audit_events', details->'payload' FROM audit_events WHERE details->>'kind' = 'analysis.ocr'
)
SELECT location, count(*) AS total,
       count(*) FILTER (WHERE jsonb_typeof(body) IS DISTINCT FROM 'object'
          OR body - ARRAY['wordCount','status','sourceId','capturedAtMs','timelineOffsetNs','modelSha256','ruleIds'] <> '{}'::jsonb
          OR NOT (body ?& ARRAY['wordCount','status'])) AS legacy_or_unrecognized
FROM copies GROUP BY location ORDER BY location;
COMMIT;
