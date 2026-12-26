mod attachment_duration;
mod bandcamp;
mod discord;
mod niconico;
mod twitch;
mod vimeo;
mod youtube;
pub(crate) mod yt_dlp;
mod yt_dlp_sites;

pub use bandcamp::BandcampProvider;
pub use discord::DiscordAttachmentProvider;
pub use niconico::NiconicoProvider;
pub use twitch::TwitchProvider;
pub use vimeo::VimeoProvider;
pub use youtube::YouTubeProvider;
pub use yt_dlp_sites::{SoundCloudProvider, XProvider};
