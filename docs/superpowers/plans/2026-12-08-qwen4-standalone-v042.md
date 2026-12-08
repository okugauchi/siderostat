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

### Task 2: Artifact と Mac Studio への適用

**Interfaces:** Task 1 の manifest CLI、Q4 config、0.4.2 App。

- [ ] version/build number と署名条件を固定し App/package を構築・検証。
- [ ] Mac Studio に新 config/manifest/App を準備し、既存 config と distributed 情報の保持を確認。
- [ ] 処理中要求ゼロを確認し管理サービスを停止、バックアップ後に更新。
- [ ] Qwen4 の Solo/Paired-Standalone と短い生成を確認。
- [ ] Automatic に戻し既存 DeepSeek TP の両ノード readiness を確認。
- [ ] 実機結果と rollback path を記録し完了報告。
