import { For, Show, createMemo, createSignal, onCleanup, onMount } from "solid-js";
import {
  AudioLines,
  Check,
  ChevronLeft,
  Clock3,
  Compass,
  Disc3,
  Heart,
  House,
  ListMusic,
  Menu,
  MoreHorizontal,
  Music2,
  Pause,
  Play,
  Plus,
  Radio,
  Repeat2,
  Search,
  Settings2,
  Shuffle,
  SkipBack,
  SkipForward,
  Volume2,
  VolumeX,
  X,
} from "lucide-solid";
import { albums, starterQueue, tracks } from "../data/catalog";
import type { MusicAlbum, MusicTrack, QueueEntry } from "../lib/music";

type Section = "home" | "discover" | "library";

const sectionContent: Record<Section, { title: string }> = {
  home: {
    title: "A little more\nlike you.",
  },
  discover: {
    title: "Find your next\nfavorite sound.",
  },
  library: {
    title: "Keep what\nmoves you.",
  },
};

function Artwork(props: { art: MusicTrack["art"]; label: string; className?: string; compact?: boolean }) {
  return (
    <div
      class={`artwork artwork--${props.art} ${props.className ?? ""}`}
      data-art={props.art}
      role="img"
      aria-label={`${props.label} artwork`}
    >
      <span class="artwork__glow" />
      <span class="artwork__shape artwork__shape--one" />
      <span class="artwork__shape artwork__shape--two" />
      <span class="artwork__shape artwork__shape--three" />
      <Show when={!props.compact}>
        <span class="artwork__mark">W / 01</span>
      </Show>
      <span class="artwork__grain" />
    </div>
  );
}

export default function MusicDashboard() {
  const [activeSection, setActiveSection] = createSignal<Section>("discover");
  const [currentTrack, setCurrentTrack] = createSignal<MusicTrack>(tracks[0]!);
  const [isPlaying, setIsPlaying] = createSignal(true);
  const [queue, setQueue] = createSignal<QueueEntry[]>([...starterQueue]);
  const [queueOpen, setQueueOpen] = createSignal(true);
  const [query, setQuery] = createSignal("");
  const [searchOpen, setSearchOpen] = createSignal(false);
  const [accountMenuOpen, setAccountMenuOpen] = createSignal(false);
  const [mobileMenuOpen, setMobileMenuOpen] = createSignal(false);
  const [savedTracks, setSavedTracks] = createSignal<string[]>(["paper-moons", "golden-hour"]);
  const [shuffle, setShuffle] = createSignal(false);
  const [repeat, setRepeat] = createSignal(false);
  const [volume, setVolume] = createSignal(74);
  const [progress, setProgress] = createSignal(36);
  const [botModalOpen, setBotModalOpen] = createSignal(false);
  const [toast, setToast] = createSignal("");
  let toastTimer: number | undefined;
  let searchInput: HTMLInputElement | undefined;

  const page = createMemo(() => sectionContent[activeSection()]);
  const visibleAlbums = createMemo(() => activeSection() === "library"
    ? albums.filter((album) => savedTracks().includes(album.trackId))
    : albums);
  const visibleTracks = createMemo(() => activeSection() === "library"
    ? tracks.filter((track) => savedTracks().includes(track.id))
    : tracks.slice(0, 6));
  const searchResults = createMemo(() => {
    const term = query().trim().toLocaleLowerCase();
    if (!term) return tracks.slice(0, 5);
    return tracks
      .filter((track) => `${track.title} ${track.artist} ${track.album} ${track.mood}`.toLocaleLowerCase().includes(term))
      .slice(0, 7);
  });

  function notify(message: string) {
    setToast(message);
    if (toastTimer) window.clearTimeout(toastTimer);
    toastTimer = window.setTimeout(() => setToast(""), 2300);
  }

  function playTrack(track: MusicTrack) {
    setCurrentTrack(track);
    setIsPlaying(true);
    setProgress(0);
    setSearchOpen(false);
    setQuery("");
  }

  function addToQueue(track: MusicTrack) {
    const entry: QueueEntry = {
      key: `${track.id}-${Date.now()}-${Math.random().toString(16).slice(2, 7)}`,
      track,
    };
    setQueue((items) => [...items, entry]);
    notify(`Added “${track.title}” to the queue`);
  }

  function addAllSearchResults() {
    const entries = searchResults().map((track, index) => ({
      key: `${track.id}-batch-${Date.now()}-${index}`,
      track,
    }));
    setQueue((items) => [...items, ...entries]);
    notify(`${entries.length} ${entries.length === 1 ? "track" : "tracks"} added to the queue`);
  }

  function removeFromQueue(key: string) {
    setQueue((items) => items.filter((entry) => entry.key !== key));
  }

  function playNext() {
    const next = queue()[0];
    if (!next) {
      setIsPlaying(false);
      notify("Your queue is clear");
      return;
    }
    setCurrentTrack(next.track);
    setQueue((items) => items.slice(1));
    setIsPlaying(true);
    setProgress(0);
  }

  function playPrevious() {
    const currentIndex = tracks.findIndex((track) => track.id === currentTrack().id);
    const previous = tracks[(currentIndex - 1 + tracks.length) % tracks.length];
    if (previous) playTrack(previous);
  }

  function toggleSaved(track: MusicTrack) {
    const saved = savedTracks().includes(track.id);
    setSavedTracks((items) => saved ? items.filter((id) => id !== track.id) : [...items, track.id]);
    notify(saved ? "Removed from your favourites" : "Saved to your favourites");
  }

  function playAlbum(album: MusicAlbum) {
    const track = tracks.find((item) => item.id === album.trackId);
    if (track) playTrack(track);
  }

  function handleSearchKeyDown(event: KeyboardEvent) {
    if (event.key === "Enter" && searchResults()[0]) {
      event.preventDefault();
      playTrack(searchResults()[0]!);
    }
    if (event.key === "Escape") {
      setQuery("");
      setSearchOpen(false);
      searchInput?.blur();
    }
  }

  onMount(() => {
    const updateLayout = () => setQueueOpen(window.innerWidth >= 1180);
    const handleShortcut = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        searchInput?.focus();
      }
      if (event.key === "Escape") {
        setSearchOpen(false);
        setAccountMenuOpen(false);
        setMobileMenuOpen(false);
        setBotModalOpen(false);
      }
    };
    updateLayout();
    window.addEventListener("resize", updateLayout, { passive: true });
    window.addEventListener("keydown", handleShortcut);
    onCleanup(() => {
      window.removeEventListener("resize", updateLayout);
      window.removeEventListener("keydown", handleShortcut);
    });
  });

  return (
    <div class={`app-shell ${queueOpen() ? "" : "app-shell--queue-closed"}`}>
      <Show when={mobileMenuOpen()}>
        <button class="mobile-backdrop" aria-label="Close navigation" onClick={() => setMobileMenuOpen(false)} />
      </Show>

      <aside class={`sidebar ${mobileMenuOpen() ? "sidebar--open" : ""}`} aria-label="Main navigation">
        <div class="sidebar-top">
          <a class="brand" href="#top" aria-label="WOTOHA home" onClick={() => setActiveSection("home")}>
            <span class="brand-mark"><AudioLines size={20} strokeWidth={2.2} /></span>
            <span class="brand-word">wotoha<span class="brand-period">.</span></span>
          </a>
          <button class="icon-button sidebar-close" aria-label="Close navigation" onClick={() => setMobileMenuOpen(false)}>
            <X size={18} />
          </button>
        </div>

        <section class="server-list" aria-label="Servers">
          <div class="server-list-heading">
            <h2>Servers</h2>
            <button class="server-add" aria-label="Add a server" onClick={() => notify("Server setup will be available here") }><Plus size={16} /></button>
          </div>
          <div class="server-list-items">
            <div class="server-item is-selected" aria-current="true">
              <span class="server-avatar"><AudioLines size={15} /></span>
              <strong>Vocard</strong>
            </div>
          </div>
        </section>

        <nav class="primary-nav" aria-label="Sections">
          <button class={`nav-item ${activeSection() === "home" ? "is-active" : ""}`} onClick={() => { setActiveSection("home"); setMobileMenuOpen(false); }}>
            <House size={18} strokeWidth={1.8} /><span>Home</span>
          </button>
          <button class={`nav-item ${activeSection() === "discover" ? "is-active" : ""}`} onClick={() => { setActiveSection("discover"); setMobileMenuOpen(false); }}>
            <Compass size={18} strokeWidth={1.8} /><span>Discover</span>
          </button>
          <button class={`nav-item ${activeSection() === "library" ? "is-active" : ""}`} onClick={() => { setActiveSection("library"); setMobileMenuOpen(false); }}>
            <Disc3 size={18} strokeWidth={1.8} /><span>Your library</span>
          </button>
        </nav>

      </aside>

      <main id="top" class="main-column">
        <header class="topbar" onClick={(event) => { if (!(event.target as HTMLElement).closest(".account-menu-wrap")) setAccountMenuOpen(false); }}>
          <button class="icon-button mobile-menu-toggle" aria-label="Open navigation" onClick={() => setMobileMenuOpen(true)}><Menu size={20} /></button>
          <button class="icon-button back-button" aria-label="Go to home" onClick={() => setActiveSection("home")}><ChevronLeft size={19} /></button>
          <label class="search-box">
            <Search size={18} strokeWidth={2} />
            <input
              ref={(element) => { searchInput = element; }}
              value={query()}
              placeholder="Search songs, artists, albums..."
              aria-label="Search music"
              onFocus={() => setSearchOpen(true)}
              onInput={(event) => { setQuery(event.currentTarget.value); setSearchOpen(true); }}
              onBlur={() => window.setTimeout(() => setSearchOpen(false), 120)}
              onKeyDown={handleSearchKeyDown}
            />
            <Show when={query()}><button class="search-clear" aria-label="Clear search" onMouseDown={(event) => event.preventDefault()} onClick={() => { setQuery(""); searchInput?.focus(); }}><X size={15} /></button></Show>
            <span class="search-shortcut">⌘ K</span>
          </label>
          <div class="topbar-actions">
            <div class="account-menu-wrap" onFocusOut={(event) => { if (!event.currentTarget.contains(event.relatedTarget as Node | null)) setAccountMenuOpen(false); }}>
              <button class="top-avatar" aria-label="Open account menu" aria-expanded={accountMenuOpen()} onClick={(event) => { event.stopPropagation(); setAccountMenuOpen((open) => !open); }}>A7</button>
              <Show when={accountMenuOpen()}>
                <div class="account-menu">
                  <div class="account-menu-profile"><strong>DJ A7</strong><small>Room host</small></div>
                  <button class="account-menu-item" onClick={() => { setAccountMenuOpen(false); setBotModalOpen(true); }}><Settings2 size={15} /> Settings</button>
                </div>
              </Show>
            </div>
          </div>

          <Show when={searchOpen()}>
            <div class="search-popover" onMouseDown={(event) => event.preventDefault()}>
              <div class="search-popover-head">
                <div><span class="search-caption">{query().trim() ? "MATCHES IN YOUR ROOM" : "A FEW GOOD STARTS"}</span><strong>{query().trim() ? `${searchResults().length} ${searchResults().length === 1 ? "track" : "tracks"} found` : "Try a little something"}</strong></div>
                <Show when={searchResults().length > 0}>
                  <button class="popover-add-all" onClick={addAllSearchResults}><Plus size={15} /> Add all</button>
                </Show>
              </div>
              <Show when={searchResults().length > 0} fallback={<div class="search-empty"><Search size={19} /><strong>No matches yet</strong><span>Try a different song, artist, or mood.</span></div>}>
                <div class="search-results">
                  <For each={searchResults()}>{(track) => (
                    <div class="search-result">
                      <button class="search-result-main" onClick={() => playTrack(track)}>
                        <Artwork art={track.art} label={track.album} compact />
                        <span class="search-result-copy"><strong>{track.title}</strong><small>{track.artist} <span>·</span> {track.album}</small></span>
                      </button>
                      <span class="result-duration">{track.duration}</span>
                      <button class="result-add" aria-label={`Add ${track.title} to queue`} onClick={() => addToQueue(track)}><Plus size={17} /></button>
                    </div>
                  )}</For>
                </div>
              </Show>
              <div class="search-popover-foot"><span>Press <kbd>↵</kbd> to play the top result</span><button onClick={() => { setSearchOpen(false); setQuery(""); searchInput?.blur(); }}>Close <kbd>esc</kbd></button></div>
            </div>
          </Show>
        </header>

        <div class="main-scroll-area">
          <section class="welcome-row">
            <div class="welcome-copy">
              <h1>{page().title.split("\n")[0]}<br /><span>{page().title.split("\n")[1]}</span></h1>
              <div class="welcome-actions">
                <button class="button-primary" onClick={() => playTrack(tracks[0]!)}><Play size={16} fill="currentColor" /> Play your mix</button>
              </div>
            </div>
            <button class="feature-card" onClick={() => playTrack(tracks[3]!)} aria-label="Play the Room Tones mix">
              <div class="feature-art"><Artwork art="blue-hour" label="Room Tones" /></div>
              <div class="feature-overlay" />
              <div class="feature-copy"><strong>Room Tones</strong></div>
              <span class="feature-play"><Play size={18} fill="currentColor" /></span>
              <div class="feature-wave" aria-hidden="true"><i /><i /><i /><i /><i /><i /><i /><i /><i /><i /><i /><i /><i /><i /><i /><i /><i /><i /></div>
            </button>
          </section>

          <section class="content-section album-section">
            <div class="section-heading">
              <h2>{activeSection() === "library" ? "Saved for later" : "Picked for your room"}</h2>
              <button class="text-button" onClick={() => setActiveSection("discover")}>Explore all <span>↗</span></button>
            </div>
            <div class="album-grid">
              <Show when={visibleAlbums().length > 0} fallback={<div class="library-empty">Save a track with the heart button and it will be waiting here.</div>}>
                <For each={visibleAlbums().slice(0, 6)}>{(album, index) => (
                  <button class="album-card" onClick={() => playAlbum(album)} aria-label={`Play ${album.title} by ${album.artist}`}>
                    <span class="album-art-wrap"><Artwork art={album.art} label={album.title} /><span class="album-play"><Play size={17} fill="currentColor" /></span><span class="album-index">0{index() + 1}</span></span>
                    <span class="album-copy"><strong>{album.title}</strong><span>{album.artist}</span><span class="album-mood">{album.mood}</span></span>
                  </button>
                )}</For>
              </Show>
            </div>
          </section>

          <section class="content-section track-section">
            <div class="section-heading section-heading--compact">
              <h2>{activeSection() === "library" ? "Your favourites" : "Now in the room"}</h2>
              <button class="text-button" onClick={() => setQueueOpen(true)}>Open queue <span>↗</span></button>
            </div>
            <div class="track-table-head"><span>TRACK</span><span>MOOD</span><span><Clock3 size={14} /></span><span /></div>
            <div class="track-list">
              <Show when={visibleTracks().length > 0} fallback={<div class="library-empty">Your favourites are empty. Save a track with the heart button to keep it here.</div>}>
                <For each={visibleTracks()}>{(track, index) => (
                  <div class={`track-row ${currentTrack().id === track.id ? "track-row--active" : ""}`}>
                    <button class="track-row-main" onClick={() => playTrack(track)} aria-label={`Play ${track.title} by ${track.artist}`}>
                      <span class="track-row-index">{currentTrack().id === track.id && isPlaying() ? <AudioLines size={15} /> : String(index() + 1).padStart(2, "0")}</span>
                      <Artwork art={track.art} label={track.album} compact />
                      <span class="track-row-copy"><strong>{track.title}</strong><span>{track.artist} <i>·</i> {track.album}</span></span>
                    </button>
                    <span class="track-mood">{track.mood}</span>
                    <span class="track-duration">{track.duration}</span>
                    <button class={`track-action ${savedTracks().includes(track.id) ? "is-liked" : ""}`} aria-label={savedTracks().includes(track.id) ? `Remove ${track.title} from favourites` : `Save ${track.title} to favourites`} onClick={() => toggleSaved(track)}><Heart size={16} fill={savedTracks().includes(track.id) ? "currentColor" : "none"} /></button>
                    <button class="track-action" aria-label={`Add ${track.title} to queue`} onClick={() => addToQueue(track)}><Plus size={17} /></button>
                  </div>
                )}</For>
              </Show>
            </div>
          </section>
          <footer class="main-footer"><span>MADE FOR THE MOMENT</span><span>WOTOHA <i>·</i> MUSIC ROOM UI CONCEPT</span></footer>
        </div>
      </main>

      <aside class={`queue-panel ${queueOpen() ? "queue-panel--open" : ""}`} aria-label="Listening queue">
        <div class="queue-header">
          <h2>Queue</h2>
          <div class="queue-header-actions">
            <Show when={queue().length > 0}><button class="text-button clear-queue" onClick={() => { setQueue([]); notify("Queue cleared"); }}>Clear</button></Show>
            <button class="icon-button queue-close" aria-label="Close queue" onClick={() => setQueueOpen(false)}><X size={19} /></button>
          </div>
        </div>
        <div class="queue-list">
          <Show when={queue().length > 0} fallback={<div class="queue-empty"><strong>Queue is empty</strong><button class="text-button" onClick={() => { setQueueOpen(false); searchInput?.focus(); }}>Find a track <span>↗</span></button></div>}>
            <For each={queue()}>{(entry, index) => (
              <div class="queue-item">
                <button class="queue-item-main" onClick={() => { setCurrentTrack(entry.track); setQueue((items) => items.filter((item) => item.key !== entry.key)); setIsPlaying(true); setProgress(0); }}>
                  <Artwork art={entry.track.art} label={entry.track.album} compact />
                  <span class="queue-item-copy"><strong>{entry.track.title}</strong><span>{entry.track.artist}</span></span>
                </button>
                <span class="queue-position">{String(index() + 1).padStart(2, "0")}</span>
                <button class="queue-remove" aria-label={`Remove ${entry.track.title} from queue`} onClick={() => removeFromQueue(entry.key)}><X size={15} /></button>
              </div>
            )}</For>
          </Show>
        </div>

      </aside>

      <footer class="player-bar" aria-label="Music player controls">
        <div class="player-track">
          <Artwork art={currentTrack().art} label={currentTrack().album} compact />
          <button class="player-track-copy" onClick={() => setQueueOpen(true)}><strong>{currentTrack().title}</strong><span>{currentTrack().artist}</span></button>
          <button class={`player-like ${savedTracks().includes(currentTrack().id) ? "is-liked" : ""}`} aria-label="Add current track to favourites" onClick={() => toggleSaved(currentTrack())}><Heart size={18} fill={savedTracks().includes(currentTrack().id) ? "currentColor" : "none"} /></button>
          <button class="player-more" aria-label="More track options" onClick={() => addToQueue(currentTrack())}><MoreHorizontal size={19} /></button>
        </div>
        <div class="player-center">
          <div class="player-controls">
            <button class={`player-control ${shuffle() ? "control-active" : ""}`} aria-label="Toggle shuffle" aria-pressed={shuffle()} onClick={() => setShuffle((value) => !value)}><Shuffle size={17} /></button>
            <button class="player-control" aria-label="Play previous track" onClick={playPrevious}><SkipBack size={18} fill="currentColor" /></button>
            <button class="play-button" aria-label={isPlaying() ? "Pause" : "Play"} onClick={() => setIsPlaying((playing) => !playing)}>{isPlaying() ? <Pause size={19} fill="currentColor" /> : <Play size={19} fill="currentColor" />}</button>
            <button class="player-control" aria-label="Play next track" onClick={playNext}><SkipForward size={18} fill="currentColor" /></button>
            <button class={`player-control ${repeat() ? "control-active" : ""}`} aria-label="Toggle repeat" aria-pressed={repeat()} onClick={() => setRepeat((value) => !value)}><Repeat2 size={17} /></button>
          </div>
          <div class="progress-row"><span>01:24</span><input aria-label="Playback position" type="range" min="0" max="100" value={progress()} onInput={(event) => setProgress(Number(event.currentTarget.value))} /><span>{currentTrack().duration}</span></div>
        </div>
        <div class="player-tools">
          <button class="player-tool queue-tool" aria-label="Show queue" aria-pressed={queueOpen()} onClick={() => setQueueOpen((open) => !open)}><ListMusic size={18} /></button>
          <button class="player-tool volume-icon" aria-label={volume() === 0 ? "Unmute" : "Mute"} onClick={() => setVolume((value) => value === 0 ? 74 : 0)}>{volume() === 0 ? <VolumeX size={18} /> : <Volume2 size={18} />}</button>
          <input class="volume-slider" aria-label="Volume" type="range" min="0" max="100" value={volume()} onInput={(event) => setVolume(Number(event.currentTarget.value))} />
          <button class="player-tool player-settings" aria-label="Player settings" onClick={() => setBotModalOpen(true)}><Settings2 size={18} /></button>
        </div>
      </footer>

      <Show when={botModalOpen()}>
        <div class="modal-backdrop" role="presentation" onClick={() => setBotModalOpen(false)}>
          <section class="modal-card bot-modal" role="dialog" aria-modal="true" aria-labelledby="room-settings-title" onClick={(event) => event.stopPropagation()}>
            <button class="modal-close icon-button" aria-label="Close dialog" onClick={() => setBotModalOpen(false)}><X size={18} /></button>
            <span class="modal-icon modal-icon--bot"><Radio size={21} /></span>
            <h2 id="room-settings-title">Room settings</h2>
            <div class="bot-connection-row"><span class="bot-connection-dot" /><span><strong>Waiting for a connection</strong><small>Bot credentials stay server-side.</small></span><span class="connection-tag">NOT CONNECTED</span></div>
            <button class="button-primary modal-submit" onClick={() => setBotModalOpen(false)}>Sounds good <Check size={16} /></button>
          </section>
        </div>
      </Show>

      <Show when={toast()}><div class="toast" role="status"><span class="toast-check"><Check size={14} /></span>{toast()}</div></Show>
    </div>
  );
}
