# Privacy

Wotoha handles Discord identifiers, requested track URLs and metadata, playback history, and voice-membership state needed to operate playback and estimate listening time. It does not store voice audio or message bodies.

The Bot keeps operational data and telemetry in its configured local data directory. The Web Worker stores account-linked Likes and other web records in the D1 database for that environment. Production and development data are separate. Discord and media providers receive requests needed for login, Bot operation, and playback.

Operators control local Bot data and logs. The project currently has no user-facing opt-out or automatic retention policy for playback records. Do not include tokens, private media URLs, or personal data in public issues. For a deployment-specific data request, contact that deployment's operator.
