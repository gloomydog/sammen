# sammen

[English](README.md)

**sammen**（ノルウェー語で「一緒に」）。コマンドは CLI 版 `sammen` と GUI 版 `sammen-gui`。旧名は mpvsync（旧版とも一緒に使える。`mpvsync join …` の形で貼り付けても受け付ける）。

mpv で同期再生する、サーバーなしの watch party。

- 動画は**各自のPCで mpv + yt-dlp が直接再生**し、ネットワークには再生・停止・シーク・位置・チャットしか流さない（数百バイト/秒）
- yt-dlp が対応しているサイト（YouTube、ニコニコなど）とローカルファイルをそのまま扱える
- bilibili は yt-dlp が弾かれる（HTTP 412）ので、API から直接 CDN の URL を取得して再生する
- yt-dlp で開けないページは、HTML 内の動画 URL（og:video / `<video>` / `.m3u8` `.mp4` など）を探して再生する
- yt-dlp が対応していないサイトは、隠れた Chromium でページを開いて通信を監視し、動画を探して再生する（JavaScript で後から読み込むサイト用）
- CLI 版 `sammen` と、軽量な GUI 版 `sammen-gui`（egui）がある
- 通信は [iroh](https://iroh.computer)（QUIC）。NAT越えを試み、無理ならn0の公開リレー経由。自前のサーバーは不要
- 誰が操作しても全員に反映される（再生/停止・シーク・再生速度・動画の切り替え）。誰が操作したかは mpv の画面に出る
- ホストが時刻基準になり、小さなずれは再生速度±5%で滑らかに、1秒以上のずれはシークで補正する
- 誰かが読み込み中（バッファ不足）になると全員で止まって待つ（最大30秒）
- 参加者の回線が切れても自動で再接続する
- 参加は `acorn-blimp-cider-dusk-ember` のような**5語のルームコード**だけ。IP アドレスはコードに入らない
- 画面（GUI・CLI・mpv の表示）は英語

## 必要なもの (Arch)

```sh
sudo pacman -S mpv yt-dlp rust
sudo pacman -S chromium python-playwright   # 任意: yt-dlp が対応していないサイトをブラウザで開いて再生する
```

## ビルド

```sh
cargo build --release                  # CLI 版のみ
cargo build --release --features gui   # GUI 版 (target/release/sammen-gui) も
# あるいは ~/.cargo/bin に入れる
cargo install --path . --features gui
```

## GUI 版

```sh
sammen-gui                    # 起動してから URL / ルームコードを入力
sammen-gui '<URL>'            # URL を入れた状態で起動
sammen-gui '<ルームコード>'    # ルームコードを入れた状態で起動（「sammen join …」ごとでも可）
```

- 「Host a room」で URL を入れる（ファイルはウィンドウにドラッグ&ドロップでも可）→「Start room」。ルームコードは「Copy code」で送る
- 「Join a room」でルームコードを入れて「Join room」
- 動画は mpv のウィンドウで操作する。GUI 側には再生状態・参加者・RTT・チャット・アクティビティが出る（mpv の出力は「mpv output」で表示）
- 実行中は「Next video」欄に URL を入れて「Change」で全員の動画を切り替えられる（ファイルのドロップも可。参加者からはホストへの依頼になる）
- ルームに入ってからも「⚙ Settings」で名前・画質の上限・テーマを変えられる。見た目は Dark / Light の 2 つで、どちらもシアンが基調（開始画面の Appearance でも、キャラクターの画像を選んで切り替えられる。次回も残る）
- タイトルのキャラクターとルームコード横のキャラクターは、起動・開始のたびにランダムな表情になる（クリックでも変わる）。画像は `assets/chibi/`（chibi-all.zip を幅 240px に縮小したもの）をバイナリに埋め込んでいる
- 名前や詳細設定は次回起動時も残る。動画の URL と Referer は「Remember the video URL and referer」をオンにしたときだけ保存する。bilibili の SESSDATA は保存しない（環境変数 `BILI_SESSDATA` も使える）
- CLI 版と GUI 版は混在して使える

## 使い方

ホスト:

```sh
sammen host 'https://www.bilibili.com/video/BV1xx411c7mD'
```

表示される `sammen join acorn-blimp-cider-dusk-ember` のようなルームコードを相手に送る。相手はそれを実行するだけ。

```sh
sammen join acorn-blimp-cider-dusk-ember
```

- mpv のウィンドウで普通に操作（スペースで再生/停止、矢印キーでシーク）すると全員に同期される
- ターミナルに文字を打って Enter → チャット（mpv の画面にも表示）
- `/load <URL かファイル>` で全員の動画を切り替える。切り替え後は全員一時停止の状態で始まる
- `/name <新しい名前>` で表示名を変える（重複していれば番号がつく）。`/quality <best|1080|720|…>` で画質の上限を変える（今の動画が YouTube などなら、その画質で今の位置から読み込み直す。読み込み中はみんな少し止まる）
- `/who` で参加者一覧、`/status` で位置・速度・RTT、`/ticket` で直接チケット（後述）、`/quit` か Ctrl+C で終了
- mpv のウィンドウを閉じてもルームからは抜けない（チャットも届く）。`/open`（GUI: 「Open player」）で今の動画の続きから開き直せる。誰かが次の動画に切り替えたときは自動で開く
  - ホストが閉じたときは、時間の基準がいなくなるので全員一時停止になる。開き直すと閉じた位置から
  - 参加者が開き直すと、ホストの位置・速度に自動で合わせる
- 同じ名前の人がいると `名前(2)` のように番号がつく

### ルームコードの仕組み

ホストは5語（EFF の短い単語リスト 1296 語から。約 51.7 ビット）をランダムに選び、そこから iroh の鍵を作る。参加者は同じ5語から同じ鍵の公開側（エンドポイント ID）を計算し、n0 の DNS（pkarr）でホストを探す。自前のサーバーは要らない。

- コードを知っている人は誰でも参加できる（ホストの鍵も作れる）。コードは合言葉として、見せたい人にだけ送る
- ホストを起動するたびにコードは変わる
- n0 の DNS が使えないときや同じ LAN だけで使うときは、ホストが `/ticket` で出す**直接チケット**（長い文字列）でも参加できる。こちらは IP アドレス入りなので扱いに注意

### プライバシーとセキュリティ

- `--relay-only`（GUI: Hide my IP address）: 直接接続をやめ、暗号化されたリレー経由だけで通信する。他の参加者に IP アドレスが見えない（リレーの運営者には見える）。遅延は少し増える。各自が自分で指定する
- 参加者による動画の切り替えは、ホストが `--allow-guest-load`（GUI: Let guests change the video）を付けたときだけ。参加者が送れるのは http/https の URL だけ
- ネットワークから届いた URL は http/https だけ開く（`av://` `fd://` `file://` などの mpv の特殊な入力は断る）
- ネットワークから届いた URL が自分の PC や LAN・VPN の中（`localhost`、`192.168.x.x`、`10.x.x.x`、Tailscale の `100.64.0.0/10`、`*.local` など）を指していたら開かない。他の人に家の中の機器へアクセスさせないため。家の NAS などを一緒に見るときは `--allow-private-urls`（GUI: Allow LAN links）。普通のドメイン名が内部の IP を指している場合までは防げない
- ローカルファイルは**パスを送らず、ファイル名とサイズだけ**を送る。参加者は自分の `~/Videos` `~/Movies` `~/Downloads` `~/Desktop` と今いるフォルダ（3階層まで）、`--media-dir`（GUI: Media folders）で指定したフォルダから同じ名前のファイルを探す
- 同じファイル（名前と大きさが同じもの）が見つからない参加者には、ホストがファイルの中身を配信する。参加者の mpv は、自分のマシンの `127.0.0.1` に立てた中継用の HTTP サーバー（推測できない秘密のパス付き）から再生するので、シークもできる。配信するのは今再生中のファイルだけで、参加を受け付けた相手にだけ出す。ホストの上り回線を参加者の人数分使う。やめるには `--no-stream-files`（GUI: Stream local files to guests を外す）
- 受信する1メッセージは 64KB まで、1人あたり毎秒10件（瞬間的に30件）まで（Ping も含む）、名前は32文字・チャットは500文字まで。制御文字は取り除く
- ルームの参加者は50人まで。参加しないままの接続は15秒で切る。受け取らない相手への送信待ちが溜まりすぎたら切る。ファイル配信は1人あたり同時に4本まで
- 既定の表示名はランダムな2語（OS のユーザー名は使わない）
- mpv の画面に出す文字列は `${...}` が展開されないようにエスケープしている
- mpv の IPC ソケットは `$XDG_RUNTIME_DIR`（本人しか入れない）に作り、終了時に消す

### bilibili の高画質

ログインしていないと 480p 程度になるので、ブラウザの cookie から `SESSDATA` を取り出して渡す:

```sh
BILI_SESSDATA=xxxx sammen host '<URL>'      # または --sessdata xxxx
```

参加者側もそれぞれ自分の SESSDATA を指定する（各自が自分で再生するため）。
CDN を変えたいときは `--cdn upos-sz-mirrorali.bilivideo.com` など。

### Referer が必要な動画

```sh
sammen host 'https://…/index.m3u8' --referer 'https://元のページ/'
```

Referer は参加者にも自動で共有される。

### 画質

YouTube など yt-dlp で開くサイトの画質の上限は、各自が自分の回線に合わせて選べる（既定 1080p）。動画はそれぞれが自分で取ってくるので、人によって違っても同期には影響しない。

```sh
sammen --quality 720 join <ルームコード>     # best / 2160 / 1440 / 1080 / 720 / 480 / 360
```

GUI では「Max quality」で選ぶ。`--mpv-arg=--ytdl-format=…` を渡した場合はそちらが優先される。

### YouTube の高速スタート

mpv 標準の yt-dlp 連携は、動画ごとに yt-dlp を起動し直して YouTube の JS チャレンジを一から解くため、再生開始まで約 15 秒かかる。sammen は既定で次のようにして、**CLI で約 4.5 秒**に縮めている（GUI は準備済みなのでさらに約 1 秒速い。画質は落ちない）:

- yt-dlp を読み込んだ Python を裏で常駐させる（起動の時間を省く。GUI はアプリを開いた時点で準備を始める）
- まず JS チャレンジの要らない YouTube のクライアント（visionos / ios_producer）で HD の直リンクを取る（約 2〜3 秒）。だめなら yt-dlp 既定のクライアント（約 9 秒）でやり直す
- 直リンクを少しだけ読んで開けることを確かめてから mpv に渡す。それでも mpv で開けなければ、mpv 標準の方法でやり直す

詳しい経緯は NOTES.md の「YouTube」。

python3 から `yt_dlp` を import できない環境（単体バイナリ版の yt-dlp など）や、解決に失敗したとき、`--ytdl-raw-options…` を自分で渡したときは、自動で mpv 標準の方法に戻る。無効にするには `--no-fast-youtube`（GUI: Advanced の Fast YouTube start）。

### yt-dlp が対応していないサイト（ブラウザで探す）

yt-dlp に専用の対応がないサイトと、他の方法で開けなかったページは、隠れた Chromium で開いて通信を監視し（開発者ツールの Network タブと同じ）、見つけた動画を順に試す。`chromium`（か Google Chrome）と `python-playwright` が必要。再生が始まるまで 10 秒〜1 分ほどかかる。

- ページの URL をそのまま渡すだけでよい。参加者に送るのはページの URL で、動画は各自が自分のブラウザで探すので、**参加者側にも同じものが必要**
- mpv が直接取れない動画（ブラウザ以外を断るサイトなど）は、再生が終わるまでブラウザを裏で開いておき、その中を通して取る
- 自分で再生ボタンを押す必要があるサイトは `--show-browser`（GUI: Advanced の Show the browser window）でウィンドウを表示して操作する
- 普段のブラウザとは別の空の環境で開くので、ログインが必要なサイトには使えない
- DRM（Widevine など）付きの動画は再生できない
- 使わないときは `--no-browser`（GUI: Find videos with a browser を外す）。参加者側では、ホストが選んだページが自分の PC のブラウザで開かれることになる。Chromium のサンドボックスの中で動かし、ページから自分の PC や LAN（IP の直書きとローカル用のドメイン名）へのアクセスは止めている（`--allow-private-urls` を付けたときと、LAN 内のページを自分で開いたときを除く）

### mpv オプションを渡す

```sh
sammen --mpv-arg='--ytdl-format=bv*[height<=1080]+ba/b' --mpv-arg=--hwdec=auto host '<URL>'
```

## 仕組み

コード: `src/session.rs`（同期のコア。`Event` を出し `Cmd` を受ける）、`src/room.rs`（ルームコード）、`src/main.rs`（CLI）、`src/bin/sammen-gui.rs`（GUI）、`src/bilibili.rs`、`src/scan.rs`、`src/browser.rs` + `browser.py`（ブラウザでの検索）

```
  host (mpv) ──IPC── sammen ═══ iroh/QUIC ═══ sammen ──IPC── (mpv) guest
                         ║
                         ╚═══════ iroh/QUIC ═══ sammen ──IPC── (mpv) guest
```

- mpv は `--input-ipc-server` で起動し、JSON IPC で `pause` / `playback-time` を監視、`seek` / `speed` を操作
- ホストを中心にしたスター型。参加者の操作はホストが他の参加者へ中継する
- 参加者は最初に `Join`（名前・プロトコル版）を送り、ホストが `Hello`（再生するもの・表示名）で受け付ける。プロトコル版が違えば理由つきで断る
- ホストは1秒ごとに位置・速度・待ち合わせ状態を配信し、参加者は Ping/Pong で測った RTT の半分を足して追従する
- 再生速度は「共有の速度」×「ずれ補正」で mpv に設定している。mpv で速度を変えると補正分を除いて共有する
- 各自が mpv の `paused-for-cache` と動画切り替え中かどうかをホストに知らせ、ホストは誰かが読み込み中なら全員を止める
- 参加者は Pong が10秒来ないかホストとの接続が切れると、同じルームコードでつなぎ直す（ホストが終了した場合はつなぎ直さない）
- リモートから適用した変更を再送しないよう、エコーを抑制している

デバッグ: `SAMMEN_DEBUG=1 sammen ...`

## 既知の制限 / TODO

- ホストが抜けるとルームが終わる（ホスト移譲はまだない）。ホストを起動し直すとルームコードも変わる
- ホストが参加者を追い出す機能はまだない
- 違う版（プロトコル版が違うもの）とは混ぜて使えない。参加時にエラーになるので同じ版をそろえる
- ルームコードでの参加は、ホストが n0 の DNS に登録し終えるまで（起動から数秒）は見つからないことがある。参加側は数回再試行する
- 地域制限のある動画（港澳台限定など）は、見られない人がいると成立しない
- ホストがファイルを配信しない設定（`--no-stream-files`）のときは、全員が同じ名前のファイルを持っている必要がある。名前が同じでサイズが違うときは警告を出して再生する（配信しているときは配信の方を再生する）
- ファイルの配信は参加者ごとに別々に送るので、人数が多いとホストの上り回線が足りなくなる（足りない人は待ち合わせで止まる）
- 待ち合わせは最大30秒。それ以上読み込みが終わらない人は待たずに進め、追いついたらシークで合わせる
- 途中参加した人の読み込みは待たない（他の人の再生は止まらない）
- mpv で速度キー（`[` `]`）を押したときと `set speed` で直接指定したときを区別できないので、補正中に変えると 0.05 刻みに近い方の値として共有する
- mpv の操作に Unix ソケットを使っているので Windows では動かない（Linux / macOS）
- ブラウザでの検索は、独自の暗号化・DRM・ログインが必要なサイト、ボット判定の厳しいサイトでは動かない

## ライセンス

[MIT](LICENSE)。ルームコードの単語リスト（`src/words.txt`）は EFF の short wordlist（CC BY）が元。
