import type { MusicTrack, QueueEntry } from "./music";

/** Current room state consumed by the player UI. */
export interface MusicRoomSnapshot {
  currentTrack: MusicTrack | null;
  isPlaying: boolean;
  queue: QueueEntry[];
  positionMs: number | null;
  shuffleEnabled: boolean;
  loopEnabled: boolean;
  volume: number;
}

export type MusicRoomCommand =
  | { type: "play"; trackId: string }
  | { type: "pause" }
  | { type: "skip" }
  | { type: "enqueue"; trackId: string }
  | { type: "removeFromQueue"; entryId: string }
  | { type: "clearQueue" }
  | { type: "setShuffle"; enabled: boolean }
  | { type: "setLoop"; enabled: boolean }
  | { type: "setVolume"; volume: number };

/**
 * Boundary between the Solid UI and a future authenticated Wotoha service.
 * The transport and endpoint are intentionally undefined until the bot's
 * web-facing API is designed; the current page uses local demo state.
 */
export interface MusicService {
  getSnapshot(): Promise<MusicRoomSnapshot>;
  searchTracks(query: string): Promise<MusicTrack[]>;
  send(command: MusicRoomCommand): Promise<MusicRoomSnapshot>;
  subscribe(listener: (snapshot: MusicRoomSnapshot) => void): () => void;
}
