# Qwen4 Standalone v0.4.2 Implementation Plan

> **For agentic workers:** Use superpowers:executing-plans to implement this plan task-by-task.

**Goal:** Mac Studio の Solo/Paired-Standalone に Qwen4 routed Q4 を使い、既存 DeepSeek TP を維持する。

**Architecture:** Standalone に量子化 `q4` を追加する。省略可能な Standalone 専用 binary/working_directory 指定を追加し、分散実行ファイルと GPU コードを含む CWD を維持する。Standalone manifest のみを生成する xtask を追加し、既存 distributed manifest を変更しない。

**Tech Stack:** Rust / TOML schema v2 / existing manifest and argv builders / macOS bundle.

**Spec:** このチャットで承認された計画。Solo/Paired は Qwen4、TP は既存 DeepSeek、version 0.4.2。

## Global Constraints

- 現行 Q2/Q2-Q4/MXFP4 設定は互換維持。Q4 の distributed 対応は追加しない。
- MTP の新しい設定体系は追加しない。Qwen4 はまず通常生成を検証する。
- 実機 config/manifest/App はバックアップし、失敗時は既存構成へ戻す。
- secret、model、runtime state を repository/artifact に含めない。
- 0.x artifact は timestampなし・公証なしの手動検証用とする。

## Review Focus

- Q4 Standalone と既存 TP の executable/argv/digest が混在しない。
- manifest 生成が distributed 情報や既存出力を上書きしない。
- 量子化変更後も status/monitor に正しく反映される。
- 検証失敗時に稼働中 config を変更しない。
- 旧設定への復帰と既存 TP readiness を実機で確認する。

### Task 1: Q4 Standalone と manifest 作成経路

**Files:** src/config.rs, src/cluster/ds4_command.rs, xtask/src/manifest.rs, xtask/src/main.rs, Cargo manifests, release/operation docs.

**Interfaces:** `Quantization::Q4` / name `q4`; `ds4.standalone.binary` / `working_directory`（省略時は従来値を継承）; `cargo xtask standalone-manifest --config FILE --output NEW_FILE`.

- [x] 既存テストを baseline 実行。
- [x] Q4 parse/argv と distributed Q4 拒否の失敗テストを作成・実行。
- [x] Standalone manifest の生成と既存ファイル非上書きの失敗テストを作成・実行。
- [x] 必要最小限の実装、version 0.4.2、英日運用説明を追加。
- [x] fmt / clippy / workspace tests と独立レビューを完了し commit。

### Task 2: Artifact とコピー・引き継ぎ

**Interfaces:** Task 1 の manifest CLI、Q4 config、0.4.2 App。

- [x] version/build number と署名条件を固定し App/package を構築・検証。
- [x] Mac Studio に新 config/manifest と成果物をコピーし、稼働設定と distributed 情報を維持。
- [x] インストールはユーザーが実施する。管理サービス停止、App 置換、稼働設定反映は行わない。
- [x] コピー先と署名・checksum、設定候補と backup の場所を案内。
- [x] インストール後の Qwen4 Solo/Paired と既存 TP 復帰の確認手順を引き継ぐ。

### Task 3: Monitor アイコンの追加修正（Task 2 の再構築前に実行）

**Files:** monitor/src/tray.rs, docs/operations.md, docs/operations.ja.md, docs/releases/v0.4.2.md.

- [x] TP と Paired の描画不一致を実際の RGBA 出力テストで再現。
- [x] Distributed LP/TP/旧 alias は緑/緑＋接続線、Paired は緑/黄に修正。
- [x] Solo の緑/赤と offline の赤/赤を回帰確認。
- [x] 全体 gate と独立レビューを完了し、Task 2 の build 42 作成へ引き継ぐ。

### Task 4: ユーザー導入後の実機受入（追加承認済み・完了）

ユーザーが両ノードへ 0.4.2 build 42 を導入した後、稼働確認と Mac Studio の Qwen4 設定反映を追加で依頼した。Task 2 のコピーまでという範囲を、この依頼に基づいて拡張した。

- [x] 両 App の version/build・署名・成果物 hash と TP 公開 API の応答を確認。
- [x] 元設定を backup して Qwen4 設定を反映し、Solo／Paired Standalone で実推論を確認。
- [x] 一時的な自動 promotion 抑制を解除し、両ノードの TP Ready と公開 API 応答を確認。
- [x] TP の manifest・実行ファイル・CWD を維持し、英日 README・導入ガイドと release notes に結果を反映。

詳細な実機証跡はローカルの `build/acceptance/v042-build42/` に保存。ユーザー固有設定や runtime artifact は commit しない。
