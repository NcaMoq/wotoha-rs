# 現在のシステム構成

最終確認: 2026-12-14

この図は現在のコード、ローカル設定、production Worker設定と
[`apps/worker/README.md`](../apps/worker/README.md)、
[`apps/web/README.md`](../apps/web/README.md) に基づいています。Cloudflare production D1へmigrationとローカルD1の永続データ移行を適用済みです。Web buildとWorker dry-runは成功していますが、Worker deployとBot接続は未実施です。Discord OAuth callback登録と本番用Secretsが残っています。
Worker APIは現在TypeScriptです。Rust/Wasmへの再構築は検討段階です。

## 1. 再生操作とリアルタイム状態

```mermaid
flowchart LR
  subgraph Clients[利用者側]
    Browser[ブラウザ\nAstro + SolidJS\napps/web]
    DiscordUser[Discordユーザー]
  end

  subgraph Edge[Webバックエンド\n開発時はローカルWrangler]
    Worker[Cloudflare Worker (TypeScript)\nStatic Assets・HTTP API・OAuth・認可\napps/worker/src/index.ts]
    Room[GuildRoom Durable Object\nguildごとのWebSocket中継\n最新snapshot・command ledger]
    D1[(D1\n履歴・Recap・session\nLikes・guild設定・profile cache)]
  end

  subgraph BotHost[オンプレLinux / 開発Botコンテナ]
    Bot[Rust Discord Bot\nSerenity・Songbird]
    Control[再生制御・guild状態\nメモリが現在状態の正本]
    Media[音源解決・音声処理\nwotoha-media / wotoha-voice]
    Bridge[Cloudflare bridge\nBot outbound WebSocket・同期worker]
  end

  subgraph External[外部サービス]
    Discord[Discord\nOAuth2・Gateway・Voice]
    Providers[音源サービス\nYouTube等]
    CDN[Discord CDN\navatar / server icon]
  end

  Browser <-->|同一origin: Web・login・guild・履歴・再生操作| Worker
  Browser <-->|WebSocket route: room state| Worker
  Worker <-->|DO binding / WebSocket upgrade| Room
  Worker <-->|履歴・session・Recap・設定| D1

  Worker <-->|OAuth・guild/member情報| Discord
  Browser -->|画像URLを直接読み込み| CDN

  DiscordUser -->|Slash command / voice参加| Discord
  Discord <-->|Gatewayイベント・slash command| Bot
  Bot <-->|接続・音声送受信| Discord
  Bot --> Control
  Control --> Media
  Media -->|decoded audio| Bot
  Media <-->|metadata / audio取得| Providers
  Control -->|snapshot・state update| Bridge

  Bridge <-->|Botが接続を開始するWSS\nsnapshot / state / command / result| Room
  Worker -->|commandをDOへ転送| Room
  Room -->|commandをBotへ中継| Bridge
  Bridge -->|Bot側で再検証して実行| Control
  Control -->|command result| Bridge
```

Botが再生状態をメモリで管理し、WorkerやDurable Objectを音声再生状態の正本にはしません。
Durable Objectはブラウザ向けのリアルタイム中継とsnapshot保持、操作要求の重複管理を担います。
D1は履歴や集計結果などの確定データを保存します。

本番のWeb UIはAstroの静的出力をWorkers Static Assetsとして同じWorkerにbundleします。
静的ファイルはアセット配信が処理し、`/api/*` と `/internal/*` はWorker scriptへ送ります。
Pagesプロジェクトや別ホストのAPI proxyは使いません。同一originにすることでOAuth callback、
HttpOnly session cookie、ブラウザーWebSocketを同じhostで扱います。

## 2. 再生履歴とRecapのデータ経路

```mermaid
flowchart LR
  subgraph BotSide[オンプレLinux / 開発Botコンテナ]
    Control[再生制御・再生終了イベント]
    Collector[テレメトリー収集\n音声処理から分離]
    SQLite[(SQLite\nplayback history + Outbox)]
    Bridge[Bot sync worker]
    Recap[Recap CLI\nSQLiteから集計]
  end

  subgraph Backend[Webバックエンド\n開発時はローカルWrangler]
    Worker[Cloudflare Worker\npublic + internal API]
    D1[(D1\nplayback / listening history\nServer / My Recap)]
  end

  Browser[ブラウザ\nAstro + SolidJS]

  Control -->|再生終了情報| Collector
  Collector -->|非同期・永続化| SQLite
  SQLite -->|最大25件ずつ送信| Bridge
  Bridge -->|POST /internal/telemetry/batch| Worker
  Worker -->|冪等・イベント単位で登録| D1

  SQLite -->|読み取り| Recap
  Recap -->|POST /internal/recaps/guild または user| Worker
  Worker -->|Recap JSONをupsert| D1

  Browser <-->|history / recap / likes API| Worker
  Bridge -->|telemetry batch| Worker
  Worker <-->|session・履歴・Recap・Likes| D1
```

テレメトリー同期とRecap publishは別経路です。Recapを再生成する元データはローカルSQLiteに残し、
D1への保存がBotの音声再生完了条件になることはありません。

## 主な処理経路

### Webから再生を操作する

1. ブラウザがWorker APIへ再生操作を送信します。セッション、guild所属、CSRFを確認します。
2. WorkerがguildのDurable Objectへcommandを転送します。
3. Durable ObjectがBotから接続中のWebSocketへcommandを送ります。
4. Rust Botが現在の再生状態と利用者のボイス状態を再確認して制御層へ渡します。Webからの曲追加ではBotがDiscord Gatewayキャッシュから利用者のVCを解決し、未接続ならそのVCへ参加してから音源をキューへ追加します。別VCで再生中の場合はBotを移動せず拒否します。
5. Botの実行結果と新しい状態がDurable Objectを経由してブラウザへ届きます。

ブラウザのWebSocketは状態の受信に使い、操作commandはHTTP APIから送ります。外部Seek APIはありません。
Discord内のslash commandは従来どおりDiscord Gateway経由でBotへ届きます。

### 再生履歴とRecapを保存する

1. 再生終了イベントをRust側のテレメトリーが受け取り、音声処理を待たせずローカルSQLiteへ保存します。
2. Botの同期処理が未送信Outboxから最大25件をWorkerへ送り、D1へ冪等に登録します。
3. Recap CLIはローカルSQLiteを読んでServer Recap / My Recap JSONを生成し、Workerへupsertします。
4. ブラウザはWorker APIから履歴・Recapをページ単位で取得します。

Cloudflareとの通信やD1障害が起きても、Botの音声再生は同期完了を待ちません。
Outboxは既定で保持され、同期先ごとの状態を記録します。

## 開発時の配置

| 部品 | ローカルでの役割 | 接続先・保存先 |
|---|---|---|
| Web | Astro dev serverとSolidJSのUI | `http://localhost:4321` |
| Worker | 認証、HTTP API、D1/DO routing、Static Assets統合preview | `http://127.0.0.1:8787` |
| D1 | 開発用の履歴・Recap・session等 | Wrangler local state |
| Durable Object | 開発用のguild別状態中継 | Wrangler / Miniflare local state |
| Rust Bot | Discord Gateway/Voice、音源再生、Bridge | 専用開発Botと開発データvolume |
| SQLite | 再生イベントとOutbox | Botの `WOTOHA_DATA_DIR/telemetry.sqlite3` |

Webは通常、開いたページと同じhostnameのport `8787` をAPI先として使います。
BotからWorkerへのWebSocketはBot側から接続を開始するため、Botホストの受信用port開放は不要です。
起動・環境変数・開発Botの分離は[Worker README](../apps/worker/README.md)を参照してください。

Cloudflareの公開先は `wrangler.production.toml` で管理する単一のWorkerです。
ローカル開発は `wrangler.toml` とローカルD1を使い、本番D1とは分離します。
Worker名は `wotoha-web`、公開URLは `https://wotoha.ncamoq.com` です。`https://wotoha-web.ncamoqi.workers.dev` は復旧用に維持します。

## 主な実装箇所

- BotのWorker bridge: [`crates/wotoha-app/src/cloudflare.rs`](../crates/wotoha-app/src/cloudflare.rs)
- Worker API / D1処理: [`apps/worker/src/index.ts`](../apps/worker/src/index.ts)
- guild単位WebSocket中継: [`apps/worker/src/durable-room.ts`](../apps/worker/src/durable-room.ts)
- Web API client: [`apps/web/src/lib/music-service.ts`](../apps/web/src/lib/music-service.ts)
- Web画面: [`apps/web/src/components/MusicDashboard.tsx`](../apps/web/src/components/MusicDashboard.tsx)
- 再生データ・Outbox・Recap: [`crates/wotoha-telemetry`](../crates/wotoha-telemetry)
