ALTER TABLE sessions ALTER COLUMN live_media_policy SET DEFAULT
    '{"version":1,"allowed_sources":["screen_share","camera","microphone","system_audio"]}'::jsonb;
