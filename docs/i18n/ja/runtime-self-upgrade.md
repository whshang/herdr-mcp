# Runtime のアップグレード

*A/B でローカル runtime をアップグレードし、リモート開発を壊さない。*

herdr-mcp は公開接続プレーンとローカル runtime プレーンを分離します。

ChatGPT 側では、Edge の origin、OAuth identity、MCP URL は安定したままにすべきです。ワークステーション側では、herdr-mcp runtime をアップグレード・検証・切り替え・rollback できます。Connector を再接続する必要はありません。

```text
ChatGPT
  │ 安定した MCP/OAuth origin
  ▼
Cloudflare Edge
  │ 永続的なワークステーション WSS
  ▼
herdr-link
  │ active generation ポインタ
  ├───────────────┐
  ▼               ▼
runtime A       runtime B
127.0.0.1:8772 127.0.0.1:8773
```

## 解決する課題

分離しない場合、ローカルのアップグレードは公開経路、OAuth identity、実行中の tool call、ChatGPT セッションに同時に影響し得ます。

A/B デプロイは次を分離します。

- candidate runtime のビルド
- その runtime の検証
- 新しいトラフィックをそこへ送ること
- 以前の runtime の drain

## Runtime generation とは

generation とは、独立してアドレス指定できるローカル herdr-mcp runtime の 1 つです。

```text
generation A
  現在の stable runtime

generation B
  candidate runtime
```

`herdr-link` が active generation のポインタを所有します。Edge はローカルのポート変更を知る必要がありません。

したがって次のようになります。

```text
runtime の切り替え != Connector の切り替え
```

## DEV / PROD は generation 上の provenance プレーン

現在の runtime は、同じ generation の仕組みの上に明示的なソース開発プレーンを提供します。3 つ目の恒久的な runtime 環境を作るものではありません。

```text
PROD
  公開済み / 検証済みのインストール済み binary
  固定された recovery source

DEV
  source provenance を持つ repo/worktree build
  managed generation として activate
```

通常のソース dogfooding では次を使用します。

```bash
herdr-mcp dev status
herdr-mcp dev sync
herdr-mcp dev rollback
```

`dev sync` は、repo ビルドの DEV generation を activate する前に現在の PROD binary/checksum を固定し、server/Link の generation reconcile が完了した後にのみ切り替えを受け入れます。`dev rollback` は、ソースを再ビルドしたり「どの previous generation が安定だったか」を推測したりするのではなく、その固定された PROD source に戻ります。低レベルの `bin/herdr-runtime-generation ...` コマンドは実装/UAT 作業では引き続き有用ですが、ソース dogfooding における通常のメンテナ向け入口ではありません。

Runtime の DEV/PROD は、ブラウザ拡張の DEV/STANDALONE/STORE identity とは無関係です。

## A/B はプロセスマネージャではない

generation manager は任意のコマンドを起動するものではありません。推奨フローは次のとおりです。

1. candidate をビルドする
2. 新しい loopback endpoint で candidate を起動する
3. generation を登録する
4. health チェックと contract チェックを実行する
5. activate する
6. 観察する
7. 後で古い generation を削除する

プロセスの生成とトラフィックの activate は分離したままにします。

## CLI

```bash
bin/herdr-runtime-generation status

bin/herdr-runtime-generation register \
  --generation candidate-<id> \
  --endpoint http://127.0.0.1:8773/mcp \
  --runtime-version <version>

bin/herdr-runtime-generation activate --generation candidate-<id>

bin/herdr-runtime-generation rollback

bin/herdr-runtime-generation remove --generation candidate-<id>
```

アップグレードや rollback の前には、必ず `status` から始めてください。古いデプロイログから active な runtime を推測してはいけません。

lifecycle mutation では決して `launchctl submit` を使ってはいけません。推測された launchd job はコマンド終了後に replay される可能性があるため、破壊的な rollback/update が複数回実行され得ます。独立したプロセスから managed lifecycle コマンドを直接実行するか、`RunAtLoad=true` と `KeepAlive=false` を設定した明示的な one-shot plist を使用してください。

## Activation gate

candidate は検証を通過した後にのみ active になります。

1. endpoint に到達できる
2. health/discovery が動作する
3. 実際の `tools/list` が成功する
4. public tool contract が現在の contract epoch と一致する
5. 任意の runtime version チェックを通過する
6. 必要な場合、observation チェックが healthy なままである

現在の first-party DEV/PROD の public Edge contract は **epoch 8 / 19 actions**、ワークステーションの Runtime Execution Contract は **epoch 7 / 18 tools** です。直前の凍結された epoch 6・epoch 5・epoch 4 contract と凍結された epoch 2 catalog は、有界な rollback/compatibility ベースラインとしてのみ残ります。epoch 3 は historical only であり、public Edge の epoch 3 identity は非 DEV/PROD の有界なベースラインとして残ります。正確な build hash は Release の証拠であり、長期にわたるドキュメント上の事実ではありません。activation は現在の凍結された contract 定義に従います。

## Runtime のアップグレードと contract migration は別物

Runtime A/B が意味するのは次のことです。

> 公開 contract を維持したまま実装を置き換えること。

例を示します。

- filesystem の挙動を修正する
- snapshot fallback を改善する
- 実行の信頼性を改善する
- tools を変更せずに内部の relay 挙動を変更する

tool surface の変更は別物です。

```text
runtime implementation upgrade
    !=
public MCP contract migration
```

contract migration は ChatGPT の tool snapshot、Edge compatibility、Link の期待値に影響します。明示的な epoch migration プロセスが必要です。

### 1 つの epoch をまたぐ（N → N+1）

Release の選択は 2 つの独立した段階、discovery と admission から成ります。

**Discovery** は「このワークステーションが次にインストールすべき Release はどれか」を決めます。GitHub releases インデックスと、設定されたチャネル上の attestation 済み manifest を読み、各 manifest の `contract`、`state_schema`、`contract_migration`、`state_schema_migration` を使用します。この Runtime が受理できる最も高い Release を選択します。その Release を受理できない場合、引き続きその最も高い Release へ到達できる最初の attestation 済みホップを選択し、残りのホップを正確な `herdr-mcp update apply --manifest <url>` コマンドとして出力します。1 つのコマンドでインストールされるのは、そのホップのみです。最も高い Release へ到達できる attestation 済みホップが存在しない場合、discovery は拒否し、ローカルの contract epoch、ローカルの state schema、対象 Release を明示します。

**Admission** は、何かをダウンロードする前にその選択された manifest を検証します。公開済みのすべてのアップデータは admission を「完全一致」としてのみ実装しています。manifest の `contract` identity `{epoch, hash, tool_count}` が実行中 Runtime の contract identity と一致しなければ、`release manifest contract identity mismatch` で fail closed します。したがって公開済みの v1.0.x（epoch 4）は、どのチャネルでも epoch 5 の Release へ直接 update できず、その結果は拒否であって別の Release へのフォールバックではありません。

前方にちょうど 1 つの epoch をまたぐことは**計画機能**であり、公開済みのどのアップデータにもまだ実装されていません。実装されると、`runtime-manifest.json` 内で次のように宣言されます:

```json
"contract": { "epoch": 5, "hash": "sha256:<epoch-5>", "tool_count": 18 },
"contract_migration": {
  "from": { "epoch": 4, "hash": "sha256:<epoch-4>", "tool_count": 18 },
  "state_schema_from": 15
}
```

この宣言は manifest のバイト列の一部であり、（実装後は）既存の manifest digest に対する GitHub artifact attestation の対象に含まれます。

計画中の受理規則（`L` をローカルの contract identity、`M` を manifest の `contract` とします）:

1. `M == L` — 通常の同一 contract 更新。挙動は変わりません。
2. `M != L` — 次がすべて成り立つ場合のみ受理します。`M.epoch == L.epoch + 1`、`contract_migration` が存在し形式が正しい、`contract_migration.from` が `L` と完全に一致（epoch, hash, tool_count）、`contract_migration.state_schema_from` がローカルの state schema と一致、`manifest.state_schema` がローカルの state schema と一致。
3. それ以外は何もインストールする前に拒否し、ローカルと対象の epoch を明示したエラーを返します。複数 epoch のスキップ、より低い epoch、`from` の hash/tool_count 不一致、宣言の欠落または不正な形式、`contract_migration` 内の未知フィールドが該当します。

その他のゲートはすべて変更なく実行されます。manifest attestation、tag/source_ref identity、asset sha256、candidate probe、health をゲートにした activation、update fence、チャネル規則です。cross-epoch 更新では、ダウンロードした candidate は `L` ではなく対象 contract `M` に対して検証されます。

`update auto` は対話コマンドと同じ discovery と同じ admission チェックを使うため、まったく同じ規則で（計画上の）1 つの epoch をまたぐことができ、PROD + Stable 限定のままです。このプロトコルは state schema の移行を許可しません。schema 変更は引き続き明示的な major migration 経路です。

### v1.0.4 bridge は計画中で未公開

通常の v1.0.x → v1.1 経路は 2 段階です。まず `herdr-mcp update` で v1.0.4 epoch-4 bridge（contract identity が同一なので通常の同一 contract 更新）へ進み、次に `herdr-mcp update` で `contract_migration.from = epoch 4` を manifest で宣言した最初の v1.1 Release（予定は v1.1.0-rc.2）へ進みます。

v1.0.4 は**計画中で未公開**の bridge です。公開されるまではインストール可能な bridge がなく、v1.1.0-rc.1 は v1.0.x から到達できません。

v1.0.4 が公開されれば、公開済みの v1.0.0–v1.0.3 は通常の更新で到達できます。その `version` 出力は `contract epoch 2 / 18 tools` を含むレガシー互換行も印字するため、これらの公開済みアップデータが既に実行する candidate probe は bridge を受理します。フォアグラウンドの `herdr-mcp update` と macOS のバックグラウンドの stable scheduler（`update auto`）の両方がインストールします。手動インストールは不要です。

第 2 段階は、公開済みのどのアップデータにもまだ実装されていない、計画中の `contract_migration` 受理規則に依存します。v1.1.0-rc.1 は `contract_migration` を宣言しないため、それを宣言する最初の v1.1 Release（予定は v1.1.0-rc.2）だけが v1.0.4 bridge から受理されます。

### epoch をまたいだ後の rollback

`herdr-mcp rollback` は直前のインストール済み generation を再アクティブ化します（例: 1.1 → v1.0.4）。これは service rollback なのでプラットフォーム境界が重要です:

- macOS では、成功した install/activation が ready な service rollback（以前の service 定義と以前の generation）を記録し、`herdr-mcp rollback` がそれを再検証して再アクティブ化します;
- Windows では公開 `herdr-mcp service rollback` が `state.db`（`runtime_generations` と `service_rollbacks`）を唯一の信頼源（SSOT）として使用します。Linux は成功後の service rollback レコードを書き込みません（`herdr-mcp service rollback --restore-split` で Linux/Windows の明示的なトポロジ戻しを行います）。

両側とも state schema 15 なのでデータベースの復元は不要であり、更新後に書き込まれた durable state は巻き戻りません。依拠する前に実際の service/state を確認してください。

- `browser_dispatches.message_canonical_digest` は nullable な前向き追加列であり、番号付き migration ではありません。schema 15 の epoch 4 binary は同じデータベースを開き、この列を無視します。以前に書き込まれた行は `NULL` のままで raw のみで照合され、これは偽の canonical 一致ではなく fail-closed です。
- [PR #605](https://github.com/whshang/herdr-mcp/pull/605) がマージされた後、この修正を含むリリースでは、1.1 の再登録時に明示的な webchat-control の拒否が保持されるようになります。そのため epoch 4 への rollback で権限が広がることはなくなります。

## トラフィックの切り替え

activation はローカルのルーティングポインタを変更します。

```text
切り替え前
新規リクエスト → A

activate B

切り替え後
新規リクエスト → B
既存リクエスト → A は drain
```

望ましい結果は次のとおりです。

- persistent WSS は接続されたまま
- Edge URL は変わらない
- OAuth identity は変わらない
- すでに delivery された作業は二重実行されない

## Rollback

rollback は新しいリクエストを以前の known-good generation に戻します。

```bash
bin/herdr-runtime-generation status
bin/herdr-runtime-generation rollback
```

Runtime rollback はビジネス rollback ではありません。以前の runtime がすでに実行した Git の変更、ファイル、リモートサービス、Agent の副作用を巻き戻すものではありません。

## ローカル制御状態

generation の状態が保存するものは次のとおりです。

- generation specification
- desired active generation
- observed active generation
- previous/last-good generation
- activation observation

これはワークステーションの制御状態であり、リポジトリのソースではありません。bearer 資格情報も保存しません。

## Heartbeat と Edge の状態

ワークステーションの link は、heartbeat データを通じて active な runtime identity を報告します。

したがって Edge は次を観察できます。

```text
workstation online
active generation changed
runtime version changed
```

heartbeat の状態が収束するまでの短い遅延は、必ずしも activation の失敗を意味しません。ローカルの generation 状態と、その後の heartbeat 更新を確認してください。

## 推奨アップグレードフロー

```text
現在の状態を確認
  ↓
candidate をビルド
  ↓
candidate を起動
  ↓
generation を登録
  ↓
health と contract を検証
  ↓
activate
  ↓
実際の使用を観察
  ↓
後で古い generation を削除
```

いずれかの手順が失敗した場合の対応は次のとおりです。

- activation 前: candidate を修正する
- activation 後: rollback を評価する
- mutation の delivery が不確実: 先に確認し、盲目的に繰り返さない

## 既存 v0.4.8 から 1.0 へのワンコマンドアップグレード

通常の enrolled user が実行するのは 1 コマンドだけです。

```bash
herdr-mcp update
```

ユーザーが 1.0 binary を手動ダウンロードしたり、`update major-apply` を直接実行したり、Worker を作り直したり、device を再 pair したり、ChatGPT Connector を追加し直す必要はありません。immutable な v0.4.8 updater は、schema 5 / Runtime epoch 2 の identity を保つ v0.4.9 migration bridge を最初に発見します。bridge は元の update job の detached worker としてだけ動き、成功経路では v0.4.9 を production service として install しません。互換性のある schema 15 / Runtime Contract epoch 4 Runtime を download/attest し、正確な v0.4.8 service が source のまま qualified major migration を実行した後、新 Runtime が既存 Cloudflare Worker を in-place reconcile します。

Worker name と public origin は変わらず、Durable Objects、secrets、既知の optional binding、enrolled devices、OAuth issuer、Connector records を保持します。同じ update job の中で Cloudflare authorization が browser に開く場合があります。複数の accessible Cloudflare account に同名 Worker がある場合は fail-closed し、non-secret の `CLOUDFLARE_ACCOUNT_ID` で明示的に disambiguate できます。v0.4.8 foreground updater の bounded watch が先に終了しても、authorization 中の detached migration は継続するため、2 回目の update command は不要です。

migration 前には exact v0.4.8 binary と schema-5 database snapshot を N-1 rollback material として保存します。必要な場合の recovery command は `herdr-mcp update major-rollback` です。`update major-apply` は bridge 内部および maintainer recovery/UAT 用 primitive として残りますが、通常の v0.4.8 user の手順ではありません。

この 1 コマンドの経路は schema-5 の v0.4.8 → 1.0 境界だけを対象とします。計画中の v1.0.4 epoch-4 bridge は別の境界です。その未公開 Release が存在するようになれば、公開済みの v1.0.0–v1.0.3 はフォアグラウンドの `herdr-mcp update` と macOS のバックグラウンドの stable scheduler（`update auto`）でインストールします。前述の節を参照してください。

## `herdr-mcp update`

`herdr-mcp update` は generation の仕組みを使用します。

次のような用途に適しています。

- 同じ contract epoch 内の更新
- candidate の検証と制御された切り替え

次のための近道ではありません。

- public contract の変更
- Edge/OAuth の移行
- Domain/DNS の変更
- 無関係な Herdr daemon のアップグレード

これらは別々の Release プレーンです。

## Release プレーン

```text
Public Edge plane
Worker / Durable Object / OAuth / public MCP relay

Local runtime plane
herdr-link / runtime generation
```

これらを分離しておくと、Release の爆発半径（blast radius）を小さくできます。

## セキュリティルール

- candidate は loopback endpoint 上に留まらなければならない
- contract の不一致は active になれない
- delivery 済みの mutation は切り替えによって二重化されない
- 古い generation は削除前に drain する
- 資格情報は generation の状態の外に置く
- rollback の前後に実際の Git/Agent/サービスの状態を確認する
- contract migration と domain の mutation は通常の self-update 操作ではない

## アップグレード後：macOS のプロンプトと旧 Worker のメッセージ

1.1 への最初のアップデート時、およびそれ以降のすべてのアップデートで、運用担当は
次の 2 つに遭遇します。

**一度だけ表示される macOS「書類」アクセスのプロンプト。** runtime の更新は毎回
`runtime/generations/rust-<sha256>/` に新しい世代のバイナリを配置します。署名されて
いないバイナリは macOS 上で新しいプライバシー（TCC）ID になるため、新しい世代の
ために `~/Documents`、`~/Desktop`、`~/Downloads` へアクセスする最初の機会に一度だけ
確認されます：

```text
"herdr-mcp" would like to access files in your Documents folder.
```

**Allow** をクリックしてください。他に必要な操作はなく、その許可はその世代に対して
有効です。runtime の暗黙的な経路はこれらのフォルダに一切触れなくなりました。経路の
分類は純粋な字句比較であり（APFS は大文字小文字を区別しないため、比較も区別しません）、
プロジェクト探索や work-tailer の scope は保護フォルダを走査せずにスキップし、保護
された読み書き・Git メタデータ・コマンドは安定した broker
（`HERDR_MCP_TCC_BROKER=1`）、またはそのフォルダを既に所有している Herdr pane を
経由します。プロンプトに到達し得るのはシンボリックリンクのフォールバック解決だけで、
それは有界なので 1 つの応答が劣化するだけで制御経路を塞ぎません。したがって保留中の
プロンプトが無関係な制御リクエストを止めることはなくなりました。その保護フォルダを
実際に読む必要があるアクセスは、プロンプトに回答するまで待機し、`herdr-mcp doctor`
が最終状態を報告します。更新結果には `macos_documents_tcc_prompt` の通知も含まれる
ため、無人アップデートが制御プレーンの障害と誤認されることはありません。

**`v1.1.0-rc.8` 以前の updater は `ok: false` を返します。** それらの updater は
独立した fleet Worker のリリースを runtime の結果に連結していたため、Worker の認証
情報や reconcile に問題があると、runtime の更新がコミットされヘルスゲートも通過して
いても `ok: false` と `update_succeeded_worker_update_required` で終了しました。これは
想定された動作であり、アップグレードの失敗ではありません。`v1.1.0-rc.9` より前の
updater は、runtime だけを更新する場合でもその Worker ステップを試行することがあります
（例: 古い runtime から stable/preview チャネルで `update apply --manifest <新しい
manifest>`）。その試行は runtime に対して非致命的で、runtime は既に更新済みであり、
残るのは以下に示す独立した Worker リリース手順だけです。まず runtime を確認して
ください：

```bash
herdr-mcp --version
herdr-mcp update status
herdr-mcp doctor
```

`update status` は記録された runtime ジョブを `runtime_outcome` として分類するため、
記録された detail に旧 Worker の文言が残っていても、成功した runtime は成功として
報告されます。fleet Worker の更新は独立した明示的な運用担当の手順です：

```bash
herdr-mcp worker update
```

`v1.1.0-rc.9` 以降、`update apply` は runtime のみを更新します。Worker の遅れは致命的
でない `worker_update_required` 通知（`next_action: herdr-mcp worker update` 付き）と
なり、トップレベルの結果は `ok: true` のままです。

## アップグレード注記：tmux 書き込み既定無効と単一プロセス移行

### 動作変更：tmux 書き込みは既定で無効

1.5 以降、登録済み `terminals.tmux` エンドポイントへの `herdr_mcp.terminal.{run,send,keys,kill}` は**既定で無効**になります。明示的オプトインがない場合、すべての書き込みは `write_opt_in_required` で fail-closed 拒否され、機能要約では `unavailable`（`write_opt_in: false`）と報告されます。

既存の `config.json` で `terminals.tmux` を設定済みであり、管理対象ペインへの書き込みを許可する場合は、対象エイリアスを `terminals.tmux_write_opt_in` に明示追加してください：

```json
{
  "terminals": {
    "tmux": {
      "default": "/tmp/tmux-501/default"
    },
    "tmux_write_opt_in": [
      "default"
    ]
  }
}
```

### 単一プロセスサービス移行（macOS・Linux・Windows）

`herdr-mcp` は従来の 3〜4 分割バックグラウンドプロセス（server・Link・Herdr supervisor・watchdog）を 1 つの保護されたホストプロセス（`herdr-mcp host run`）へ統合する単一ホスト構成を提供しています（macOS TCC broker は `broker_retirement_state`: `retained_compatibility` として維持されます）。

**本番移行は必ずオーナーが独立したローカル端末から手動実行してください**。管理された `herdr_exec` セッション内からの実行（`HERDR_MCP_EXEC_ID` 検出時は拒否）および CI／無人エージェントによる自動実行は禁止されています。

macOS 移行コマンド（`crates/herdr-mcp/src/service_manager/macos/migrate.rs`）：

```bash
herdr-mcp host migrate --dry-run
herdr-mcp host migrate --execute
herdr-mcp host migrate --execute --force
herdr-mcp host migrate --execute --app
herdr-mcp host migrate --restore-bare
herdr-mcp host migrate --restore-split
```

Linux・Windows 明示トポロジロールバック（`crates/herdr-mcp/src/linux_service_manager/migration.rs`、`crates/herdr-mcp/src/windows_rollback.rs`）：

```bash
herdr-mcp service rollback
herdr-mcp service rollback --restore-split
```

各コマンドの動作：

- `herdr-mcp host migrate` / `herdr-mcp host migrate --dry-run`：読み取り専用の事前インベントリ確認（`preflight_ok`・`preflight_issues`）、LaunchAgent/TCC 状態、移行ジャーナル要約を表示し、サービス設定は変更しません。
- `herdr-mcp host migrate --execute`：ジャーナル付きの split→単一ホスト切替を実行します。対象 generation と単一ホスト plist をステージングし、split plist と forward archive をバックアップし、TCC 認可を確認（未認可時は `--force` 指定がない限り `tcc_authorization_required` で一時停止）したうえで、旧 Link/server/supervisor を終了証明付きで停止してから単一ホストを起動し、ヘルスと単一 Link を検証してコミットします。コミット前の失敗は自動で中止・split 復元され、`cutover_committed=true` 以降は自動復元しません。
- `herdr-mcp host migrate --execute --app`：macOS で `split_candidate_v1` または素の `single_host_v1` からローカル署名済み `~/Applications/Herdr MCP.app`（`single_host_app_v1`）へ明示的に切り替えます（`--execute` 必須、`--dry-run`・`--force`・`--restore-split` とは併用不可）。初回切替時は `authorization_required`（終了コード 2）で一時停止するため、`herdr-mcp permissions grant` で 1 回だけフルディスクアクセスを許可したうえで `herdr-mcp host migrate --execute --app` を再実行すると切替がコミットされ、以降の更新では同一ローカル署名 ID により TCC 認可が維持されます。
- `herdr-mcp host migrate --restore-bare`：macOS で `single_host_app_v1` から保存済みの App 導入前 bare `single_host_v1` 世代へ明示的に復元します（`--dry-run`・`--execute`・`--force`・`--app`・`--restore-split` と併用不可）。
- `herdr-mcp host migrate --restore-split`：コミット後の明示的な逆移行を実行します（`--dry-run`・`--execute`・`--force` とは併用不可）。独立した逆移行ジャーナル、forward archive、単一ホスト復旧バックアップを用いて単一ホストを停止し、split plist の復元とハッシュ・MCP・TCC・単一 Link を検証し、シークレットを含まない本番演習チェックリスト付きエビデンスを出力します。途中の失敗時は正確な単一ホスト状態に復旧します。TCC 境界を跨ぐ場合は保護フォルダの再認可が必要になることがあります。Linux と Windows では `host migrate` は非対応で、代わりに `herdr-mcp service rollback --restore-split` で明示的にトポロジを戻し、Windows では `state.db`（`runtime_generations` + `service_rollbacks`）に基づく公開 `herdr-mcp service rollback` も利用できます。
- Windows 実機移行の運用制約：`hc exec` / `hc run` で実行したコマンドはジョブオブジェクト（Job Object）内で動作するため、コマンド終了時に `install` が起動した子孫プロセスが終了させられます。Windows 実機で `install` を実行する際は `Win32_Process::Create`（例：`Invoke-CimMethod Win32_Process Create`）経由でジョブから切り離して起動してください。

## 受け入れ基準

A/B アップグレードの成功が証明するものは次のとおりです。

- candidate が healthy
- contract gate を通過
- active generation が変更された
- Edge heartbeat が収束した
- 新しいリクエストが candidate を使用する
- Connector/OAuth identity が安定したままだった
- 実際の MCP call が成功した
- 観察中も rollback 先が利用可能だった

関連:

- [Cloudflare Edge デプロイ](cloudflare-edge-deployment.md)
- [CLI リファレンス](cli-reference.md)
- [トラブルシューティング](troubleshooting.md)
- [アーキテクチャ](architecture.md)
