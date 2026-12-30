# linear-skills リポジトリの入口

ここではクラウド版 Linear とリポジトリの検査を結び付ける `linear-workflow` を開発します。ローカル台帳の操作には `aios-linear`、クラウドの課題の検索には `linear-cli` を使います。このリポジトリの `./linear-api --harness` は自動検査専用の読み取りコマンドです。

このリポジトリで `skills/linear-workflow/SKILL.md` を読むときは、編集や監査の対象として扱います。導入手順は実行しません。自動検査用の `harness` はこのリポジトリでも使用します。実行方法は下の「進め方」を参照してください。

作業の前に [DESIGN.md](DESIGN.md) を読む。要求、根幹の問題、作ったもの、失敗の記録が書いてある。要求の基準はユーザーの発言で、DESIGN.md とスキル本文はそこから導いた設計。設計の維持を新しい要求に昇格させない。

配布物は [skills/linear-workflow/SKILL.md](skills/linear-workflow/SKILL.md) と `skills/linear-workflow/harness` の2つ。**ここにファイルを増やす変更は、理由を DESIGN.md に書いてから行う。** 最小のファイル数が要求で、受入が検査している。

現在地は、セッションの開始時に渡る（`skills/linear-workflow/harness status` でも出る）。**この入口と DESIGN.md に、進捗や状態の写しを作らない。** 写しは片方だけ古くなる（2026-11-06 に実際にそうなった）。

直すのは型か機構。規則文を足して直したことにしない。使っていない間に、観測で代用する装置を作らない。検証用のProject、採点表、判定書、指紋の類を増やさない。試行するなら、使い捨てで、終わったら残さない。やり方と落とし穴は DESIGN.md の「試行のやり方」。

以前の3つのスキルと共通設定は、ほかのリポジトリにも影響したため、2026年10月14日に撤去されました。当時の検査結果を現在の合格判定に使わないでください。

## 進め方
- Linearプロジェクト: https://linear.app/matsunai/project/linear-skills-メタハーネス-f87a91fbda72
- Linearの叩き方: `./linear-api --harness`（GraphQLのJSONを標準入力で渡す）
- 受入: `skills/linear-workflow/harness accept`（出力は Issue ID ごとの緑・赤）
- モジュール: skills/linear-workflow = 配布物、. = つなぎ
- 確認が要る: Issueの削除、ほかの Linear Project への書き込み、スキルの導入（`~/.claude/skills`・`~/.codex/skills`・ほかのリポジトリへの配置）、ほかのリポジトリと `~/.claude`・`~/.codex` への操作
