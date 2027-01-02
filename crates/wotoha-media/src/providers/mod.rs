mod attachment_duration;
mod discord;
mod vimeo;
mod youtube;
pub(crate) mod yt_dlp;
mod yt_dlp_sites;

pub use discord::DiscordAttachmentProvider;
pub use vimeo::VimeoProvider;
pub use youtube::YouTubeProvider;
pub use yt_dlp_sites::{
    BandcampProvider, NiconicoProvider, SoundCloudProvider, TwitchProvider, XProvider,
};
