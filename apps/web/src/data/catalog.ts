import type { MusicAlbum, MusicTrack, QueueEntry } from "../lib/music";

export const tracks: MusicTrack[] = [
  { id: "low-tide", title: "Low Tide", artist: "Mira Sol", album: "Blue Hour", duration: "03:42", art: "blue-hour", mood: "Soft electronic" },
  { id: "slow-motion", title: "Slow Motion", artist: "Noa June", album: "Afterglow", duration: "04:08", art: "afterglow", mood: "Warm R&B" },
  { id: "paper-moons", title: "Paper Moons", artist: "Kiri", album: "Quiet Tide", duration: "03:29", art: "quiet-tide", mood: "Indie pop" },
  { id: "soft-signal", title: "Soft Signal", artist: "WOTOHA Radio", album: "Room Tones, Vol. 1", duration: "05:16", art: "violet", mood: "Ambient" },
  { id: "window-seat", title: "Window Seat", artist: "Night Service", album: "Night Drive", duration: "03:54", art: "night-drive", mood: "Late night" },
  { id: "open-water", title: "Open Water", artist: "Amai", album: "Slow Bloom", duration: "04:31", art: "slow-bloom", mood: "Dream pop" },
  { id: "golden-hour", title: "Golden Hour", artist: "June & The Coast", album: "Warmth", duration: "03:37", art: "golden", mood: "Soul" },
  { id: "soft-focus", title: "Soft Focus", artist: "Mellow Fellow", album: "Soft Focus", duration: "03:18", art: "soft-focus", mood: "Bedroom pop" },
  { id: "after-image", title: "After Image", artist: "Sora", album: "Quiet Tide", duration: "04:02", art: "mono", mood: "Alternative" },
  { id: "somewhere", title: "Somewhere, Slowly", artist: "Mira Sol", album: "Blue Hour", duration: "04:45", art: "blue-hour", mood: "Soft electronic" },
  { id: "stay-a-while", title: "Stay a While", artist: "Noa June", album: "Afterglow", duration: "03:56", art: "afterglow", mood: "Warm R&B" },
  { id: "small-hours", title: "Small Hours", artist: "Night Service", album: "Night Drive", duration: "05:02", art: "night-drive", mood: "Late night" },
];

export const albums: MusicAlbum[] = [
  { id: "blue-hour", title: "Blue Hour", artist: "Mira Sol", art: "blue-hour", trackId: "low-tide", mood: "Soft electronic", year: "2025" },
  { id: "afterglow", title: "Afterglow", artist: "Noa June", art: "afterglow", trackId: "slow-motion", mood: "Warm R&B", year: "2025" },
  { id: "quiet-tide", title: "Quiet Tide", artist: "Kiri", art: "quiet-tide", trackId: "paper-moons", mood: "Indie pop", year: "2024" },
  { id: "room-tones", title: "Room Tones, Vol. 1", artist: "WOTOHA Radio", art: "violet", trackId: "soft-signal", mood: "Ambient", year: "2025" },
  { id: "night-drive", title: "Night Drive", artist: "Night Service", art: "night-drive", trackId: "window-seat", mood: "Late night", year: "2024" },
  { id: "slow-bloom", title: "Slow Bloom", artist: "Amai", art: "slow-bloom", trackId: "open-water", mood: "Dream pop", year: "2025" },
  { id: "warmth", title: "Warmth", artist: "June & The Coast", art: "golden", trackId: "golden-hour", mood: "Soul", year: "2024" },
  { id: "soft-focus", title: "Soft Focus", artist: "Mellow Fellow", art: "soft-focus", trackId: "soft-focus", mood: "Bedroom pop", year: "2025" },
];

export const starterQueue: QueueEntry[] = [
  { key: "queue-open-water", track: tracks[5] },
  { key: "queue-golden-hour", track: tracks[6] },
  { key: "queue-window-seat", track: tracks[4] },
].filter((entry): entry is QueueEntry => Boolean(entry.track));
