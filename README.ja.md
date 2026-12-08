# siDeroStat

英語版（正本）: [README.md](README.md)

siDeroStat は、2台の Apple シリコン搭載 Mac を Thunderbolt で接続し、2ノードの推論環境として
利用するためのソフトウェアです。接続の準備状態に応じて、単独稼働と分散稼働を切り替えます。
DS4 推論サービス（DwarfStar）を基盤とし、推論サービス・モデル・認証情報はローカルに保持します。

> [!NOTE]
> 分散推論には検証済みの DeepSeek V4 Flash プロファイルを使用します。0.4.2 では単独動作向けに
> Qwen4-35B-A3B routed Q4 の設定にも対応します。[運用ガイド](docs/operations.ja.md#qwen4-の単独動作)を参照してください。
> リリースで明示されていない他のモデルには対応していません。

> [!NOTE]
> 対応する構成は、Thunderbolt ネットワークで接続した2台の Mac だけです。3台以上の構成には対応していません。

## バージョン 0.4.2（build 42）

- Solo／Paired Standalone で Qwen4-35B-A3B-Q4_K-Routed-BF16 を使用できます。専用の実行ファイル、
  作業ディレクトリ、検証済みモデル manifest を設定し、既存の DeepSeek 分散推論の実行ファイルと
  Metal カーネルを保持します。この設定では MTP は有効にしません。
- メニューアイコンは Distributed の LP／TP ともに上下が緑、Paired Standalone は上が緑・下が黄になります。
- 2台の実機で build・署名、両単独状態での Qwen4 推論、DeepSeek TP への自動復帰、
  両ノードの公開 API からの推論を確認しました。

設定・検証・ロールバックの詳細は[リリースノート（英語）](docs/releases/v0.4.2.md)を参照してください。

## 主な機能

- 相手の Mac が利用できない場合は、各 Mac を単独で稼働させる
- 2台の接続状態と認証状態を確認する
- 両方の Mac の準備が整うと分散稼働へ移行する
- 接続または相手の Mac に問題がある場合は単独稼働へ戻る
- メニューバーから接続モードを選択する: `Automatic`（自動）は接続状態に従い、
  `ForcedStandalone`（強制単独）は相手が見えていてもこの Mac を単独に保つ
- Thunderbolt 接続上で Mac 間 tensor parallelism（TP）を実行する（両方の Mac とモデルが対応する場合）。
  TP は接続モード・peer プロトコル交渉・upstream capability で gate され、非対応 peer では起動しない
- 任意の Web Search Bridge（SearXNG 基盤）を提供する。検索は既定でオフ、外部アクセスは
  opt-in、推論サービスの通常の要求待ち行列を迂回しない
- メニューバーから管理対象の推論サービスを起動、停止、再起動する
- メニューバーのモニターと通知で、動作状態、準備状態、推論の進行状況を表示する
- 推論本文や認証情報を通知・診断出力へ記録しない

## 対応する動作状態

| 状態 | 意味 |
|---|---|
| `Solo Standalone` | この Mac だけで推論を提供しています。 |
| `Paired Standalone` | 2台の接続と認証は完了していますが、分散稼働の準備中です。 |
| `Distributed (layer-parallel)` | 2台が協力して1つの推論を処理しています。 |
| `Distributed (tensor-parallel)` | 両 TP child の RDMA 接続と生成 warm-up が完了しています。 |

接続モード（`Automatic` / `ForcedStandalone`）はこれらの動作状態とは独立です。
`ForcedStandalone` は相手が見えていても単独稼働を維持し、`Automatic` は接続状態に従います。

`MXFP4` はモデルの量子化情報です。`DSpark` は投機実行のサポート情報です。これらは動作状態や
トポロジーの名称ではなく、モデルに属する詳細情報です。

## 必要なもの

- 対応する macOS を搭載した Apple シリコン Mac 2台
- Thunderbolt ケーブルと、両方の Mac で有効にした Thunderbolt ネットワーク
- 承認済みの取得元から用意した、対応する推論サービスとモデル

## インストール

両方の Mac に同じ `Siderostat-0.4.2-no-timestamp.pkg` を macOS の Installer で開いて導入し、管理者認証を完了します。
この package は正式な `Siderostat.app` bundle を導入します。対象 Mac では `cargo xtask install` を実行しないでください。

旧来の source 導入が残っている場合は、package を開く前にその source checkout から `cargo xtask uninstall` を一度実行します。
設定、secret、モデル、実行状態、cache は保持されます。

公開パッケージは Developer ID 署名付きですが、公証・secure timestamp はありません。
`distribution_ready=false` の手動導入用成果物です。

package は確認済み source リビジョンから、[導入ガイドのビルド手順](docs/installation.ja.md#ビルドとインストール)に従って作成し、同じ file をもう一方の Mac へコピーします。

両方の Mac が通常の単独稼働状態になってから Thunderbolt ケーブルを接続してください。

詳細な手順は[導入ガイド](docs/installation.ja.md)を参照してください。

## siDeroStat の利用

利用するアプリケーションには、次のローカル OpenAI 互換エンドポイントを設定します。

```text
http://127.0.0.1:18080/v1
```

メニューバーのモニターで現在の状態と進行状況を確認できます。起動中や状態の切り替え中は、要求が HTTP 503 または HTTP 504 で
一時的に失敗することがあります。siDeroStat は失敗した要求を再実行しないため、安全に再試行できるかは利用するアプリケーション側で判断してください。

`/v1/chat/completions` と `/v1/completions` の非圧縮ストリームが中断した場合、`[DONE]` のない
SSE `error` イベントを返すことがあります。クライアントはエラーまたは完了マーカーの欠落を失敗として扱ってください。
SSEイベントは1件あたり最大1 MiBです。クライアントとの接続自体が失われた場合はエラーの到達を保証できず、
圧縮ストリームは通信エラーとして終了します。

runtimeの停止中は、要求・操作の完了待ち、子プロセスの回収中、停止失敗をメニューバーに表示できます。
短い段階は監視間隔の間に終了することがあります。runtimeに接続できない場合は `offline` と表示し、
子プロセスの停止完了を意味しません。
サービスの停止時は、処理中のproxy要求を中断してから所有する子プロセスを回収します。同梱サービスの
停止期限として600秒を指定していますが、実機のmacOSでは両機とも60秒と表示されました。
停滞した操作や変更されたtimeoutによっては実際の期限を超えることがあります。
旧版から更新する際は、その版の停止期限が適用されるため、先に処理中の要求を終了してください。
要求がなくても子プロセスの停止が旧期限を超える場合があります。

### 接続モード

メニューバーから接続モードを選択できます。

- `Automatic`（自動）— 接続状態に従います。peer の準備が整うと分散稼働へ移行し、
  利用できなくなると単独稼働へ戻ります。既定値です。
- `ForcedStandalone`（強制単独）— 相手が見えていてもこの Mac を単独に保ちます。
  このモード中は TP・pairing・promotion を開始せず、選択は再起動後も維持されます。

選択したモードは operation-policy API 経由でクラスタに適用されます（表示専用ではありません）。
ポリシー変更の進行中は、メニューに保留中のジョブと busy 理由を表示します。

### DS4 マネージャー

DS4 の source・model・activation を管理する画面は v0.4.2 に含まれません。
v0.5.0 以降に再検討します。

### Web Search Bridge

Responses API 用の任意の Web Search Bridge（SearXNG 基盤）を提供します。既定でオフ、
外部アクセスは opt-in、SearXNG は自動インストール・起動しません。検索には上限があり、
推論サービスの通常の要求待ち行列を迂回しません。Bridge の状態と SearXNG の health は
モニターに表示されます。

## 制限事項

- 対応する Mac は2台だけです。
- Mac とモデルの構成は、ソースリビジョンで定められた互換性条件を満たす必要があります。
- 動作状態の切り替え中や推論サービスの起動中は、短い中断が発生することがあります。
- 自動的な縮退復旧は既定で無効です。有効にした場合も、復旧回数に上限があり、推論サービスの通常の要求待ち行列を迂回しません。
- Mac 間 tensor parallelism は通常の起動・復帰経路を使い、role artifact、RDMA capability、
  child の接続、HTTP 準備、生成 warm-up を確認します。build 42 は2台の実機でも Qwen4 の単独推論と
  DeepSeek V4.1 Flash 1017 Q2 TP への自動復帰を確認しました。これは検証した構成の結果であり、
  他のモデルやハードウェア構成では別途受入確認が必要です。[リリースノート（英語）](docs/releases/v0.4.2.md)と
  [TP の運用](docs/operations.ja.md#tensor-parallel-の運用)を参照してください。
- RDMA transport と distributed DSpark の最適化は再実装しません。TP は upstream の
  DS4 main 契約に従います。
- `serve --dry-run` は開発専用のクラスタリング確認であり、実推論を処理しません。

## エンドユーザー向け文書

- [導入ガイド](docs/installation.ja.md) · [English](docs/installation.md)
- [運用ガイド](docs/operations.ja.md) · [English](docs/operations.md)
- [V4.1 Flash 1017 Q2の設定とダウンロード](docs/tp-v41-1017-setup.ja.md)
- [トラブルシューティング](docs/troubleshooting.ja.md) · [English](docs/troubleshooting.md)
