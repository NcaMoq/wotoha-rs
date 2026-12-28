# Wotoha RS

A Rust Discord music bot.

Invite: https://discord.com/oauth2/authorize?client_id=1238488423208063107

Web: https://wotoha.ncamoq.com

Add a playable URL or an audio or video file in Discord:

~~~text
/play url:https://example.com/music
~~~

You can also attach an audio or video file with `/play file:` or choose **Apps → 音葉で再生** on a message. The message command queues supported attachments in order (up to 10), or uses the first supported track URL in the message when there are no playable attachments.

Each server has one player panel for the current track and queue, with playback controls below. Supported media sources can change as provider interfaces change.

YouTube, X, SoundCloud, NicoNico, Bandcamp tracks, and Twitch channels and VODs
are resolved through the Bot's bundled yt-dlp backend. X posts use the first
playable video, and SoundCloud sets use their first track. Bandcamp albums and
Twitch clips are not supported.

## Development

- [Local setup](docs/development.md)
- [System architecture](docs/architecture.md)
- [Deployment workflow](docs/deployment.md)
- [Bot container operations](docs/docker-deploy.md)
- [Worker setup](apps/worker/README.md)
- [Web setup](apps/web/README.md)

The Bot, Worker, and D1 use separate development and production environments. Read the deployment guide before changing production configuration.

Licensed under the [MIT License](LICENSE).
