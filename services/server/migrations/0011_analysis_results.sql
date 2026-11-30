CREATE TABLE session_analysis_counters (
  session_id UUID PRIMARY KEY REFERENCES sessions(id),
  transcript_sequence BIGINT NOT NULL DEFAULT 0 CHECK (transcript_sequence >= 0),
  finding_sequence BIGINT NOT NULL DEFAULT 0 CHECK (finding_sequence >= 0)
);

CREATE TABLE transcript_segments (
  session_id UUID NOT NULL REFERENCES sessions(id),
  transcript_id UUID NOT NULL,
  sequence BIGINT NOT NULL CHECK (sequence > 0),
  writer_subject TEXT NOT NULL,
  source_id TEXT NOT NULL CHECK (length(source_id) BETWEEN 1 AND 128),
  started_at_ms BIGINT NOT NULL CHECK (started_at_ms >= 0),
  ended_at_ms BIGINT NOT NULL CHECK (ended_at_ms >= started_at_ms),
  text TEXT NOT NULL CHECK (octet_length(text) <= 49152),
  language TEXT CHECK (language IS NULL OR length(language) BETWEEN 1 AND 32),
  status TEXT NOT NULL CHECK (status IN ('complete','partial','unavailable','failed')),
  provenance JSONB NOT NULL CHECK (jsonb_typeof(provenance) = 'object'),
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (session_id, transcript_id),
  UNIQUE (session_id, sequence),
  CHECK ((status = 'complete' AND length(btrim(text)) > 0)
      OR (status = 'partial')
      OR (status IN ('unavailable','failed') AND length(btrim(text)) = 0))
);
CREATE INDEX transcript_segments_page ON transcript_segments(session_id, sequence);

CREATE TABLE automated_findings (
  session_id UUID NOT NULL REFERENCES sessions(id),
  finding_id UUID NOT NULL,
  sequence BIGINT NOT NULL CHECK (sequence > 0),
  writer_subject TEXT NOT NULL,
  source_id TEXT NOT NULL CHECK (length(source_id) BETWEEN 1 AND 128),
  started_at_ms BIGINT NOT NULL CHECK (started_at_ms >= 0),
  ended_at_ms BIGINT NOT NULL CHECK (ended_at_ms >= started_at_ms),
  finding_type TEXT CHECK (finding_type IS NULL OR length(finding_type) BETWEEN 1 AND 96),
  severity TEXT CHECK (severity IS NULL OR severity IN ('info','low','medium','high','critical')),
  summary TEXT NOT NULL CHECK (octet_length(summary) <= 8000),
  details JSONB NOT NULL CHECK (jsonb_typeof(details) IN ('object','array','string','number','boolean','null')),
  status TEXT NOT NULL CHECK (status IN ('detected','not_detected','unavailable','failed')),
  provenance JSONB NOT NULL CHECK (jsonb_typeof(provenance) = 'object'),
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (session_id, finding_id),
  UNIQUE (session_id, sequence),
  CHECK ((status = 'detected' AND finding_type IS NOT NULL AND severity IS NOT NULL)
      OR (status <> 'detected' AND severity IS NULL))
);
CREATE INDEX automated_findings_page ON automated_findings(session_id, sequence);
