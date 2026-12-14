# 再生データ収集基盤

`wotoha-telemetry` は、音葉の再生イベントとVC参加者に基づく聴取相当時間を収集し、ローカルSQLiteのOutboxへ保存するWorkspace crateです。音声処理はメモリ上の再生状態を正本とし、SQLiteへの書き込みは専用スレッドに渡します。ローカルWorkers/D1/DOとの接続方法は [`apps/worker/README.md`](../../apps/worker/README.md) を参照してください。本番デプロイは行いません。

## 既存コードの調査結果

- 曲の再生開始は `PlaybackCoordinator::play_request` がVoice runtimeから受理結果を受け取った後、AutoMixは実際のデッキ引き継ぎ時点で記録します。準備しただけの曲は記録しません。
- 再生終了はruntimeの `TrackEnded` / `TrackErrored`、Skip、Bot切断、AutoMix引き継ぎ、プロセス終了から取得します。
- DiscordのVoice State UpdateはSerenityキャッシュを参照してVoice indexを更新します。サーバー内の在室ユーザーを追跡し、同じBot VCにいるユーザーだけを対象にします。
- 再生キューの `TrackRequest` がprovider/canonical key、リクエストURL、メタデータを持ちます。実音源とリクエスト元は別々に抽出し、音源URLや署名クエリは保存しません。
- 既存runtimeにはユーザー操作としてのPause/ResumeやSeekに対応する履歴イベントがありません。AutoMixの準備中デッキと実再生中デッキは区別できます。
- 過去ログには再生開始・終了・一部の `/play` 成功者が残っていますが、VC参加履歴や正確な音源長・ISRCはありません。

## イベントと計測

終了した論理再生ごとに `schema_version: 1` の `playback.ended` を生成します。イベント型は `src/lib.rs` の `PlaybackEvent` です。Discord Snowflakeは精度を落とさない文字列で保持します。取得できないサービス固有情報は `null` にします。

- `source` / `source_id`: 実際の音声取得元
- `request_source` / `request_source_id`: ユーザーが指定したURLのサービス
- `request_url`: リクエスト者が指定した元ページURL。requester不明・AutoMix等ではnull
- `source_url`: 実際のproviderの永続的なページURL。stream/HLS/CDN URLは含めない
- `requested_by`: 手動リクエストのDiscordユーザーID。自動再生ではnull
- `end_reason`: `completed`, `skipped`, `stopped`, `disconnected`, `error`, `replaced`, `interrupted`, `unknown`
- `enqueue_type`: `manual`, `loop`, `restore`, `legacy_unknown`, `loop_heuristic` など。ライブの `loop` はループによる再開始1回を示します。
- `played_ms_quality`: ライブ計測は `runtime_active_monotonic`、過去ログ由来は `legacy_estimate`

ライブの `played_ms` は、runtimeが再生を受理してから終了処理までの単調増加時計の経過時間です。メディア位置の差分ではありません。現在のコードからPause/Seekの状態遷移や音声underflowを取得できないため、これらの停止区間を厳密には除外できず、バッファ待ちが含まれる場合があります。この制約を `played_ms_quality` で識別します。将来runtimeに実出力フレーム数とPause/Seekイベントが追加されたら計測元を差し替えます。

VC聴取相当時間は再生開始・終了とVoice State Updateごとに現在のユーザー集合へ加算します。Botアカウント、Botと別のVCにいるユーザー、サーバーdeafまたはself-deafのユーザーは対象外です。自己ミュート・サーバーミュートはマイク入力を示す状態で聴取可否を示さないため除外しません。プロフィールやメッセージ内容は保存しません。

AutoMixで同時に有効な曲が複数ある区間は、在室ユーザーごとの経過時間を有効曲数で均等に分配し、全曲の `listened_ms` 合計が重複区間の実時間を超えないようにします。フェーダーゲインによる寄与率ではないため、各曲を聴いた音量の精密な推定ではありません。曲ごとの `played_ms` はその曲が有効デッキとして再生されていた時間です。

URLはRustの `url` parserでネットワーク通信なしに正規化します。YouTubeの `v`/playlist `list`/`index`、Apple Musicの `i`、Vimeoの非公開ページhash、SoundCloudのset contextを残し、汎用 `utm_*` や認識済みservice trackerを削除します。userinfo、token/signature/credential、CDN stream host、期限付きmedia file URL、HTTP URLはnull扱いにします。未知hostは汎用trackerと秘密情報以外のqueryを保持します。正規化は冪等です。実音源ページは `TrackRequest.canonical_url`、ストリームURLは `PreparedSource` に分け、後者を履歴へ保存しません。

Recapの年・月は `started_at_ms` が属する期間へ1再生を帰属させます。期間をまたぐ再生も分割しないため、境界をまたぐ曲の聴取時間は開始時刻側の期間へ全量計上します。

## ローカル保存と障害時の動作

アプリは `WOTOHA_DATA_DIR/telemetry.sqlite3` に保存します。未指定時は `/wotoha/telemetry.sqlite3` です。Docker Composeの既定データマウントは `./data:/wotoha` です。DBはWAL/NORMAL同期を使用し、イベント・Outbox・聴取行をSQLiteトランザクションで登録します。

テレメトリーの呼び出し側は有界キューへ `try_send` するため、SQLite I/O待ちを音声スレッドで行いません。通常キュー2,048件とoverflow 4,096件を上限とし、古いチェックポイントはまとめます。障害または極端な飽和時はテレメトリーをログに記録して破棄し、再生を止めません。

再生中状態は30秒ごと、および参加者変化時に低頻度でチェックポイント保存します。起動時に残った状態は `interrupted` としてOutboxへ復元し、停止中の時間は再生時間に足しません。異常終了直前の最大約30秒分は最新チェックポイントに含まれず、復元記録が短くなる可能性があります。DBに到達する前のプロセス強制終了やディスク障害からの復旧は保証しません。

### CLI

```sh
# 過去ログを複数まとめて取り込み（同じ入力の再実行は冪等）
cargo run -p wotoha-telemetry -- import-legacy data/telemetry.sqlite3 /path/to/runtime.log /path/to/journal.jsonl

# SQLite Outboxから書き出したイベントJSONLを統合（同じ内容の再実行は冪等）
cargo run -p wotoha-telemetry -- import-jsonl data/telemetry.sqlite3 /path/to/events.jsonl

# OutboxをJSONLへ排出。排出後もローカル行は保持する
cargo run -p wotoha-telemetry -- export data/telemetry.sqlite3 data/playbacks.jsonl

# 未送信イベント数を表示
cargo run -p wotoha-telemetry -- count data/telemetry.sqlite3
```

Rust Botに `WOTOHA_CLOUDFLARE_URL` と専用 `WOTOHA_CLOUDFLARE_BOT_TOKEN` を設定すると、Bot側Cloudflare bridgeがOutboxを25件ずつ送信します。target別checkpointで成功を記録し、既定では元Outboxを保持します。Cloudflare本番通信・デプロイはせず、ローカル確認は [`apps/worker/README.md`](../../apps/worker/README.md) のWrangler手順に従います。

## DB設計

D1向けSQLは [`migrations/d1`](migrations/d1)、ローカルDBは [`migrations/local`](migrations/local) にあります。再生履歴と聴取履歴を正規化し、曲マスターは設けません。Server RecapとMy Recapのオンプレ集計エンジンは `src/recap.rs` です。URL列はnullableで後方互換マイグレーションにより追加され、URL indexは作りません。

主なクエリと索引:

| クエリ | 索引・理由 |
|---|---|
| サーバーの期間内再生履歴・Server Recap | `idx_playback_guild_cursor(guild_id, started_at_ms DESC, playback_id DESC)` がguild/期間を絞り、同時刻のcursor順も支える。再生単位のPKが聴取行とのJoinに使われる。 |
| ユーザーの聴取履歴 | `idx_listening_user(user_id, playback_id)` がユーザーから再生IDを引く。再生行のPKで曲情報をJoinする。 |
| Outboxの送信順 | `idx_outbox_created(created_at_ms, event_id)` が送信対象の順序付けを支える。 |

両migrationをSQLiteで実行し、サーバー期間検索が `idx_playback_guild_cursor` を使い、ユーザー起点のJoinが `idx_listening_user` と playback index を使うことを `EXPLAIN QUERY PLAN` とローカルD1で確認しています。個人Recapをguild・期間で集計するクエリはguild索引から履歴を絞り、聴取表の複合PKでユーザーを照合できます。

個人削除・サーバー削除用のDB関数も用意しています。UI/コマンドのオプトアウト、削除要求の認可・監査、保持期限による自動削除は未実装です。

## 既存ログの取り込み結果

2026-12-10に旧Rustコンテナログと稼働BotのSQLite Outboxを調査して `data/telemetry.sqlite3` へ統合しました。このSQLiteスナップショットは668再生（7サーバー、2026-04-26〜2026-12-10）、`requested_by` あり632再生・13ユーザー、約1.07 MiBです。当時のローカルD1にも同じ668件があり、再生IDと `requested_by` は全件一致していました。D1のメディア情報はSQLiteからNULL項目のみ補完し、artist 652件、artwork_url 651件、source_url 668件でした。その後、Web連携のローカルD1に再生・聴取・Recap・お気に入り等の更新が加わりました。2026-12-14時点のローカルD1は703再生（7サーバー）・120聴取レコード・Server Recap 7件・My Recap 22件・お気に入り8件・guildプロフィール22件です。このローカルD1をWebデータの正本としてCloudflare production D1へ移行しました。Discordセッションは移行していません。旧SQLiteファイルは履歴の復元・Bot Outbox向けの別スナップショットであり、今回の本番D1移行元ではありません。

2026-12-10時点のSQLite再生履歴では、終了理由はcompleted 356、replaced 264、stopped 35、interrupted 3、skipped 6、disconnected 4です。追加種別はmanual 573（requesterあり569）、measured `loop` 16、estimated `loop_heuristic` 28、legacy_unknown 51です。過去ログの `legacy_unknown` 19件は、同一サーバー・同一音源IDの再生開始直前5秒以内に唯一の利用者による `/play` 成功があり、開始時刻もログと一致したため、その利用者を推定補完しました。残る36件（legacy_unknown 32件、manual 4件）は追加者を特定できるログがなく、`requested_by` はNULLのままです。推定補完した19件もログにURLが残っていないため、コマンド対象IDとの直接照合ではありません。SQLite履歴668件には稼働BotのOutbox31件を含みます。聴取履歴39行は過去ログ由来ではなく、Botの計測分です。旧コンテナログの未登録1件は終了マーカーがない0msのinterrupted記録として保持しています。ログのカバー範囲に欠落期間があるため、これを完全な再生履歴とは扱いません。importerはデバッグログとtracingログの重複を除き、近い時刻の成功イベントと `/play` 利用者を保守的に対応付けます。

旧Python版（2025年）とJava版（2026年初頭）の存在はVS Code履歴・起動履歴から確認できましたが、元の作業ディレクトリはなく、履歴からもファイル/DBへの再生ログ出力設定は見つかりませんでした。journaldの保持期間も旧版の稼働時期より後からです。旧Java/Python版について復元できる再生イベントは0件ですが、これは当時再生がなかったことを意味しません。

- 収集できた過去レコード数、ユーザー紐付け数、DB容量は作業完了報告に記載します。
- ログに残っていない期間は復元できません。
- 過去のVCイベントログは見つからず、listening履歴11件は2026-12-10以降の開発Bot計測です。それ以前の聴取者・聴取時間は復元できません。
- URLが伏字・省略されたログから、リクエスト元ID、曲長、ISRCを補いません。
- 過去の再生時間はログ開始・終了時刻差の推定値です。AutoMixの重なり、pause、seek、bufferingを分離できません。
- 過去のループ判定 `loop_heuristic` は、同一曲の短時間連続開始等から推定した値であり、正確なループ回数として扱えません。ライブの `loop` は正確なタグです。
- Server Recapの `top_requesters` は上位3人を `play_count`（requester付き再生行総数）で並べ、ライブの `loop` と過去ログ由来の `loop_heuristic` も再生回数へ含めます。`request_count` は従来どおりループ行を除いた件数、ループ内訳は実測・推定を分けて出力します。Top listeners UIはこのrequesterランキングを使い、実際のVC聴取者ランキングとは区別します。

## D1無料枠の概算

2026-12-09時点の公式[D1 Limits](https://developers.cloudflare.com/d1/platform/limits/)と[Pricing](https://developers.cloudflare.com/d1/platform/pricing/)では、Workers FreeアカウントのD1上限は1日5,000,000行読み取り、100,000行書き込み、1 DB 500 MB、アカウント合計5 GBです。インデックスも行読み書き量に影響します。日次上限超過後はUTC 00:00のリセットまでD1クエリが失敗しますが、音声再生はローカルの再生状態とOutboxで継続し、Cloudflareを待ちません。無料枠の制限はCloudflareのプラン更新により変わるため、実際に同期を開始する前に再確認してください。現在のWorker側試算は [`apps/worker/README.md`](../../apps/worker/README.md) に記載しています。

次の概算は、サーバー数を `S`、1サーバー当たり再生数/日を `P`、平均聴取人数を `L` とします。

- 再生テーブルは1曲につきデータ行+文字列主キー索引+サーバー時間索引で約3行書き込み。
- 聴取テーブルは1ユーザー行とユーザー索引で約2行書き込み。
- よって日次書込行数は `S × P × (3 + 2L)`。
- 1サーバー100再生/日、平均3人、7サーバーの例: 700再生、約6,300行/日、無料枠の約6.3%。
- 容量見積りの実測値、仮定、限界は [`apps/worker/README.md`](../../apps/worker/README.md) に記載しています。SQLiteローカルファイルの増加量を本番D1容量と同一視しません。
- 重複確認は最大25 ID単位です。履歴APIはindexed pageで最大100件を読み、Recap集計はオンプレSQLiteで行うため、D1で全履歴スキャンをしません。Recap表示では該当する1行を読みます。
- 古い履歴の保持・削除ポリシーを本番前に決め、CloudflareのRow MetricsとD1サイズで概算を更新してください。

音声再生はCloudflareの利用枠に依存しません。無料枠試算には変数、書き込み、容量前提があるため、詳細と制約はWorker READMEを参照してください。

## 検証

```sh
cargo test -p wotoha-telemetry
cargo test --workspace
```

テストはシリアライズ、Snowflake精度、AutoMix時間分配、メタデータ由来元とURL秘匿、ローカル/D1 migration、Recap query plans、Outbox再試行・削除、異常終了復元、過去ログの冪等取り込みを確認します。
