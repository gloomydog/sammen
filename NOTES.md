# sammen 技術メモ

旧名は mpvsync（2026-12-15 にコマンド名・バイナリ名・ファイル名を sammen に統一）。

README は「使い方」、このメモは「なぜこう作ったか・調べて分かったこと」の記録。
数値は 2026-12 時点の手元（Arch、mpv 0.42、yt-dlp 2026.12.12、iroh 1.7）での実測。

---

## 1. 全体の考え方

- **動画は各自が自分で取ってくる。** サーバーを持たず、映像を中継もしない。送り合うのは「何を・どこから・止まっているか・速度」という小さな状態だけ
  - 帯域はほぼ使わない。画質も各自が選べる（同期には影響しない）
  - その代わり、全員が同じ動画を開ける必要がある
  - ローカルファイルだけは例外で、持っていない参加者にはホストが中身を配信する（下の「ローカルファイルの配信」）
- **再生は mpv に任せる。** mpv を JSON IPC（UNIX ソケット）で操作・監視する
- **通信は iroh（QUIC）の P2P。** 直接つながらなければ n0 のリレー経由（中身は暗号化されたまま）

```
 [mpv] ⇄ IPC ⇄ [Session] ⇄ iroh/QUIC ⇄ [Session(ホスト)] ⇄ iroh ⇄ [Session] ⇄ IPC ⇄ [mpv]
                    ↑                                                  
             CLI (main.rs) / GUI (sammen-gui.rs) は Event を受け Cmd を送るだけ
```

### ファイル
| ファイル | 役割 |
|---|---|
| `src/session.rs` | 中核。mpv の起動と IPC、通信、同期、待ち合わせ、再接続 |
| `src/room.rs` + `words.txt` | 5 語のルームコード |
| `src/bilibili.rs` | bilibili の API から直リンクを得る |
| `src/ytfast.rs` + `ytfast.py` | YouTube 用の常駐 yt-dlp ヘルパー |
| `src/fileshare.rs` | ホストのローカルファイルを参加者へ配信する |
| `src/scan.rs` | 開けなかったページの HTML から動画 URL を探す |
| `src/browser.rs` + `browser.py` | それでも見つからないページを Chromium で開いて探す最後の手段 |
| `src/main.rs` | CLI |
| `src/bin/sammen-gui.rs` | GUI（egui）。表示名は sammen |

---

## 2. 同期の仕組み

### スター型
ホストが時間の基準で、全メッセージを中継する。参加者同士は直接つながらない。
- 単純で、矛盾が起きない（「誰の位置が正しいか」で揉めない）
- 代わりにホストが落ちるとルームが止まる（参加者は再接続を試み続ける）

### メッセージ（1 行 1 JSON、`PROTO = 2`）
`Join` / `Hello` / `Reject` / `Info` / `Members` / `Load` / `Pause` / `Seek` / `Speed` / `Sync` / `Buffering` / `Chat` / `Ping` / `Pong`

- ALPN は `mpvsync/0` のまま据え置き、バージョンは `Hello.proto` で見る。ALPN を変えると古い版が「つながらない」としか分からないが、こうすると「バージョンが違う」と表示できる
- 操作系（`Pause`/`Seek`/`Speed`/`Load`）は `by` に操作した人の名前を持つ。名前はホストが付け直してから中継する（なりすまし防止）

### 位置合わせ
- ホストは毎秒 `Sync{pos, paused, speed, epoch, ready, wait}` を全員へ
- 参加者は `ホストの位置 + RTT/2 × 速度` を目標に
  - ずれ > 1 秒（`SEEK_THRESHOLD`）→ シーク
  - 0.08 秒（`DEADBAND`）〜 1 秒 → 再生速度を最大 ±5%（`MAX_SPEED_ADJ`）変えて滑らかに追いつく
  - シーク直後 3 秒は補正しない（バッファリングで位置が暴れるため）
- `epoch` は動画を切り替えるたびに増える。古い動画の `Sync` で新しい動画をシークしないため

### エコー抑制
mpv に「止めて」と送ると、mpv から「止まった」イベントが返ってくる。これを自分の操作と勘違いして送り返すと無限ループになる。
- `expect_pause` / `expect_seek`：自分が設定した値と時刻を覚え、3 秒（シークは 15 秒）以内に同じ値が返ってきたら無視
- `recent_speeds`：速度も同様。ずれ補正で 1.05 倍などにしているので、ユーザーが変えた速度は `user_speed()` で「補正分を割り戻して 0.05 刻みに最も近い値」を推定する（1.5 にしたのに 1.51 が共有される問題があった）

### 待ち合わせ（バッファリング）
- 動画の切り替え直後・`paused-for-cache` 中の人は `Buffering{on}` をホストへ
- ホストは待っている人の名前を `Sync.wait` で配り、空でない間は全員 mpv を止める（共有の「一時停止」状態とは別に持つ）
- 30 秒（`BUFFER_WAIT_MAX`）以上待たせる人は置いていく
- 画面表示は待ち始めの 1 回だけ（回線が細いと頻繁に出入りして OSD が埋まったため）

### ローカルファイルの配信（2026-12-15 追加）
- `Source::File` に `stream` を足した（`serde(default)` なので PROTO は上げていない。旧版のホストからは false で届く）
- 同じ QUIC 接続の上で、最初の双方向ストリームが制御用（JSON Lines）、参加者が後から開くストリームがファイル要求
  - 要求 1 行 `{epoch, start, end}` → 応答 1 行 `{size}` か `{error}`、続けてバイト列
  - ホストは「今の epoch のファイル」しか出さない。パスは受け取らない。Join 済みの PeerId にだけ出す（`ServeState.members`）
- 参加者は `127.0.0.1:<空きポート>/<秘密 128 ビット>/<epoch>/<名前>` で HTTP を受け、mpv にこの URL を渡す
  - ffmpeg はシークのたびに新しい接続と Range で要求し直すので、1 接続 1 リクエスト（`Connection: close`）で足りる
  - mpv が接続を閉じたら QUIC のストリームを `stop` して、ホストにも送るのをやめさせる
  - ホストとの接続は要求のたびに `Peers` から取り直す（再接続しても同じ URL のまま使える）。切れている間は 503 を返し、mpv 側は `stream-lavf-o` の `reconnect_on_http_error=5xx` で再試行する
- 参加者の判断：名前と大きさが同じファイルが手元にあればそれ、なければ配信、配信もなければ今までどおり名前だけ同じものか、エラー
- 確かめたこと（同じマシンでホストと参加者）：読み込み、再生、前後へのシーク、動画の切り替え（epoch 1 の URL になる）、Range のバイトが元ファイルと一致、秘密のパス違い・古い epoch は 404

### 名前・画質の変更（2026-12-15 追加）
- `Msg::Rename{name}`（参加者→ホスト）と `Msg::Renamed{you}`（ホスト→参加者）を足した。PROTO は上げていない（旧版のホストは「知らないメッセージ」として無視し、名前は変わらないだけ）
- ホストが `unique_name` で重複を避け、`Members` を配り直す。待ち合わせの名前も新しい名前で配り直す
- 画質を変えたら、今の動画が URL（bilibili 以外）なら読み込み直す。`switching = true` にして待ち合わせの対象にするので、読み込み中はみんな止まる
  - ホストは `resume_at` の位置から。参加者はホストの `Sync` がシークで合わせる
- **落とし穴：読み込み直した直後のシークは mpv に無視されることがある。** 以前は `file-loaded` を見てから `seek` を送っていたが、同じ mpv で `loadfile replace` したときは位置 0 から再生された。今は `loadfile` のファイル単位のオプション `start=<秒>` で開始位置を渡す（mpv を開き直すときも同じ）。`resume_at` は mpv がその位置（±2 秒）を報告した時点で消す
- テストの落とし穴：`python -m http.server` は Range に対応していないので、途中から開けない（`start` もシークも効かない）。Range 対応の簡単なサーバーで試すこと

### テーマ（GUI）
- 色の定数をやめ、`Palette` を `RwLock` に入れて `pal()` で読む。`Theme`（Dark / Light。どちらもシアン基調で、文字もシアン系）は `Form` に保存
  - 最初は 6 色（Cyan / Red / Purple / Green / Black / White）だったが、Dark / Light の 2 つに絞った。古い保存値は White → Light、それ以外 → Dark として読む（`Theme` の手書きの `Deserialize`。読めない値で失敗すると `Form` 全体が既定値に戻ってしまうため）
- 選択欄はキャラクターの画像（黒い服 = Dark、白い服 = Light。`assets/appearance/`、元は 720px を 200px に縮小）を、それぞれのテーマの背景色の上に並べる
- Light は egui の Light テーマのスタイルを書き換える。名前の色は白い背景では読みにくいので 6 割の明るさにする（u8 のまま掛けるとあふれて debug ビルドで落ちたので u16 で計算）
- 反映は `App::ui` の先頭で、`form.theme` が変わったときだけ `apply_theme`

### 再接続
- 参加者は毎秒 `Ping`、10 秒 `Pong` がなければ切って再接続（1, 2, 4… 最大 15 秒間隔）
- 閉じるときのコード 1 = 「ホストがルームを閉じた」→ 再接続しない
- 実装の落とし穴：接続を `Peers` から先に消すと、読み取り側が `Left` を出せず再接続が始まらなかった。`Peers::disconnect`（閉じるだけで消さない）で解決

### mpv を閉じても続く（2026-12-14 追加）
- mpv の終了を「セッション終了」ではなく「プレイヤーを閉じた」として扱う。`run_session` は `Option<Player>` を持ち、閉じている間は `Mpv::closed()`（送ったコマンドを捨てるダミー）を使う
- 開き直すのは `Cmd::OpenPlayer`（GUI「Open player」/ CLI `/open`）か、新しい動画が来たとき（`start_load` が `want_player` を立てる）
- ホストが閉じる → 時間の基準がなくなるので全員一時停止。開き直すと閉じた位置へシーク
  - 読み込み直後の mpv は位置 0 を報告するので、シーク完了まで `resume_at` の位置を配り続ける（そうしないと参加者が一瞬 0 秒に飛ぶ）
  - 起動し直した mpv は速度 1 で始まるので、`reopened` のときは起動時の速度を共有の速度にせず、読み込み後に共有の速度へ戻す
- 参加者が開き直す → ホストの `Sync` が位置と速度を合わせる

---

## 3. ルームコード

- EFF の short wordlist（1296 語）から 5 語。約 51.7 ビット
  - 「yo-yo」は区切りの `-` と衝突するので「yeti」に差し替え、`LC_ALL=C` でソート（`binary_search` で検証するため）
- `SHA-256("mpvsync room code v1\0" + コード)` → iroh の秘密鍵 → `EndpointId`
  - 参加者はコードから同じ計算で `EndpointId` を出し、n0 の DNS（pkarr）でホストのリレーを引く
  - **この文字列にアプリ名が入っているので、名前を sammen に変えても `mpvsync` のまま**（変えると旧版と互換がなくなる）。ALPN（`mpvsync/0`）も同じ理由で旧名のまま
- 改名で変えたもの：パッケージ・バイナリ名（`sammen` / `sammen-gui`）、IPC ソケット（`sammen-<pid>.sock`。旧名の残骸も片付ける）、GUI の設定の場所（`~/.local/share/sammen`。起動時に `~/.local/share/mpvsync` があれば移す）、`SAMMEN_DEBUG`（`MPVSYNC_DEBUG` も効く）、表示する `sammen join …`（`mpvsync join …` を貼っても読める）
- 生成は `SecretKey::generate()` のバイトを使った棄却サンプリング（偏りを出さない）
- 長い「直接チケット」（`/ticket`、GUI の Direct ticket）は DNS を使わずにつながるが、IP アドレスが入っている

---

## 4. プライバシー・セキュリティ

### IP アドレスは誰に見える？（調査結果）
- n0 の DNS（pkarr）に公開されるのは**リレーの URL だけ**（iroh 1.7 の `presets::N0` は `AddrFilter::relay_only` が既定）
- LAN・Tailscale・Docker・グローバルなどの直接アドレスは、**つながった相手にだけ** QUIC の暗号化された中で送られる（`add_nat_traversal_address`）。グローバル IP だけでなく全部送られる
- リレーの運営者（n0）には接続元 IP が見える
- `--relay-only`（GUI: Hide my IP address）は `Builder::clear_ip_transports()` で直接接続をやめる。相手に IP が見えなくなる代わりに RTT が増える（実測 179 ms）

### 受け取る側の防御
- 受け取った URL は http/https だけ開く（`Source::check_remote`）。`file://` や mpv 独自プロトコルは開かない
- localhost・プライベート IP・リンクローカル・CGNAT（Tailscale）・`*.local` などを指す URL も、既定では開かない（`is_private_url`、2026-12-15 追加）。ページ解析で見つけた URL にも同じ制限をかける
  - ホストが参加者の家の中の機器（ルーターの管理画面など）や参加者の PC で動いているサービスへ、参加者の mpv から GET させられたため
  - url クレートは http(s) のホストを解析時に正規化する（`0x7f000001` や `2130706433` → `127.0.0.1`）ので、`host_str()` を IP として読めば足りる
  - DNS で内部の IP に解決される普通のドメイン名や、リダイレクト先は防げない（mpv・yt-dlp の中で解決されるため）
- ローカルファイルは**名前と大きさだけ**送る。パス（ユーザー名やフォルダ構成）は送らない。参加者はメディアフォルダを探す（深さ 3、2 万件まで、同じ大きさを優先）
- 参加者による動画の切り替えは、ホストが許可したときだけ（`allow_guest_load`、既定オフ）。参加者は URL だけ送れて、Referer は捨てる
- 1 行 64 KB まで、1 人 10 件/秒（瞬間 30 件）まで、名前 32 文字、チャット 500 文字、制御文字は除去
- 上限（2026-12-15 追加。見直しで見つけた、ホストを止められる穴の対策）
  - 以前は Ping だけ頻度制限の外だった。Ping を大量に送って Pong を受け取らないと、ホストの送信待ちが際限なく増えた → Ping も数える
  - 送信待ちは接続ごとに 4096 件まで（`SEND_QUEUE`）。溢れたら切る
  - 参加者 50 人まで（`MAX_MEMBERS`）。人数が多すぎると `Members` が 64 KB を超え、受け取った参加者がホストを切ってしまっていた
  - Join 前も含めた接続は 100 本まで。15 秒以内に Join しない接続は切る（空き枠を埋められないように）
  - ファイル配信は 1 人あたり同時 4 本まで（超えた分は待たせる）
- 既定の表示名は単語リストからランダムな 2 語。以前は `$USER`（ログイン名）で、何も設定しないと全員に見えていた
- OSD の `show-text` は `${...}` を展開するので、`$` を `$$` にしてから表示する
- Referer にカンマを入れて yt-dlp に別オプション（`exec` など）を注入できないことを確認済み（ytdl_hook は URL の前に `--` を入れる）

### 手元の防御
- IPC ソケットは他のユーザーが書けない `$XDG_RUNTIME_DIR` に置き、終了時に消す。強制終了で残ったものは次回起動時に `/proc/<pid>` を見て片付ける
- mpv は `PR_SET_PDEATHSIG` で、親が死んだら一緒に終わる
- GUI は動画 URL を既定では保存しない（`remember_urls`）。bilibili の SESSDATA は保存しない

### 未実装
- キック・ルームのロック（ルームコードを知っている人は誰でも入れる）

---

## 5. YouTube

### なぜ遅いのか（実測、合計 13〜15 秒）
| 段階 | 時間 |
|---|---|
| Python と yt-dlp の起動 | 約 2 秒 |
| ページ・プレイヤー・API の取得 | 約 2 秒 |
| **deno で JS チャレンジを解く** | **約 8 秒**（速いクライアントなら不要） |
| m3u8 などの取得 | 約 0.5 秒 |

YouTube は動画 URL の一部（`n` パラメータや署名）を、プレイヤーの JavaScript を実行しないと正しく作れないようにしている。yt-dlp は約 2.5 MB のプレイヤーを deno に渡して解かせる。mpv の ytdl_hook は動画ごとに yt-dlp を起動し直すので、毎回全部やり直す。

### watchparty が速い理由
YouTube の IFrame Player API（埋め込みプレイヤー）を使っていて、yt-dlp を使っていない。ページを開いた時点で `iframe_api` を読み込み、埋め込みを作っておき、URL が来たら `cueVideoById` するだけ。ブラウザの中では YouTube 自身のプレイヤーが JS を実行するので、この問題がない。mpv で再生する以上、同じ手は使えない。

### クライアント別の結果（Big Buck Bunny）
| クライアント | 時間 | 画質 |
|---|---|---|
| 既定 | 12.1 秒 | 最大 2160p |
| android_vr | 4.1 秒 | **360p のみ**（JS チャレンジ不要。ときどき 403） |
| android / ios / web_safari | 5.6〜11 秒 | 映像なし（PO トークンが要るらしい） |
| tv / tv_simply / mweb | 16〜17 秒 | 360p |
| web_embedded | 16.9 秒 | 1080p |

速くて高画質なものはない。

### 採用した方法（`ytfast`）
- yt-dlp を読み込んだ Python を常駐させる（`python3 -I -c <埋め込んだスクリプト>`）。GUI はアプリを開いた時点で起動
  - `-I`：カレントディレクトリ（Downloads など）に偽の `yt_dlp.py` があっても読まない
- **まず `player_client=visionos,ios_producer` で解決する（約 2〜3 秒）。** だめなら（エラーや確認で 403）yt-dlp 既定のクライアントでやり直す（約 9 秒）
- 解決した直リンクを、返す前に先頭 1 KB だけ読んで確かめる
- mpv には直リンク（映像）＋ `audio-files-append`（音声）と `curl-max-request-size=10MiB` を渡す。返ってきた URL が https 以外なら使わない
- それでも mpv が開けなければ（`via_ytfast` の動画で `end-file` が error）、mpv 自身の yt-dlp（ytdl_hook）でやり直す
- 結果：mpv 標準の約 15 秒 → CLI 約 4.5 秒（ヘルパーの起動込み）。1080p60 で再生・シークも問題なし

### JS チャレンジの要らないクライアント（2026-12-14 の調査）
yt-dlp の `INNERTUBE_CLIENTS` のうち `REQUIRE_JS_PLAYER = False` のもの：

| クライアント | 結果 |
|---|---|
| android | 360p（itag 18）だけ。URL は使える |
| android_vr | 360p だけ。**URL がすべて 403**（以前は使えた。塞がれた） |
| ios | 映像なし |
| ios_producer | 約 1.5 秒、最大 1080p、URL 使える |
| visionos | 約 2 秒、最大 2160p、URL 使える |

これで「360p で先に出して高画質に差し替える」案は不要になった（そもそも 360p の元だった android_vr が塞がれていた）。
いずれ YouTube に塞がれる可能性が高いので、失敗したら既定のクライアントに戻す作りにしてある。

### 速いクライアントの URL の落とし穴：終わりのない Range は 403
visionos / ios_producer の直リンクは
- `Range: bytes=0-1023`、`bytes=0-10485759` → 206
- `Range: bytes=0-`、Range なし → **必ず 403**

（既定のクライアントの URL はどちらも通る。）mpv 0.42 の curl はときどき終わりのない Range を送るので、約 10 回に 1 回「loading failed」になっていた。`curl-max-request-size=10MiB` で区切らせると 16 回中 16 回成功（yt-dlp も 10 MB 区切りでダウンロードしている）。

### mpv の落とし穴：ファイル単位の `ytdl=no` は使わない
以前は直リンクを渡すとき `ytdl=no` をファイル単位のオプションで付けていた。しかし mpv は `ytdl` オプションが変わると ytdl_hook スクリプトを**読み込み直す**（ログに `client removed during hook handling`）。次のファイルでは読み込み直しが間に合わず、YouTube の URL が「unrecognized file format」で失敗する。
- 例：bilibili（`ytdl=no`）を見たあと、mpv 標準の方法で YouTube に切り替えると失敗していた
- 直リンク（googlevideo、bilibili の CDN）は ytdl_hook が最初に手を出す対象（youtube.com など）ではないので、`ytdl=no` がなくてもそのまま開かれる。今は付けていない

### やってはいけないこと：前処理済みプレイヤーのキャッシュ
yt-dlp には `EJSBaseJCP._ENABLE_PREPROCESSED_PLAYER_CACHE` という、既定で無効の機能がある（コメントは「ファイルが大きく、入れ替えに対応していないため無効」）。有効にすると JS チャレンジが約 8 秒 → 約 2 秒になり、合計約 7 秒になる。

**しかし答えをよく間違える。** 同じ動画で比べると：
- 標準：6 回中 6 回成功
- キャッシュあり：6 回中 1 回だけ成功（最初の、まだキャッシュがない回）。残りは googlevideo が 403

一度これで出したら、実際に「YouTube がつながらない」という不具合になった。今の版では使っておらず、以前の版が作ったキャッシュ（`~/.cache/mpvsync/yt-dlp/challenge-solver`、1 つ約 5 MB）は起動時に消している。

### Rust で書き直したら？ API を直接叩いたら？
- 常駐させた今、Python 自体の時間はほぼ残っていない。残りは通信と deno
- bilibili と違い、YouTube の API が返す URL は JS チャレンジを解かないと使えない。自前でやっても JS エンジンが要り、YouTube は数週間ごとに仕組みを変える（yt-dlp が毎回追従している）ので、維持できない
- 結局、JS チャレンジの要らないクライアント（visionos など）で HD が直接速く取れたので、これで解決した（上記）

### 画質
- 既定は 1080p 上限（`bestvideo[height<=1080]+bestaudio/best[height<=1080]/best`）。以前は無指定で 4K を取っていた
- 各自が選ぶ（`--quality`、GUI の Max quality）。`--mpv-arg=--ytdl-format=…` があればそちらが優先
- 画質を下げても開始は速くならない（時間の大半は画質を選ぶ前の解析）

### その他の気づき
- 負荷が高いと全部遅くなる。テストで 4K を `--vo=null` でデコードし続けるプロセスが残っていて、ロードアベレージ 12 で計測が狂ったことがある
- YouTube は複数のプレイヤーの版を入れ替えで配っている（同じ時期に `b6fad11a`、`6a2b8527` など）

---

## 6. bilibili

- yt-dlp は HTML をスクレイピングするので、bilibili の bot 対策（HTTP 412）で失敗する
- `bilibili.rs` は JSON API を直接叩く：`view` で cid を得て、WBI 署名付きの `playurl` で DASH の映像・音声 URL を得る。`buvid3`/`buvid4` cookie を付ける
- 1080p 以上は SESSDATA（ログインの cookie）が要る。SESSDATA は保存しない
- 遅い・つながらない CDN を避けて選び直せる（`--cdn`）
- 直リンクには Referer と User-Agent が必須なので、mpv にファイル単位のオプションで渡す

---

## 6.5 ブラウザでの検索（2026-12-15 追加）

元は `grab_video_url.py`（単体のツール。検出の原理と失敗例は `grab_video_url.md`）。

- 順番：yt-dlp に専用の対応があるサイトは mpv + yt-dlp → HTML の検索 → ブラウザ。**ないサイトはブラウザが先**で、だめなら残りを試す
  - 最初はどのサイトでもブラウザを最後にしていたが、yt-dlp の generic や HTML の検索が広告などの別の動画を「開けた」ことにして、元のツールで見られたサイトが見られなくなった
  - 専用の対応の有無は常駐ヘルパーに聞く（`op: supports`）。動画ファイルへの直リンクは Content-Type で見分けて、ブラウザを通さない
- ブラウザの候補は `file-loaded` だけでは成功とみなさず、`video-params` が出るまで待つ（`check_candidate`）。PNG に偽装したセグメントなどは、mpv が「読み込めた」と言ったまま何も映さない
- Rust（CDP を直接）ではなく Python + Playwright のまま組み込んだ。Rust 版は iframe の中の通信の取りこぼしが多かったため。`ytfast` と同じく埋め込んで `python3 -I -c` で起動する
- 候補ごとに「mpv で直接 → ブラウザ経由（HLS だけ）→ yt-dlp 経由」。`end-file` の error で次へ進む（元のツールは mpv の終了コードで見ていた）
- 元のツールから変えたところ
  - 取得（Playwright は 1 スレッドだけ）と mpv への書き出し（接続ごとのスレッド）を分けた。映像と音声が別のとき、mpv が映像の受け取りを止めると音声も渡せなくなりうるため
  - Range に対応（`EXT-X-BYTERANGE` の HLS 用）
  - 生放送のプレイリストは、ブラウザが受け取った本文を使うのは最初の 1 回だけ
  - 画質の上限を、マスターの `BANDWIDTH` から `hls-bitrate` に直して反映
- ブラウザは見つけたあとも開いておく。mpv が直接開けたら閉じる。経由しているなら動画の切り替え・mpv を閉じる・終了まで開いておく（ヘルパーの標準入力を閉じると片付く）
- 一度ブラウザで開けたページは `browser_page` に覚え、画質の変更や開き直しでは最初からブラウザを使う
- 落とし穴：直接の候補が 403 でも、mpv の ytdl_hook が自動で拾って中身のない動画を「開けた」ことにし、次の候補へ進まないことがあった。`script-opts-append=ytdl_hook-exclude=^<ホスト>`（`https://` を除いた URL と照合される） をファイル単位で渡して防ぐ（`ytdl=no` は 5 節の理由で使えない）
- 落とし穴：AES-128 で暗号化されたセグメントに「偽装の除去」をかけると、偶然 TS の目印に一致して中身を削ることがある（テストで約 100 KB 削られた）。`#EXT-X-KEY` のあるセグメントは対象外にした（元のツールにはこの問題が残っている）
- 安全のため
  - Playwright の既定は `--no-sandbox` なので、`chromium_sandbox=True` を必ず付ける
  - 公開のページから LAN へのアクセスは `--host-resolver-rules` で止める（IP の直書きとリダイレクトにも効く。`route` はリダイレクトに効かず、全部の通信が遅くなる）
  - プロキシの URL には推測できない秘密を入れる。Cookie のファイルは `$XDG_RUNTIME_DIR` に 0600 で作り、使い終わったら消す
- Cloudflare の確認画面は、応答ヘッダーの `cf-mitigated: challenge` で見分ける（題名は言語で変わる）。隠れたブラウザでは 10 秒待って通らなければあきらめ、理由をログに出す。判定のすり抜けはしない
- 待ち時間の短縮や画像のブロックは、再生できないサイトが出たので入れない（`grab_video_url.md` の 6 節）

---

## 7. mpv IPC の小技・落とし穴

- `loadfile` は名前付き引数で、ファイル単位のオプションを渡せる（次のファイルでは元に戻る）
  `{"name":"loadfile","url":…,"flags":"replace","options":{…}}`
- 監視しているプロパティ：`pause`、`playback-time`、`duration`、`speed`、`paused-for-cache`
- イベント：`file-loaded`、`seek`、`playback-restart`、`end-file`（`reason=error` で読み込み失敗）
- シーク完了後の位置は `playback-restart` の後に `get_property` で取り直す（`playback-time` の通知だけだと古い値が混じる）
- `--keep-open=yes`：最後まで再生しても閉じない。`--idle=yes`：ファイルなしで起動して待つ
- lavfi の合成映像はシークできないので、テストには ffmpeg で作った mkv を使う

---

## 8. テストのやり方

- 単体テスト：`cargo test --lib`（21 件。`--ignored` で bilibili・YouTube に実際にアクセスするもの）
- 結合テスト：ホストと参加者の CLI を fifo で操作し、各 mpv の IPC ソケット（`$XDG_RUNTIME_DIR/sammen-<pid>.sock`）に直接コマンドを送って確かめる。`--mpv-arg=--vo=null --mpv-arg=--ao=null` で画面なし
  - シーク・速度・動画切り替え・再接続（ホストを `SIGSTOP`）・ルーム終了・名前の重複・mpv を閉じて開き直す
  - 帯域を絞った HTTP サーバーで待ち合わせを確認
- GUI：Xvfb 上で起動し、XTest でクリックしてスクリーンショットを見る
- 注意：`pkill -f <パターン>` は自分のシェルのコマンドラインにも一致して、自分を殺すことがある。プロセスは PID で止める
- release ビルドは LTO + `codegen-units=1` で約 18〜22 分

---

## 9. 今後の候補

- キック・ルームのロック
- 参加者一覧で「mpv を閉じている人」を表示する
- ホストの引き継ぎ（今はホストが抜けるとルームが終わる）
