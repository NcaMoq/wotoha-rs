# Workers backend and deployment

このディレクトリにはローカル統合バックエンドと、単一のCloudflare本番Workerの設定があります。Rust Botが再生状態の正本を持ち、WorkerがAstro静的ファイル・認証・APIを同じホストから配信します。D1は確定済み履歴、GuildRoom Durable Objectはリアルタイム状態と操作要求を中継します。ローカル用 `wrangler.toml` とCloudflare本番用 `wrangler.production.toml` は分離しています。CloudflareアカウントID/host、production D1のschema migrationは設定済みで、ローカルD1の永続データもproduction D1へ移行済みです。Web buildとWrangler dry-runは成功しています。Workerは未デプロイで、本番Discord OAuth/Bot用Secretsは未設定です。

## 起動

Node.js 22.12 以降が必要です。初回だけ次を実行します。

```sh
cd apps/worker
npm ci
npm --prefix ../web ci
cp .dev.vars.example .dev.vars
```

`.dev.vars` の `INTERNAL_BOT_TOKEN` を `openssl rand -hex 32` 等で生成した値へ置き換えてください。このファイルは Git 管理対象外です。開発ログインは `ENVIRONMENT=local` かつ `DEV_AUTH_ENABLED=true` の時だけ有効です。

Workers、ローカルD1、Durable Objectsを一度に起動します。初回起動時はローカルD1マイグレーションも適用されます。

```sh
npm run dev
```

- Integrated Web and Workers API: `http://127.0.0.1:8787`
- Astro hot-reload UI (optional): `http://localhost:4321`
- OpenAPI: [`openapi.json`](openapi.json)
- ローカルD1: Wrangler の `.wrangler/state/v3/d1` 以下
- Durable Objects: Wrangler/Miniflare のローカル状態

Astroをビルドして同じWorkerホストからWebとAPIを配信する統合プレビューは次の通りです。Workerは `http://127.0.0.1:8787` で待ち受けます。

```sh
npm run dev:integrated
```

通常のUI開発では `apps/web` の `npm run dev` を使い、Astro dev serverが `/api` とWebSocketをWorkerへproxyします。統合プレビューは本番のStatic Assetsルーティングを確認する用途です。

手動でマイグレーションを適用する場合は `npm run db:migrate:local` を実行します。`--remote`、`deploy`、本番アカウントへのログインは不要です。

## Cloudflareへのデプロイ準備

本番Worker名は `wotoha-web` です。ブラウザーのUI・API・OAuth callback・WebSocketは `https://wotoha.ncamoq.com` に集約します。Cloudflareが割り当てる `https://wotoha-web.ncamoqi.workers.dev` は確認・復旧用に維持し、ログイン開始時はcanonical domainへ転送します。OAuth state cookieとcallbackは同じhostを使います。カスタムドメインは `wrangler.production.toml` でWorker Custom Domainとして管理します。

Astroの静的出力 `../web/dist` をWorker Static Assetsとしてbundleします。通常の静的ファイルはアセット配信へ任せ、`/api/*` と `/internal/*` だけWorker scriptを先に通します。Astroは静的生成のためCloudflare adapterを使いません。productionビルドで `PUBLIC_WOTOHA_API_URL` は設定しません。同じoriginのAPI URLをブラウザーが使用します。

### リソースと値の設定

初回構築・デプロイに使うAPI Tokenは、対象アカウントだけに権限対象を絞ります。

- Account Settings > Read（Account IDなどの確認）
- D1 > Edit（API権限名ではD1 Write）— D1一覧・作成・マイグレーション・データ投入
- Workers Scripts > Edit（API権限名ではWorkers Scripts Write）— Worker作成・deploy・secrets・Durable Object binding・workers.dev subdomainの管理
- Zone > Workers Routes > Write — 初回Custom Domain登録、またはCustom Domain設定を変更する場合

新しいロール選択画面の場合は、D1 product > AdminとWorkers product > Adminを選んでください。未作成のD1/Workerを初回作成する権限が必要です。Workers Adminはアカウント内のWorkersを作成・編集・削除できる強い権限です。カスタムAPI Tokenの権限選択画面では、上記のD1 EditとWorkers Scripts Edit/Writeが該当します。作成後の通常デプロイ用Tokenは、対象Worker単位のEditorへ絞れます。

Custom Domainを追加・変更する場合、Cloudflareの現行権限仕様では対象WorkerのEditorに加えてZoneの `Workers Routes Write` が必要です。Custom DomainのDNS recordと証明書はCloudflareが管理します。既存のCustom Domain設定を変更せずWorkerコードだけを更新する通常デプロイでは、対象WorkerのEditor権限で足ります。([Workers権限](https://developers.cloudflare.com/workers/authorization/workers/), [Custom Domains](https://developers.cloudflare.com/workers/configuration/routing/custom-domains/)) WorkersのbindingとDurable Object migrationはWorker deployの権限に含まれます。初回Worker作成にはWorkers AdminまたはWorkers Scripts Write、D1作成にはD1 Writeが必要です。

`wrangler whoami` が成功しても、非対話のWrangler操作には `CLOUDFLARE_API_TOKEN` が必要です。Git管理外の `.cloudflare.env` を作業用に用意しています。ここへTokenを設定してください。権限例は `.cloudflare.env.example` を参照してください。Tokenをチャット、コマンド引数、ログへ貼らないでください。Node.js 22以降のWrangler環境で次のように読み込めます。

```sh
set -a
. ./.cloudflare.env
set +a
npx wrangler d1 list
```

このTokenは初回構築に十分な権限を持ちます。Cloudflare設定の読み取り・書き込みが終わったら、長期利用Tokenは既存Worker単位のEditorへ下げるか、初回構築Tokenを失効させてください。API Token権限の説明は[Cloudflare API Token permissions](https://developers.cloudflare.com/fundamentals/api/reference/permissions/)も参照してください。

1. 対象Cloudflareアカウントは `ncamoqi.workers.dev`、Account IDと `wrangler.production.toml` の `account_id` は確認済みです。公開URLは `https://wotoha.ncamoq.com`、復旧用の `workers.dev` URLは `https://wotoha-web.ncamoqi.workers.dev` です。
2. `wotoha-production` D1をAPACに作成し、IDをWrangler設定へ反映済みです。D1 migration `0001`〜`0008` を適用済みです。ローカルD1を正本として、再生753件、聴取516件、Server Recap 7件、My Recap 22件、サーバー設定12件、お気に入り9件、guildプロフィール23件を移行しました。Discordセッションは移行していません。再生行と聴取行の参照整合性を確認済みです。
3. `WEB_ORIGIN` と `DISCORD_REDIRECT_URI` は `https://wotoha.ncamoq.com` に設定します。Discord Developer Portalで `https://wotoha.ncamoq.com/api/auth/discord/callback` を使用するOAuth Applicationへ完全一致で登録してください。WorkerはOAuth開始時のrequest hostからcallback URIを作るため、state cookieとDiscord callbackのhostが一致します。
4. `.secrets.production` はGit管理外のローカル設定ファイルです。`INTERNAL_BOT_TOKEN`、`DISCORD_CLIENT_SECRET`、`SESSION_ENCRYPTION_KEY`、`DISCORD_BOT_TOKEN` を設定します。`SESSION_ENCRYPTION_KEY` は32-byte base64urlです。OAuth Application IDは `wrangler.production.toml` に設定します。自動deployでは同じ値をGitHubの `production` Environment secretsにも設定します。

Cloudflare上でD1を作成し、ローカルD1の永続データを移行済みです。`.github/workflows/web-deploy.yml` がWeb/WorkerのCI/CDを行います。Pull Requestと `main` の対象ファイルへのpushでWorkerのtypecheck・テスト・Web buildを実行し、CI成功後の `main` pushでは本番D1 migrationを適用してWorkerをdeployします。GitHub Actionsの `production` Environmentには次のSecretsが必要です。

- `CLOUDFLARE_API_TOKEN`
- `INTERNAL_BOT_TOKEN`
- `DISCORD_CLIENT_SECRET`
- `SESSION_ENCRYPTION_KEY`
- `DISCORD_BOT_TOKEN`

自動deploy前に `DISCORD_CLIENT_ID` を `wrangler.production.toml` へ設定します。初回deploy前に `npm run preflight:production` を実行してWorker bundleを確認してください。手動再deployは `workflow_dispatch` から `main` に対して実行できます。

ローカルでWeb、API、WebSocket、Bot操作を確認してから本番Workerへデプロイします。Rust Botには本番Worker URLと同じ `INTERNAL_BOT_TOKEN` を設定します。ローカルD1のコピーにはログインセッションを含めず、再生データとユーザー向け永続データだけを移行しました。ProductionのOutbox ACKは受信件数を照合してから有効にします。

`preflight:*` はWeb build、D1 ID、Worker origin、OAuth callback、Discord Client ID、migration directoryを確認し、Wranglerのdry-runを行います。`deploy:*` は同じ確認に加えてsecret file内の必要な値と32-byte session keyを検査してから実deployします。Secretsの中身はpreflightログに出しません。

## 同一originの配信

本番Workerは `/api/*` と `/internal/*` をWorker APIへ、他のパスをStatic Assetsへ振り分けます。未知のWebパスもAsset bindingへ渡し、APIの未知パスはWorkerのJSON 404を返します。OAuthの `WEB_ORIGIN` とcallback URIはWorkerの公開originに一致させ、`ENVIRONMENT=production` によりローカル開発ログインを無効にします。

開発認証は次のルートでセッションを作成します。Cookie はブラウザが保持し、状態変更APIには返された `csrf_token` を `X-CSRF-Token` として付けます。

```sh
curl -i -X POST http://127.0.0.1:8787/api/auth/dev \
  -H 'Origin: http://localhost:4321'
```

### Discord OAuth2

実OAuthを試す場合は Discord Developer Portal に `http://localhost:8787/api/auth/discord/callback` を登録し、`.dev.vars` に `DISCORD_CLIENT_ID`、`DISCORD_CLIENT_SECRET`、32-byte base64url の `SESSION_ENCRYPTION_KEY` を設定します。OAuth scope は `identify guilds` のみです。`state` cookie、CSRF用トークン、HttpOnly/SameSite cookie、production時のSecure/`__Host-`属性を使います。アクセストークンは AES-GCM で暗号化し、refresh token は保存しません。セッションはアクセストークン期限を越えないため、期限後は再ログインが必要です。

### Discord Activity

`/activity/` はDiscord内で起動した場合に Embedded App SDK を使い、起動元のguild/channelへ直接接続します。Activity内ではWotohaのログイン画面を使いません。Discord `identify` scopeで本人を確定し、既存の許可があれば `prompt=none` で認証します。初回だけDiscordの許可画面が出る場合があります。本人IDを安全に記録するにはDiscordが認めたID情報が必要なので、初回許可なしを保証することはできません。

設定:

- Developer PortalのActivityを有効にし、OAuth2 RedirectsにDiscord公式手順どおり `https://127.0.0.1` を登録します。これはActivityのSDK内認証が使うplaceholderで、Workerの通常OAuth callbackとは別です。
- `.dev.vars` またはCloudflare Worker secretsに、同じDiscord Applicationの `DISCORD_CLIENT_ID`、`DISCORD_CLIENT_SECRET`、`DISCORD_BOT_TOKEN`、既存の32-byte base64url `SESSION_ENCRYPTION_KEY` を設定します。Application IDはWorkerの `DISCORD_CLIENT_ID` とDeveloper PortalのActivityで一致させます。
- Activity URL Mappingは本番Web originを向けます。Activity page自体は `/activity/` です。
- Activityのアートワーク画像はDiscordの外部通信制限に合わせ、許可した音楽サービスの画像CDNから `/api/artwork` 経由でWorkerが取得します。転送はラスター画像のみ、最大5 MiBです。外部画像ホストごとのDeveloper Portal URL Mappingは不要です。

WorkerはDiscordから受け取った一時認証コードをサーバー側で交換し、Activityの実行instance・guild・channel・参加ユーザーをBot tokenで照合します。その後、ユーザーIDとguild IDを含むAES-GCM暗号化bearerを6時間発行します。トークンはブラウザメモリ上だけで使い、Discord access tokenやActivity tokenを保存・ログ出力しません。Activity tokenで読める情報と操作は起動guild内のルーム状態・キュー・プロフィール、およびキュー追加/skip/loop/shuffleに限定されます。操作時にはBot側でもそのDiscordユーザーがBotと同じVCにいることを再確認し、履歴・Replay・停止操作には使えません。

Discord SDKは有効な許可がなければ自身の許可UIを開きます。ユーザーが許可を取り消した場合はActivityを開き直して再試行できます。
Top listenersはWebにログインした人だけでなく、再生履歴にリクエスト者として記録された全ユーザーを再生回数順に表示します。Activityのルーム参加者とあわせ、`.dev.vars` に専用開発Botの `DISCORD_BOT_TOKEN` を設定すると、WorkerはDiscord APIからプロフィールを取得し、表示名とDiscord CDN画像URLを15分間D1にキャッシュします。Discord APIの短いレート制限応答は待機後に再試行します。ユーザーが対象guildから退出済みの場合や開発Botがguildにいない場合はDiscordのユーザー情報APIへフォールバックし、global name・username・アカウント画像を表示します。画像データは保存せず、ブラウザがDiscord CDNから直接読み込みます。本番ではCloudflare Worker secret `DISCORD_BOT_TOKEN` に本番Bot tokenを設定してください。APIが利用できない時はキャッシュ済みプロフィールまたはログインプロフィールを使います。

OAuth認証情報がない場合はローカル専用認証でAPIを検証できます。DiscordそのものとのOAuth接続をローカルで確認した結果とは区別してください。Discord所属サーバー一覧はWorker isolate内で最大30秒キャッシュし、リクエストごとにDiscordへ問い合わせません。

実OAuthの手動確認は `http://localhost:8787/api/auth/discord` を開き、Discordの同意後にcallbackへ戻ることを確認します。開始URLとcallbackのhostnameを一致させ、state cookieをcallbackにも送信できるようにしてください。テスト中は開発者ポータルに `http://localhost:8787/api/auth/discord/callback` を完全一致で登録してください。OAuth Client ID/Secretと32-byte base64urlのsession keyを `.dev.vars` に設定します。実Botを接続する場合も本番アプリとBot tokenを共有せず、開発用Discord Applicationをテストguildにのみ招待してください。

## Rust Bot との接続

Bot側の環境変数を設定してローカルWorkersへ接続します。

```text
WOTOHA_CLOUDFLARE_URL=http://127.0.0.1:8787
WOTOHA_CLOUDFLARE_BOT_TOKEN=<.dev.vars の INTERNAL_BOT_TOKEN と同じ値>
WOTOHA_CLOUDFLARE_SYNC_TARGET=local-dev
WOTOHA_CLOUDFLARE_ACK_OUTBOX=false
WOTOHA_DATA_DIR=<リポジトリ>/data
```

Botが別マシンなら `wrangler dev --local --ip 0.0.0.0` を使い、Bot側URLをそのマシンの到達可能なアドレスへ設定します。信頼できないネットワークではHTTPを直接公開せず、認証付きの開発用TLSトンネルを使ってください。Bot接続はオンプレから開始し、オンプレ側の公開ポートは要求しません。

同一マシンの実Bot接続には、開発Bot tokenを `.local-bot.env` の `LOCAL_DISCORD_BOT_TOKEN` に設定し、`npm run bot:local -- --check`、起動時は `npm run bot:local` を実行します。このrunnerはその専用開発tokenだけを `DISCORD_TOKEN` に渡し、本番tokenへのfallbackをしません。Workers接続先をlocalhostに固定し、同期先は `local-dev`、Outbox ACKは常に無効、Bot用データ・ログ・再接続状態は `.wrangler/local-bot-data` 以下へ分離します。開発Botのtokenが現在のプロセス環境に設定された `DISCORD_TOKEN` と一致する場合は起動を拒否します。テストguild以外へ開発Botを招待しないでください。

開発用Composeを本番Workerへのブリッジ検証に使う場合は、`.local-bot.env` に加えて `.secrets.production` も `--env-file` で指定してください。Composeは `INTERNAL_BOT_TOKEN` をブリッジ認証に使うため、ローカル用の値のまま本番Workerへ接続すると401になり、Activity操作とテレメトリー同期の両方が失敗します。本番秘密ファイルは最後に指定し、値をログやコマンド引数へ出さないでください。

### 1つのBot tokenを使うLinux開発コンテナ

本番と開発で同じDiscord Bot tokenを使う場合は、両方を同時起動しないでください。現行Botを停止してから、専用の開発イメージ・データvolumeで起動します。`.local-bot.env` には `LOCAL_DISCORD_BOT_TOKEN` と `.dev.vars` の `INTERNAL_BOT_TOKEN` を設定します。secret値はGitへ追加しません。

```sh
docker build --tag wotoha-rs:development --build-arg IMAGE_VERSION=local-development .
docker stop wotoha-wotoha-1
docker compose --env-file apps/worker/.local-bot.env \
  -f apps/worker/compose.dev-bot.yaml -p wotoha-development up -d
docker compose --env-file apps/worker/.local-bot.env \
  -f apps/worker/compose.dev-bot.yaml -p wotoha-development logs -f wotoha-dev
```

このComposeはLinuxのhost networkでlocalhostのWranglerへ接続し、Botデータは `wotoha-dev-data` に分離します。停止・ロールバック時は同じCompose指定で `down` してから `docker start wotoha-wotoha-1` を実行します。開発volumeを本番データとして流用せず、動作確認後に本番Composeへ必要な設定を移してください。

Botは起動時にGatewayから受け取った全guildへ初回snapshotを送信し、その後は状態変化時だけguild別WebSocketへ送ります。これにより再生中でないサーバーもWebの一覧へ反映されます。テレメトリーは25イベント以下で `/internal/telemetry/batch` へ送信します。ローカル確認では同期先を `local-dev` にし、`ACK_OUTBOX=false` を維持してください。同期済みチェックポイントはターゲット別で、共有Outboxを消費しません。Outbox削除は `ACK_OUTBOX=true` の明示設定時だけです。

通信障害、HTTP 408/429/5xxでは指数バックオフとジッターを使います。内部認証失敗では再試行を止めてデータを保持し、恒久的な4xxはイベントを分割して原因イベントをdead-letterへ隔離します。音声処理はWorker通信を待ちません。

## API

ログイン後のguild APIは、Discord所属guildとBotがD1に記録したguildの両方を確認します。操作はWeb側のセッション/CSRF検証に加え、Bot側で最新revisionとユーザーのVC状態を再確認します。

| Method | Path | 内容 |
|---|---|---|
| GET | `/api/auth/discord` | Discord OAuth開始 |
| GET | `/api/auth/discord/callback` | OAuth callback |
| POST | `/api/auth/dev` | ローカルのみの開発セッション |
| POST | `/api/auth/logout` | セッション失効、CSRF必須 |
| GET | `/api/me` | ログインユーザー |
| GET | `/api/me/recaps/{year}` | 全guildの履歴から集計した自分のPersonal Replay |
| GET | `/api/me/history` | 自分がリクエストした曲のカーソルページング履歴、最大100件 |
| GET | `/api/me/favorites` | 自分の保存済み楽曲一覧 |
| POST | `/api/me/favorites` | 楽曲をLikesへ保存、CSRF必須 |
| DELETE | `/api/me/favorites/{favorite_key}` | 自分のLikesから削除、CSRF必須 |
| GET | `/api/guilds` | Bot利用可能guildとの共通部分 |
| GET | `/api/activity/config` | Discord内Activity用の公開Application ID |
| POST | `/api/activity/session` | Activity認証コードをguild限定の短期トークンに交換 |
| GET | `/api/artwork?url=...` | Activity用の許可済み画像CDNから画像を中継 |
| GET | `/api/guilds/{guild_id}` | 状態snapshot |
| GET | `/api/guilds/{guild_id}/room-profiles?user_id=...` | 現在のVC参加者・再生リクエスターに限ったプロフィール画像と表示名 |
| GET | `/api/guilds/{guild_id}/playback` | 現在曲・接続状態 |
| GET | `/api/guilds/{guild_id}/queue` | キュー |
| POST | `/api/guilds/{guild_id}/queue` | URLをキューへ追加 |
| POST | `/api/guilds/{guild_id}/playback/skip` | Skip |
| POST | `/api/guilds/{guild_id}/playback/stop` | 停止・切断 |
| POST | `/api/guilds/{guild_id}/playback/loop` | 現在曲のLoop切替 |
| POST | `/api/guilds/{guild_id}/playback/shuffle` | キューのShuffle切替 |
| GET | `/api/guilds/{guild_id}/history` | カーソルページング履歴、最大100件。リクエスト者のDiscord CDNアバターURLを返し、リクエスト者IDは管理権限のあるユーザーに限って返す |
| GET | `/api/guilds/{guild_id}/recaps/{year}` | Server Recap |
| GET | `/api/guilds/{guild_id}/recaps/{year}/me` | 自分のMy Recapのみ |
| POST | `/internal/telemetry/batch` | Bot専用、最大25イベント |
| POST | `/internal/recaps/guild` | Bot専用Server Recap upsert |
| POST | `/internal/recaps/user` | Bot専用My Recap upsert |
| GET | `/internal/bot/ws?guild_id=...` | Bot専用WebSocket |
| GET | `/api/guilds/{guild_id}/ws` | guild参加者向けWebSocket |

Botの既存制御層が現時点で対応する追加・Skip・Stop・Loop・Shuffleを公開しています。キュー削除・並べ替え、曲検索、Pause/Resume、Seekの外部APIはありません。シーク要求をHTTP/WSで送る方法もありません。commandにはUUID `command_id`、`process_epoch`、状態 `revision` が必要です。同じcommand_idの再送はDOの7日間ledgerで冪等化され、結果が不明なtimeoutは自動再実行せず `command_uncertain` を返します。

### WebSocket

- Botから `/internal/bot/ws` に接続し、Bearer tokenで認証します。
- 接続直後に `hello {schema_version,guild_id,snapshot}` を受信します。
- Botから `snapshot {snapshot}` / `state {snapshot}`、操作完了時に `command_result` を送ります。
- snapshotの`voice_members`とcurrent/queue項目の`requester_id`はSnowflake文字列です。参加者IDはBot接続中のroom snapshotに限って保持し、切断時に消去します。プロフィールAPIはsnapshotにあるIDだけを受け付け、room参加者の新しいプロフィールをD1へ保存しません。
- DOはブラウザへ `snapshot`、`connection`、`command_result` を配信します。
- Bot向け操作は内部的に `command` で中継します。ブラウザWebSocketからのコマンド送信は拒否され、操作はCSRF付きHTTP APIから送ります。
- snapshotのrevisionは同じ `process_epoch` 内で単調増加します。Bot再起動でepochが変わればrevisionのリセットを許可し、古いsnapshotを現在状態に使いません。
- DOはSQLite-backed classとHibernation WebSocket APIを使います。Browser接続が切れた場合は最終snapshotを `stale` として返します。Seek commandは定義していません。

## D1と同期データ

マイグレーションは [`../../crates/wotoha-telemetry/migrations/d1`](../../crates/wotoha-telemetry/migrations/d1) にあります。

| Table | 用途 |
|---|---|
| `playback_history` | 再生単位。曲サービス固有ID、request/source URL、再生者、時間、終了理由、loop/計測精度 |
| `listening_history` | 再生ごと・ユーザーごとの集約聴取時間 |
| `guild_recaps` | Server Recap |
| `user_recaps` | guild単位の保存済みMy Recap（旧API） |
| `guild_settings` | Botが観測したguild |
| `sessions` | ハッシュ化したsession id、CSRF、暗号化OAuth access token |
| `guild_member_profiles` | Recapランキング用のDiscord表示名とCDN画像URLをguild単位でキャッシュ。room参加者のプロフィール解決では読み取りのみ |

`playback_history` のページングは `(guild_id, started_at_ms DESC, playback_id DESC)` の複合indexを使います。Personal Replayは `idx_listening_user` と `idx_playback_requester_time` で、セッション本人の聴取・リクエスト履歴を全guildから集計します。URLにindexは作りません。`payload_hash`とinsert triggerで同一ID・異なるpayloadを拒否します。再生行とlistener行はイベント単位のD1 batch transactionで確定します。

### 過去履歴のローカル同期

2026-12-10時点のオンプレSQLiteは再生649件、7guild、listening履歴11件、Outbox 649件です。旧Rustコンテナログから1件、稼働中開発BotのOutboxから12件を重複確認後に統合しました。旧コンテナログの1件は終了マーカーのない0ms interrupted記録です。開発Bot分の12件はD1にも反映済みで、追加listening記録11件も含みます。旧636件の再送時は新規0件・重複636件となる冪等性を確認済みです。ローカルD1は再生656件・listening18件で、差分7件は統合テスト用fixtureです。これらはローカル専用データです。

```sh
cd apps/worker
npm run db:migrate:local
```

Outbox JSONLを書き出す既存CLIは次の通りです。排出はOutboxを削除しません。

```sh
cd ../..
cargo run -p wotoha-telemetry --bin wotoha-telemetry -- export data/telemetry.sqlite3 /tmp/wotoha-events.jsonl
```

Botを `local-dev` targetで起動すると同期workerがAPIを通じて再送します。手動HTTP確認では `.dev.vars` のトークンをBearerとして `/internal/telemetry/batch` に最大25件ずつPOSTします。テスト用seedを重複させる必要はありません。

## URL保存

イベントにはnullableな `request_url` と `source_url` を持たせています。

- `request_url`: リクエスト者が指定した元ページURL。AutoMix等の自動追加・requester不明の場合はnull。
- `source_url`: 実際に解決したproviderの `TrackRequest.canonical_url`。prepared source/HLS/音声ストリームURLは使用しません。
- request URLとsource URLはそれぞれ独立にRust側でURLパーサーを通し、通信なしでHTTPS、認証情報なし、不要なtracker queryなしのページURLへ正規化します。
- YouTubeの`v`・`list`・`index`、Apple Musicの`i`、Vimeoの非公開ページhash、SoundCloudのset contextは保持します。Spotify等はサービス固有のshare tracker `si` を除き、意味のある不明パラメータを保持します。未認識hostでは `utm_*` 等の汎用trackerと秘密情報だけを除きます。
- token/signature/credential、期限付き配信query、CDN stream host、`.m3u8`・音声/動画ファイルURL、HTTP、userinfo付きURLは保存しません。不正/取得不可はnullです。
- 旧ログ由来の637件には正確なpage URLが残っていないため、曲名等から推測補完せずURLはnullのままです。開発Botから統合した12件は取得できたURL・artwork metadataを保持しています。

URLフィールドのDB変更はnullable列の追加だけです。旧Outbox eventはserde defaultでnullとして読み取れます。Workerは旧イベントhash形式も照合して、既存再生を改変せず再送を重複として扱います。

## Recap

Rust `wotoha-telemetry` がローカルSQLiteの確定履歴からServer Recapとguild単位のMy Recapを生成します。WebのPersonal Replayは `/api/me/recaps/{year}` でD1の生履歴からログインユーザー本人のデータを全guild横断で集計し、アクティブな再生サーバーには依存しません。聴取回数の最多サーバーもguild ID単位で集計します。期間はUTC年、境界をまたぐ再生は開始時刻の年に帰属し、期間で分割しません。確定年は`is_final=true`、当年は途中集計です。ISRCがある場合だけサービス横断グループ化し、それ以外はsource+source_idの完全一致、識別子がなければ再生ごとに分けます。source URLが同一曲グループ内で一意に定まらない場合はnullです。

2026-12-10にローカルD1の649件からServer Recap 7件を再生成し、measured 1件とestimated 28件のloop replayを含む上位3 requesterランキング（algorithm v1.3.0）を保存しました。既存のMy Recap 21件のうち、今回listening履歴が追加された2 guild-user組合せも再生成しました。過去ログ期間にはVC在室記録がないため、聴取統計が利用できるのは2026-12-10以降の計測分です。

```sh
cd <repository-root>
cargo run -p wotoha-telemetry --bin wotoha-telemetry -- recap-guild data/telemetry.sqlite3 <GUILD_ID> 2026 > /tmp/server-recap.json
cd apps/worker
npm run recap:publish -- guild /tmp/server-recap.json

# user_idは当人のRecap用。listeningデータがない期間はtotalをnullにする。
cd <repository-root>
cargo run -p wotoha-telemetry --bin wotoha-telemetry -- recap-user data/telemetry.sqlite3 <GUILD_ID> <USER_ID> 2026 > /tmp/user-recap.json
cd apps/worker
npm run recap:publish -- user /tmp/user-recap.json
```

`recap:publish` は127.0.0.1上のlocal Wranglerだけを許可します。保存後、Server Recapはguild member、旧guild単位My Recapは同じguildの本人sessionに限定して取得します。Personal Replay APIはセッションのDiscord user IDだけで抽出し、サーバーをまたいで聴取・リクエスト統計を集約します。過去ログはリクエスト者しかなく、聴取者・聴取時間として推定しません。requester統計とlistening統計は分離し、聴取データがない場合は `available=false`、`total_listened_ms=null`、取得可能開始日時を含めます。

Server Recapの `top_listeners` は `listening_history` の実測記録のみ、`top_requesters` は `playback_history.requested_by` の集計として別に返します。WebのTop listenersパネルは、再生回数合計の上位3人を `Plays` として表示します。`play_count` にはrequesterが紐付く通常再生と `loop` の実測再開、`loop_heuristic` の推定再開を含み、内訳は `request_count` / `measured_loop_play_count` / `estimated_loop_play_count` で区別します。`loop_heuristic` は過去ログからの推定で、実測値とは区別します。旧ログのリクエスト者を実際の聴取者・聴取時間として扱いません。プロフィール画像は保存済みの有効なDiscord sessionがある場合に実アバターを使い、ない場合はDiscordの既定アバターを表示します。

## API検証とテスト

```sh
cd apps/worker
npm run typecheck
WOTOHA_TEST_BASE_URL=http://127.0.0.1:8787 npx -y node@22 --test tests/backend.integration.test.mjs

cd ../..
OPUS_LIB_DIR=/tmp/wotoha-review-opus.OAIacq cargo test --workspace
```

ローカル統合テストは開発認証、内部API拒否、event insert/idempotency/conflict、URL検証と履歴出力、guild認可経路、Recap保存/本人取得、Bot/browser WebSocket、command転送/再送を確認します。Discord OAuthの実サービス通信は開発者アプリ認証情報なしでは確認できません。RustのCloudflare通信コードはコンパイルとユニット/ワークスペーステストで検証し、運用中Discord Botとの二重接続・再生操作は行いません。

## 無料枠試算

2026-12-09に確認したCloudflare公式上限は、Workers Freeが100,000 request/day・10ms CPU/request、D1 Freeが5,000,000 row reads/day・100,000 row writes/day・1 DB 500 MB・account合計5 GB、SQLite-backed Durable Objectsが100,000 request/day・13,000 GB-s/dayです。DOはアイドル中のduration課金を避けるためHibernation WebSocket APIを使用します。上限超過は当日の該当D1/DO処理を止め得ますが、Bot再生はCloudflare通信を待たず、未同期データはOutboxに残ります。[Workers limits](https://developers.cloudflare.com/workers/platform/limits/)、[D1 pricing](https://developers.cloudflare.com/d1/platform/pricing/)、[D1 limits](https://developers.cloudflare.com/d1/platform/limits/)、[Durable Objects pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/)、[DO WebSocket hibernation](https://developers.cloudflare.com/durable-objects/best-practices/websockets/)。

変数は日次guild数 `S`、guildごとの再生数 `P`、平均聴取者 `L` とします。現在のindexはplayback table+primary key+guild cursorで1再生あたり約3 D1 row writes、listening table+user indexで1聴取者あたり約2 writesです。したがって概算は `S × P × (3 + 2L)` row writes/dayです。

| 例（7 guild） | 再生数/日 | 平均聴取者 | D1書き込み行/日 | 100,000上限 |
|---|---:|---:|---:|---:|
| 小 | 70（各10） | 2 | 2,380 | 2.38% |
| 基準 | 700（各100） | 3 | 6,300 | 6.3% |
| 多 | 7,000（各1,000） | 5 | 91,000 | 91% |

基準例でWorker ingestは最大25イベント/HTTP requestなので28 request/day（100kの0.028%）に、ブラウザーAPI要求とWebSocket接続が加わります。1回のingest Worker invocationでは既存IDの検索1回、イベント別transaction batch最大25回、guild upsert batch1回で通常最大27 D1 query callsとなり、Freeの50 query calls/invocation内です。1回のbatchは再生row+最大200 listener rowを原子的に登録します。D1 readsは重複確認で概ね `S×P` 行以下、履歴ページはindexで最大要求件数分を読みます。Recap集計はオンプレSQLiteで行い、D1には生成JSONだけupsertします。

DO要求の目安は `Bot接続数 + Browser接続数 + incoming状態message数/20 + command/snapshot HTTP request数` です。20:1はCloudflareのincoming WebSocket message billing ratioです。基準例を700再生/日、1再生につき状態message4件と置くと、状態message分は140 request/day + Bot接続7回/日（browser/commands別）で、100k/dayを十分下回ります。ただし実イベント頻度・同時接続数は運用計測で置き換えてください。Idle Hibernation eligibleな時間はduration課金対象外です。オンプレBotの出向き接続自体はDO側で受信WebSocketになるため、CloudflareのDOから外向き接続する構成ではありません。

ローカルMiniflare D1で再生約638件を保存した時のSQLite data fileは数百KiBでした。これはローカルSQLite page allocationを含む観測値で、本番ストレージ量の実測とは同一視しません。容量計画の暫定値は、観測したplayback行+2 indexを約600 bytes/event、listener行+indexを約150 bytes/listenerと仮定します。基準例なら `(700×600 + 2,100×150) ≈ 735 KB/day`、約22 MB/月・268 MB/年で、500 MB/DBへ単純換算約1.8年です。150 bytes/listenerは少数ローカル行からの概算であり、本番Row MetricsとD1サイズを見て更新が必要です。DB単体上限が最初の容量制約になり得るため、保持期間/古い履歴の圧縮・削除方針は本番前に決めてください。

## Artwork URLの速度測定状況

旧ログ由来637件には実在アートワークURLがありませんが、今回統合した開発Botの12件では利用可能なURLを保持しています。外部画像サービスのP50/P95・TTFB・取得サイズ・成功率は今回測定していません。画像の取得確認は実在URLを使い、各サービス数件のHTTPS HEAD/GETを低頻度で行ってください。画像データの保存・変換・キャッシュは実装していません。

## 未解決事項

- OAuthを実際のDiscord Developer Applicationで確認するにはローカル用Client ID/Secretが必要です。
- listening履歴は導入前期間について存在しません。精密なpause/seek/buffering時間計測も未対応です。
- 個人データの保持期間、削除要求/オプトアウトUI、古いD1履歴の削除方針は別途決定が必要です。
- BotがguildからuninstallされたことをD1へ確定反映するイベントはまだなく、`guild_settings`はBotが過去に観測した記録です。操作APIでは現在のBot WebSocket接続状態とBot側のVC・revision再検証が必要です。
- 本番Worker/Durable Objectには未接続・未デプロイです。Cloudflare D1 databaseとschemaは作成済みですが、履歴データは未投入です。無料枠の試算は変数ベースであり、本番メトリクスの実測ではありません。
