# Wotoha RS

Rust製のDiscord音楽Botです。

招待: https://discord.com/oauth2/authorize?client_id=1238488423208063107

Web: https://wotoha.ncamoq.com

Discordで再生できるURLを追加します。

~~~text
/play url:https://example.com/music
~~~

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
