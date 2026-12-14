export type ArtworkKey =
  | "blue-hour"
  | "afterglow"
  | "quiet-tide"
  | "soft-focus"
  | "warmth"
  | "night-drive"
  | "slow-bloom"
  | "golden"
  | "violet"
  | "mono";

export interface MusicTrack {
  id: string;
  title: string;
  artist: string;
  album: string;
  duration: string;
  art: ArtworkKey;
  source?: string;
  sourceId?: string | null;
  isrc?: string | null;
  durationMs?: number | null;
  artworkUrl?: string;
  sourceUrl?: string;
  requestedBy?: string | null;
  requesterAvatarUrl?: string;
}

export interface QueueEntry {
  key: string;
  track: MusicTrack;
}
