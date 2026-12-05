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
target/release/zrsh                          # 端末から起動すると対話モード（-i で強制）
target/release/zrsh --parse-only script.sh   # パースだけ
target/release/zrsh --profile -c 'echo hi'   # プロファイルを stderr に出力
ZRSH_PROFILE=1 target/release/zrsh script.sh  # 環境変数でも有効
```

## 対話モード

`-i` を付けたとき、またはオペランドも `-c` もなく標準入力と標準エラーが端末のとき、対話モードで動く（POSIX の規定）。`$-` に `i` が入る。

- 入力: `PS1`（既定は `$ `、root では `# `）をパラメータ展開して表示し、1行読む。クォートやヒアドキュメントが閉じていない、`if` に `fi` がない、行末が `\`・`|`・`&&` のように続きが必要な入力では `PS2`（既定は `> `）を表示して次の行を読む。今は端末の cooked モード（OS の行編集）で1行ずつ読むだけで、行編集・履歴・補完・ハイライトは次の段階で入れる
- エラー: 構文エラー、特殊組み込みのエラー、展開エラーではシェルを終了せず、そのコマンド行を捨てて次のプロンプトに戻る。`exit` と EOF（`Ctrl-D`）で終了する。停止中のジョブがあるときの EOF は1回だけ警告して終了しない。`set -e` と `{ } catch / always` はスクリプトと同じに動く（`set -e` は POSIX どおり対話シェルも終了させる。捕まえられなかった `{ }` の失敗はスクリプトなら終了、対話ではそのコマンド行の終わりになる）
- 起動時に `$ENV` をパラメータ展開し、そのファイルがあれば `.` で読む
- シグナル: シェル自身は `SIGINT` で終了しない。`Ctrl-C` は入力中の行、またはシェル内で動いているコマンド行を中止してプロンプトに戻る（`$?` は 130）。前景のコマンドが `Ctrl-C` で終わったときも残りのコマンド行を実行しない。`SIGQUIT` と `SIGTERM` は無視する。子プロセスではどれも既定の動作に戻す（`trap '' SIG` で無視したものは無視のまま）
- ジョブ制御（`set -m`）が既定で有効（`zrsh -i +m` で無効にできる）。シェルは自分のプロセスグループを持ち端末を所有する。トップレベルの外部コマンドとそれだけからなるパイプラインは専用のプロセスグループで動き、端末を渡される（`tcsetpgrp`）。`Ctrl-Z` で止まると `[1] + Stopped  cmd` を表示して停止ジョブになり、`$?` は 148。プロンプトの前に、終わったジョブ・止まったジョブを `jobs` と同じ書式で標準エラーに報告し、終わったジョブは表から消す。`cmd &` は `[1] PID` を表示する
- 仕様 §2「最終要素の `Ctrl-Z`」: パイプラインの最後の要素や関数・複合コマンド・組み込みのように、シェルのプロセス内で動いているものは中断できない。このとき `Ctrl-Z` を受けると「中断できません（Ctrl-Cで中止）」を表示して実行を続ける。そこから起動した子プロセスはシェルのプロセスグループに残り、`SIGTSTP` を無視する（自分で止まった場合はシェルが `SIGCONT` で再開させる）。`set -m` のスクリプトでも同じに動く
- 仕様 §2: パイプラインの最後の要素が `exit` のときは、実行前に端末（`/dev/tty`）で `y/N` を確認する。`y` 以外、または端末がない場合はパイプライン全体を実行せず `$?` を 1 にする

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
- 起動: POSIX `sh` の引数（`-c` / `-s` / `-i` / `-aCefmnuvx` / `-o name` / `+...` / `--` / `-`）、`$-`（`-s` 時の `s`、対話時の `i` を含む。dash と同じく `-c` の `c` は出さない）、起動時に `IFS` を既定値に、`PATH` 未設定なら既定値に、`PWD` と読み取り専用の `PPID` を設定する。`HOME` は設定しない
- 標準入力から読むスクリプト（`zrsh -s`、`zrsh < file`、パイプ）は1行ずつ読み、次の完全なコマンドの終わりより先を読まない。スクリプト内のコマンドは残りの入力を標準入力として読める（パイプは1バイトずつ、シーク可能なファイルはブロックで読んで読みすぎた分だけ位置を戻す）

## 既知の制限（仕様との差分）

仕様書の全範囲はまだ実装していません。以下は明示的に未対応／簡略化です。

- `trap` のシグナル処理はコマンドとコマンドの間で実行する（実行中の組み込みループの途中では割り込まない）
- ジョブ制御: 非同期リスト（`cmd &`、パイプライン全体で1ジョブ）と、`Ctrl-Z` で止まった前景のジョブをジョブ表に載せ、ジョブ ID（`%n` / `%%` / `%+` / `%-` / `%string` / `%?string`）を `wait` / `kill` / `jobs` / `fg` / `bg` で受け付ける。パイプラインの各段は別々のプロセスとして記録し、全段が終わるとジョブの終了、どれかが止まるとジョブの停止とする。ジョブの終了ステータスは最後の段のもの（`pipefail` なら右端の非ゼロ）。`set -m` なしの `kill %n` は全段に届き、`set -m` ではプロセスグループに送る。止まったジョブへの `kill %n` は `SIGCONT` も送る。`jobs` は dash と同じ書式（`[1] + Running`、`Done`、`Done(n)`、`Stopped`）で表示し、終了済みのジョブは表示後に表から消す。`jobs -p` / `-l` はジョブの最初のプロセスの PID を出す。`set -m` なしの `fg` / `bg` は dash と同じく失敗する。ジョブ制御が無効のときだけ、非同期リストの標準入力を `/dev/null` にする（POSIX の規定）。fork したサブシェルはジョブ制御を持たない。端末での動作（`tcsetpgrp`、`Ctrl-Z` / `Ctrl-C`）は util-linux の `script` があるときだけ疑似端末で自動テストする

- `jobs` などに出すコマンド文字列は AST から組み立てる。`( )` / `{ }` 以外の複合コマンドは種類名（`if` など）だけになる
- パイプラインの最後以外の要素は、外部コマンドは直接起動、`echo` / `printf` 等の出力専用組み込みはメモリにバッファして渡し、それ以外（複合コマンド・関数・状態を変える組み込み）は fork したサブシェルで実行する。ここ専用の `fork` / `memfd_create` 宣言は Linux の ABI 前提
- `echo` は dash と同じく第1引数の `-n` だけをオプションとして扱い、`-e` / `-E` / `--` はそのまま出力する。エスケープは常に解釈する（`printf %b` と同じ集合: `\0ddd` と `\ddd` の8進バイト、`\c` で出力打ち切り）。bash の `\x` / `\u` / `\e` は未対応

POSIX 適合テスト（仕様 §8）は `tests/posix/cases/*.sh` に話題ごとの台本と期待出力（dash で生成し、dash が POSIX.1-2024 に追いついていない箇所は手で確認）を置き、`cargo test --test posix` で検査する。`tests/posix/compare.sh` は zrsh と dash / bash --posix / busybox sh の差分を表示し、`--update` で期待出力を作り直す。外部スイートは Oils spec tests を使う。`tests/oils/fetch.sh` が固定コミットを `target/oils` に取得し（リポジトリには含めない）、`cargo run --release --example oils_spec [-- -v] [ファイル名の一部]` で dash を比較対象に含むファイルのケースを実行する。
