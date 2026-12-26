# Wotoha RS

A Rust Discord music bot.

Invite: https://discord.com/oauth2/authorize?client_id=1238488423208063107

Web: https://wotoha.ncamoq.com

Add a playable URL in Discord:

~~~text
/play url:https://example.com/music
~~~

Each server has one player panel for the current track and queue, with playback controls below. Supported media sources can change as provider interfaces change.

## Development

- [Local setup](docs/development.md)
- [System architecture](docs/architecture.md)
- [Deployment workflow](docs/deployment.md)
- [Bot container operations](docs/docker-deploy.md)
- [Worker setup](apps/worker/README.md)
- [Web setup](apps/web/README.md)

The Bot, Worker, and D1 use separate development and production environments. Read the deployment guide before changing production configuration.

Licensed under the [MIT License](LICENSE).
