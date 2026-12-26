# Wotoha RS

Rust製のDiscord音楽Botです。

招待: https://discord.com/oauth2/authorize?client_id=1238488423208063107

Web: https://wotoha.ncamoq.com

Discordで再生できるURLまたは音声・動画ファイルを追加します。

~~~text
/play url:https://example.com/music
~~~

`/play file:` でファイルを添付するか、メッセージの **アプリ → 音葉で再生** から再生できます。メッセージに対応ファイルが複数ある場合は順番に最大10件を追加し、対応ファイルがない場合は本文内の最初の対応URLを使います。

再生中のプレイヤーメッセージから操作できます。音源サービスの仕様変更により、対応状況が変わる場合があります。

## 開発・運用

- [ローカル開発](docs/development.md)
- [システム構成](docs/architecture.md)
- [デプロイの流れ](docs/deployment.md)
- [Botコンテナ運用](docs/docker-deploy.md)
- [Worker開発](apps/worker/README.md)
- [Web開発](apps/web/README.md)

本番と開発では認証情報とDBを分けます。開発Botには専用のDiscord Applicationとトークンが必要です。本番設定を変更する前にデプロイガイドを確認してください。

[MIT License](LICENSE)
