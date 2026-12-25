# disk-usage

Windows のどのフォルダ・ファイルが容量を使っているかを調べるツールです。GUI と CLI があります。
対象ファイルは変更も削除もしません。NAS などのネットワークドライブは対象外です。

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
disk-usage show f.scan.json --issues           # 保存した結果を表示
```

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

C: と F: の空きが少ないため、生成物は `D:\_build\disk-usage` に出ます（`.cargo/config.toml`）。
依存クレートも D: に置く場合は、`$env:CARGO_HOME = 'D:\_build\cargo-home'` を設定してからビルドします。
