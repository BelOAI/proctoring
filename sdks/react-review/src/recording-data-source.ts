import type { ReactNode } from "react";

export type RecordingReviewEntry = {
  id: string;
  at: number;
  endedAt?: number;
  title: string;
  detail?: string;
  attribution?: string;
  kind?: "event" | "gap" | "mark" | "anchor";
};

export type RecordingReviewSeries = {
  id: string;
  label: string;
  points: { at: number; value: number; title?: string }[];
};

export type RecordingReviewSourceData = {
  entries?: RecordingReviewEntry[];
  series?: RecordingReviewSeries[];
  render?: (controls: { position: number; seek: (ms: number) => void }) => ReactNode;
};

export type RecordingReviewDataSource = {
  id: string;
  label: string;
} & (
  | { data: RecordingReviewSourceData; load?: never; loadOnOpen?: never }
  | { data?: never; load: (signal: AbortSignal) => Promise<RecordingReviewSourceData>; loadOnOpen?: boolean }
);
