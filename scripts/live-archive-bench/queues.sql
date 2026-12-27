SELECT extract(epoch from clock_timestamp()), count(*),
    count(*) FILTER (WHERE media_validation_status='pending'),
    count(*) FILTER (WHERE media_validation_status='valid'),
    count(*) FILTER (WHERE media_validation_status IN ('invalid','unavailable')),
    (SELECT count(*) FROM analysis_jobs WHERE state IN ('queued','leased','retry')),
    (SELECT count(*) FROM analysis_jobs WHERE state='complete'),
    (SELECT count(*) FROM analysis_jobs WHERE state='dead_letter'),
    (SELECT count(*) FROM analysis_recovery_windows),
    (SELECT count(DISTINCT session_id) FROM analysis_recovery_windows
       WHERE detector='screen_ocr' AND result->>'status'='ocr' AND start_ms=1000 AND end_ms=1500),
    (SELECT count(*) FROM analysis_jobs WHERE attempt_count>1),
    (SELECT count(*) FROM session_manifests),
    (SELECT deadlocks FROM pg_stat_database WHERE datname=current_database())
FROM evidence_objects WHERE state='verified';
