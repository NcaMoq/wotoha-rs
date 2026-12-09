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
  mood: string;
}

export interface MusicAlbum {
  id: string;
  title: string;
  artist: string;
  art: ArtworkKey;
  trackId: string;
  mood: string;
  year: string;
}

export interface QueueEntry {
  key: string;
  track: MusicTrack;
}
