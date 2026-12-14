import type { MusicTrack, QueueEntry } from "../lib/music";

export const tracks: MusicTrack[] = [
  { id: "low-tide", title: "Low Tide", artist: "Mira Sol", album: "Blue Hour", duration: "03:42", art: "blue-hour" },
  { id: "slow-motion", title: "Slow Motion", artist: "Noa June", album: "Afterglow", duration: "04:08", art: "afterglow" },
  { id: "paper-moons", title: "Paper Moons", artist: "Kiri", album: "Quiet Tide", duration: "03:29", art: "quiet-tide" },
  { id: "soft-signal", title: "Soft Signal", artist: "WOTOHA Radio", album: "Room Tones, Vol. 1", duration: "05:16", art: "violet" },
  { id: "window-seat", title: "Window Seat", artist: "Night Service", album: "Night Drive", duration: "03:54", art: "night-drive" },
  { id: "open-water", title: "Open Water", artist: "Amai", album: "Slow Bloom", duration: "04:31", art: "slow-bloom" },
  { id: "golden-hour", title: "Golden Hour", artist: "June & The Coast", album: "Warmth", duration: "03:37", art: "golden" },
  { id: "soft-focus", title: "Soft Focus", artist: "Mellow Fellow", album: "Soft Focus", duration: "03:18", art: "soft-focus" },
  { id: "after-image", title: "After Image", artist: "Sora", album: "Quiet Tide", duration: "04:02", art: "mono" },
  { id: "somewhere", title: "Somewhere, Slowly", artist: "Mira Sol", album: "Blue Hour", duration: "04:45", art: "blue-hour" },
  { id: "stay-a-while", title: "Stay a While", artist: "Noa June", album: "Afterglow", duration: "03:56", art: "afterglow" },
  { id: "small-hours", title: "Small Hours", artist: "Night Service", album: "Night Drive", duration: "05:02", art: "night-drive" },
];

export const starterQueue: QueueEntry[] = [
  { key: "queue-open-water", track: tracks[5] },
  { key: "queue-golden-hour", track: tracks[6] },
  { key: "queue-window-seat", track: tracks[4] },
].filter((entry): entry is QueueEntry => Boolean(entry.track));
