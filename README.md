# zrsh

POSIX.1-2024 を目指す Rust 製シェル。現在は `spec/spec.md` v0.2 に基づく
**最初の実行スライス** まで実装済みです。

## ビルドと実行

```sh
cargo build --release
target/release/zrsh script.sh ARG...
target/release/zrsh -c 'echo "$0 $1"' name arg
target/release/zrsh -eu -o noglob script.sh  # POSIX sh と同じオプション（+e で解除）
echo 'echo hi' | target/release/zrsh -s ARG...  # 標準入力から読む
target/release/zrsh --parse-only script.sh   # パースだけ
target/release/zrsh --profile -c 'echo hi'   # プロファイルを stderr に出力
ZRSH_PROFILE=1 target/release/zrsh script.sh  # 環境変数でも有効
```

## プロファイラ

`--profile`（または `ZRSH_PROFILE=1`）で以下を stderr に出力します。

- parse / exec の所要時間（マイクロ秒）
- 実行したコマンド数、組み込み数、fork 数、展開回数、リダイレクト回数、制御構文数

パーサ単体のマイクロベンチ:

```sh
cargo run --release --example bench_parse 500
```

## ベンチマーク

`hyperfine` が必要です。`dash` は `PATH` または Nix store から自動検出し、
見つからない場合は比較から除外します。

```sh
benches/run.sh                 # 既定: warmup 2 / runs 20
benches/run.sh --runs 50 --warmup 5
```

比較対象: zrsh / dash / bash / zsh。測定項目は起動（`:`）、パースのみ
（`--parse-only` と `sh -n`）、組み込みループ、パイプライン、外部コマンドの
fork です。結果は `benches/results-*.md` に出力されます（git 管理外）。

30 runs の平均（参考値、環境依存）:

| 項目 | zrsh | dash | bash | zsh |
| --- | --- | --- | --- | --- |
| 起動 | 0.94 ms | 0.80 ms | 1.94 ms | 4.23 ms |
| パースのみ | 0.91 ms | 0.79 ms | 2.07 ms | 2.82 ms |
| 組み込みループ | 1.7 ms | 1.7 ms | 3.5 ms | 6.2 ms |
| パイプライン | 1.0 ms | 21.4 ms | 30.7 ms | 24.6 ms |
| 外部 fork | 26.5 ms | 25.4 ms | 31.5 ms | 37.0 ms |

組み込みループは dash と同じ速さになった。10 万回まわすループでは dash より約 1 割遅い（ユーザー空間の命令数で 1.05 倍）。起動と外部コマンドの fork も dash よりわずかに遅い。

## 実装済みの範囲

- トークナイズ + パース: 単純コマンド、パイプ、`&&` / `||`、`!`、グループ
  `( ... )`、`if`/`elif`/`else`、`while`、`until`、`for var in ...`、`case`（`a|b)`、`;;` / `;&`）、
  `name() { ... }` 関数、`{ ... }`、リダイレクト（`<`, `>`, `>>`, `<<`, `>&`, `<&`）、
  コメント、`${...}` / `$(...)` / `$((...))` を語内で保持
- 実行: 変数・位置パラメータ展開、コマンド置換、算術展開、フィールド分割、
  パス名展開、パイプ、リダイレクト（fd 0〜9 の複製・クローズを含む）、here-doc、制御構文、
  関数、動的スコープの `local`、サブシェル、短絡評価、複数語の `"$@"`
- 構造化エラー処理: `{ ... } catch [var] { ... } always { ... }`（隣接規則、
  本体での `set -u` / `pipefail` 強制、条件位置の非ゼロは「偽」、
  `catch` の連想配列 `cmd` / `status` / `file` / `line`、`always` は `exit`
  以外で実行）
- グロブ修飾子: `<glob>(条件; 操作)` — 条件 `file` / `dir` / `link` / `exec` /
  `fifo` / `socket` / `empty` / `readable` / `writable` / `owner:` /
  `size` / `age`（`!` / `&` / `|` / 括弧）、操作 `dotfiles` / `sort` /
  `take` / `nomatch: empty`
- 配列: `name=(...)` / `local name=(...)`、`${a[1]}` / `${a[2..5]}` /
  `${#a}` / `${a[@]}` / `${a[*]}`、連想配列 `([key]=val)` と
  `${m.keys}` / `${m.values}` / `${m[$k]}`、メソッド
  `push` / `pop` / `set` / `insert` / `remove` / `has`、`collect <var>`
- 組み込み: `:`, `true`, `false`, `echo`, `printf`, `cd`, `pwd`, `exit`,
  `return`, `break`, `continue`, `set`, `shift`, `export`（`-p` / `-n`）, `readonly`（`-p`）,
  `local`, `unset`（`-f`）, `read`, `collect`, `test`（`-a` / `-o` / 括弧）, `[`, `eval`, `type`, `getopts`,
  `command`（`-p` / `-v` / `-V`）, `trap`, `umask`, `times`, `wait`, `kill`（`-s` / `-l`）, `jobs`（`-l` / `-p`）, `fg`, `bg`, `ulimit`, `builtin`,
  `.`（PATH のみ探索）, `exec`（コマンド置換と、リダイレクトのみの永続化）, `alias` / `unalias`
- スクリプト・`eval`・`.`・コマンド置換は1行ずつ解析して実行する（前の行で定義した alias が次の行に効く。構文エラーより前の行は実行される）
- `set -e`, `set -u`, `set -f`, `set -x`, `set -a`, `set -C`（`>|` で上書き）, `set -n`, `set -m`, `set -o pipefail`
- 起動: POSIX `sh` の引数（`-c` / `-s` / `-aCefnuvx` / `-o name` / `+...` / `--` / `-`）、`$-`（`-s` 時の `s` を含む。dash と同じく `-c` の `c` は出さない）、起動時に `IFS` を既定値に、`PATH` 未設定なら既定値に、`PWD` と読み取り専用の `PPID` を設定する。`HOME` は設定しない。対話シェル（`-i`）は未対応で、端末からの起動は使い方を表示して終わる

## 既知の制限（仕様との差分）

仕様書の全範囲はまだ実装していません。以下は明示的に未対応／簡略化です。

- `trap` のシグナル処理はコマンドとコマンドの間で実行する（実行中の組み込みループの途中では割り込まない）
- ジョブ制御は対話モードなしで動く範囲に限る。非同期リスト（`cmd &`、パイプライン全体で1ジョブ）をジョブ表に載せ、ジョブ ID（`%n` / `%%` / `%+` / `%-` / `%string` / `%?string`）を `wait` / `kill` / `jobs` / `fg` / `bg` で受け付ける。`jobs` は dash と同じ書式（`[1] + Running`、`Done`、`Done(n)`、`Stopped`）で表示し、終了済みのジョブは表示後に表から消す。`set -m`（monitor）では各ジョブを専用のプロセスグループ（`setpgid`）で起動し、`fg` / `bg` が使える。標準入力が端末なら `fg` は端末の制御を渡して（`tcsetpgrp`）停止も待ち、シェルは `SIGTSTP` / `SIGTTIN` / `SIGTTOU` を無視する（子では既定に戻す）。`set -m` なしの `fg` / `bg` は dash と同じく失敗する。パイプラインのジョブは fork したサブシェル1つで表すため、`set -m` なしの `kill %n` はサブシェルにだけ届く。端末での動作（`tcsetpgrp` と停止）は自動テストしていない。仕様の「最終要素の `Ctrl-Z`」の拒否とジョブ終了の通知は、対話層の実装時に扱う
- パイプラインの最後以外の要素は、外部コマンドは直接起動、`echo` / `printf` 等の出力専用組み込みはメモリにバッファして渡し、それ以外（複合コマンド・関数・状態を変える組み込み）は fork したサブシェルで実行する。ここ専用の `fork` / `memfd_create` 宣言は Linux の ABI 前提
- `echo` は dash と同じく第1引数の `-n` だけをオプションとして扱い、`-e` / `-E` / `--` はそのまま出力する。エスケープは常に解釈する（`printf %b` と同じ集合: `\0ddd` と `\ddd` の8進バイト、`\c` で出力打ち切り）。bash の `\x` / `\u` / `\e` は未対応
- 標準入力から読むスクリプト（`zrsh -s` やパイプ）は全体を読んでから実行する。スクリプト内のコマンドは残りの行を標準入力として読めない

POSIX 適合テスト（仕様 §8）は `tests/posix/cases/*.sh` に話題ごとの台本と期待出力（dash で生成し、dash が POSIX.1-2024 に追いついていない箇所は手で確認）を置き、`cargo test --test posix` で検査する。`tests/posix/compare.sh` は zrsh と dash / bash --posix / busybox sh の差分を表示し、`--update` で期待出力を作り直す。外部スイートは Oils spec tests を使う。`tests/oils/fetch.sh` が固定コミットを `target/oils` に取得し（リポジトリには含めない）、`cargo run --release --example oils_spec [-- -v] [ファイル名の一部]` で dash を比較対象に含むファイルのケースを実行する。
