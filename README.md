# disk-usage

Windows のどのフォルダ・ファイルが容量を使っているかを調べるツールです。GUI と CLI があります。
対象ファイルは変更も削除もしません。NAS などのネットワークドライブは対象外です。

## 入手

[Releases](https://github.com/kato-kyo/disk-usage/releases) から ZIP をダウンロードし、好きな場所に展開します。
インストールは不要です。対応環境は 64bit 版の Windows 10 / 11 です。

実行ファイルには署名がないため、初回起動時に SmartScreen やウイルス対策ソフトの確認が出ることがあります。

## 使い方

GUI は `disk-usage-gui.exe` を起動し、ドライブかフォルダを選んでボタンを押します。
「スキャン」は中まですべて、「直下のみ」はサブフォルダを開かずに調べます。
結果のツリーでフォルダを選ぶと、そこが次に調べる場所になります。

```powershell
disk-usage drives                              # ドライブ一覧と空き容量
disk-usage scan D:                             # D: 全体
disk-usage scan C:\Users --depth 3 --top 30    # 深さと件数を指定
disk-usage scan D: --shallow                   # 直下だけを調べる
disk-usage scan F: --skip-small                # 細かいファイルが多い場所をスキップ
disk-usage scan F: --exclude backup --json     # 名前で除外し、JSON で出力
disk-usage scan F: --save f.scan.json          # 保存
disk-usage show F: --cleanup                   # 整理の候補を表示
disk-usage show F:                             # 前回の結果を表示（スキャンしない）
disk-usage show f.scan.json --issues           # 保存した結果を表示
```

## 整理候補

一時ファイル、キャッシュ、作り直せるもの、ログ、Windows の設定で減らすものを、フォルダ名とファイル名から推定して示します。
1MB 以上のものだけが対象です。`Windows` と `Program Files` の中は、一部の決まった場所以外を候補にしません。
推定なので、消す前に中身を確認してください。このツールは削除を行いません。

## 前回の結果

スキャンの結果は `%LOCALAPPDATA%\disk-usage` に自動で保存します。GUI は起動時に最後の結果を、
ドライブを選んだときにそのドライブの前回の結果を表示し、いつのデータかも示します。
調べた場所ごとに最新の 1 件だけを残し、20 か所を超えると古いものから消します。
「直下のみ」の結果は保存しません。

保存するのは、フォルダ名、1MB 以上（`--keep-min`）のファイル名、サイズなどです。ファイルの中身は含みません。
Windows の DPAPI で暗号化するため、この PC の自分のアカウントでしか開けません。
保存しない設定と消去は、GUI の左下にあります。CLI では `scan --no-store` と `forget` です。
「保存…」と `--save` で書き出すファイルは、ほかの PC でも開けるように暗号化しません。

## 読み取り方式

| 方式 | 条件 | 内容 |
|---|---|---|
| `mft` | 管理者権限、NTFS のドライブ全体 | NTFS の管理表 (MFT) をまとめて読む |
| `walk` | なし | フォルダを順に列挙する。並列数は SSD が最大 8、HDD が 1、判別不能なら 2 |

`--mode auto`（既定）は、条件を満たせば `mft` を使い、それ以外は `walk` を使います。
どちらも低優先度 I/O で読みます。`--full-speed` を付けると通常の優先度になります。

HDD では `walk` はフォルダごとにシークが発生し、キャッシュに載っていないと数分かかることがあります。
ドライブ全体を調べるなら、管理者で `mft` を使うほうが向いています。

## 細かいファイルのスキップ（`--skip-small`、walk のみ）

- `node_modules`、`.git`、`WinSxS` などのフォルダを開きません（一覧は `src/scan.rs` の `SMALL_FILE_DIRS`）
- 1 つのフォルダで 2000 件読み、平均が 64KB 未満なら、そこで列挙を打ち切ります。
  打ち切る前に見つかったサブフォルダは調べます。まだ列挙していないサブフォルダは数えません
- サブフォルダが 256 個以上あるフォルダでは、等間隔に選んだ 16 個を先に調べます。平均が 64KB 未満で、
  1MB 以上のファイルも無ければ、残りのサブフォルダを開きません
- スキップした分は合計に含まれません。場所は `--issues` か GUI の「数えていない場所」で確認できます

## 数え方

- 「占有量」はディスク上の割り当て量、「見かけ」はファイルサイズです
- ハードリンクは 1 回だけ数えます（NTFS のみ）。どのパスに計上されるかは決まっていません
- ジャンクションとシンボリックリンクはたどりません
- 1MB 未満のファイルは個別に記録せず、フォルダごとの合計にまとめます（`--keep-min` で変更可）
- `walk` は代替データストリームを数えず、読めないフォルダも含まれません。
  そのため、管理者で `mft` を使うほうが、ドライブの使用量に近い値になります

## ビルド

```powershell
cargo build --release
cargo test
```

実行ファイルは `target\release` に出ます（`disk-usage.exe` と `disk-usage-gui.exe`）。
生成物は 1GB 近くになります。別のドライブに出すときは、`.cargo/config.toml` で `target-dir` を指定します。
必要なもの: Rust（edition 2024）と、Visual Studio の C++ ビルドツール。

## リリース

1. `Cargo.toml` の `version` を上げ、`cargo build` で `Cargo.lock` にも反映する
2. `CHANGELOG.md` に、そのバージョンの項目を書く
3. コミットして push し、同じバージョンのタグを push する（例: `git tag v0.2.0` のあと `git push origin v0.2.0`）

タグを push すると、GitHub Actions がテストとビルドを行い、ZIP を Releases に公開します。
