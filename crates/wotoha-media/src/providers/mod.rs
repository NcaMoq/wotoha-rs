mod attachment_duration;
mod bandcamp;
mod discord;
mod niconico;
mod soundcloud;
mod twitch;
mod vimeo;
mod x;
mod youtube;
pub(crate) mod youtube_ytdlp;

pub use bandcamp::BandcampProvider;
pub use discord::DiscordAttachmentProvider;
pub use niconico::NiconicoProvider;
pub use soundcloud::SoundCloudProvider;
pub use twitch::TwitchProvider;
pub use vimeo::VimeoProvider;
pub use x::XProvider;
pub use youtube::YouTubeProvider;
