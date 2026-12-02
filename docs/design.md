# yt-browser 設計書

[requirements-definition.md](requirements-definition.md) に基づく概要設計と詳細設計。
確定済みの判断は「仕様決定 A」などの ID で [decision-records.md](decision-records.md) を参照する。

## 1. システムアーキテクチャ

### 1.1 全体構成

```mermaid
flowchart LR
    subgraph Tauri プロセス
        UI[Svelte 5 フロントエンド<br/>WebView]
        CORE[Rust コア<br/>Tokio ランタイム]
        DB[(SQLite<br/>rusqlite + WAL)]
        UI <-->|invoke / emit| CORE
        CORE <--> DB
    end

    CORE -->|JSON IPC<br/>Unix socket / named pipe| MPV[mpv プロセス群<br/>独自ウィンドウで再生]
    CORE -->|子プロセス起動| YTDLP[yt-dlp<br/>検索・メタデータ・更新]
    MPV -->|ytdl_hook が内部利用| YTDLP
    CORE -->|HTTPS| RSS[YouTube チャンネル RSS]
    CORE -->|HTTPS| IT[InnerTube<br/>get_live_chat / get_live_chat_replay / next / player]
    CORE -->|HTTPS| SB[SponsorBlock API]
```

要点は「動画再生と UI の分離」にある。
mpv は独自ウィンドウで再生し、Rust コアは IPC で操縦だけを担う（仕様決定 B）。
WebView の描画パイプラインに動画を通さないため、WebKitGTK の GL 統合やプラットフォーム差に左右されない。

### 1.2 プロセスとタスクのモデル

- **WebView スレッド**：UI の描画と入力だけを持ち、重い処理は持たせない
- **Tokio ワーカー群**：mpv IPC の読み取りと書き込み、RSS ポーラー、チャットポーラー、yt-dlp 起動をタスクとして動かす
- **DB 接続**：rusqlite は同期 API なので、`Mutex<Connection>` を 1 本持ち、書き込みは短いトランザクションに収める
  書き込み量が少ない用途のため接続プールは持たない。
- **mpv プロセス**：1 再生につき 1 プロセス 1 IPC ソケットとし、マルチビューはインスタンスを増やすだけで済む
- **yt-dlp**：都度起動の短命プロセスとし、常駐させない

## 2. モジュール構成

`src-tauri` 以下の Rust 側を、責務ごとのモジュールに分ける。

| モジュール | 責務 |
|---|---|
| `commands` | Tauri の invoke ハンドラ。入力検証と UI 向けの直列化に徹する |
| `mpv` | プロセス起動、ソケット管理、JSON IPC クライアント、プロパティ監視、再生開始失敗の診断（`error_diag.rs`） |
| `yt` | yt-dlp 子プロセスの呼び出し層。検索、動画情報、チャンネル動画一覧（`YoutubeBackend` トレイト抽象化は現状未導入。§9.2） |
| `feed` | チャンネル RSS のポーラー。新着の検出と未読への積み上げ、新規投入アイテムの shorts 非同期判定、新着のデスクトップ通知（FR-58）と自動既読（FR-64）の適用 |
| `innertube` | ytcfg の取得と InnerTube への POST。`chat` と `related` が共用する |
| `ytapi` | YouTube Data API v3 クライアント（`videos.list`、`channels.list`、`playlists.list`、`playlistItems.list`、`search.list` と `SearchSession` の取得を含む）、日次 2 系統サーキットブレーカー、接続テスト、状態管理（FR-97、FR-98、FR-99、FR-100、FR-101、§4.24、§4.25、§4.26、§4.27、§4.28） |
| `livewait` | ライブ配信待機のポーラー。待機リストの巡回（`ytapi` 優先と `InnerTube` フォールバック）、開始と終了と自動解除の検出、および `live_wait.action` に応じた動作（FR-44、FR-98、§4.16） |
| `metaresolve` | メタの遅延解決ワーカー。`videos` の欠けた投稿日時、説明文、未確定や失敗の kind を `ytapi` `videos.list` 優先（フォールバック時は InnerTube `player`）で後から埋める（FR-53、FR-56、FR-57、FR-85、FR-96、FR-98、§4.18） |
| `chat` | get_live_chat ポーラーと renderer → `ChatEvent` への正規化 |
| `filter` | NG フィルタのモデルと、Aho-Corasick / RegexSet によるマッチャおよび対象別有効ルール判定（`has_video_desc_rules` 等、§4.27） |
| `sponsor` | SponsorBlock API クライアントとスキップ判定 |
| `ui` | 表示設定（`ui.*` キー）の解釈の正。配色・一覧密度・UI 言語はフロントだけで使う（FR-76・FR-77・FR-81、仕様決定 DA・DB・DF） |
| `db` | 接続、マイグレーション、クエリ |
| `model` | `Video`、`ChatEvent`、`FeedItem`、`BroadcastStatus`、`MetaSnapshot` などの共通型と放送状態分類 |
| `util` | ロック取得、設定値解釈、時刻および ISO 8601 継続時間変換などの共通補助関数 |
| `error` | `UiError { code, message }` への直列化と、各エラー型からの変換 |

モジュール間の依存方向は「上位層（`lib`・`main`・`commands`・`error`）→ ドメイン層（`mpv`・`yt`・`feed`・`innertube`・`ytapi`・`livewait`・`metaresolve`・`chat`・`filter`・`sponsor`・`ui`・`deep_link`・`deps`・`diag`・`native_host`）→ 下位共有層（`db`・`model`・`util`）」の 3 層一方向に揃える。
このうち `ytapi` は `model` と `util` のみに依存する純粋リーフモジュールとし、他のドメインモジュールおよび上位層（`lib`、`commands`、`error`）への依存を持たない。
ドメイン層および下位共有層から上位層への逆参照、下位共有層からドメイン層への逆参照、ならびに 2 ノード以上の循環依存を禁止する。
ドメイン層間の非循環な一方向参照（`metaresolve` と `livewait` から `ytapi` および `innertube` への参照を含む）は許容し、連携で循環が生じる場合はフックやコールバックを定義して上位層（`lib` / `commands`）から注入する。
これら 3 層の逆参照禁止と循環禁止は `scripts/check_docs_consistency.py`（check 19）で機械検証する。

## 3. IPC 設計（Tauri コマンドとイベント）

### 3.1 コマンド（フロント → Rust）

| コマンド | 引数 | 戻り値 |
|---|---|---|
| `db_status` | なし | `Result<DbStatus>`（`schema_version`） |
| `settings_get` | `key` | `Result<Option<String>>` |
| `settings_set` | `key`, `value` | `Result<()>` |
| `monitor_list` | なし | `Vec<MonitorInfo>`（接続中モニターの列挙。FR-31、仕様決定 AZ） |
| `windowing_system` | なし | `String`（mpv 窓の移動・前面化が動作する表示環境の分類。"windows" / "x11" / "wayland" / "other"。FR-41・FR-42、仕様決定 BQ・BR、§4.12・§4.14） |
| `play_video` | `video_id`, `resume`, `pip?`, `format?`, `start_sec?` | `Result<instance_id>` |
| `player_list` | なし | `Vec<PlayerState>` |
| `player_control` | `instance_id`, `action`（後述の `PlayerAction` 列挙） | `Result<()>` |
| `player_close` | `instance_id` | `Result<()>` |
| `audio_device_list` | なし | `Result<Vec<AudioDevice>>`（mpv が列挙する音声出力デバイス。FR-32、仕様決定 BA） |
| `player_set_queue` | `instance_id`, `items`（`QueueArmItem` 列：`uid`＋`video_id` の対）、`loop_all`, `base_seq` | `Result<bool>`（置き換えを適用したか） |
| `player_switch` | `instance_id`, `video_id`, `resume`, `start_sec?` | `Result<()>` |
| `player_screenshot` | `instance_id` | `Result<String>`（保存先のフルパス。FR-38、仕様決定 BN、§4.11） |
| `history_get` | `video_id` | `Result<Option<WatchHistory>>` |
| `history_list` | `cursor?`（前ページの `next_cursor` をそのまま渡すカーソル、FR-52・仕様決定 CC）、`query?`（タイトル・チャンネル名の部分一致絞り込み、FR-61・仕様決定 CL）、`limit?`（既定 500、上限 1000） | `Result<HistoryPage>`（`items`＋`next_cursor`。末尾まで達したら `next_cursor` は null） |
| `history_remove` | `video_id` | `Result<Option<WatchHistory>>`（削除した行のスナップショット。対象行が無ければ null。FR-54、仕様決定 CE） |
| `history_restore` | `entry`（`history_remove` が返した `WatchHistory`） | `Result<()>`（FR-54、仕様決定 CE） |
| `favorite_add` | `video`（`VideoRef`） | `Result<()>` |
| `favorite_remove` | `video_id` | `Result<Option<FavoriteEntry>>`（削除した行のスナップショット。対象行が無ければ null。FR-54、仕様決定 CE） |
| `favorite_restore` | `entry`（`favorite_remove` が返した `FavoriteEntry`） | `Result<()>`（FR-54、仕様決定 CE） |
| `favorite_list` | なし | `Result<Vec<FavoriteEntry>>` |
| `playlist_list` | なし | `Result<Vec<Playlist>>` |
| `playlist_create` | `name` | `Result<Playlist>` |
| `playlist_rename` | `playlist_id`, `name` | `Result<()>` |
| `playlist_delete` | `playlist_id` | `Result<()>` |
| `playlist_items` | `playlist_id`, `after_position?`, `limit?`（両省略で全件。ページングは末尾行の `position` を `after_position` に渡す） | `Result<Vec<PlaylistEntry>>` |
| `playlist_add` | `playlist_id`, `video`（`VideoRef`） | `Result<()>` |
| `playlist_remove` | `playlist_id`, `video_id` | `Result<Option<PlaylistEntry>>`（削除した行のスナップショット。対象行が無ければ null。FR-54、仕様決定 CE） |
| `playlist_item_restore` | `playlist_id`, `entry`（`playlist_remove` が返した `PlaylistEntry`） | `Result<PlaylistEntry>`（実際に登録された行。FR-54、仕様決定 CE） |
| `playlist_import` | `url`, `name?` | `Result<Playlist>`（FR-10、FR-99、FR-101、仕様決定 R、DZ、EE、EG、§4.26、§4.28：標準プレイリストは `ytapi` の `playlists.list` と `playlistItems.list` を優先し、個人用リストや障害時は `yt-dlp` へフォールバックし、同期元メタを保存） |
| `playlist_sync` | `playlist_id` | `Result<PlaylistSyncOutcome>`（FR-101、仕様決定 EG、§4.28：取り込み済みプレイリストの `source_list_id` で差分を再取得し未登録動画のみ末尾追記） |
| `playlist_reorder` | `playlist_id`, `video_ids` | `Result<()>` |
| `playlist_reorder_lists` | `playlist_ids`（プレイリスト全件の新しい表示順） | `Result<()>` |
| `playlist_sort` | `playlist_id` | `Result<()>` |
| `playlist_reverse` | `playlist_id` | `Result<()>` |
| `watch_later_add` | `video`（`VideoRef`） | `Result<()>`（FR-59、仕様決定 CJ。同一動画の再登録は追加日時を変えない冪等） |
| `watch_later_remove` | `video_id` | `Result<()>`（未登録でも正常終了） |
| `watch_later_list` | なし | `Result<Vec<WatchLaterEntry>>`（追加が新しい順） |
| `library_search` | `query`, `limit?`（既定 200、上限 1000） | `Result<Vec<LibrarySearchItem>>`（FR-60、仕様決定 CK。ライブラリ横断検索。同一動画は `sources` に区分を持つ 1 件へまとめる） |
| `ytdlp_status` | なし | `Result<YtDlpStatus>`（`path` と `version`） |
| `ytdlp_update` | なし | `Result<String>`（`yt-dlp -U` の出力） |
| `deps_status` | なし | `Result<Vec<DepStatus>>`（mpv・yt-dlp・deno の検出状況・バージョン・解決パス。FR-74、仕様決定 CY、§5） |
| `setup_deps_pending` | なし | `Result<bool>`（初回起動の依存検出画面が未表示か。FR-75、仕様決定 CZ、§5） |
| `subscribe_channel` | `input`（UC ID、channel URL、`@handle` のいずれか）, `category_id?` | `Result<Channel>`（FR-3、FR-99、仕様決定 EE、§4.26：`@handle` は `ytapi` の `channels.list` を優先し、不在時は `NotFound`、失敗や未設定時は `yt-dlp` へフォールバック） |
| `playing_channel` | `video_id` | `Result<PlayingChannel>`（FR-12、FR-98、仕様決定 U、DY、ED。videos → watch_history → 外部メタ（`ytapi` `videos.list` を優先し、失敗時や UC ID 未取得時は InnerTube `video_meta` → 15 秒タイムアウト付き yt-dlp `video_channel_ref`）の順に `subscribe_channel` へ渡せる入力と表示名を解決し、UC 確定時は購読済みかも返す） |
| `unsubscribe_channel` | `channel_id` | `Result<()>` |
| `list_channels` | なし | `Result<Vec<Channel>>` |
| `set_channel_category` | `channel_id`, `category_id?` | `Result<()>` |
| `list_categories` | なし | `Result<Vec<Category>>` |
| `create_category` | `name` | `Result<Category>` |
| `category_reorder` | `category_ids`（カテゴリ全件の新しい表示順） | `Result<()>`（FR-63、仕様決定 CN） |
| `list_feed` | `filter`（`unread_only`、`category_id`、`days`、`kind`（`video` / `short` / `live` / `live_now` / `upcoming`）、`cursor`（`is_live`+`published_at`+`video_id`）、`channel_id`（チャンネル別フィード、仕様決定 AN）、全項目省略可。shorts 既定除外は `feed.show_shorts` で制御（仕様決定 AP）） | `Result<Vec<FeedItem>>`（`broadcastState`・`broadcastStartMs` 付き、FR-96） |
| `mark_read` | `video_ids?`, `all?` | `Result<u64>`（`all` 指定時は既読化した件数、個別指定時は入力した ID 数） |
| `feed_refresh` | `channel_id?` | `Result<()>`（`FeedPoller::force_refresh` に加えて `MetaResolver::wake_manual` を呼ぶ、FR-96） |
| `feed_backfill` | `channel_id`（購読中の 1 件。`/videos`・`/streams`・`/shorts` タブを遡る手動バックフィル。1 回各タブ 100 件・暫定、仕様決定 AN。`/shorts` は FR-55・仕様決定 CF） | `Result<BackfillOutcome>`（`inserted`、タブ別の次回開始位置（`videos_pos`・`streams_pos`・`shorts_pos`）、`errors`） |
| `search` | `query`, `count?`（返す表示件数の上限で省略時 20、上限 500、累積 `count` を増やした再取得および画面側の増分上限と未表示バッファ管理とし、任意 API キー有効時は `ytapi` `SearchSession` 10 分 TTL を優先、未設定や障害時は `yt::search` と条件付き `videos.list` 補強へフォールバック、FR-25、FR-100、仕様決定 AR、EF、§4.27） | `Result<SearchPage>`（`items` と継続可否 `hasMore`） |
| `get_related` | `video_id` | `Result<Vec<SearchResult>>` |
| `get_description` | `video_id` | `Result<String>`（`ytapi` `videos.list` の `snippet.description` を優先し、未設定や失敗や欠落時は InnerTube `player` の `videoDetails.shortDescription` へフォールバック。空や未設定は空文字列。FR-33、FR-98、仕様決定 BB、ED） |
| `block_channel` | `channel_id`, `title` | `Result<()>` |
| `unblock_channel` | `channel_id` | `Result<()>` |
| `blocked_channels` | なし | `Result<Vec<BlockedChannel>>` |
| `chat_start` | `video_id`, `instance_id`（省略可） | `Result<()>` |
| `chat_stop` | `video_id`, `instance_id`（省略可） | `Result<()>` |
| `chat_popup_open` | `video_id`, `instance_id`（省略可） | `Result<()>` |
| `chat_popup_return` | `video_id`, `instance_id` | `Result<()>` |
| `filter_add` | `target`, `kind`, `pattern` | `Result<Filter>` |
| `filter_remove` | `id` | `Result<()>` |
| `filter_list` | なし | `Result<Vec<Filter>>` |
| `take_open_urls` | なし | `Result<Vec<{seq, url}>>` |
| `queue_save` | `items`（`QueueItem` 列）、`current_index` | `Result<()>` |
| `queue_load` | なし | `Result<QueueSnapshot>`（`items`＋`current_index`） |
| `queue_save_as_playlist` | `name`, `items`（`VideoRef` 列） | `Result<Playlist>`（FR-47、仕様決定 BX。選択中キューの項目を新規プレイリストへ複製） |
| `queue_playlist_save` | `playlist_id`, `current_index` | `Result<()>`（FR-48、仕様決定 BY。プレイリストキューの現在位置の write-through） |
| `queue_playlist_clear` | `playlist_id` | `Result<()>`（FR-48。保存済みプレイリストキュー行の消去） |
| `queue_playlist_load` | なし | `Result<Vec<PlaylistQueueState>>`（FR-48。`playlist_id`・`playlist_name`・`current_index` の列） |
| `video_meta_lookup` | `video_id` | `Result<Option<VideoRef>>`（台帳・履歴のどちらにも無ければ None） |
| `video_meta_resolve` | `video_id` | `Result<Option<VideoRef>>`（`ytapi` `videos.list` で非空タイトルが取れれば優先返却し、未設定や失敗や欠落時は InnerTube `player` の `videoDetails` へフォールバック。タイトルが取れなければ None。FR-29、FR-98、仕様決定 BD、ED） |
| `live_wait_add` | `video`（`VideoRef`） | `Result<LiveWaitAddOutcome>`（`result` は `added` / `duplicate` / `live` / `ended` / `notBroadcast`。登録前に `ytapi` `videos.list`（1 回で放送状態と補完メタを同時取得）を優先して放送状態を確認し、未設定や失敗や欠落時は InnerTube `player` へフォールバックして開始前のみ `added` で登録する。FR-44、FR-98、仕様決定 BT、ED） |
| `live_wait_remove` | `video_id` | `Result<()>`（未登録でも正常終了） |
| `live_wait_list` | なし | `Result<Vec<LiveWait>>`（予定時刻の昇順・未定は末尾） |
| `bookmark_add` | `video_id`, `position_sec`（再生位置の秒。小数以下は切り捨てて整数秒で保存） | `Result<Option<VideoBookmark>>`（登録した行。同動画の同位置は None で重複抑止。FR-49、仕様決定 BZ、§4.17） |
| `bookmark_list` | なし | `Result<Vec<VideoBookmark>>`（保存の新しい順。`title` は `videos` 台帳 → `watch_history` の順に解決した表示用の値で、未解決は None） |
| `bookmark_remove` | `id` | `Result<()>`（未登録でも正常終了） |
| `bookmark_set_label` | `id`, `label` | `Result<VideoBookmark>`（更新後の行。空・空白のみは位置表記へ戻す。未登録は NotFound） |
| `history_stats` | なし | `Result<HistoryStats>`（FR-65、仕様決定 CP。`watch_history` 集計の累計視聴時間・チャンネル別・日別） |
| `data_export` | `path`（保存先ファイルパス。保存ダイアログで選択） | `Result<()>`（FR-62・FR-94、仕様決定 CM・DX） |
| `data_import` | `path`（読込元ファイルパス。開くダイアログで選択） | `Result<()>`（FR-62・FR-94、仕様決定 CM・DX） |
| `db_size` | なし | `Result<DbSize>`（`bytes`。FR-66、仕様決定 CQ） |
| `db_vacuum` | なし | `Result<()>`（FR-66、仕様決定 CQ） |
| `db_cleanup_orphans` | なし | `Result<u64>`（削除した行数。FR-66、仕様決定 CQ） |
| `diag_export` | `path`（保存先ファイルパス。保存ダイアログで選択） | `Result<()>`（FR-82、仕様決定 DG、§4.21） |
| `diag_open_log_dir` | なし | `Result<()>`（FR-95、仕様決定 EA、§4.23。アプリログディレクトリを未作成なら作成して OS のファイルマネージャで開く） |
| `ytapi_status` | なし | `Result<YtApiStatus>`（FR-97、仕様決定 EC、§4.24。設定有無、キー無効状態、クォータ残状態、次回リセット時刻を返す） |
| `ytapi_test_connection` | `api_key`（任意） | `Result<YtApiTestOutcome>`（FR-97、仕様決定 EC、§4.24。`videos.list` 1 unit で疎通を検証し、未保存候補キー試行時は保存済み遮断器を変えない） |

`play_video` の `video_id` は URL 各形式（`watch?v=`、`youtu.be/`、`/shorts/`、`/live/`、`/embed/`）と裸の動画 ID の両方を受け取り、サーバ側で正規化する。
開始位置の解決順は「`start_sec` 引数の明示指定 > `video_id` が URL ならその `t=`/`start=` パラメータ > `resume` が true なら履歴位置 > 0」。`t=` は `2630s`・`1h2m3s` のような h/m/s 接尾辞と素の秒数を受理する（仕様決定 AF）。
`pip` は省略時に設定 `pip.default`（§4.5、仕様決定 AJ）で解決し、明示の `true`/`false` は強制 PiP・強制通常窓として既定に優先する。
`play_video` が返す `instance_id` が制御対象の識別子で、UI はアクティブな窓の ID を保持して全操作に付ける。
単一再生でも必須引数に揃え、マルチビュー時の操作経路を初期から担保する（FR-1）。
`player_control` に操作を集約するのは、mpv 側への転送層を一箇所に保つためである。
頻繁に増減するイベント型の操作をコマンド名で細分化しない。
表の引数名は Rust 側の受け取り名（snake_case）で記し、JS 側は camelCase のキーで渡す（`video_id` → `videoId`）。
戻り値とイベントのペイロードは camelCase に直列化される。
`action` は `type` をタグとする列挙で、`pause{value}`（`true` が一時停止、`false` が再開）、`seek{seconds}`（絶対位置の秒数）、`volume{value}`（0〜130 の絶対設定）、`speed{value}`（絶対設定）、`quality{format}`（`ytdl-format` 式の変更、変更後は現在位置を保持してリロード）、`frame_step`、`frame_back_step`、`pip{enabled}`、`audio_device{device}`（音声出力先の切替、§4.8）、`ab_loop_set_a`、`ab_loop_set_b`、`ab_loop_clear`（A-B リピート、§4.11）、`pip_tile{geometry}`（PiP 窓の一括整列、§4.12）、`sub_track{sid}`（字幕選択、§4.13）、`focus_window`（mpv 窓の前面化、§4.14）を取る。
`player_list` は稼働中インスタンスのスナップショット一覧を返す。
一時停止中は `player://state` が流れないため（§3.2）、ページ再読み込み後のカード復元はこの一覧で行う。
`player_set_queue` は連続再生の武装キューを登録する。`items` は今後再生する項目の順序列で、各項目は `uid`＋`video_id` の対（`QueueArmItem`、空列は武装の解除）。`uid` はフロント側のキュー項目のユニーク ID で、継続時に `player://ended` の `continuedUid` としてそのまま返す（BG-10、仕様決定 BK）。`loop_all` は取り出し分を末尾へ戻して巡回させるフラグ（仕様決定 AD）。`base_seq` はフロントが計画した時点の取り出し世代（`player://ended` の `armedSeq`）で、指定時は世代が一致するときだけ置き換え、食い違い（その間に別項目を取り出した）では適用せず false を返す。古い置換で消費済み項目が復活する順序ずれを防ぐための束縛で、拒否はエラーではない。
登録済み項目は次の終端（自然終了・途中失敗）で同一 mpv が先頭から読み込む。
`playlist_import` は YouTube プレイリストを取り込み、各項目を `videos` テーブルへ集約したうえで新規プレイリストへ登録する（FR-10、FR-99、FR-101、仕様決定 R、DZ、EE、EG、§4.26、§4.28）。
`url` は YouTube 系ホスト（youtube.com、youtu.be、music.youtube.com、www.youtube.com）のみ受け付け、`list` クエリを持つ標準プレイリストでは `ytapi` の `playlists.list`（`name` 省略時のみ）と `playlistItems.list`（最大 100 ページ、5,000 件、非公開と削除済み項目を除外）を優先する。
個人用または自動生成リスト（`WL`、`HL`、`LM`、`LL` で始まる ID、`RD` で始まる ID）と公式 API 障害時は `yt-dlp --flat-playlist` へフォールバックし、登録は `playlist_add_many_with_published` により `+00:00` 正規化済みの投稿日時を既存の非 NULL 値を保持したまま補完する。
さらに、`list` パラメータから `is_playlist_source_id` を満たす同期元 ID を抽出できた場合は、`playlists.source_list_id` と `+00:00` UTC 形式の `playlists.synced_at` を保存する。
項目登録や同期メタ保存に失敗したときは作成済みの空プレイリストを削除してからエラーを返す。
プレイリスト名の上限は YouTube 本家と同じ 150 文字（Unicode スカラ値単位）とし、`name` 省略時は取り込んだプレイリストのタイトルの前後空白をトリムして 150 文字超のみ省略記号なしで単純切り詰めし、空のときは「取り込みプレイリスト」とする（仕様決定 DZ、回帰テスト DB-LD-37）。
`playlist_sync` は取り込み済みプレイリストの `source_list_id` を用いてリモート項目を再取得し、未登録の動画だけを末尾へ非破壊追記する（FR-101、仕様決定 EG、§4.28）。
`fetch_title = false` で `playlists.list` を省いて再取得し、単一トランザクションで `INSERT OR IGNORE` による末尾追加と `videos` メタ補強および `synced_at` 更新を行い、更新後 `Playlist` と `addedCount` を `PlaylistSyncOutcome` として返す（`library://playlists_changed` は送出しない）。
`playlist_reorder` は項目順の一括書き換え（FR-11、仕様決定 T）。渡した `video_ids` が
現在の項目と同一集合でない場合は変更せずエラーとする（並行編集の誤適用防止。
検証は `playlist_items` の更新と同じ書き込みトランザクション内で行う）。
`playlist_reorder_lists` はプレイリスト一覧の表示順の一括書き換え（FR-35、仕様決定 BF）。`playlist_reorder` と同じ方針で、渡した `playlist_ids` が現在のプレイリスト全件と同一集合でない場合（欠落・余剰・重複）は変更せずエラーとし、検証と `playlists.sort_order` の 0..n-1 への書き換えを同じ書き込みトランザクションで行う。
`playlist_list` は `ORDER BY sort_order, id` で返し、`playlist_create`（`playlist_import` も同じ経路）は `sort_order` に既存の `MAX(sort_order)+1` を付けて末尾に置く。並べ替え前の全行 0 のデータも id 順のまま崩れず、初回の並べ替え保存で 0..n-1 に正規化される。
フロントは一覧の並べ替え保存を直列化し、飛行中の保存があれば完了を待って最新順で追い送りする。一覧の再取得（`playlist_list`）も飛行中の保存の確定を待ってから行い、保存前の DB 順でローカルの並べ替え結果を巻き戻さない。保存に失敗したら `playlist_list` を取り直して確定済みの DB 順で表示し直す。行アクションの「プレイリストに追加」メニューは同じ `playlist_list` の順序を使い、キューパネルの切替タブ（FR-26）はキュー作成順のまま据え置く。
`category_reorder` はカテゴリ一覧の表示順の一括書き換え（FR-63、仕様決定 CN）。`playlist_reorder_lists` と同じ方針で、渡した `category_ids` が現在のカテゴリ全件と同一集合でない場合（欠落・余剰・重複・未登録）は `MismatchedItems` で変更せず、検証と `categories.sort_order` の 0..n-1 への書き換えを同じ書き込みトランザクションで行う。`category_list` は `ORDER BY sort_order, id` で返し、`category_create` も `MAX(sort_order)+1` で末尾に置く（並べ替え前の全行 0 のデータも id 順のまま崩れない）。UI は設定画面のカテゴリ節にプレイリストと同じ上下ボタン＋ドラッグ＆ドロップの並べ替えを置く（暫定解釈: 並べ替え UI はフィードの購読パネルではなく設定画面に置く。フィード側はチャンネル割り当ての select に留める）。保存の直列化と失敗時の取り直しもプレイリスト一覧と同じ構造で行う。
`playlist_sort` は `published_at` 昇順の一括ソート（one-shot）。`published_at` の無い項目は末尾に寄せ、同キー内は現在順を保つ。
`playlist_reverse` は項目順の一括反転（one-shot、FR-11、仕様決定 Z）。読み出しと書き込みを同一トランザクションで行い、YouTube が新しい順で返すプレイリストを古い順へ変える用途に使う。
フロント側では一括操作（`playlist_sort`・`playlist_reverse`）の実行中に行の並べ替え保存を開始せず、開始前に飛行中の `playlist_reorder` の確定を待つ。一括操作と個別並べ替えの適用順を「確定した並べ替え → 一括操作」に固定し、結果の反映は項目取得の世代管理で行う（操作後は必ず確定済みの DB 順を再取得して表示する）。
`list_feed` はブロック済みチャンネルをクエリで除外し、返却前に動画系 NG フィルタ（§7 の動画系 target）を後段適用する（FR-9）。
`take_open_urls` は deep link の保留分を取り出す初期ドレイン用で、呼び出し後は `app://open_url` イベント経路のみで届く。戻り値とイベントは `{seq, url}` で、seq は重複除去用の配送識別子（§3.4）。
`queue_save` / `queue_load` は一時キューの永続化（FR-30、仕様決定 AY。構造は §4.6、DDL は §8）。`queue_save` は表示メタと `uid`（項目のユニーク ID、BG-10、仕様決定 BK）付きの項目列と現在位置を全置換で書き、`queue_load` は起動時の復元に使う。
`video_meta_lookup` は拡張からのキュー追加（FR-29、仕様決定 AX）で動画 ID だけ判明する項目の表示メタを `videos` 台帳 → `watch_history` の順に補完する。
`video_meta_resolve` は補完が外れた項目を `ytapi` `videos.list` 優先（未設定や失敗や欠落時は InnerTube `player` 応答の `videoDetails` へフォールバック）から遅延解決する（FR-29、FR-98、仕様決定 BD、ED）。
タイトルが取れなければ None を返し、呼び出し側は動画 ID 表示のままとする。
`videos` テーブルの投稿日時や kind や説明文、動的放送状態を後から埋めるメタの遅延解決基盤も同じ `ytapi` 優先と InnerTube `player` フォールバック経路を共用する（FR-53、FR-56、FR-85、FR-96、FR-98、仕様決定 CD、CG、DJ、EB、ED、§4.18）。
`list_feed` はライブ中（`broadcast_state='live'`）走査と非ライブ走査の 2 段階クエリでライブ中項目を先頭配置し、種別フィルタ `live_now`・`upcoming` に対応する（仕様決定 EB）。
`history_list` のカーソルは末尾行の `(last_watched_at, rowid)` の対で、一覧の全順序（`last_watched_at` 降順、同時刻は rowid 降順）と同じ基準で「その行の次（より古い側）から」を取る（FR-52、仕様決定 CC。`history_prune` の保持対象とも同じ順序）。`next_cursor` の有無は `limit`+1 件の取得で確定し、末尾ちょうどのページでも空の次ページを要求しない。`query` はタイトルと `channel_title` への `%...%` 部分一致 LIKE で、`%`・`_`・`\` を退避して利用者入力のワイルドカードを無力化する（FR-61、仕様決定 CL。空・空白のみは絞り込みなし）。一覧取得のページングであり、保持上限 10000 件の剪定運用（仕様決定 AV）とは別物。
`watch_later_add` は `favorite_add` と同じく `video_upsert` で `videos` 台帳へ登録してから `watch_later` へ挿入し、`watch_later_list` は台帳との JOIN で表示メタを取る（FR-59、仕様決定 CJ）。
`library_search` は履歴・お気に入り・プレイリスト項目・あとで見るの 4 区分をタイトルとチャンネル名の `%...%` 部分一致 LIKE（`history_list` の `query` と同じ退避規則）で横断検索する（FR-60、仕様決定 CK）。`query` の空・空白のみは 0 件を返す（暫定解釈）。同一動画が複数区分でヒットしたときは 1 件へまとめ、ヒットした区分の列を `sources` に履歴→お気に入り→プレイリスト→あとで見るの正準順で持つ。表示メタは区分をまたいだ先出の行を使い、空欄は後出の行で補完する。履歴区分は履歴行自身の列に加えて `videos` 台帳のメタでも照合する（履歴行の channel 列が未入力でも台帳にあれば拾う）。結果の並びは履歴の新しい順→お気に入りの新しい順→プレイリストの登録順→あとで見るの新しい順の先出順（暫定解釈）で、`limit` は統合後の件数上限。UI はライブラリ画面の「検索」タブに検索ボックスを置き、各行はヒット区分のバッジを付ける（検索 UI の置き場所は FR-60 が指定しないため、タブ構成に合わせた暫定解釈）。

履歴・お気に入り・プレイリスト項目の削除は「元に戻す」で取り消せる（FR-54、仕様決定 CE）。
ソフトデリート列は持たせず、`*_remove` 系コマンドが削除前の行全体をスナップショットとして返し、
トーストの「元に戻す」アクションがそのまま `history_restore` / `favorite_restore` / `playlist_item_restore`
へ渡して削除前の値で書き戻す。スナップショットはフロント側のメモリ内保持で永続化せず、
トーストの表示時間（約 6 秒）が有効期限となる（暫定）。連続する削除は削除ごとに独立した
トーストとスナップショットを持ち、それぞれ個別に取り消せる（暫定）。
`history_restore` は手動削除による保存抑止（`history_suppressed`）も解除し、
既存行がある場合はスナップショットで置き換える（暫定: 復元は削除直前の状態を正とする）。
`favorite_restore` は登録日時（`added_at`）も削除前の値へ戻す。
`playlist_item_restore` はスナップショットの `position` が空いていれば元位置へ、
他項目に埋まっていれば末尾（`MAX(position)+1`）へ挿す（暫定: 削除と復元の間に
並べ替えや末尾への追加が走った場合の収束先）。同一動画が既に登録済みなら既存行を返す冪等とする。
お気に入りトグル（`VideoActions`）経由の解除も同じトーストで取り消せる。

`history_stats` は `watch_history` を集計して累計視聴時間・チャンネル別内訳・日別内訳を返す（FR-65、仕様決定 CP）。ライブラリの統計タブがそのまま表示する。
1 行の視聴量は「`completed` なら `COALESCE(duration_sec, position_sec)`、それ以外は `position_sec`」で見積もる（暫定解釈: 完了行は位置が 0 へ戻るため動画長で見積もり、再視聴の上乗せはしない）。
チャンネル別は `channel_id` 単位（空文字は `NULL` へ正規化）で視聴時間の降順、同率時は `channel_id` 昇順とする（未設定 `NULL` は 1 つのまとまりとして扱い、`channel_title` のみが判明している他動画との混在で視聴時間が特定チャンネル名へ誤帰属するのを防ぐため `channel_title` は `NULL` 固定とする。上位 50 件までの暫定上限）。
日別は `last_watched_at` の `date()`（UTC 基準の暦日。履歴の日時は `datetime('now')` で UTC 保存のため）の降順。

`data_export` / `data_import` は `channels`、`categories`、`settings`、`playlists`（＋項目）のダンプと復元（FR-62、FR-94、仕様決定 CM、DX）。
ファイル選択は設定画面から `tauri-plugin-dialog` の保存/開くダイアログで行い、選んだパスをそのままコマンドへ渡す。
ダンプ形式は `{ version, exportedAt, channels, categories, settings, playlists }` の JSON で、`version` は `EXPORT_FORMAT_VERSION = 1`。
ローカル環境依存および秘密情報を含む保護 5 キー（`ytdlp.po_token`、`ytdlp.path`、`mpv.extra_args`、`setup.deps_shown`、`youtube.api_key`）は `export_dump` の出力から除外し、`import_dump` では単一トランザクション内の `DELETE FROM settings` 直前に既存 DB の同 5 キーを退避してダンプ側の同 5 キーを読み飛ばした上で復元する（行不在のローカル未設定時は注入せず、空文字 `""` の既存行は保護値として保持する。FR-94、FR-97、仕様決定 DX、EC、回帰テスト DB-LD-31、DB-LD-32、DB-LD-42）。
チャンネル行は `channels` の全列（バックフィル位置・条件付き取得メタを含む）、プレイリスト項目は `position` と `videos` 台帳の表示メタを持つ。
インポートは「ダンプした時点の状態へ戻す」リストア扱いで、対象テーブルの内容をダンプで置き換える（マージではなく置き換え。ダンプに無い行は消える）。
書き込みは 1 トランザクションで行い、先に全内容を検証する（形式版の一致、ID の一意性、`category_id` 参照の有効性、項目の `video_id` 重複に加えて、保護 5 キーを検証ループ先頭で読み飛ばした上で `ExportChannel.channel_id` の `is_channel_id`、`ExportPlaylistItem.video_id` の `is_video_id`、`settings` のキー 1〜128 UTF-8 バイトおよび値 0〜16,384 UTF-8 バイト上限、`playlists.name` のトリム後 1〜150 文字上限とトリム保存を強制し、`ExportPlaylistItem.channel_id` の非 UC 値のみ `None` へ正規化する。回帰テスト DB-LD-33）。
受理できないダンプは `DbError::Import` で拒否して DB を変更しない。
`categories.id` / `playlists.id` はダンプの値をそのまま使い（参照の整合だけ取る。AUTOINCREMENT 採番は最大 ID 以降へ進む）、プレイリスト項目の表示メタは `video_upsert` と同じ規則で `videos` 台帳へ補完登録する（既存メタは壊さない）。
`watch_history` など対象外のユーザーデータは保持する。
インポート成功後、上位層 `commands::system::data_import` は変化した非保護設定キーへ `settings://changed`（未設定へ戻ったキーは `""`）を送出し、テーマ・言語・ショートカット・シークバー区間帯表示（`sponsor.show_segments`）等の購読リスナーへ追従させるとともに、稼働中プレイヤーの `pip.fit_aspect` 即時反映（未設定既定 `true`）、`FeedPoller::sync_after_import`（DB に無い `sched` 除去、自動既読適用、巡回起床）、`MetaResolver::wake_now` を実行する。
フロント側では `SettingsOpsSection` がインポート開始前に `beginImportQueueGuard` で旧プレイリストキューの保存・削除を世代ガードと抑止フラグで遮断しつつプレイリスト ID ごとに最後の操作を保留し、失敗時（`endImportQueueGuard(false)`）は保留操作を `persistChain` へ戻して保存し、成功時は旧プレイリスト向け保留分を破棄したうえで DB サイズ再取得および `handleImported` から設定フォーム、表示設定、ショートカット、カテゴリ一覧、`refreshQueues` を再同期する（回帰テスト QS-03）。

`db_size` / `db_vacuum` / `db_cleanup_orphans` は設定画面の運用節が使う DB メンテナンス（FR-66、仕様決定 CQ）。
`db_size` は `PRAGMA database_list` の `main` ファイルと WAL/SHM サイドファイルの合計バイト数を返す（暫定解釈。ファイルを持たない接続では `page_count × page_size` の近似値）。
`db_vacuum` は接続を 1 本しか持たないため、そのロック内で `VACUUM` をそのまま実行できる。
`db_cleanup_orphans` は孤児行を削除して件数を返す（暫定解釈の対象: `channels` に無いチャンネルの `videos` 行のうち favorites/playlist_items/watch_later/watch_history/queue_items/live_waits/video_bookmarks のどれにも参照されないもの、および `videos` 台帳に無い `video_id` を持つ playlist_items/favorites/watch_later の参照切れ行。`watch_history` は表示メタを自列に持つユーザーデータのため消さない）。
フロントは「インポート」「孤児行整理」の実行前にダイアログで確認し、「VACUUM」はデータを壊さないため確認なしで実行する。

`ytapi_status` と `ytapi_test_connection` は設定画面「依存コマンド」節が YouTube Data API v3 の任意キー状態を確認するために使う（FR-97、仕様決定 EC、§4.24）。
`ytapi_status` は `YtApi` が保持する設定有無、キー無効ラッチ状態、共通枠と検索枠の遮断状態と次回リセット時刻（ミリ秒）を返す。
`ytapi_test_connection` は `api_key` 省略時（または保存済みキーと同値時）に保存済みキーで `videos.list` 1 unit を試し、未保存の候補キーを渡された場合は保存済みキーの遮断器やラッチを変えずに試行結果のみを返す。

### 3.2 イベント（Rust → フロント）

| イベント | ペイロード | 発火条件 |
|---|---|---|
| `player://state` | `{ instanceId, videoId, pause, position, duration, fps, state, volume, speed, mediaTitle, pip, format, audioDevice, subTracks, sid }` | observe_property の変化を間引いて発火[^statesample] |
| `player://ended` | `{ instanceId, videoId, reason, continued, continuedVideoId, continuedUid, armedSeq, closed, errorKind?, errorDetail? }` | 終了またはエラー。`closed` はその終端でインスタンスが畳まれたか（§4.15、FR-43）。`errorKind` / `errorDetail` は `file-loaded` 到達前の `reason="error"` 終端のときのみ付与する（§4.23、FR-95、仕様決定 EA） |
| `player://closed` | `{ instanceId }` | 手動 `player_close`。emitter が先に止まるため `player://ended` は出ず、別ウィンドウがインスタンス消滅を検知するための専用イベント（FR-27） |
| `player://restarted` | `{ instanceId, videoId, attempt }` | IPC 無応答ウォッチドッグによる mpv 自動再起動の開始（§4.9、仕様決定 BE）。インスタンスは消滅しないため `player://ended` は出さない |
| `feed://new_items` | `{ count }` | ポーラーの新着検出、新規購読の初回投入 |
| `feed://kind_updated` | `{ count }` | shorts 非同期判定またはメタの遅延解決で `videos.kind` / `published_at` / `description` が更新された（一覧の再読込を促す。§4.18）。自動既読（§4.19）で既読化があったときも出す |
| `feed://status` | `{ channelId?, level, message }` | 取得失敗と復帰 |
| `chat://message` | `Vec<ChatEvent>` | ポーリング応答 1 回分を 1 バッチとして送出 |
| `chat://status` | `{ videoId?, level, message }` | ポーラーの劣化と停止（フィルタ再構築の失敗通知など `videoId` が null の全体通知もある） |
| `chat://reset` | `{ videoId }` | リプレイの後方シーク再アンカー。対象動画を開くパネルは既表示行を消してから後続の再送分を表示する（FR-24） |
| `chat://open_panel` | `{ instanceId, videoId }` | `chat_popup_return` がメイン窓へだけ発行するパネル復帰要求（FR-27） |
| `sponsor://skipped` | `{ instanceId, videoId, category, segment, action }` | スキップまたは通知（`action` は `"skip"` / `"notify"`） |
| `sponsor://segments` | `{ instanceId, videoId, segments: [{ category, start, end, action }] }` | SponsorBlock 区間の取得完了時にインスタンスごとに送出（FR-36、仕様決定 BI）。区間なしと取得失敗は空列。`action` は `"skip"` / `"notify"` / `"off"` |
| `app://open_url` | `{ seq, url }` | deep link（`yt-browser://open?url=` / `yt-browser://queue?url=`）の受信（§3.4） |
| `library://playlists_changed` | `Playlist`（作成されたプレイリスト） | `playlist_import`・`queue_save_as_playlist` 成功時。表示中の /library が deep link など画面外からの一覧変更を検知するために使う。他のプレイリスト操作コマンドからは現時点で発火しない |
| `settings://changed` | `{ key, value }` | `settings_set` のコミット毎および `data_import` の非保護設定変化時に発火。コミット済みの値を載せるため購読側の再読み取りは不要で、設定値を保持する画面（ホームの逆モードボタンが使う `pip.default` など）が画面外の変更に追従するために使う。秘匿キー（`youtube.api_key`、`ytdlp.po_token`）では送出時に `value` を空文字 `""` へ伏せる（FR-97、仕様決定 EC） |
| `livewait://changed` | `{ videoId? }` | 待機集合の変更（登録・解除・開始検出・終了・自動解除・予定時刻の追随更新）。購読側は `live_wait_list` で一覧を取り直す（FR-44、仕様決定 BT） |
| `livewait://status` | `{ videoId?, level, message }` | 待機の状態通知。開始検出（`notify` 動作・自動再生の成否）、終了・自動解除、状態確認の劣化・復帰をトーストへ流す（FR-44、仕様決定 BT） |

`player://state` は mpv の `time-pos` 変化をそのまま横流しするとイベント洪水になるため、サンプリングで間引いて送る。

[^statesample]: 実装は 300ms のティックで状態スナップショットを比較して変化時のみ送出するため、一時停止中はイベントが流れず、ページ再読み込み後のカード復元は `player_list` コマンド（§3.1）が補完経路になる。

### 3.3 設定キー

`settings_get` / `settings_set` で読み書きする永続設定のキー一覧。
コード側は `SETTING_*` 定数として保持し、CI でこの表と両方向に照合する（scripts/check_docs_consistency.py）。

| キー | 値の形式 | 内容 |
|---|---|---|
| `quality.format` | `ytdl-format` 式 | 画質。プリセットまたは自由記述のフォーマット式（§4.3） |
| `sponsor.categories` | JSON マップ `{"<カテゴリ>":"<動作>"}` | SponsorBlock のカテゴリごとの動作（§4.4）。動作は `skip` / `notify` / `off` |
| `sponsor.show_segments` | `on` / `off` | シークバーへの SponsorBlock 区間帯の表示（§4.4、FR-36、仕様決定 BI）。未設定・その他の値は `on` |
| `wheel.volume_delta` | 数値 | ホイール再生中の 1 ノッチあたりの音量変化量（§4.2、mpv script-opts の `wheel-volume_delta`） |
| `pip.geometry` | `WxH±x±y` | PiP 小窓の位置とサイズ（§4.5、既定 `480x270-40-40`） |
| `pip.quality.format` | `ytdl-format` 式 | PiP インスタンスの既定画質（§4.5）。未設定・空文字は `quality.format` に従う（仕様決定 W） |
| `pip.default` | `on` / `off` | 再生の既定表示を PiP 小窓にするか（§4.5、仕様決定 AJ）。未設定・その他の値は `on`（PiP が既定） |
| `pip.fit_aspect` | `on` / `off` | PiP 小窓のサイズを動画の表示アスペクト比へ追従させるか（§4.5、仕様決定 AL）。未設定・その他の値は `on`（追従する）。受理集合は `pip.default` と同一 |
| `ytdlp.path` | ファイルパス | ユーザー指定の yt-dlp 実行ファイル（§5）。設定画面の依存節の入力欄からも設定できる（FR-72、仕様決定 CW） |
| `ytdlp.po_token` | 文字列 | YouTube の PO Token（FR-86、仕様決定 DK）。空・未設定は未指定。設定時は yt-dlp 呼び出しへ `--extractor-args "youtube:po_token=<値>"` を自動構成する（§5）。値は yt-dlp の `po_token` 引数の形式そのまま。設定画面の依存節の入力欄からも設定できる |
| `hdr.tone_mapping` | mpv `--tone-mapping` の方式名 | HDR→SDR 変換のトーンマッピング（§4.7、仕様決定 Y）。`auto`/空は未指定として mpv 既定 |
| `hdr.compute_peak` | `yes` / `no` | HDR ピーク輝度のフレーム計測（§4.7、仕様決定 Y）。`auto`/空は未指定として mpv 既定 |
| `mpv.extra_args` | 空白区切りの mpv 引数 | spawn 引数の末尾に追加する汎用受け皿（§4.7、仕様決定 Y）。無効な引数は mpv 起動失敗になる |
| `mpv.network_timeout_ms` | 整数（ミリ秒） | mpv のストリーム読み取りタイムアウト（§4.9、仕様決定 BE）。未設定・空・非整数は既定 `30000` で、`0` は無効化 |
| `mpv.hwdec` | mpv `--hwdec` の値 | mpv のハードウェアデコード方式（§4.9、仕様決定 BE）。受理集合は `auto-safe` / `auto` / `auto-copy` / `d3d11va` / `d3d11va-copy` / `dxva2` / `dxva2-copy` / `nvdec` / `nvdec-copy` / `vulkan` / `no`。未設定・空・集合外は既定 `auto-safe`。`no` はドライバ内デッドロック環境での回避策 |
| `feed.show_shorts` | `on` / `off` | フィード一覧に `kind='short'` の項目を含めるか（FR-23、仕様決定 AP）。未設定・その他の値は `off`（除外）。種別フィルタで `short` を明示選択した場合は設定に関わらず表示する。`list_feed` が都度読み取る |
| `feed.notify_new` | `on` / `off` | フィード更新後の新着検出でデスクトップ通知するか（§4.19、FR-58、仕様決定 CI）。受理集合は `feed.show_shorts` と同一で、未設定・その他の値は `off`（通知しない）。ポーラーが新着検出のたびに都度読み取る |
| `feed.auto_read_played` | `on` / `off` | 再生済みの項目を既読にする自動既読（§4.19、FR-64、仕様決定 CO）。受理集合は `feed.show_shorts` と同一で、未設定・その他の値は `off`。起動時とフィード更新後の適用時に読み取る |
| `feed.auto_read_days` | 整数（日数） | N 日経過で既読にする自動既読（§4.19、FR-64、仕様決定 CO）。1 以上の整数だけを受理し、未設定・空・非数・0 以下は既定 `0`（無効）。起動時とフィード更新後の適用時に読み取る |
| `chat.popup_ontop` | `on` / `off` | チャットポップアップ窓を最前面で開くか（§6.2、FR-27、仕様決定 AT）。未設定・その他の値は `on`（最前面）。受理集合は `pip.default` と同一 |
| `chat.popup_geometry` | `WxH±x±y` | チャットポップアップ窓の位置とサイズ（§6.2、FR-67、仕様決定 CR）。論理ピクセルで座標は符号付き・必須。移動・リサイズの窓イベントで自動保存し、次回 `chat_popup_open` で復元する。未設定・形式外は既定サイズ 360x560・位置は OS 任せ |
| `chat.popup_show_author` | `on` / `off` | チャットポップアップに投稿者名を表示するか（§6.2、FR-68、仕様決定 CS）。受理集合は `feed.show_shorts` と同一で、未設定・その他の値は `off`（非表示）。superchat / membership のバッジは設定化の対象外 |
| `chat.popup_font_size` | 数値 | チャットポップアップの文字サイズ px（§6.2、FR-68、仕様決定 CS）。受理範囲は 10〜32 で、未設定・空・非数・範囲外は既定 `14`（範囲と既定値は暫定） |
| `chat.popup_opacity` | 数値 | チャットポップアップ内容の不透明度（§6.2、FR-68、仕様決定 CS）。受理範囲は 0.2〜1.0 で、未設定・空・非数・範囲外は既定 `1.0`。内容の CSS opacity へ適用する（適用先は暫定解釈） |
| `chat.popup_close_on_end` | `on` / `off` | 配信終了および再生終了時にチャットポップアップ窓を自動で閉じるか（§6.2、FR-93、仕様決定 DV）。受理集合は `pip.default` と同一で、未設定・その他の値は `on`（自動で閉じる）。終端や動画切替の時点で都度読み取る |
| `window.screen` | モニター名 | 再生窓を開くディスプレイ（§4.5、FR-31、仕様決定 AZ）。`monitor_list` が返すモニター名。空・未設定・現在の列挙に無い名前は自動（mpv 既定）。PiP 窓の一括整列の対象ディスプレイ解決でも同じ保存値を使う（§4.12） |
| `player.initial_speed` | 数値 | 新規インスタンスの初期再生速度（§4.1、FR-39、仕様決定 BO）。mpv `--speed` へ渡す。受理範囲は 0.25〜4.0 で、未設定・空・非数・範囲外は既定 `1.0` |
| `player.initial_volume` | 数値 | 新規インスタンスの初期音量（§4.1、FR-39、仕様決定 BO）。mpv `--volume` へ渡す。受理範囲は 0〜130 で、未設定・空・非数・範囲外は既定 `100` |
| `player.close_on_eof` | `on` / `off` | 再生完了時の自動クローズ（§4.15、FR-43、仕様決定 BS）。`on` のとき継続再生を伴わない `reason=eof` の終端でインスタンスを畳む。受理集合は `feed.show_shorts` と同一で、未設定・その他の値は `off`（残す）。終端時点の値で都度判定する |
| `player.navigate_on_play` | `on` / `off` | 再生開始時に再生タブ `/` へ自動遷移するか（FR-92、仕様決定 DU）。受理集合は `pip.default` と同一で、未設定・その他の値は `on`（自動遷移する）。フロント側 `ui-prefs.ts` の `navigateOnPlay()` で参照し、`settings://changed` で即時に反映される |
| `live_wait.action` | `play` / `notify` | ライブ待機の開始検出時の動作（§4.16、FR-44、仕様決定 BT）。`play` は新規インスタンスで自動再生、`notify` はトースト通知のみ。未設定・その他の値は `play` |
| `setup.deps_shown` | `on` / `off` | 初回起動の依存検出画面の既出フラグ（§5、FR-75、仕様決定 CZ）。on 系のみ表示済み＝次回以降は出さない。未設定・その他の値は未表示（初回起動で表示する）。受理集合は `feed.show_shorts` と同一 |
| `ui.theme` | `dark` / `light` / `system` | 配色テーマ（FR-76、仕様決定 DA）。色は `app.css` の CSS 変数で持ち、`<html>` の `data-theme` 属性で切り替える。`system` は OS の `prefers-color-scheme` に従う。未設定・その他の値は `dark`。解釈の正は Rust 側 `src-tauri/src/ui.rs` |
| `ui.density` | `comfortable` / `compact` | 一覧の表示密度（FR-77、仕様決定 DB）。`compact` は動画行（VideoRow）の行高・サムネイルを CSS 変数で縮小する（暫定解釈: 対象は VideoRow のみ）。`<html>` の `data-density` 属性で切り替える。未設定・その他の値は `comfortable` |
| `ui.shortcuts` | `on` / `off` | アプリ側キーボードショートカットの有効化（§4.20、FR-79、仕様決定 DD）。受理集合は `feed.show_shorts` と同一で、未設定・その他の値は `off`（暫定解釈の既定）。値の解釈と既定キーマップの適用はフロント側が持つ |
| `ui.language` | `ja` / `en` | UI 言語（FR-81、仕様決定 DF）。i18n の現行ロケールを切り替え、`en` で UI が英語リソース表示になる（未翻訳キーは ja へフォールバックする機構を持つが、en リソースは全キーを網羅）。`<html>` の `lang` 属性と日時・再生数表示のロケールも連動する。`settings://changed` で即時に反映される。未設定・その他の値は `ja`。解釈の正は Rust 側 `src-tauri/src/ui.rs` |
| `ui.confirm_unsaved` | `on` / `off` | 設定画面に未保存の変更がある状態で別タブや別ルートへ離脱するとき確認ダイアログを出すか（FR-91、仕様決定 DT）。受理集合は `pip.default` と同一で、未設定・その他の値は `on`（確認する）。フロント側 `settings/+page.svelte` の `beforeNavigate` で保存済みスナップショットの値を参照する |
| `youtube.api_key` | 文字列 | YouTube Data API v3 の任意 API キー（FR-97、仕様決定 EC、§4.24）。空文字または未設定時は利用せず既存の `InnerTube` と `yt-dlp` のみで動作する。保存前後のトリム後文字列が変化したときのみ `YtApi` の遮断器とラッチをリセットし、ローカル保護 5 キーとしてダンプ出力から除外する |

### 3.4 外部起動（deep link）と Chrome 拡張（FR-17、仕様決定 AC）

外部からの起動はカスタムスキーム `yt-browser://open?url=<encoded>` で受ける。
受信経路は 2 つあり、どちらも `deep_link.rs` が `app://open_url` イベントへ転送する。

- 未起動での起動: OS が新しいプロセスを立て argv にスキーム URL を渡す。
  `tauri-plugin-deep-link` の `get_current()` で setup 時に拾う
- 起動中での転送: `tauri-plugin-single-instance` が 2 つ目のプロセスを抑制し、
  その argv をコールバックで既存プロセスへ渡す

リスナー登録前に届いた分は `PendingOpenUrls` へ溜め、`take_open_urls`
コマンドの初回ドレインで回収する。フロントは listen 登録の完了後に
drain を呼ぶ（先に drain すると ready が立ち、リスナー不在の間に届いた
URL がイベントだけでは届かず失われる）。ドレインで `ready` が立ち以後は
イベント経路のみを使う。ready 判定とバッファ挿入は同じ Mutex 内で行い、
切替中の URL 損失を防ぐ。各配送には `seq` を振り、保留分とイベントで
同一配送が二度届く場合にフロントが seq で重複除去する（URL ではなく
配送単位で識別するため、同じリンクの再オープンは常に処理される）。
スキームアクションは `open`・`queue`（FR-29、仕様決定 AX）・`playlist_add`
（FR-50、仕様決定 CA）の 3 種を受理する。
フロント側の振り分け（`deeplink.svelte.ts`）は、`open` では動画 URL → `play_video` で
その場で再生、プレイリスト URL → `playlist_import` で取り込み、
`watch`+`list` 複合は動画として扱う。`queue` は動画 URL のみ受理し、
`video_meta_lookup` で表示メタを補完してからキューへ追加する
（追加先は行アクションと同じくパネル選択中のキュー、FR-45、仕様決定 BV）
（再生は開始しない）。補完が外れた、または補完結果のタイトルが空の項目は
`video_meta_resolve` で非同期に遅延解決し、結果が届けば表示メタを実タイトルへ
更新して `queue_save` で永続化へ反映する（仕様決定 BD）。キュー表示メタの
更新規則は「既存がフォールバック（タイトル＝動画 ID）の項目に限り後着の実タイトルで
上書き」で、起動時の一時キュー復元での再補完と、`player://state` の `mediaTitle`
到着（URL 形式の未取得値は sanitize で除外）による更新も同じ規則で行う。
`playlist_add` は `playlist_id`（正の整数。欠落・非整数は対象外）で指定した
ローカルプレイリストへ、動画 URL のみを追加する。表示メタの補完と遅延解決は
`queue` と同じ規則（AX・BD）で、解決した実タイトルは `playlist_add` の
再実行で台帳へ反映する（`playlist_items` の行は重複登録しないため位置は保たれる）。
非対応 URL は通知のみで落とさない。

`extension/` の MV3 拡張（ストア未公開、パッケージ化なし読み込み）は
YouTube ページ上のアクション実行とリンク右クリックメニューから起動する。
アクションは「yt-browser で開く」「再生位置を引き継いで開く」「キューに追加」
「プレイリストへ追加」のポップアップ（FR-29・FR-50・FR-51、仕様決定 AX・CA・CB）、
メニューは「yt-browser で開く」と動画リンク上のみ出る「yt-browser のキューに追加」の 2 項目。
アクションは既定で無効化し、ワーカー起動・インストール・ブラウザ起動時に全タブを走査して
対象ページのみ有効化する（BG-11、仕様決定 DN）。メニューは YouTube リンク上のみ出る。
ポップアップ内の対象 URL 判定は `shared.js` の `classifyKind` を直接呼び出して行い、
`background.js` と共通化する。動画 ID 判定は `/shorts/<id>`・`/live/<id>` を含め
11 文字の境界（末尾または `/`）まで検証する（本体 `deeplink.svelte.ts` と同一規則）。
「再生位置を引き継いで開く」はコンテントスクリプト（`content.js`）が
広告再生中（`#movie_player.ad-showing`）を除外した上で、メインプレイヤーと
アクティブな Shorts リールを優先して動画要素の `currentTime` を読み、
`t=<秒>` 付きの URL で `open` を送る（アプリ側の `t=` 解釈は既存の
`parseTimeParam` をそのまま使う）。クリック時にも最新位置を再取得し、
取得できない場合はポップアップ表示時の取得値へフォールバックする。
再生位置が取れない・冒頭付近（1 秒未満）のときはボタンを無効にする。
「プレイリストへ追加」は選択肢をホストの `list_playlists` 要求で埋め、
選んだ ID を `playlist_add` アクションとして送る。一覧が取れない・
プレイリストが無いときは選択肢を無効のままにする。
どちらも動画ページでのみ有効で、プレイリスト単体や対象外ページでは無効のまま。

#### 3.4.1 Native Messaging ホスト（仕様決定 AH、Phase 23）

Phase 19 の拡張は `yt-browser://open?url=` を非アクティブの新規タブで開いていた。
Chrome の外部アプリ確認はそのタブ上に出るため、利用者は毎回タブを移動して承認する必要があった。
Phase 23 で拡張からの受け渡しを Native Messaging に切り替え、さらに Phase 85 でローカル IPC への直接配送と本体バイナリの直接起動フォールバックを導入した。

```mermaid
sequenceDiagram
    participant Ext as 拡張（background.js）
    participant Host as yt-browser（ホストモード）
    participant App as yt-browser（本体）
    participant OS as OS 既定ハンドラ（最終フォールバック）
    Ext->>Host: sendNativeMessage {url, action?, playlist_id?}
    alt 本体起動中（ローカル IPC 接続成功）
        Host->>App: Pipe / Unix socket でスキーム URL を 1 行送信
    else 本体未起動（直接 spawn 成功）
        Host->>App: host_binary_path を Stdio::null() 付きで直接 spawn
    else 直接 spawn も失敗
        Host->>OS: open::that_detached で yt-browser://<action>?url=...
        OS->>App: 既定ハンドラ経由で起動
    end
    Host-->>Ext: {ok: true}
```

- ホスト名：`io.github.tkg_tamagohan.yt_browser`（Native Messaging のホスト名は英小文字、数字、`_`、`.` に限られるため、識別子のハイフンを `_` に置き換える）
- ホストモードの判定：`main.rs` で、Chrome がホスト起動時に渡す引数 `chrome-extension://<ID>/` を検出したら `run()` を呼ばずにホスト処理へ分岐する。
  Windows では `--parent-window=<hwnd>` も渡されるが使わない。
  Tauri の Builder を組む前に分岐するため、single-instance や deep link の初期化は走らない
- 通信：標準入出力で、4 バイトのネイティブエンディアン長と UTF-8 JSON の組を 1 往復だけ行う。
  要求は `{"url": "<対象 URL>", "action": "open" | "queue" | "playlist_add", "playlist_id": <数値>}`
  （`action` 省略は `open`、仕様決定 AX。`playlist_id` は `playlist_add` で必須、FR-50、仕様決定 CA）と、
  URL を取らない `{"action": "list_playlists"}`（拡張の選択肢表示用）の 2 系統とする。
  応答は `{"ok": true}` か `{"ok": false, "error": "<コード>"}` で、`list_playlists` だけは
  `{"ok": true, "playlists": [{"id": <数値>, "name": "<名前>"}]}` を返す。
  エラーコードは `invalid_message`（長さ付き JSON として読めない、`url` が文字列でない、
  必須フィールドが欠けた・形が不正）、`invalid_url`（http(s) の URL でない）、
  `invalid_action`（`action` が受理集合外）、`open_failed`（ローカル IPC・直接起動・OS の既定ハンドラのいずれでも配送できない）、
  `db_unavailable`（`list_playlists` で本体の DB を開けない・読めない）の 5 種で、受け取る要求の長さは 64KiB までとする。
  ホストは `url` が http(s) の URL として解析できることだけを確かめ、動画とプレイリストの振り分けは従来どおり本体の `deeplink.svelte.ts` が行う
- 起動：ホストは組み立てたスキーム URL（`open` は `yt-browser://open?url=<encoded>`、`queue` は `yt-browser://queue?url=<encoded>`、`playlist_add` は `yt-browser://playlist_add?url=<encoded>&playlist_id=<id>`、仕様決定 AX・CA）を以下の 3 段階で配送する
  1. **ローカル IPC 直接送信（最優先）**：本体が `PendingOpenUrls` 登録後に `start_ipc_listener` で待ち受けるエンドポイント（Windows は名前付きパイプ `\\.\pipe\io.github.tkg-tamagohan.yt-browser-nm-ipc`、Linux は `<アプリデータ>/native-ipc.sock`）へ 1 行（`writeln!`）で直接送る。Windows で `ERROR_PIPE_BUSY` の場合は最大 500ms（25ms 間隔）リトライし、Unix ソケットの書き込みタイムアウトは 2 秒とする。本体側は 1 行を受信して `deep_link::handle_open_url` へそのまま渡す
  2. **本体バイナリ直接 `spawn`（未起動時フォールバック）**：ローカル IPC へ接続できないときは、`host_binary_path`（AppImage 環境では `$APPIMAGE`、通常は `current_exe()`）にスキーム URL を引数として渡し、`stdin` / `stdout` / `stderr` をすべて `Stdio::null()` へ切り離したうえで直接 `spawn` する（Native Messaging の標準出力パイプを子プロセスが継承して Chrome 側が終了待ちでハングするのを防ぐため）
  3. **OS 既定ハンドラ（最終フォールバック）**：直接 `spawn` も失敗した場合のみ、従来どおり `open::that_detached`（Windows は ShellExecute 相当、Linux は xdg-open 相当）でスキーム URL を開き、既存の deep link 受信経路（`get_current()` / single-instance）へ流す
- 一覧要求：`list_playlists` はスキームを組まず、本体の DB（`<アプリデータ>/yt-browser.db`）を
  読み取り専用で開き、`playlists` 表を `playlist_list` と同じ `ORDER BY sort_order, id` で読む。
  ホストモードでは Tauri の PathResolver を組めないため、データディレクトリは
  OS ごとに自前で解決する（Windows は `%APPDATA%`、Linux は `$XDG_DATA_HOME` または
  `~/.local/share` 配下のアプリ識別子名）。DB への書き込み経路は持たず、
  仕様決定 AX の「ホストが DB へ直接書き込む経路は持たない」を維持する
- 登録：本体の setup で毎回、ホスト定義 JSON を書き、内容が同じなら書き換えない。
  JSON の `path` は実行中のバイナリの絶対パスとし、AppImage では `$APPIMAGE` を使う（マウント先の一時パスを登録しないため）。
  `allowed_origins` は拡張の固定 ID（`manifest.json` の `key` で固定する）の `chrome-extension://<ID>/` とする。
  拡張 ID は `key` で固定されるためブラウザによらず同一で、Edge や Chromium 系でも同じ `allowed_origins` を使う。
  登録の失敗は警告ログに留め、起動は止めない。
  Phase 79 で登録先をブラウザ別の置き場へ拡張した（FR-88、仕様決定 DM）
  - Windows：JSON をアプリデータ配下の `native-messaging/<ホスト名>.json` に置き、
    `HKCU` 配下の各ブラウザの `NativeMessagingHosts\<ホスト名>` キーの既定値にそのパスを書く。
    キーの起点は `Software\Google\Chrome`・`Software\Microsoft\Edge`・`Software\Chromium`。
    ブラウザ導入の有無は判定せず全対象へ書く暫定解釈（未導入ブラウザの残存キーは無害と判断）。
    `Software\Chromium` は仕様決定 DM の「Edge と Chrome」に対し、FR-88 の「Chromium 系」を
    Windows の Chromium 系ブラウザにも広げた暫定解釈の追加対象
  - Linux：`~/.config/google-chrome/NativeMessagingHosts/<ホスト名>.json` に加え、
    `microsoft-edge`・`chromium` の設定ディレクトリ配下にも置く（`XDG_CONFIG_HOME` があればその配下）。
    Edge と Chromium はブラウザの設定ディレクトリが既にあるときだけ書き込む暫定解釈
    （未導入ブラウザの設定ディレクトリを新規作成しない。
    後から導入した場合はブラウザの初回起動後の本体起動で登録される）
  - 開発ビルド（`pnpm tauri dev`）も同じ処理で登録するため、最後に起動したバイナリのパスが有効になる
- 拡張側：`nativeMessaging` 権限を足し、`sendNativeMessage` の応答で分岐する。
  `chrome.runtime.lastError`（ホスト未登録など）か `ok: false` のときは、従来のスキーム方式でタブを**アクティブ**で開いてフォールバックし、操作元の `tabId` が指定されている場合はそのタブ単位（未指定の全体操作時は拡張全体）でバッジ `!` とツールチップに理由を出す（仕様決定 DO）。
  フォールバックのスキーム URL も要求と同じ action で組み立てる（`queue` 操作は `yt-browser://queue?url=`、`playlist_add` 操作は `playlist_id` を付けた `yt-browser://playlist_add?url=`）。
  成功時は該当タブのバッジを消し、`tabId` 指定のない操作の成功時は記録済みの全タブと拡張全体のバッジを消す。
  アクション実行はポップアップ（「yt-browser で開く」「再生位置を引き継いで開く」「キューに追加」「プレイリストへ追加」）になり、
  プレイリスト単体のページではキュー追加・プレイリスト追加を無効化する（FR-29・FR-50、仕様決定 AX・CA）。
  ポップアップのプレイリスト選択肢は `list_playlists` の応答で埋め、失敗時は選択肢を無効のままにする

## 4. 動画再生サブシステム

### 4.1 mpv の起動と制御

mpv を子プロセスとして起動し、`--input-ipc-server` でソケットを開かせる。
ソケットは Linux が Unix ドメインソケット、Windows が名前付きパイプになる。

```text
mpv --idle=yes
    --input-ipc-server=<runtime_dir>/mpv-<instance>.sock
    --ytdl=yes
    --ytdl-format=<設定値>
    --hr-seek=yes
    --cache=yes
    --hwdec=<mpv.hwdec 値>
    --keep-open=yes
    --speed=<player.initial_speed 値>
    --volume=<player.initial_volume 値>
    --stream-lavf-o-append=timeout=<mpv.network_timeout_ms×1000>
    --log-file=<app_log_dir>/mpv-<アプリpid>-<instance>-<世代>.log
    --script=<app_data>/mpv/wheel.lua
    --script-opts=ytdl_hook-ytdl_path=<yt-dlp のパス>,wheel-volume_delta=<設定値>
```

Windows の `--input-ipc-server` は `\\.\pipe\yt-browser-mpv-<instance>-<pid>`（名前付きパイプ、アプリ多重起動の衝突回避にプロセス ID を含める）を渡す。名前付きパイプはファイルシステムに実体を持たないため、出現待ちは `Path::exists` ではなく接続プローブで判定する。

`--stream-lavf-o-append` と `--log-file` は応答停止対策（§4.9、仕様決定 BE）のための常時付与で、前者は設定 `mpv.network_timeout_ms` の値（0 は省略して無効化）をマイクロ秒へ換算して渡す。

`ytdl_path` を明示するのは、同梱 yt-dlp とシステム yt-dlp が混在する環境でどちらが使われるかを確定させるためである。
`wheel-volume_delta` も同じ `--script-opts` の値に併合される。
mpv のリスト型オプションは同じ指定を重ねると後が前を上書きするため、全エントリを 1 つのカンマ区切り値にまとめて渡す（設定キーは `wheel.volume_delta`、§4.2）。

設定 `ytdlp.po_token` がある場合は `--ytdl-raw-options=extractor-args=youtube:po_token=<値>` を付ける
（FR-86、仕様決定 DK、§5）。mpv の `ytdl-raw-options` は `key=value` 形式で ytdl_hook が yt-dlp 起動引数へ展開するため、
ytdl_hook 経由のストリーム解決にも PO Token が伝わる。起動引数のため変更は次回の再生開始から有効。

送受信の例。

```json
{"command": ["loadfile", "https://www.youtube.com/watch?v=XXXX", "replace"]}
{"command": ["set_property", "pause", true]}
{"command": ["seek", 30.5, "absolute"]}
{"command": ["frame-step"]}
{"command": ["frame-back-step"]}
{"command": ["observe_property", 1, "time-pos"]}
{"command": ["observe_property", 2, "pause"]}
{"command": ["observe_property", 3, "duration"]}
{"command": ["observe_property", 4, "video-params"]}
```

監視するプロパティは `time-pos`、`duration`、`pause`、`eof-reached`、`media-title`、`paused-for-cache`、`video-params`（fps 表示用）、`volume`、`speed`、`audio-device`（§4.8）、`track-list`・`sid`（字幕選択、§4.13）。

`--speed` と `--volume` は初期速度・初期音量の設定値（FR-39、仕様決定 BO）をそのまま渡す。起動引数で適用するため変更は次回の再生開始から有効で、稼働中インスタンスへの速度・音量の変更は `player_control` 経由のセッション限りの変更として従来どおり扱う。
IPC 接続確立と `observe_property` 登録の直後（最初の `loadfile` を送る前、ウォッチドッグ再起動後の再接続も同じ順序）に、`["request_log_messages", "error"]` と `["change-list", "ytdl-raw-options", "append", "verbose="]` を順に送信して応答を受け取る（FR-95、仕様決定 EA、§4.23）。
どちらかのコマンドが失敗しても警告をアプリログへ書くだけで起動と再生は続行する。
受信側は 1 ソケットにつき 1 読み取りタスクを持ち、`event` 行を購読者に振り分ける。

視聴履歴のチャンネル情報補完（仕様決定 DY、回帰テスト DB-LD-34）は、`history_upsert` と `history_update_progress` で既存非空値を保持しつつ `videos` → `live_waits` → `queue_items`（`channel_title` のみ）の順で SQL 補完を行う。
ライブ待機からの自動再生は仕様決定 BT(3) に従い再生開始前に `live_waits` 行を削除するため、`livewait::auto_play` が削除前に保持していた `LiveWait` の `channel_id`・`channel_title`・`title` を `HistoryChannelHint` として `PlayerManager::play_with_channel_hint` へ渡し、`history_upsert` 直後かつ `VideoStartHook` 発火前に `history_set_channel` で同期書き戻しする（既知 `channel_id` がある場合に不要な外部解決が走らない順序を保証する）。
DB にチャンネル情報が無い未購読動画向けには、`PlayerManager` に `VideoStartHook` を設けて `play`、`switch`、連続再生 `continued: true` の 3 契機で `players` ロック解放後に発火し、`lib.rs` から同一 `video_id` の in-flight 重複抑止（RAII `Drop` 解放の `InFlightSet`）付きバックグラウンド処理で `watch_history.channel_id` が空かつ削除抑止中でない場合に限り `YtApi::videos_list` → 失敗または UC ID 欠落時は `InnerTube::video_meta` → 失敗または UC ID 欠落時は 15 秒タイムアウト付き `yt::video_channel_ref`（単一 JSON 応答から参照候補・`channel_title`・`title` を同時抽出し、参照候補が無く `channel_title` のみ取れた場合も保持）を呼んで `Db` ロック内で `history_suppressed` を再確認する順序非依存 UPSERT の `history_set_channel` で書き戻す（`mpv` から `innertube` への直接依存を持たず、`playing_channel` 第 3 段も同じヘルパ `resolve_video_channel` を共用し、`ytapi` で得たタイトル類を後段フォールバックへ引き継ぎつつ購読用 `input` と検証済み正規 UC `channel_id` を型分離する）。

### 4.2 コマ送り

`frame-step` と `frame-back-step` はデコード単位の移動なので、秒数換算や fps 推定を伴わず、丸め誤差が原理的に発生しない[^drift]。
逆向き移動は `hr-seek=yes` を前提とし、デコード済みバッファが浅いソースでは最初の 1 回だけ遅延し得る点を仕様として明記する。

ホイールの条件分岐は mpv の input 機構に属するため、アプリ同梱の Lua スクリプトで実装する。

```lua
-- wheel.lua: 一時停止中はコマ送り、再生中は音量（設計書 §4.2 / 仕様決定 D）
-- 音量の変化量は script-opts の wheel-volume_delta（設定キー wheel.volume_delta）で上書きできる
local options = { volume_delta = 2 }
require("mp.options").read_options(options, "wheel")

local STEP_UNMUTE_DELAY = 0.15
local saved_mute = nil
local unmute_timer = nil

local function silent_step(cmd)
  if saved_mute == nil then
    saved_mute = mp.get_property_bool("mute") or false
  end
  mp.set_property_bool("mute", true)
  mp.command(cmd)
  if unmute_timer ~= nil then
    unmute_timer:kill()
  end
  unmute_timer = mp.add_timeout(STEP_UNMUTE_DELAY, function()
    unmute_timer = nil
    if saved_mute ~= nil then
      mp.set_property_bool("mute", saved_mute)
      saved_mute = nil
    end
  end)
end

local function wheel(ev, paused_cmd, playing_delta)
  if ev.event ~= "press" and ev.event ~= "down" then return end
  if mp.get_property_bool("pause") then
    silent_step(paused_cmd)
  else
    mp.commandv("add", "volume", playing_delta)
  end
end

mp.add_key_binding("WHEEL_UP",   "yb_wheel_up",   function(e) wheel(e, "frame-step",       options.volume_delta) end, {complex=true})
mp.add_key_binding("WHEEL_DOWN", "yb_wheel_down", function(e) wheel(e, "frame-back-step", -options.volume_delta) end, {complex=true})
mp.add_key_binding(",", "yb_frame_back_step_key", function() silent_step("frame-back-step") end)
mp.add_key_binding(".", "yb_frame_step_key",      function() silent_step("frame-step") end)
mp.register_script_message("yb_frame_step",      function() silent_step("frame-step") end)
mp.register_script_message("yb_frame_back_step", function() silent_step("frame-back-step") end)
```

アプリ側 UI ボタンとキーバインドは `player_control` 経由で `script-message` を送り、Lua 側のラッパへ委譲する。
割り当ての既定は仕様決定 D、音量の変化量は設定 `wheel.volume_delta` を script-opts の `wheel-volume_delta` として mpv 起動時に注入する[^wheelconf]。
wheel.lua の書き出しに失敗してスクリプト未搭載で起動した場合は、アプリ側のコマ送りを素の `frame-step` / `frame-back-step` 直送信へ縮退させる（縮退経路でもコマ送り自体は動くことを優先し、無音化だけが欠ける状態に留める）。

コマ送りの操作中は音声を出力しない（FR-22、仕様決定 AO）。
mpv はステップ実行時に短い音声断片を出しうるため、実現方式は「ステップを `mute=yes` の窓で包み、タイマーで元のミュート状態へ復帰する」`silent_step` ラッパとした。
mpv 標準の `,` / `.` キーバインドは `wheel.lua` や `player_control` を通らないため、スクリプト側で上書きバインドして同じラッパへ向け、mpv 窓上の経路をすべて包む。
連続ステップでは復帰タイマーを張り替えて最初に捕捉したミュート値で復帰する。窓の途中でユーザーがミュートを切り替えた場合は開始時の値で上書きされ、窓の途中で再生再開した場合は窓の残り時間だけ無音が残る（いずれも既知の制約）。
ミュート窓の長さ（実装値 0.15s）は実機検証で決めた値であり、音の漏れが残る環境では調整対象とする。
`--script-opts` への注入は起動時に限られるため、設定の変更は次回の再生から有効になり、稼働中のインスタンスには適用されない。

[^drift]: yt-frame-scrub で発生した「`currentTime * fps` の丸めによる着地ずれ」はシークでフレームに寄せる方式固有の問題であり、mpv のコマ送りはデコーダが 1 フレーム進める方式のため推定自体を行わない。
[^wheelconf]: Phase 2 で確定した注入方式で、Lua 側は `mp.options.read_options(options, "wheel")` が起動時に 1 度だけ読むため、スクリプト側での再読み込みや差し替えの経路は持たない。

### 4.3 画質選択

画質は `ytdl-format` の式で表現する。
設定にはプリセットと自由記述の両方を用意する。

| プリセット | 式 |
|---|---|
| 1080p 上限 | `bv*[height<=1080]+ba/b[height<=1080]` |
| 1080p60 優先 | `bv*[height<=1080][fps>30]+ba/bv*[height<=1080]+ba/b[height<=1080]` |
| AV1 優先 | `bv*[vcodec^=av01][height<=1080]+ba/bv*[vcodec^=vp9][height<=1080]+ba/b[height<=1080]` |
| 最高画質 | `bv*+ba/b` |

変更は `set_property ytdl-format` + `loadfile ... replace` で再生中に適用する。

### 4.4 SponsorBlock（技術方針 N）

`GET https://sponsor.ajay.app/api/skipSegments?videoID=<id>&categories=[...]` を再生開始時に取得する。
`time-pos` の監視で現在位置が区間 `[start, end)` に入ったら `seek` で `end` に飛ばし、`sponsor://skipped` を発火する。
スキップはアプリ側の責務に寄せるため、mpv 側の SponsorBlock スクリプトには依存しない。
カテゴリごとの「スキップ / 通知のみ / 無効」は設定で持つ。

取得した区間は判定用にインスタンスへ差し込むと同時に `sponsor://segments` で UI へ送り、プレイヤーカードのシークバー上に色帯として重ねる（FR-36、仕様決定 BI）。
シークバーは `input[type=range]` の値丸めでドラッグ終点がずれる問題（BG-8）を避けるため、Pointer Events でピクセル→割合→秒を直接換算する自前スライダーとし、左右キー ±5 秒と Home/End のキーボード操作を備える。
帯の描画は設定 `sponsor.show_segments`（既定 `on`）が on のときだけ行い、動作が `off` の区間は出さない。
動作別の色分けはせず単色とし、カテゴリ名は帯のホバーで示す。
取得の応答が遅れて再生中動画が変わっていた場合は、前動画の区間を差し込みも送出もしない（応答時の video_id 照合）。
区間なしと取得失敗は空列を送り、フロントは `player://ended`（継続を含む）と `player://closed` でインスタンスの区間保持を消す。

### 4.5 PiP とマルチビュー

マルチビューは mpv インスタンスを複数立てるだけで成立する。
PiP は mpv を `--ontop --no-border --geometry=WxH+X+Y` で小窓起動したものを指す。
アプリのウィンドウにはピクセルを持ち込まないので、WebView との合成は発生しない。
`ontop`・`border`・`geometry` はいずれも起動後に `set_property` で変更できるため、稼働中インスタンスを後から PiP 化・解除できる（`player_control` の `pip` アクション、`PlayerState.pip` で状態を伝える）。小窓の位置とサイズは設定 `pip.geometry`（mpv の `WxH±x±y` 形式のみ受理、既定 `480x270-40-40`）で変更する。

PiP 小窓のサイズは動画の表示アスペクト比へ追従する（FR-19、仕様決定 AL）。
追従が有効なとき `pip.geometry` の WxH は上限枠として扱い、映像の表示比率を保ったまま内接するサイズへ丸める（例: `480x270-40-40` の枠に対し約 2.39:1 の動画は約 `480x201`、9:16 の縦動画は約 `152x270`）。
起動時、PiP 化、および一括整列（`pip_tile`）では位置指定（`±x±y`）を含めて適用する。
一方、稼働中の `video-params` 変化や設定変更に伴う `reapply_pip_geometry` では、位置オフセットを含まないサイズ専用文字列（`WxH`、`fit_pip_size`）のみを送り、ユーザーが手動移動した位置を `pip_base` へ引き戻さない（FR-103、仕様決定 EJ）。
アスペクト比は監視済み `video-params` プロパティの `aspect`（代替は `dw`/`dh`、`w`/`h`）から取り、比率が変わったときや設定変更時に `set_property geometry` で再適用する。
比率の再通知や取得不能な変化ではサイズを動かさず、直前送信値とサイズ部が一致する再送信も `geometry_already_applied` で抑止するため、ユーザーの手動リサイズは次の比率変化まで維持される。
また、通常ウィンドウを含む全インスタンスの起動引数へ `--auto-window-resize=no` と `--force-window=yes` を既定で付与し、同じアスペクト比で解像度のみが変わる遷移や `pip.fit_aspect=off` 時の異比率遷移で mpv が勝手にウィンドウをリサイズまたは再生成しないようにする（FR-103、仕様決定 EJ）。
さらに `OBSERVED_PROPERTIES` で `fullscreen` を監視し、`fullscreen == true` の間は `reapply_pip_geometry` の送信を抑止して保留フラグを立て、フルスクリーン解除時（`true -> false`）に `pip.fit_aspect=on` ならサイズのみを遅延再適用する。
フルスクリーン状態から `set_pip(true)` を実行する経路は `window-maximized` と同様に解除・猶予待機・PiP 解除時の復元を行う。
追従の切替は `settings_set` が稼働中インスタンスへ即時反映する。
連続再生・ループ遷移では同一プロセスの `video-params` 更新経由で追従が継続する。

起動時の画質式は「`play_video` の `format` 引数（インスタンス別指定）> PiP なら `pip.quality.format` > `quality.format`」の順で解決する（仕様決定 W、実装レベル細目「PiP 画質の解決順」）。稼働中インスタンスの画質はプレイヤーカードの画質選択から `player_control` の `quality` アクションで変えられる。この変更は DB に保存せずセッション内に限り有効で、次回再生は既定画質に戻る（仕様決定 X）。現在の適用値は `PlayerState.format` としてカードへ伝える。

再生の既定表示は PiP とする（FR-18、仕様決定 AJ）。`play_video` の `pip` 引数は省略時に設定 `pip.default`（`on`/`off`、未設定・その他の値は `on`）で解決し、明示の `true`/`false` は強制 PiP・強制通常窓として既定に優先する。PiP が既定のため `pip.quality.format` はほぼ全再生の起動画質式として機能する（解決順自体は変更しない）。連続再生・ループの遷移は同一 mpv プロセスで行われ、`ontop`・`border`・`geometry` は遷移を跨いで維持される。

再生窓を開くディスプレイは設定 `window.screen` で選ぶ（FR-31、仕様決定 AZ）。設定画面の「再生窓」節は `monitor_list` コマンドが返す接続中モニターの列挙からモニター名を選ばせ、空・未設定は自動（mpv 既定）とする。保存値のモニター名は `PlayerManager::play` が spawn のたびに `available_monitors()` の列挙順インデックスへ解決し、`--screen=<番号>` として mpv 起動引数に渡す。保存名が現在の列挙に無いときは `--screen` を渡さず mpv 既定にフォールバックする。`--screen` は起動時引数のため稼働中インスタンスの単独移動には使わないが、PiP 窓の一括整列（§4.12、FR-41）は同じ保存値を整列先の解決に使う。`--geometry` の位置座標は指定ディスプレイ上の相対座標として mpv が解釈する。

### 4.6 連続再生キュー（FR-10、仕様決定 S）

キューはフロント側の状態（`queue.svelte.ts`）に持つ。一時キューは DB へ永続化する
（FR-30、仕様決定 AY。後述）。
ライブラリの項目から「ここから連続再生」を選ぶと、その項目を通常の `play_video` で起動し、
同時に今後の項目列を `player_set_queue` でバックエンドへ武装する。
対象プレイリストのキューが実行中の場合は新しいインスタンスを起こさず、
`player_switch` で既存インスタンスへ開始項目を読み替えてセッションを
引き継ぐ（窓位置を保つ、FR-26）。`player_switch` は切り替え前の項目の
再生位置を履歴へ保存し、読み替えで発生する旧ファイルの `end-file` は
replace 予約で終端扱いせず、読み替え後の武装キューは一度空へ戻してから
フロントが `player_set_queue` で張り替える。開始位置の解決順は
`play_video` と同じ（§3.1）。
mpv が終端（自然終了・途中失敗）を迎えると emitter が武装キューの先頭を取り出し、
同一 mpv で `loadfile` により先頭から読み込む。`--keep-open=yes` 下では EOF 後の mpv が `pause=true` で残るため、読み替え時に `set_property pause false` も送って一時停止を解除する。
また、遷移前にフルスクリーンだった場合は環境差による解除を防ぐため `load_video_inner` 内で `set_property fullscreen true` を再保証し、自動再起動（`respawn`）の実行時設定復元でも `fullscreen` を復元する（FR-103、仕様決定 EJ）。
`player://ended` の `continued` が
true のときフロントはキュー位置を照合するだけで、通常の遷移では再登録しない。
即時の継続は武装キューが将来分をまとめて持つためフロントの再登録を待たない
（再登録が終端に間に合わず継続が途切れる競合の対策、仕様決定 AD）。
モード変更やキュー変化による登録は `baseSeq` に世代を載せて送り、
遷移が挟まって世代ずれで拒否された意図だけを再適用する。拒否応答時に
観測世代が進んでいれば即時に最新意図で再送し、イベント未着なら次の
終端イベント（`armedSeq` の最新世代）で張り直す。
キュー項目は `uid`＋`videoId` の対（`QueueEntry`）で、uid はフロントが
採番するキュー内一意の連番 ID（BG-10、仕様決定 BK）。一時キューの
uid は `queue_items.uid` 列として DB にも永続化される（§8）。
継続先の照合を uid で行うため、同一動画の連続登録・削除・並べ替えで
キュー位置がずれない（video_id 基準では同一動画を区別できず
queue drift として許容していた従来の制約を解消した）。
プレイリスト側の編集はキューのスナップショットへ反映されず、
武装した時点の項目が流れる。
インスタンスの `video_id`・履歴・SponsorBlock 区間は項目ごとに更新される。
履歴は読み込み直後に `history_upsert` で行を確保し、SponsorBlock 区間は
項目ごとに再取得して差し替える。

ループ再生（FR-16、仕様決定 AA）も同じ武装機構で実現する。ループ状態
（なし / プレイリスト全体 / 1 項目）はインスタンスごとにフロントが持ち、
武装対象の選択で表現する。1 項目ループは現在項目を、全体ループは末尾到達で
先頭項目を武装し、キューの無いインスタンスでは全体ループも現在項目の
繰り返しとなる（1 項目ループはキュー中も次へ進まない）。
`player://ended` は継続先の項目を `continuedUid`（項目のユニーク ID、
BG-10、仕様決定 BK）と `continuedVideoId` の両方に載せ、フロントは
`continuedUid` で継続先の項目を特定してキュー位置を同期する
（`reconcileIndex` の uid 照合。一覧に無い uid は位置据え置き）。
ループが継続している間（`continued` かつ
モードが「なし」以外）は終了トーストを抑制し、イベント自体はキュー進行の
ため発行を続ける。各周回は終端のたびに履歴へ完了が保存され、履歴行は
動画単位のままその都度完了として更新される（周回数の行は増やさない）。

登録を伴わない一時キュー（キュースタック）も同じ武装機構で扱う（FR-20、仕様決定 AM）。
行アクションは「キューに追加」（`queueAdd`、対象キューの末尾）と「次に再生」
（`queuePlayNext`、実行中は現在項目の直後・未実行は先頭）で、
追加は再生を開始せず積み上げるだけとする。
「キューに追加」の追加先はキューパネルで選択中のキュー（一時キュー・
プレイリストキューの双方、FR-45、仕様決定 BV）で、選択が無い・
消滅済みなら一時キューとする（`resolveAddTarget`）。対象選択の UI は
増やさず、パネルのタブ選択を対象指定として使う。「次に再生」は
従来どおり一時キュー固定とする。
一覧・編集（並べ替え・個別削除・残りシャッフル・全消去）はナビのキュー入口と
キューを背負うインスタンスのカードから開く共通パネル（`QueuePanel`）で行い、
編集後は実行中キューなら `player_set_queue` を張り替えて順序へ反映する。
「残りをシャッフル」（`queueShuffleRest`、FR-46、仕様決定 BW）は
現在位置より後の項目をランダムに並べ替える（`shuffleTail`）。
項目一覧の順序変更として扱い、実行中キューなら同じ再武装経路で
連続再生へ反映する（バックエンドの取り出しロジックは不変）。
ループモードとは独立で、繰り返しの動作は従来どおりとする。
再生中の項目を削除しても再生は止めないが、その場合 `index` が指すのは
未再生の次項目になるため、`playingCurrent` フラグで武装対象の先頭を
切り替える（次項目を武装から落とすと再生されずに飛ばされる）。
項目の表示メタ（タイトル・チャンネル名・サムネイル）は `queueMeta` に持つ。
一時キューの分は項目列と現在位置とともに DB へ保存する（FR-30、仕様決定 AY）。
プレイリストキューの表示メタはセッション内メモリのみで DB には保存しない
（現在位置は FR-48・仕様決定 BY で永続化する。項目列は `playlist_items` を
正とするため表示メタは復元時に再取得する）。プレイリストキューの
スナップショット作成時はプレイリスト項目のメタをそのまま登録するため、
キュー内の一覧は動画 ID ではなく動画名で表示される。

キューパネルの「プレイリストとして保存」は、選択中キューの項目を
順序どおり新規プレイリストへ複製する（FR-47、仕様決定 BX）。
名前入力で `queue_save_as_playlist` を呼び、バックエンドが
`playlist_create`＋`playlist_add_many` で作成から項目登録までを済ませる。
元のキューは保持し、複製した項目列は新しいプレイリストのものであって
キューの uid は引き継がない（そのプレイリストからキューを作ったときに
新規採番される）。`playlist_items` の主キー制約上、キュー内の
同一動画の重複は複製先で潰れて先出の位置を保つ。
作成に成功したら `library://playlists_changed` で新規プレイリストを通知する。

キューは一時キュー 1 個（`playlistId` なし）とプレイリストごとの
キュー（最大 1 個）を同時に保持する（FR-26、仕様決定 AS）。
フロント側では `queues` マップ（キーは `playlistId`、一時キューは `null`）で
管理し、各キューは項目列・現在位置・実行インスタンスを独立に持つ。
複数のキューが別々の mpv インスタンスを背負って同時に連続再生でき、
武装・世代管理・ループ状態はこれまでどおりインスタンス単位で動く。
「キューに追加」はキューパネルで選択中のキューへ入る（FR-45、
仕様決定 BV）。「次に再生」は実行中キューの有無に関わらず常に
一時キューへ入る。
プレイリストキューは連続再生開始時点の項目列スナップショットを持ち、
開始後のプレイリスト編集は反映されない（「キューに追加」による
キュー側への追記はスナップショットへの変更であって、
プレイリストへは反映されない）。

キューの寿命は種別で分かれる（FR-26）。「連続再生を止める」
（`queueStop`）はインスタンスをキューから外すだけで、一時キューは項目だけ
残して位置を先頭に戻し、プレイリストキューは項目と現在位置を残して
パネルの「再生」で保存位置から再開できる。非継続の終端イベントでは
`queueEndOutcome` が処置を決める: プレイリストキューで末尾項目の
`eof` 終了は消費完了として位置を先頭に戻してキューを残し、それ以外の
終端（`quit`・`stop`・`error`・`process_exit` などのインスタンス消失）では
キューを畳む。なお途中項目の終了直後に継続先の読み込みが失敗した場合も
`reason=eof`＋非継続で届くため、消費完了の判定は `reason` に加えて
「現在位置が末尾項目」「終了した項目が末尾項目」の双方で行う。
キューの寿命は `player.close_on_eof` による窓・カードの存否とは独立に
適用される（§4.15。off で残されたインスタンスでも消費完了の扱いは同じ）。
全消去と対象プレイリストの削除ではキューを畳む（`discardQueue`）。
一時キューはエントリを残して中身を空に、プレイリストキューは
エントリごと消す。「ここから連続再生」による上書きはエントリを畳まず、
項目列と位置を新しいスナップショットへ差し替える（`startQueue`）。
実行中のキューへの再実行は同じインスタンスへ引き継ぐためインスタンスを
外さず、停止中または別インスタンスへの置き換えでは旧インスタンスを
外したうえで差し替える。一覧と表示メタを
破棄する際は、いずれのキューにも残らない動画の `queueMeta` 項目をあわせて
解放する。

`QueuePanel` は上部のタブで表示対象キュー（一時キュー＋存在する
プレイリストキュー）を切り替え、選択中のキューの一覧と編集を行う。
タブ選択は「キューに追加」の追加先指定でもある（FR-45、仕様決定 BV）。
選択中のキューが消滅した場合は一時キューを表示対象に戻す。
キューを背負うプレイヤーカードの「キュー」ボタンは自分のキューを
選択状態でパネルを開く。ループ状態はインスタンス単位のままで、
キューの帰属に関わらず既存の振る舞いを変えない。

一時キューは DB へ永続化する（FR-30、仕様決定 AY）。保存は write-through で、
一時キューの全ミューテーション（追加・挿入・削除・移動・位置の進行・停止・
開始・消滅）の後に `queue_save` で項目列（表示メタ付き）と現在位置を全置換する。
起動時は `queue_load` で停止状態（実行インスタンスなし）として復元し、
保存した現在位置を保持する。復元は deep link の保留分ドレインより先に
完了させ、アプリ未起動からのキュー追加（`yt-browser://queue?url=`、
FR-29）が復元済みキューの末尾へ追記される順序を保つ。
キューの消滅（消費完了・インスタンス消失・全消去）時は DB 上の項目も消す。
アプリ終了は消滅理由に含めないため、実行中に終了したキューは
「停止中・中断位置保持」として復元され、キューパネルの「再生」で
保存位置から継続できる。保存実体は §8 の `queue_items`（`position` の
連番を主キーとして同一動画の重複を許容し、項目のユニーク ID `uid`
（BG-10、仕様決定 BK）と `video_id`・`title`・`channel_title`・
`thumbnail_url` を項目行へ持って `videos` 台帳を汚染しない）と
`queue_state`（`playlist_id` が NULL の行の `current_index`）とする。

プレイリストキューも現在位置を DB へ永続化する（FR-48、仕様決定 BY。
仕様決定 AY の「プレイリストキューは DB に保存しない」を改訂）。
`queue_state` は v17 マイグレーションでキューごとの行へ広がり、
`playlist_id` NULL の行（id=1）が一時キュー、NULL 以外の行が
プレイリストキュー（playlist_id は対象プレイリストへの FK、
ON DELETE CASCADE）を表す。保存実体は playlist_id と現在位置のみで、
項目列は `playlist_items` を正として複製しない。
プレイリストキューの各ミューテーション（開始・停止・位置の進行・
項目の削除・移動・消費完了時の位置リセット）の後に
`queue_playlist_save` で位置を write-through し、キュー消滅時は
`queue_playlist_clear` で行を消す（対象プレイリストの削除では
FK の CASCADE でも消える）。
起動時は `queue_playlist_load` で永続化されたプレイリストキュー一覧を
読み、各キューの項目列は `playlist_items` から取り直して停止状態
（実行インスタンスなし）として組み立てる。復元したキューの項目の
uid は新規採番とし、表示メタは `playlist_items` のもので埋める。
対象プレイリストが空なら復元せず、残存する保存行も消す。
一時キューの復元（FR-30）とは独立に動作する。

### 4.7 HDR 設定と mpv 追加引数（INV-1、仕様決定 Y）

Windows 実機調査（INV-1）の結論として、mpv 0.41 は既定 `vo=gpu-next` + `gpu-api=auto`
（→d3d11）で DXGI swapchain の色空間書き換えによる HDR 出力経路を自力で張れるため、
Windows Auto HDR へ依存させる設定は不要と判断した。
アプリ側で露出するのは変換方法の指定のみとし、vo / gpu-api / `target-colorspace-hint`
等は設定化せず `mpv.extra_args` の汎用受け皿に任せる。

| 設定キー | 反映先 | 備考 |
|---|---|---|
| `hdr.tone_mapping` | `--tone-mapping=<v>` | 受理集合は `clip` / `mobius` / `reinhard` / `hable` / `gamma` / `linear` / `spline` / `bt.2390` / `bt.2446a` |
| `hdr.compute_peak` | `--hdr-compute-peak=<v>` | 受理は `yes` / `no` のみ |
| `mpv.extra_args` | spawn 引数の末尾へ空白分割で追加 | 無検証の汎用受け皿。末尾配置のため固定引数を上書きできる。`"..."`・`'...'` で空白を含む値を 1 引数にできる（バックスラッシュはエスケープに解釈しない。引用開始は引数先頭または `=` 直後のみで、値の途中の引用符はリテラルとして残る） |

`auto`・空・不正値は未指定として mpv 既定に任せる（`PlayerManager::play` で設定読み出し時に検証）。
いずれも起動時引数のため、変更は次回の再生開始から有効で稼働中インスタンスには即時適用しない。
INV-1 調査は HDR ディスプレイの無い環境で行ったため、HDR パススルー・Auto HDR の介入・
mpv issue #15268（d3d11 が SDR でも HDR swapchain を選びうる既知不具合）の再現は未検証として残る。

### 4.8 ウインドウごとの音声出力先（FR-32、仕様決定 BA）

稼働中インスタンスごとに音声出力デバイスを切り替える。
選択肢は `audio_device_list` コマンドが `mpv --audio-device=help` の出力
（`'name' (description)` 形式行）をパースした `AudioDevice { name, description }` 列で、
適用は `player_control` の `audio_device` アクション → `set_property audio-device`
で行う（実行時変更は mpv 0.41 で実機確認済み）。
現在値は監視プロパティ `audio-device` 経由で `PlayerState.audioDevice` に載る。

選択はセッション内のみ有効で DB には保存しない（次回再生は mpv 既定の `auto` に戻る）。
同一インスタンスの連続再生遷移では mpv プロセスが維持されるため選択値も維持される。
未知のデバイス名もプロパティ自体は受理されるため、無効値へのフォールバックは mpv 側に委ねる。
列挙に失敗した環境（mpv 不在等）ではカード側をデバイス名の直接入力欄へ縮退させる。

### 4.9 mpv の応答停止検知と自動再起動（仕様決定 BE）

ライブ HLS の再生中に mpv のストリーム読み取りが無限待ちへ入り、プロセスが残ったまま IPC が応答を返さなくなる wedge 状態が実機で発生した（BG-5）。
この種の応答停止への対策は 3 層で構成する。

後続の実機調査で、観測された wedge の発生機序は当初想定のネットワーク読み取り待ちではなく、mpv メインループが D3D11VA ハードウェアデコード経路で GPU ドライバ（AMD ユーザーモードドライバ amdxx64.dll）内にブロックされるデッドロックであることをミニダンプ解析で確認した。
素の mpv＋最小 IPC クライアントでもライブ・VOD 双方で再現し、コーデック（H.264/AV1）・音声出力（`--ao=null`）・映像出力（`--vo=null`）・レンダラ（`--gpu-api=opengl`）・コピー方式（`d3d11va-copy`）を変えても発生する一方、`--hwdec=no` のソフトウェアデコードでは発生しないことを対照実験で確認した。
アプリの mpv 経路コードは発生環境と非発生観測期間で差分がなく、発生は確率的なドライバ内レースコンディションと推定される（厳密なドライバ内部条件は未同定）。
回避経路として設定 `mpv.hwdec` で `--hwdec` 値を差し替え可能にする（既定 `auto-safe`＝mpv 既定と同じ、回避策は `no` で CPU 負荷増のトレードオフ）。
上記の 3 層は原因を問わず応答停止を検知・復帰するため、HW デコード回避を使わない環境の保険としてそのまま維持する。

第 1 層はネットワーク読み取りのタイムアウトで、応答しない接続へのブロッキングを検出可能なエラーへ変換する。
mpv のストリーム層は読み取り系に既定のタイムアウトを持たないため、`--stream-lavf-o-append=timeout=<マイクロ秒>` で ffmpeg のプロトコル層へ設定する。
この値は HLS デマクサが内部で張るセグメント接続にも伝播し、応答がなくなった読み取りを指定時間後にデマクサのエラーとして返すことを実測で確認した（同条件下で `rw_timeout` は発動せず採用していない）。
タイムアウトの値は設定 `mpv.network_timeout_ms`（ミリ秒、既定 30000、`0` で無効化して引数を省略）に従い、次回の spawn から反映する。
エラー化した読み取りは `end-file reason=error` として既存の終端・失敗通知経路へ流れる。

第 2 層は IPC の応答監視で、タイムアウト設定が届かない経路での wedge を検知する。
emitter タスクが 15 秒間隔で生存確認を行い、IPC の受信が直近 15 秒にある間は ping を省略する（再生中は property-change が絶えず流れるため、実際に ping を送るのは停止・一時停止・idle のみ）。
`get_property` への応答がタイムアウト（10 秒）3 連続した場合、および `loadfile` 処理中の猶予が 90 秒を超えた場合を無応答と判定する。
`loadfile` 処理中は yt-dlp 解決とストリームオープンでプレイループが正常に詰まるため、オープン完了（`file-loaded` / `end-file`）または猶予超過まで判定を止める。

第 3 層は同一インスタンス内での mpv 再起動である。
無応答を判定したら旧プロセスを kill し、新規 spawn・IPC 再接続・プロパティ再監視を行い、最終スナップショット位置で `loadfile` を再実行する。
`instanceId`・PlayerState・連続再生の武装キュー・PiP 状態は MpvPlayer が保持したままプロセス側が差し替わるため、チャットや関連・概要欄パネルの紐付けは維持され、終了イベントは発火しない。
再起動の開始は `player://restarted`（`{instanceId, videoId, attempt}`）で通知し、回復の判定は再起動後に `file-loaded` へ達して 30 秒稼働した時点とする。
新世代が `file-loaded` へ達する前に再度 wedge した場合を回復とみなさないよう、再起動時には回復判定の基準時刻を消去してから新世代へ移る。
回復判定のない連続再起動は 3 回で打ち切り、超過時は通常の終端 `reason=error` 経路へ切り替えて失敗を通知する。
新プロセスへは音量・速度・音声出力先に加えて一時停止状態も `set_property` で復元し、一時停止中に wedge した場合に再生が勝手に再開しないようにする。

発生時の直接証拠を残すため、全 spawn に `--log-file=<app_log_dir>/mpv-<アプリpid>-<instance>-<世代>.log` を常時付与する。
世代番号は再起動のたびに増え、再起動前の wedge 状態のログを温存する。
`app_log_dir` はアプリのログディレクトリ（§9.3）で、アプリ側ログと同じ場所に配置する。
ログは再生・再起動ごとに世代が増えるため、アプリ起動時（まだ自アプリの mpv が存在しない時点。稼働中インスタンスが書き込み中のログを消さないための措置）に更新時刻の新しい順で直近 10 件だけを残して古いものを捨て、無制限の蓄積を防ぐ。
mpv ログにはデマクサが開いた署名入りストリーム URL が記録され得る（mpv 自身の出力のためフィルタ不能）ため、外部へ共有しない前提とし、保持数の上限で露出範囲も抑える。

### 4.10 ロード失敗の自動再試行（BG-9、仕様決定 BJ）

画質変更時の再解決が稀に 403 で失敗するなど、ストリームのオープン失敗には一過性のものがある。
このため `file-loaded` に達する前の `end-file reason=error` は、終端として確定する前に 1 回だけ `loadfile` を再送する。
対象は初回再生、画質変更、ウォッチドッグ再起動、連続再生の次項目ロードの全経路で、いずれも `arm_load` で発行パラメータを世代付き記録している。
再送は約 1.5 秒の遅延後に行い、遅延中にインスタンスが終了したり別のロードへ置き換わった世代は再送しない。
再送予約の時点で記録済みの終端理由を撤回し、再送後の `end-file` が通常どおり終端判定へ戻るようにする。
あわせて再生開始失敗の診断バッファ（§4.23）は保持行を残したまま終端印フラグだけをリセットし、初回と再送の両方の出力を合わせて原因分類できるようにする。
ただし初回失敗が `video_unavailable`（非公開、削除済み、メンバー限定、配信開始前）と確定した場合は再送しても結果が変わらないため自動再送を省略して即座に終端通知へ進む（FR-95、仕様決定 EA）。
再送も失敗した場合（2 回目の `end-file reason=error` または再送コマンド自体の失敗）は従来の終端・失敗通知経路へ流れる。
再生中のストリーム断（`file-loaded` 後のエラー）は対象外で、従来どおり即座に終端となる。

### 4.11 A-B リピートとスクリーンショット（FR-37・FR-38、仕様決定 BM・BN）

A-B リピートはプレイヤーカードの「A-B」ボタン（ループボタンの右隣）で操作する。
押下ごとに「なし → A 点設定 → ループ中 → 解除」の 3 状態を巡回し、各遷移は `player_control` の `ab_loop_set_a` / `ab_loop_set_b` / `ab_loop_clear` アクションとして送る。
`ab_loop_set_*` は `get_property time-pos` で押下時点の位置を読んでから mpv の `ab-loop-a` / `ab-loop-b` プロパティへ反映し、解除は両プロパティへ `"no"` を設定する。
表示状態はフロント側のセッション状態としてインスタンス・動画 ID ごとに持ち（`ab-logic.ts` の純粋関数で遷移を管理、AB-NN 系テスト）、永続化はしない。
`ab-loop-a`/`ab-loop-b` は `loadfile` しても mpv が自動解除しないため、動画の切替でループが前動画へ残らないよう `load_video`（`player_switch`・連続再生の読み替え）で明示的に消す。
フロント側の表示状態も `player://ended`・`player://closed` で畳み、ウォッチドッグによるプロセス差し替え（`player://restarted`）でも mpv 側の設定が消えるため同様に畳む。
mpv 窓上のキー操作（既定の `l` キー）で設定したループはカード表示へ反映しない（暫定。観察プロパティには含めない）。

スクリーンショットはプレイヤーカードの「スクリーンショット」ボタンが `player_screenshot` コマンドを呼び、mpv の `screenshot-to-file`（`subtitles` フラグで字幕込み PNG）を実行する。
保存先はアプリデータ配下の `screenshots/` で、ファイル名は `ytb-<videoId>-<yyyymmddHHMMSS>.png`。
日時部分はローカル時刻で、日時整形ライブラリを持たないため SQLite の `localtime` 修飾子で生成する。
成功時は保存先パスを本文とするトーストに「フォルダを開く」アクション（`tauri-plugin-opener` の `revealItemInDir`。capabilities の `opener:default` に含まれる）を添え、失敗は既存の通知経路で知らせる。
保存先の変更設定は初版では持たない。

### 4.12 PiP 窓の一括整列（FR-41、仕様決定 BQ）

プレイヤーカード群の上部にある「PiP を整列」ボタンで、PiP 表示中の全インスタンスの窓を対象ディスプレイ上に格子状へタイリングする（窓ごとの位置プリセットは持たない、FR-41）。
対象ディスプレイは `monitor_list` の列挙から `window.screen` の保存名で解決し、未設定・保存名が現在の列挙に無いときはプライマリ、それも取れない環境では列挙先頭を使う（仕様決定 BQ の「未設定・自動は主モニター」）。
格子は `src/lib/pip-tile-logic.ts` の純粋関数が計算する（PT-NN 系テスト）。列数は `ceil(√n)`、行数は `ceil(n/cols)` とし、マス目はディスプレイ寸法を整数境界で分割した `WxH+x+y`（対象ディスプレイ左上原点の相対座標）として各窓へ割り当てる。
mpv は `geometry` の位置座標を窓のあるディスプレイ上の相対位置として解釈するため（仕様決定 AZ(4)）、座標は仮想デスクトップ絶対値ではなくモニター内相対値とする。
窓の並び順は instance_id 昇順・マス目の消費は行優先とする暫定仕様。

各窓への適用は `player_control` の `pip_tile{geometry}` アクションで行う。
受け取った geometry は `is_valid_pip_geometry` で検証し、対象が PiP 表示中でなければ拒否する。
適用時は PiP 中の基底 geometry（`pip_base`）を差し替えてから `pip_target_geometry` を送るため、`pip.fit_aspect` の追従（§4.5）はマス目を上限枠として継続する（縦長動画はマス目に内接する細い窓でマス目左上へ寄る）。
実行時の `set_property geometry` で位置オフセット（`±x±y`）が効くのは mpv 0.38 以降（win32・x11、仕様決定 BU）。
このため適用前に `get_property mpv-version` で版を確かめ、解釈できた値が 0.38 未満なら拒否する（サイズだけ変わる半端な整列を避ける）。
バージョン文字列を解釈できない構成（mpv-git 等）は判定を保留して適用を続ける暫定仕様。
旧 mpv 環境へのフォールバックとしての OS 窓操作経路（`window-id` → `XMoveWindow` / `SetWindowPos`）は、仕様決定 BU の選択肢のうち依存を増やさない側として採用せず、バージョン拒否とした。

表示環境の分類は `windowing_system` コマンドが返す。
Wayland はプロトコル上クライアント・第三者とも窓の絶対位置を決められない恒久制限（仕様決定 BU）のため、ボタンを無効化する。
`windowing_system` は `XDG_SESSION_TYPE` を優先し、未設定では `WAYLAND_DISPLAY` / `DISPLAY` の有無で推す。
整列対象はフロント側で PiP 表示中のインスタンスだけに限るため、通常窓のインスタンスは触れない。
失敗はトーストで通知し、一部のインスタンスだけ失敗した場合は成功件数と最初のエラーを表示する。

### 4.13 字幕トラックの選択（FR-40、仕様決定 BP）

プレイヤーカードの「字幕」ドロップダウンから、再生中動画の字幕トラックを選ぶ。
選択肢は「なし」（`no`）・「自動」（`auto`）・取得済みの各字幕トラックで、
トラック列は監視プロパティ `track-list` のうち `type=sub` のエントリから
`id`・`title`・`lang` を抜き出して `PlayerState.subTracks` に載せる。
表示名は `title (lang)` を基本とし、欠けたフィールドは残りで代用する。
現在値は監視プロパティ `sid` を `PlayerState.sid` へ正規化した文字列
（`"no"` / `"auto"` / トラック ID）で追従する。

適用は `player_control` の `sub_track` アクション → `set_property sid`。
トラック ID は数値として、`no` / `auto` は文字列として mpv へ渡す。
選択はセッション内のみ有効で DB には保存しない。mpv の `sid` は
ファイルロードごとに自動選択へ戻るため、連続再生遷移では追加の
リセットを送らず自動選択へ戻る（`load_video` 側でも表示状態を初期化する）。

### 4.14 mpv 窓の前面化（FR-42、仕様決定 BR）

プレイヤーカードの「前面に出す」ボタンで、そのインスタンスの mpv 窓を前面へ出す。
`player_control` の `focus_window` アクションとして送り、`MpvPlayer` が表示環境に応じて経路を選ぶ。

表示環境の分類は `windowing_system` コマンドが返し、`XDG_SESSION_TYPE` を優先、未設定では `WAYLAND_DISPLAY` / `DISPLAY` の有無で推す（"windows" / "x11" / "wayland" / "other"）。
Wayland はプロトコル上クライアント・第三者とも窓の前面化を決められない恒久制限（仕様決定 BU）のため、"wayland" と "other"（不明環境）ではボタンを無効化する。判定値の取得に失敗したときはボタンを有効に保ち、操作時のエラー通知に委ねる暫定仕様。
バックエンド側でも windows / x11 以外は `UnsupportedWindowing` で拒否する二重の防御とする。

Windows では mpv プロセスから窓ハンドルを特定する（仕様決定 BR）。
まず `get_property window-id` の値を HWND として使い（mpv 0.37 以降、仕様決定 BU）、`IsWindow` で有効性を確かめる。
プロパティが取れない構成（mpv 0.37 未満）や値が無効なときは、`EnumWindows` でプロセス ID に一致する可視トップレベル窓を列挙して特定する。
いずれでも見つからなければ `WindowNotReady`（起動直後や窓の無い状態）。
前面化は最小化中なら `SW_RESTORE` で戻してから `SetForegroundWindow` を呼び、フォアグラウンド権限で拒否された場合は現在のフォアグラウンド窓スレッドへ `AttachThreadInput` で入力をアタッチしてから `BringWindowToTop` + `SetForegroundWindow` を再試行する。
この再試行はフォアグラウンドロックの制約下でユーザーのボタン操作に追随するための暫定仕様で、環境によってはタスクバー点滅に留まる可能性がある（実機未検証）。

Linux の X11 では `get_property window-id` を XID として使う（mpv 0.36 以降、仕様決定 BU）。
x11rb（純粋 Rust 接続、MIT OR Apache-2.0）で X サーバへ接続し、対象窓を引数にした `_NET_ACTIVE_WINDOW` の ClientMessage を root 窓へ送る（source=2: ユーザーの直接操作として扱う、EWMH 主経路）。
副経路として `XRaiseWindow`（`ConfigureWindow` の stack-mode=Above）と `XSetInputFocus` も併せて送り、EWMH を見ない WM でも追従する。
`window-id` が取れないとき（起動直後・mpv 0.36 未満・窓未作成のアイドル状態）は X11 では他の特定経路を持たないため `WindowNotReady` で失敗する。

対象窓が見つからない・前面化が OS に拒否されたときはエラー（`mpv_window_not_ready` / `mpv_foreground_failed` / `mpv_windowing_unsupported`）としてトースト通知し、ボタン自体は再有効なまま残す（起動直後の一時的な不可を恒久エラーと区別しない暫定仕様）。

### 4.15 再生完了時の自動クローズ（FR-43、仕様決定 BS）

設定 `player.close_on_eof`（`on` / `off`、既定 `off`）で、継続再生を伴わない
`reason=eof` の終端の振る舞いを変える。判定は終端イベントのたびにその時点の
設定値で行い、純粋判定 `close_instance_on_end(reason, continued, close_on_eof)`
が従う: 継続時は常に残し、非継続の eof（キュー消化完了を含む）だけが設定に従う。
eof 以外の終端（`error`・`stop`・`process_exit` 等）は設定に関わらず閉じる。

`on` のとき該当終端では従来どおり emitter が管理表から外して mpv を終了させ、
カードは `player://ended` 経由で畳まれる。`off` のときはインスタンスを管理表へ
残して mpv も存続させるため、mpv 窓は `--keep-open` の pause 状態で残り、
カードもそのまま表示される。区別は `player://ended` の `closed` で伝え、
フロントは `closed === false` の終端ではカード除去・インスタンス紐付け
（ループ状態・武装世代）の後始末をしない。キューの寿命（`queueEndOutcome`）
はインスタンス存否と独立に従来どおり適用する。

残されたインスタンスは終端理由を `rearm_after_eof` で解除し、後続の終端
（mpv 窓の手動終了によるソケット切断、シーク巻き戻し後の再 eof）を受理する。
eof 到達済みの事実は `kept_eof` へ移して履歴の `completed` 判定を維持し、
次ファイルの `file-loaded` またはプロセス再起動で解除する。

### 4.16 ライブ待機ポーラー（FR-44、FR-98、仕様決定 BT、ED）

`live_waits` に登録された放送予定のライブやプレミア公開予定を、バックエンドのポーラーが巡回する。
共通クォータ枠が利用可能なときは `ytapi::videos_list` で最大 50 件チャンクごとに一括巡回し、未設定時、上限到達時、エラー時はチャンク単位で InnerTube `player` 応答へ透過フォールバックする。
待機リストは DB へ保存するため再起動でそのまま復元され、ポーリングも再開される（仕様決定 BT(5)）。

- 登録: `live_wait_add` が行アクション「配信を待機」から呼ばれ、先に `resolve_live_wait_candidate`（`ytapi` `videos.list` 優先、1 回の応答で放送状態と補完メタを同時取得し、失敗や未設定時は InnerTube へフォールバック）で放送状態を確認する。
  `isLiveNow` 真は放送中として登録せず `live` を返し（通常再生を案内）、`endTimestamp` ありは `ended`、`liveBroadcastDetails` も `isUpcoming` も無い通常動画は `notBroadcast` を返す。
  開始前のみ `added` で `live_waits` へ登録し、同一動画は `duplicate` で抑止する（仕様決定 BT(1)(6)）
- 状態分類: 優先順位は「放送中（`isLiveNow` 真）> 終了済み（`endTimestamp` あり）> 開始前（`liveBroadcastDetails` または `videoDetails.isUpcoming` あり）> 非放送」。
  予定時刻は `scheduledStartTimestamp` を優先し、無ければ `startTimestamp` を使う（暫定解釈: 要件が名指しする `scheduledStartTimestamp` は 2026-11 時点の実応答では未確認で、予約配信のロビーでは `startTimestamp` に予定開始が入ることを確認した）
- ポーリング間隔: 予定時刻が「開始 2 分前〜予定 30 分超過」の直前窓内は 15 秒、それ以外（予定無しを含む）は 60 秒とする（暫定値であり、仕様決定 BT は「直前から短間隔、無ければ 60 秒程度」のみ指定）。
  予定超過後も一定時間は短間隔で遅延開始を追う
- 一括巡回と相乗り同期: `poll_due` は存在確認と 24 時間超過解除を行った後に `active_due` を `VIDEOS_BATCH_MAX`（50 件）チャンクへ分割し、`ytapi.can_use(QuotaBucket::Shared)` が真のチャンクは `videos.list`（1 unit）で一括取得し、取得結果は `sync_feed_with_kind`（`classify_kind_for_refresh` 経由、既存の `premiere` を保持）で `ingested = 1` のフィード行へ相乗り反映してから遷移判定を行う
- 遷移: 放送中の検出で待機を解除し、`live_wait.action` が `play` なら新規インスタンスで自動再生（`play_video` と同じ pip や画質の解決順、レジュームは使わない）、`notify` なら `livewait://status` のトースト通知のみ。
  `endTimestamp` の検出は通知して解除する。
  開始予定から 24 時間を超えて始まらない項目は自動解除する（予定の無い項目は登録時刻を起点とする暫定解釈）。
  ポーリングで予定変更を検知したら保存値を追随更新する
- `liveBroadcastDetails` をポーリング中に失った項目（中止や非公開化など）、および `ytapi` `videos.list` `HTTP 200` 応答から単発で欠落した項目は `live_wait` 行も `videos.broadcast_state` もクリアせず、基本間隔（`POLL_BASE_MS`）で再スケジュールして自動解除期限の掃除に委ねる（仕様決定 ED）
- 状態確認の連続失敗は 2 回で `livewait://status` の warn 通知を出し、復帰時に info 通知する（フィードポーラーと同じ方針）

### 4.17 動画内ブックマーク（FR-49、仕様決定 BZ）

プレイヤーカードの「ブックマーク」ボタンが現在位置（`player://state` の
`position`）を `bookmark_add` で `video_bookmarks` へ保存し、キューパネルの
ブックマークタブが一覧・位置ジャンプ・個別削除・ラベル編集を提供する。
データは DB へ保存するため再起動でそのまま復元される。

- 位置は mpv の `time-pos` の小数以下を切り捨てた整数秒で保存する
  （シークバーの位置表示と同じ規則）
- 既定ラベルは位置表記（"h:mm:ss" / "m:ss"）。ラベルの後付け編集は
  `bookmark_set_label` で行い、空・空白のみの入力は位置表記へ戻す
  （暫定解釈: 空ラベルの行は残さない）
- 同一動画の同一位置の重複保存は UNIQUE (video_id, position_sec) で抑止し、
  `bookmark_add` は既存行を変えず None を返す（暫定解釈）
- 一覧の並びは保存の新しい順（`created_at` 降順、同時刻は行 ID 降順。
  暫定解釈）。表示用タイトルはテーブルに持たず、一覧取得時に `videos`
  台帳 → `watch_history` の順で解決する（`video_meta_lookup` と同じ規則）。
  どちらにも無い場合は呼び出し側が動画 ID 表示に潰す
- 行の位置ボタンは `play_video` の `start_sec` で保存位置から再生する
  （`resume: false`。開始位置の解決順は §3.1）
- ブックマーク変更の専用イベントは持たない。変更経路はコマンド呼び出しに
  限られるため、呼び出し側が成功後に `bookmark_list` で取り直す
  （暫定解釈。`livewait://changed` のようなバックエンド発の変更経路が無い）

### 4.18 メタの遅延解決基盤（FR-53、FR-56、FR-57、FR-85、FR-96、FR-98、仕様決定 CD、CG、CH、DJ、EB、ED）

`videos` 行のうち RSS やローカル記録に欠けた投稿日時（`published_at`）、RSS やバックフィルの推定に留まる種別（`kind`）、説明文（`description`）、およびアクティブな動的放送状態を、常駐ワーカー（`metaresolve` モジュール、設計書 §2）が巡回して埋める。
共通クォータ枠が利用可能なときは `ytapi::videos_list`（§4.25）を優先し、未設定時、上限到達時、エラー時は InnerTube `player` 経路へ透過フォールバックする（手動解決の `video_meta_resolve` も同じ取得優先順を取る）。

- 対象選出と統合バッチ: `kind_state` が 0（未確定）または 2（直近の試行が失敗）の行、`published_at` が NULL で `meta_checked=0` の行、`description` が NULL の行を `first_seen_at` 降順で選ぶ（巡回間隔は 60 秒）。
  `ytapi.can_use(QuotaBucket::Shared)` が真のときは期限切れ配信予定の解除後、`FR-96` の再確認対象（最大 10 件）と未解決対象（`fails < 5`、重複除去）を合計最大 50 件（`VIDEOS_BATCH_MAX`）の 1 バッチへ統合して `videos.list`（1 unit）で取得し、非放送の `video` 候補に対する `HEAD /shorts/{id}` 判定は `tokio::task::JoinSet` で並列実行する。
  InnerTube フォールバック時は未解決を 1 サイクル最大 20 件に上限化し、`is_rate_limited_at` を尊重しつつ再確認後半（最大 10 件）を実行する（仕様決定 CD、EB、ED）。
  フィードの新規投入時には `spawn_kind_detection` から `wake` で即時起こされる。
  説明文の選出は NULL 判定だけで試行済み印を持たない（暫定解釈: 応答が説明文を持たないときは空文字を書き込み、NULL でなくなることで解決済みを表す）
- 投稿日時: `ytapi` の `publishedAt`（`iso8601_ms` と `iso_utc` で `+00:00` 形式へ正規化）または InnerTube の `playerMicroformatRenderer.publishDate`（無ければ `uploadDate`）を UTC の ISO 表記へ正規化し、NULL の行だけに書き込む（FR-53、仕様決定 CD、ED）。
  応答を得た時点で `meta_checked=1` を立て、publishDate を持たない応答への繰り返し問い合わせは抑止する（kind の再試行とは独立した記録）。
  ただし `ytapi` `videos.list` の `HTTP 200` 応答から対象 ID が欠落した場合は非公開や削除などの欠落として扱い、`meta_checked=1` や空文字説明文の確定書き込みも毎 tick の InnerTube フォールバックも行わず、インメモリ `fails` 加算と `KIND_FAILED`（`2`）の記録に留める（仕様決定 ED、ガード 2）
- 説明文: `ytapi` の `snippet.description` または InnerTube の `videoDetails.shortDescription` を `description` が NULL の行だけに書き込む（FR-85、仕様決定 DJ、ED）。
  応答が説明文を持たない（パース結果が空文字）場合も空文字を書き、説明なしを確定させて再対象から外す。
  既存値は上書きしない暫定解釈（投稿後に説明文が編集されても追従しない）
- kind 分類: `isLiveNow` 真は `live`（`isLiveContent` 偽は `premiere`）、放送詳細ありかつ終了時刻なしまたは `isUpcoming` 真は `upcoming`、終了時刻ありは `isLiveContent` 真なら `live`（ライブのアーカイブ）、`isLiveContent` が偽または `None` の既存 `premiere` は `premiere` を維持して新規解決時のみ `live` へ倒す（FR-56、FR-98、仕様決定 CG、ED、ガード 4）。
  放送詳細を持たない応答でも `isLiveContent` 真は `live`、`playabilityStatus` が `LIVE_STREAM_OFFLINE` は `upcoming` と見なす暫定解釈を取る。
  いずれにも当てはまらない応答は「放送系でない」と見なし、`kind='video'` の行だけ従来の shorts 判定（`youtube.com/shorts/<id>` へのリダイレクト非追跡 HEAD、仕様決定 V）を試して `short` または `video` に確定する
- `kind='short'` の行は遅延解決側でも確定済み（`kind_state=1`）として扱い、取得結果で kind を上書きしない（仕様決定 CG の既存経路の保持）
- 試行失敗は `kind_state=2` として残し、未確定や失敗の行だけを定期再試行する（FR-57、仕様決定 CH）。
  同一行の連続失敗が 1 起動内で 5 回を超えたらその起動中は対象から外し、次回起動で再び対象に戻す（恒久に失敗する行が選出順を占有しないための暫定解釈）
- `kind` の値が変わった、または `published_at`、説明文、動的放送状態を更新した件数の合計が 1 件以上で `feed://kind_updated` を出し、一覧の再読込を促す（説明文の解決は `video_desc` フィルタの評価結果を変え得るため）
- バックフィルのタブ由来など `video` 以外の推定 kind が付いた行へ「放送系でない」応答が返ったときは、由来の kind を残したまま確定する（放送予定が応答へ載る前の誤確定を避ける暫定解釈）
- ライブラリ由来のプレースホルダ行（`ingested=0`）を RSS やバックフィル投入で本文へ昇格するとき、`kind_state=1` の行は既に確定した kind を優先し、投入側の暫定値では上書きしない（解決済みの判定を守る暫定解釈）
- フィードの種別フィルタ `live` は放送系の傘として `live`、`upcoming`、`premiere` をまとめて拾う（暫定解釈）。
  加えて種別フィルタ `live_now`（`broadcast_state='live'`）と `upcoming`（`broadcast_state='upcoming'`）を提供する（FR-96、仕様決定 EB）
- 動的放送状態と開始時刻の追跡（FR-96、FR-98、仕様決定 EB、ED）。
  `MetaResolver` は初回解決時に `videos_resolve_meta_tx` で `broadcast_state`（`'live'` / `'upcoming'` / `'ended'` / `NULL`）、`broadcast_start_ms`、`broadcast_checked_at_ms` を単一トランザクションで保存する。
  `ingested=1` のアクティブ行（`'live'` / `'upcoming'`）は 1 サイクル最大 10 件（緊急度階層 8:2 配分）で定期再確認し、再確認間隔はライブ中 3 分（開始 12 時間超は 10 分）、直前予定（15 分前〜2 時間後）2 分、遠い予定 15 分、基準時刻から 24 時間超の未開始枠は 6 時間とし、最低 1 回確認済みかつ基準時刻から 7 日超過の `upcoming` 行は一括解除する。
  `ytapi` `videos.list` の `HTTP 200` 応答から再確認対象 ID が欠落した場合は `live` と `upcoming` の双方を `blocked_live_streaks` で数え、連続 3 回欠落時（`YTAPI_MISSING_BROADCAST_THRESHOLD = 3`）に `broadcast_state = None` へ解除する（ガード 3）。
  InnerTube フォールバック経路では `HTTP 200` の `LOGIN_REQUIRED` や `ERROR` かつ詳細なしのボット判定応答で直前状態を保護し、`live` 行で連続 6 回継続時のみ個別解除する。
  HTTP 429 検知時は 5→10→15 分の指数バックオフ、連続 3 回通信失敗時はサイクル中断を発動する。
  手動 `feed_refresh` では 60 秒クールダウン内で間隔ガードをバイパスして即時再確認し、`LiveWaitPoller` も `meta_snapshot` 取得結果を `ingested=1` 行へ単調時刻ガード（および `premiere` 保護）付きで相乗り反映する（状態分類とボット応答保護の純粋関数は `model` 層および `innertube` 層へ配置し、3 層一方向依存を維持する）。

### 4.19 新着のデスクトップ通知と自動既読（FR-58・FR-64、仕様決定 CI・CO）

フィード更新に連動する 2 つの補助動作をフィードポーラーが担う。

- 新着のデスクトップ通知（FR-58、仕様決定 CI）:
  ポーラーの巡回で新着を検出し `feed://new_items` を出したとき、
  設定 `feed.notify_new` が on なら `tauri-plugin-notification` で
  デスクトップ通知を出す。通知は件数だけの 1 件まとめとし、
  項目別・チャンネル別の通知は出さない（暫定解釈）。
  新規購読の初回投入はポーラーの新着検出ではないため通知しない
  （暫定解釈）。通知はネイティブ側から出すため capabilities に
  notification 系の権限は追加しない。通知の失敗は warn ログに留め、
  取得処理を阻害しない
- 自動既読（FR-64、仕様決定 CO）: 設定 `feed.auto_read_played` が on
  なら `watch_history` に行がある（再生済みの暫定解釈。`completed`
  の完視聴までは要求しない）未読の投入済み項目を既読にし、
  `feed.auto_read_days` が 1 以上なら投稿日時が N 日経過した項目を
  既読にする。投稿日時が NULL の項目は `first_seen_at` で判定する
  （暫定解釈）。適用タイミングは起動時とフィード更新後で、
  ポーラーの各巡回の終わりと新規購読の初回投入後に呼ぶ（暫定解釈:
  初回投入も「フィード更新後」に含める）。既読化が 1 件以上あれば
  `feed://kind_updated` で一覧の再読込を促す（`feed://new_items`
  は新着専用のため流用しない）

判定と適用は `Db::feed_auto_read` に集約し、対象は `is_read=0` かつ
`ingested=1` の行に限る（`ingested=0` のプレースホルダは一覧に
出ないため対象外）。

### 4.20 動画行のコンテキストメニューとキーボードショートカット（FR-78・FR-79、仕様決定 DC・DD）

一覧の使い勝手を上げる 2 つの UI 補助。どちらもフロント側に集約し、
バックエンドは汎用の `settings_get` / `settings_set` の受け渡しのみ。

**コンテキストメニュー（FR-78、仕様決定 DC）**: `VideoRow` の
`oncontextmenu` で行の右クリックを受け、共有状態 `videoContextMenu`
（`video-actions.svelte.ts`）へ対象動画・開いた側の行アクション状態・
クリック位置を積む。OS 既定のコンテキストメニューは抑止する。
メニュー本体はレイアウトに 1 つだけマウントした `VideoContextMenu`
が出し、中身は行アクション「＋」が開くのと同じプレイリスト追加
メニュー（`VideoActions` から抽出した `VideoActionsMenu` 部品）を
そのまま使う。表示位置はクリック位置を左上とし、ビューポートの
右端・下端をはみ出すときは内側へ折り返す（開く前は未計測のため
概算寸法で決める暫定解釈。`context-menu-logic.ts`、VC-NN 系テスト）。
メニュー外のポインタ操作・Escape・画面遷移で閉じ、別行の右クリックは
開き直しになる。開く中身はプレイリスト追加メニューだけとし、
お気に入り・あとで見る・キューの各行アクションはコンテキスト
メニューに含めない（暫定解釈。仕様は「VideoActions のメニュー」と
のみ定めるため、既存メニューと同じ中身に限定する）

**キーボードショートカット（FR-79、仕様決定 DD）**: レイアウトで
`initShortcuts()`（`shortcuts.svelte.ts`）がウィンドウ レベルの
keydown を購読し、`ui.shortcuts` が on のときだけ既定キーマップを
効かせる。キーマップ・設定解釈・対象ガード・選択遷移は
`shortcuts-logic.ts` の純粋関数に集約する（KS-NN 系テスト）。
設定の変更は `settings://changed` で追従するため設定画面での保存から
即時に切り替わる。

- 既定キーマップ（暫定解釈）: `j` / `↓` は次の行、`k` / `↑` は前の行、
  `Enter` は選択行の再生（行のタイトルボタンを押す扱い）、`a` は
  選択行をキューに追加（行アクションの「キューに追加」と同じ、
  パネル選択中のキュー）、`q` はキューパネルの開閉
- 対象の「一覧」は画面に出ている動画行（`li.vr[data-video-id]`）の
  DOM 順。選択は行位置のインデックスだけを持ち、未選択から下へは
  先頭・上へは末尾へ入り、端で止まる（折り返さない）。選択行は
  `data-shortcut-selected` 属性の枠線で示す（暫定解釈）
- 「キューの操作」の範囲は選択行のキュー追加とパネル開閉までとし、
  パネル内の項目編集（並べ替え・削除・再生開始）は対象外（暫定解釈）
- 対象外ガード: 入力欄（input / textarea / select / contenteditable）
  のフォーカス中、Ctrl / Alt / Meta 付きの打鍵、コンテキストメニュー
  表示中はショートカットを効かせない。Enter はボタン・リンク上では
  その要素本来の起動を優先する
- 設定値の読み取りに失敗したときは既定（off）のまま動く

### 4.21 診断情報のエクスポート（FR-82、仕様決定 DG）

サポート目的で外部へ共有する診断情報を、設定画面の運用節から zip 1 本で
書き出す。コマンドは `diag_export`（§3.1）で、保存先は
`tauri-plugin-dialog` の保存ダイアログで選ばせる（既定名
`yt-browser-diag-<yyyymmdd>-<hhmmss>.zip`。`diag-logic.ts`）。

zip の内容は次のとおり（生成は `src-tauri/src/diag.rs`）。

| エントリ | 内容 |
|---|---|
| `README.txt` | 同梱物の説明とマスク方針の注記 |
| `environment.json` | OS・アーキテクチャ・アプリと Tauri のバージョン、表示環境（§4.14 の windowing_system）、DB スキーマバージョン、依存コマンド（mpv・yt-dlp・deno）の検出状況とバージョン、各種ディレクトリパス（マスク済み）、生成時刻 |
| `settings.json` | `settings` テーブル全件の `{キー: 値}` オブジェクト（後述のマスク適用） |
| `logs/` | アプリログ（`yt-browser.log*`）を更新時刻の新しい順に最大 10 件、各ファイル末尾側 2 MiB まで |

依存コマンドの検出は FR-74 の `deps_status` と同じ経路
（`deps::collect_deps_status`。mpv・deno は PATH 上の
`<name> --version`、yt-dlp は設定・同梱・PATH を横断する
リゾルバ経由）を使い、解決パスだけマスクしてから書き出す。
ログ収集に失敗しても zip 生成は継続し、ログ無しの zip も正常とする
（暫定解釈）。mpv ログ（`mpv-*.log`）は署名入りストリーム URL が
mpv 自身の出力として記録され得て内容を制御できないため、
§4.9 の「外部へ共有しない」前提どおり zip の対象外とする（暫定解釈）。

マスク規則（zip に入れる直前に全テキストへ適用する）:

1. 既知の絶対ディレクトリ（ログ・データ・設定・ホーム）を
   `<LOG_DIR>`・`<DATA_DIR>`・`<CONFIG_DIR>`・`<HOME>` の
   プレースホルダへ置き換える（区切りは `\` `/` 双方の表記を対象）
2. URL クエリで秘匿名の値を `***` へ置き換える
   （`sig=ABC&x=1` → `sig=***&x=1`）
3. JSON 片の `"<秘匿名>": <値>` を `"<秘匿名>": "***"` へ置き換える
4. `Authorization: Bearer|Basic <値>`、`Cookie:`、`Set-Cookie:`、`X-Goog-Api-Key:`、`X-Api-Key:` の
   ヘッダ値を `***` へ置き換える（行末まで）
5. 上記に残った汎用ユーザーディレクトリ（`C:\Users\<名>`・
   `/home/<名>`・`/Users/<名>`）のユーザー名を `***` へ置き換える

秘匿名は名前の列挙式（暫定解釈）で、署名系（`sig`・`lsig`・
`signature`・`pot`・`po_token`）、認証系（`token` 系・`auth`・
`authorization`・`key`・`api_key`・`apikey`・`secret`・
`client_secret`・`password`・`passwd`・`bearer`・`x-goog-api-key`・
`x-api-key`）、セッション系
（`session`・`session_id`・`sid`・`visitor_data`・`continuation`・
`cookie`・`cookies`）、発信元の秘匿（`ip`・`ipbits`）を対象とする。
動画 ID・itag・`expire` などの再生系パラメータは診断に要るため残す。
`settings.json` ではこれに加えて、キー名が `token`・`secret`・
`password`・`passwd`・`credential`・`cookie`・`api_key`・`apikey` の断片を含む設定は
値全体を `"***"` とする（`ytdlp.po_token` や `youtube.api_key` など、値の中身を解析せず
潰す）。それ以外の設定値は上記テキスト規則を適用する。

マスク規則は網羅を保証するものではなく、未知の形式の秘匿値が残り得る。
共有前に内容を確認するようユーザーガイドでも案内する。

回帰テストは DB-DG-01 〜 DB-DG-11（マスク、設定出力、`youtube.api_key` や
`X-Goog-Api-Key`、`x-api-key` の伏せ字、ログ収集、zip 生成の一通り）と
DX-01（既定ファイル名の規則）。

### 4.22 通知履歴（FR-83、仕様決定 DH）

共有キュー（`notices.svelte.ts` の `notify()`）経由で発行した通知を、
トースト表示とは別に履歴として保持し、設定画面の履歴一覧
（`SettingsNoticesSection`）で新しい順に一覧できるようにする。
履歴項目は `{ id, msg, at, actionLabel? }` で、実行可能な
コールバックは持たずアクションはラベルのみ表示に留める
（暫定解釈: 履歴から操作を再実行する要件は無い）。

保持はメモリ内のみとする（暫定解釈: 永続化しない。通知は DB・
イベント経路を持たないフロント側の一時表示機構であり、再起動を
跨ぐ記録は要求されていないためマイグレーションは設けない）。
保持上限は 200 件の暫定解釈（`NOTICE_HISTORY_MAX`）で、超過分は
古い方から落とす。一覧には手動の消去ボタンを置く。
なお各ページのローカル notify（設定画面の保存通知など共有キューを
通らない通知）は履歴の対象外とする（暫定解釈）。

回帰テストは NH-01 〜 NH-03（追加・上限削除・表示順・時刻形式）。

### 4.23 再生開始失敗の原因分類とエラー通知（FR-95、仕様決定 EA）

動画の再生開始前（`file-loaded` 到達前）に `end-file`（`reason: "error"`）で失敗したとき、`ytdl_hook` が出力した診断ログから原因を分類し、利用者が画面上で対処を判断できるようにする。
再生開始後の切断やデコード失敗、およびウォッチドッグの再起動上限到達による終了は対象外とし、`errorKind` を付けず従来の汎用通知を出す。

mpv との IPC 接続直後（`observe_property` 後、`loadfile` 前、ウォッチドッグ再起動後の再接続も同じ順序）に `["request_log_messages", "error"]` と `["change-list", "ytdl-raw-options", "append", "verbose="]` を順に送信する（`spawn.rs` の `configure_ytdl_logging`）。
`change-list` は起動引数由来の `ytdl-raw-options`（PO Token の `extractor-args`）を温存したまま `verbose` を追加する。
いずれのコマンドも失敗時は警告ログだけ書いて続行し、古い mpv でも起動を妨げない。

受信側の `event_pump` は `log-message` イベントを受け取ると、`mpv/error_diag.rs` の `YtdlErrorBuffer` へ渡す。
保持対象は `prefix == "ytdl_hook"` のうち `^ERROR:`、`^WARNING:`、`^\[debug\] WARNING:`、`^youtube-dl failed`（終端印）で始まる行だけに限り、`Command-line config` などの設定行は受信時点で破棄する。
保持上限は 1 プレイヤーインスタンスあたり最大 50 行かつ UTF-8 16 KiB とし、超過時は古い行から捨てる。
新規読み込み（`arm_load`）でバッファを空にし、`load_gen` を進めて旧ロードの待機タスクを無効化する。
既存の 1 回自動再送（§4.10）では行を保持したまま終端印フラグだけをリセットする。

`file-loaded` 到達前に `end-file`（`reason: "error"`）を受けると、`event_pump` 自体は止めず別タスク（`handle_load_error`）を起動する。
同タスクは終端印が未到着であれば最大 200 ミリ秒待機し（新規読み込みやポンプ停止による `load_gen` 更新時は打ち切り、IPC 切断時は即時終了）、スナップショットを次の優先順位表（大文字小文字区別なし）で分類する。

1. `video_unavailable`：`Private video`（`private`）、`Video unavailable` または `This video is unavailable`（`unavailable`。一時的なレート制限 `try again later` と地域制限 `available in your country` を含む行は誤断定と再送省略を防ぐため除外）、`members-only`（`members_only`）、`This live event will begin`（`upcoming`）
2. `cookie_failed`：`could not (?:copy|find) .*cookie` または `failed to decrypt`
3. `blocked`：`^ERROR:` で始まり、かつ `Sign in to confirm you.re not a bot` または `HTTP Error 403` に一致する行
4. `js_challenge`：`challenge solving failed` または `signature solving failed`
5. `no_format`：`Requested format is not available` または `No video formats found`
6. `network`：`timed out`、`Connection reset`、`Unable to download`
7. `unknown`：上記のいずれにも一致しない、またはスナップショットが空

アプリログと UI 補助詳細（`errorDetail`）へ渡す文字列は、URL（`http`/`https`/`socks4`/`socks5`/`socks5h`/`ftp`、認証付きプロキシを含む）、引用符内文字列（`"[^"]*"` と `'[^']*'`）、最初のパス表記（`file://`、`[A-Za-z]:[\\/]`、`\\\\`、`~/`、行頭または空白・`=` 直後の `/` から行末まで）、`=` 右辺（`=\S+`）の順に伏せ字処理を施し、先頭 200 文字へ切り詰める。
`errorDetail` は許可リスト方式で作り、`video_unavailable` は上記の理由列挙値、`unknown` は最初の `ERROR:` 行のサニタイズ済み本体を入れ、他カテゴリには付けない。
分類のたびにカテゴリとサニタイズ済みスナップショットをアプリログへ記録し、`video_unavailable` または IPC 切断済みのときは自動再送を省略して即座に `EndedSignal` から `player://ended` へ載せる。
連続再生の次項目へ進む際は `MpvPlayer::continue_video` が `video_switch_op` ロック内で `EndedSignal.kept_open` に基づく `prepare_terminal_for_continue` を呼び、`eof-reached=true`（旧ファイル未アンロード）のときだけ `begin_replace` と終端理由解除を行い、`end-file(eof)`（`--keep-open=no`）や `end-file(error)` では終端理由解除と読み込み開始記録のみ行ってから `arm_load` と `loadfile_replace` を直列実行する。これにより、正常→失敗→正常や連続失敗、および画質変更との並行競合でも次項目の診断とキュー進行が落ちないようにする。
また動画切替（`switch_video`）や画質変更（`PlayerAction::Quality`）も `video_switch_op` 内で `TerminalTracker::prepare_replace` と `arm_load` を直列化し、`handle_load_error` の 200ms 待機中や自動再送の 1.5 秒待機中のように既に `end-file` でアンロード済みの状態へ割り込んでも不要な `pending_replaces` を積まず旧 `ended_reason` を解除して新動画の失敗・切断を取りこぼさないようにする（自動再送も `video_switch_op` で直列化し、実行可否は `load_gen` 一致・IPC 未切断・`retry_gen` で判定する）。
あわせて `ArmedQueue::take_next_for_end` で `loop_all` 時の失敗項目 `uid` 集合（`failed_uids`、`file-loaded` 到達と非エラー終端でリセット）を追跡し、初回武装時に現在動画の `uid` を捕捉したうえで現行ループ対象に含まれる項目の失敗のみを数えて全項目が失敗済みになった時点で無限再読み込みを打ち切る（読み込み中に削除された項目の失敗で残存項目を打ち切らず、フロント側の単独ループ切替でも同一動画の間は同じ `uid` を維持する）。
mpv 自身の `mpv-*.log` は `diag_export` から除外したうえで、Unix 環境では起動前に `0600` 権限で事前作成して他ユーザーからの参照を防ぐ（`prepare_mpv_log_file`）。

フロントエンドの純粋モジュール `src/lib/playback-error-logic.ts` は `errorKind` と `errorDetail` から日英の文言とアクション種別を解決する（`errorKind` 未指定時は従来の汎用文言、未知値は `unknown` へフォールバック）。
`PlayerCards.svelte` は再生失敗通知を 12 秒表示かつ手動の閉じるボタン（`×`）付きで発行し、`blocked`、`js_challenge`、`no_format` では `/settings?section=deps` へ遷移して `afterNavigate` 経由で節フィルタ解除と依存コマンド節へのスクロール（別画面からの遷移時は `loadSettings` による上位節の展開完了後にスクロール）を行う「依存コマンド設定を開く」ボタンを、`unknown` では専用コマンド `diag_open_log_dir` を呼ぶ「ログフォルダを開く」ボタンを添える。

回帰テストは DB-ED-01 〜 DB-ED-17（選別、優先順位、レート制限と地域制限の除外、署名解決失敗の分類、PO Token 破棄、認証付きプロキシ URL と `=/` パスを含む伏せ字処理、上限破棄、終端印待機と世代打ち切り、再送合算と再送省略、連続失敗と正常→失敗→正常キューの終端受理、ループ再生の無限エラー再読み込み抑止、アンロード済み待機中の動画切替・画質変更での終端保護、mpv ログ `0600` 権限保護、IPC コマンド送出と退避）と PE-01 〜 PE-05（全 7 カテゴリ、理由列挙、後方互換、未知値フォールバック、英語ロケール）、QS-05（単独ループ切替時の `uid` 維持）。

### 4.24 YouTube Data API v3 クライアント基盤と秘匿保護（FR-97、仕様決定 EC）

OAuth 認証や Google アカウント連携を持たない方針（仕様決定 H）を保ったまま、利用者が任意に設定した API キー（`youtube.api_key`）がある場合だけ公式 YouTube Data API v3 の無料枠に接続するための基盤を `src-tauri/src/ytapi/mod.rs` に設ける。
未設定時、キー無効時、タイムアウト時、クォータ上限到達時は既存の `InnerTube` と `yt-dlp` のみにフォールバックする。

`ytapi` は Check 19（§2）に従って `crate::model` と `crate::util` のみに依存する純粋リーフドメインモジュールとし、他ドメインや上位層（`lib`、`commands`、`error`）を参照しない。
共用する型と判定関数（`BroadcastStatus`、`MetaSnapshot`、`classify_kind`、`classify_broadcast_meta`）は `innertube/mod.rs` から `model/parse.rs` へ移設し、時刻変換（`iso_utc`、`iso8601_ms`）と新規の ISO 8601 継続時間パーサ `parse_iso8601_duration`（`P0D`、`PT0S`、`P#DT#H#M#S` に対応し、外部クレートを使わずオーバーフローを検査）は `util.rs` へ集約する。

本番のベース URL はコード内定数 `https://www.googleapis.com/youtube/v3` に固定し、中継サーバーやベース URL の設定キーは設けない。
モックサーバー向けのベース URL 差し替えは `#[cfg(test)]` ビルドに限定し、設定ダンプの取り込み経由で第三者 URL へ API キーが送出される経路を塞ぐ。
HTTP クライアントのタイムアウトは接続 5 秒、全体 8 秒とし、API キーは URL クエリ `?key=` を禁止して `X-Goog-Api-Key` ヘッダに `HeaderValue::set_sensitive(true)` を付けて送出する。
`YtApi` はカスタム `Debug` 実装で保持キーを伏せ字化し、`reqwest::Error` は `.without_url()` で変換してからエラーやログへ載せる。

`YtApi` 内部では日次クォータ上限の異なる 2 系統を独立して遮断管理する。
共通枠（日次 10,000 units）は `shared_quota_until`、検索枠（日次 100 回）は `search_quota_until` で管理し、超過時は `std::time::SystemTime` と米国夏時間（DST）計算により求めた次回 `00:00 America/Los_Angeles` プラス 60 秒まで該当枠の呼び出しだけを止める。
`HTTP 400`（`keyInvalid`）、`HTTP 401`、`HTTP 403`（`keyExpired`、`accessNotConfigured`、`ipRefererBlocked`）を受けたときはキー文字列が変更されるまで `key_invalid` をラッチして全呼び出しを停止する。
`HTTP 429`、`5xx`、タイムアウトを含む通信失敗では 30 秒、60 秒、300 秒の段階クールダウンに入り、`HTTP 404` は遮断器を開かず個別フォールバックとする。
`settings_set` と `data_import` によるホットリロード時は、前後空白トリム後のキー文字列が実際に変化したときだけ `key_invalid` ラッチ、両クォータ遮断器、クールダウンをリセットし、同じ値の再保存では遮断状態を維持する。

フロントエンド向けコマンドは `ytapi_status` と `ytapi_test_connection`（§3.1）を提供する。
`ytapi_status` は `YtApiAvailability`（`Unset`、`Active`、`KeyInvalid`、`SharedQuota`、`SearchQuota`）と次回リセット時刻（ミリ秒）を含む `YtApiStatus` を返す。
`ytapi_test_connection` は `GET {api_base}/videos?part=id&id=dQw4w9WgXcQ`（1 unit）を実行して `YtApiTestOutcome` を返し、保存済みと異なる未保存の入力欄候補キーで試行した場合は保存済みキーの遮断器とラッチを変更しない。

設定画面の `SettingsDepsSection.svelte` は WebKitGTK でのヒットずれを防ぐため `{#if}` による再マウントを行わず単一 `<input type={showApiKey ? "text" : "password"}>` で表示と非表示を切り替え、保存済み状態バッジ（未設定、有効、キー無効、共通クォータ上限、検索クォータ上限と次回リセット時刻）と接続テスト結果を表示する。
`settings-diff-logic.ts` は `youtube.api_key` の差分表示を `***` と変更あり表記でマスクし、`routes/settings/+page.svelte` の一括保存では `saveStringSetting` の `onCommitted` コールバック内でのみ `savedSnapshot.youtubeApiKey` を更新する。

回帰テストは `DB-YA-01` 〜 `DB-YA-08`（キー変更リセットと同一キー維持、共通と検索の独立クォータ遮断と太平洋時間リセット、キー無効ラッチ、段階クールダウン、`HTTP 404` 非遮断、接続テストの保存済み遮断器非破壊、`X-Goog-Api-Key` ヘッダ送出と `?key=` 非使用、ISO 8601 継続時間パース）、`DB-LD-42`（保護 5 キー一致）、`DB-DG-10` と `DB-DG-11`（診断マスク）、`SD-06`、`SF-03`、`SV-05`、`LN-04`（差分マスク、設定検索、保存確定スナップショット更新、翻訳プレースホルダ整合）。

### 4.25 YouTube Data API v3 によるメタ解決とライブ待機および単発照会（FR-98、仕様決定 ED）

`YtApi::videos_list` は入力動画 ID 列を重複除去し、`VIDEOS_BATCH_MAX`（50 件）チャンクごとに `GET {api_base}/videos?part=snippet,contentDetails,liveStreamingDetails,statistics&id=...`（1 チャンク 1 unit）を呼び出す。
応答の各要素 `YtVideoItem` は `publishedAt` を `iso8601_ms` と `iso_utc` で `+00:00` UTC 形式へ正規化し、サムネイルは `maxres`、`standard`、`high`、`medium`、`default`、無ければ `hqdefault.jpg` の順に選び、`duration` を `parse_iso8601_duration` で秒数へ変換する。
`YtApiError::should_fallback` が示すとおり、未設定、キー無効、タイムアウト、クォータ超過、通信エラー時は例外をUI へ露出させず呼び出し元で既存経路へフォールバックする。

- ガード 1（UTC 正規化）：公式 API が返す末尾 `Z` 等の時刻文字列は `iso8601_ms` と `iso_utc` により `+00:00` 形式へ正規化してから DB へ保存し、`db/feed.rs` の文字列順ソートとキーセットカーソルとの整合を保つ。
- ガード 2（`MetaResolver` 未解決欠落の保護）：`videos.list` `HTTP 200` 応答から欠落した未解決 ID に対して `meta_checked=1` や空文字説明文の確定書込も毎 tick の InnerTube フォールバックも行わず、インメモリ `fails` 加算と `KIND_FAILED`（`2`）の記録に留める。
  非放送の `video` 候補に対する `HEAD /shorts/{id}` 判定は `tokio::task::JoinSet` により並列実行する（§4.18）。
- ガード 3（`FR-96` 欠落追跡と `LiveWaitPoller` 単発欠落保護）：`MetaResolver` の再確認対象では `live` と `upcoming` の双方を `blocked_live_streaks` で追跡し、3 回連続欠落（`YTAPI_MISSING_BROADCAST_THRESHOLD = 3`）で `broadcast_state = None` へ解除する。
  `LiveWaitPoller` では `HTTP 200` 応答からの単発欠落で `live_wait` 行も `videos.broadcast_state` も削除せず次回へ繰り越す（§4.16）。
- ガード 4（`premiere` 保護）：`classify_kind_for_initial` と `classify_kind_for_refresh` は配信前および配信中の `is_live_content` を `duration_sec.map(|d| d == 0)`（`P0D` や `PT0S` は `live`、正の尺は `premiere`、尺欠落の配信中は `live`）とし、終了後（`actualEndTime` ありかつ非放送中）は `is_live_content = None` とする。
  `db/feed.rs` の `videos_resolve_meta_tx` と `apply_broadcast_columns_tx` は SQL と分岐の双方で既存の `cur_kind == "premiere"` を `None` や `"live"` で上書きしないよう保護する。
- 単発 4 経路の優先配線：`get_description`（§3.1）、`resolve_video_channel`（`playing_channel` と `lib.rs` の `VideoStartHook` が共用、§4.1）、`video_meta_resolve`（§3.1）、`live_wait_add`（§4.16）はいずれも `ytapi.can_use(QuotaBucket::Shared)` が真のとき `videos_list` を優先し、失敗時や欠落時は従来の `InnerTube`（および 15 秒タイムアウト付き `yt::video_channel_ref`）へフォールバックする。

回帰テストは `DB-YA-09` 〜 `DB-YA-12`（重複除去と 50 件チャンク分割、`+00:00` 正規化とサムネイル優先順、ガード 4、フォールバック遷移）、`DB-MR-13` 〜 `DB-MR-16`（50 件統合バッチと `JoinSet` 並列 Shorts 判定、ガード 2、ガード 3、ガード 4 と InnerTube フォールバック）、`DB-LW-08` 〜 `DB-LW-10`（50 件チャンク巡回と `premiere` 保持、単発欠落非削除、クォータ上限時 InnerTube フォールバック）。

### 4.26 YouTube Data API v3 による @handle チャンネル購読とプレイリスト取り込み（FR-99、仕様決定 EE）

`ytapi/mod.rs` は純粋リーフモジュール（`crate::model` と `crate::util` のみ参照）のまま、`resolve_channel_handle` と `playlist_items`（`PLAYLIST_ITEMS_PAGE_SIZE = 50`、`PLAYLIST_ITEMS_MAX_PAGES = 100`）を提供する。
呼び出し元の振り分けは上位層 `commands/feed.rs`（`resolve_channel_ref` と `subscribe_channel`）および `commands/library.rs`（`import_playlist_with` と `playlist_import`）が担う。

- `@handle` チャンネル購読（`resolve_channel_handle` と `resolve_channel_ref`）：`subscribe_channel` が `@handle` 形式を受け取ったとき、`resolve_channel_ref` は前後の空白と先頭 `@` を取り除いて `GET {api_base}/channels?part=id&forHandle=@<clean>`（`QuotaBucket::Shared`、1 unit）を優先実行する（空ハンドルは通信せず `Ok(None)` を返す）。
  応答の `items[0].id` が正規 `UC` 形式（`is_channel_id`）を満たせば `yt-dlp` を一切呼ばずに購読および RSS 取得へ進むため、`yt-dlp` 不在環境でも `@handle` 購読が成立する。
  公式 API が空 `items`（`Ok(None)`）または `YtApiError::NotFound`（`HTTP 404`）を返した場合は対象チャンネル不在とみなし、`yt-dlp` へフォールバックせず `FeedError::NotFound` を返す。
  未設定、無効キー、クォータ上限、段階クールダウン、タイムアウト、通信失敗時は既存の `yt::channel_id`（`yt-dlp`）へフォールバックする。
- プレイリスト取り込み（`playlist_items` と `import_playlist_with`）：`import_playlist_with` は YouTube ホスト検証と任意の `name` 事前検証の後、`extract_list_id` で `list` パラメータを抽出する。
  `is_api_unsupported_playlist_id` が真となる個人用または自動生成リスト（`WL`、`HL`、`LM`、`LL` で始まる ID、`RD` で始まる ID、大小文字区別なし）および `list` 不在の URL は直接 `yt::playlist_meta`（`yt-dlp`）へ進む。
  対象プレイリストでは `ytapi.playlist_items(&list_id, name.is_none())` を優先し、`fetch_title == true` の場合だけ `GET {api_base}/playlists?part=snippet&id=<id>`（1 unit）を実行する（`items` が空または欠落なら `playlistItems.list` を呼ばず `YtApiError::NotFound` を返す）。
  続けて `GET {api_base}/playlistItems?part=snippet,contentDetails,status&playlistId=<id>&maxResults=50` を `nextPageToken` と `seen_tokens` ループ抑止付きで最大 100 ページ（5,000 件）まで巡回する。
  項目抽出（`parse_playlist_item`）では `status.privacyStatus` が `"public"` または `"unlisted"` の項目だけを残して非公開や削除済み項目を除外し、動画 ID は `snippet.resourceId.videoId`（フォールバックで `contentDetails.videoId`）を `is_video_id` 検証し、チャンネル ID はプレイリスト所有者 `snippet.channelId` を除外して `snippet.videoOwnerChannelId` のみを `is_channel_id` 検証する。
  投稿日時は `contentDetails.videoPublishedAt` を `iso8601_ms` と `iso_utc` により `+00:00` UTC 文字列へ正規化し、サムネイルは `extract_thumbnail_url`（`videos.list` と共有）で解決して `YtPlaylist`（`YtPlaylistItem` 列）を返す。
  `NotFound` または有効項目 0 件時は `yt-dlp` へフォールバックせず `invalid_input` を返し、その他の失敗時のみ `yt::playlist_meta` へフォールバックする。
- DB 永続化（`db/library.rs`）：既存の `VideoRef`、`video_upsert`、`playlist_add_many` の契約を維持したまま `PlaylistImportItem`、`video_upsert_with_published`、`playlist_add_many_with_published` を追加し、`COALESCE(videos.published_at, excluded.published_at)` により既存の非 NULL 投稿日時を上書きせず新規行および NULL 行のみ `+00:00` 投稿日時を補完する。

回帰テストは `DB-YA-13` 〜 `DB-YA-16`（`@handle` 解決の正常系と空 `items` と `HTTP 404`、プレイリストのページネーションと `seen_tokens` と `fetch_title=false` 時の `playlists.list` 省略、非公開と削除済み項目の除外と `videoOwnerChannelId` と `+00:00` 正規化、`playlists.list` 空 `items` 時の `NotFound` と非巡回）、`DB-PF-14`（`subscribe_channel` の `yt-dlp` 不在成功、不在時非フォールバック、クォータ上限時フォールバック）、`DB-LD-43`（`playlist_import` の公式 API 優先と `+00:00` 保存および既存非 NULL 保持、`NotFound` と有効 0 件の非フォールバック、`WL` と `RD` の直行、`yt-dlp` フォールバック）。

### 4.27 YouTube Data API v3 によるキーワード検索と動画説明文フィルタ補完（FR-100、仕様決定 EF）

`ytapi/mod.rs` は純粋リーフモジュール（`crate::model` と `crate::util` のみ参照）のまま、`YtApiState` 内に `SearchSession`（10 分 TTL = `600` 秒、`SEARCH_MAX_PAGES_PER_CALL = 2`、`SEARCH_LIST_PAGE_SIZE = 50`）と `YtApi::search_videos`（決定論的テスト用の `search_videos_at`）を提供する。
`commands/search.rs`（`search` およびテスト可能な `search_with`）が `ytapi`、`yt`、`filter` を調停し、フロントエンドの累積 `count` プロトコルを維持したまま `search` コマンドは `SearchPage`（`items` と継続可否 `hasMore`）を返す。
検索画面（`src/routes/search/+page.svelte` と純粋ロジック `src/lib/search-page-logic.ts`）は `hasMore` により 2 ページ上限やフィルタ通過後の短応答でも次ページ残余があれば「さらに読み込む」を維持し、重複排除後の追記は 1 回の増分（20 件）と最大表示上限（500 件）に制限して余剰候補を `pending` バッファへ繰り越す。

- `SearchSession` と `search.list` 併用：`search_videos` は空白トリム後のクエリが一致し、同一 `session_epoch` かつ経過時間 `now_sec - created_at_sec < 600` の `SearchSession` が存在するときキャッシュを再利用し、呼び出し元の `enough(&sess.items)`（フィルタ通過後生存数が `count` 以上）または `sess.exhausted` が真であれば追加通信なしで `YtSearchOutcome`（`items` と `!sess.exhausted`）を返す。
  `on_key_changed` ではトリム後のキー文字列が変化したときだけ `search_session = None` として `session_epoch` を進め、`.await` 跨ぎの古いセッション書き戻しを抑止する。
  追加取得時は 1 ページごとに `GET {api_base}/search?part=id&type=video&maxResults=50&q=...`（`QuotaBucket::Search`、次ページがある場合は `pageToken` を付与、廃止済みの `relatedToVideoId` は送信しない）を呼び、重複 `pageToken` は `seen_tokens` で抑止する。
  取得した新規 `video_id` 列は `sess.seen_ids`（`HashSet`）で初回出現順を保ったまま重複排除したうえで `videos_list`（`QuotaBucket::Shared`）へ 1 バッチで渡し、非エスケープ文字列、説明文、`duration_sec`、`statistics.viewCount`、`+00:00` 正規化済み `published_at` を得る。
  1 呼び出しの巡回上限は 2 ページとし、`enough` 到達または終端到達で打ち切る。
  `commands/search.rs` は `has_buffered_more`（フィルタ後生存数が `count` を超えたか）または `outcome.has_more` が真で `count < 500` のときに `SearchPage.has_more = true` を返し、`yt::search` フォールバック時も生存数到達または取得上限到達かつ `count < 500` のとき `has_more = true` を返す。
- `view_count` と `channel_id` 検証：`parse_video_item` は `statistics.viewCount`（文字列または非負整数）を `YtVideoItem.view_count` へ解析し、既存メタ補完互換（`DB-YA-10`）を保ちつつ `YtVideoItem::to_search_result()` が `model::is_channel_id`（`UC` 始まり 24 文字）を満たす `channel_id` のみを `SearchResult` へ載せる。
- 独立サーキットブレーカー：`search_videos` は `/search` 送信前に `Search` と `Shared` 双方の遮断器を確認して片側枯渇時の不要な検索枠消費を防ぎつつ、`/search` のクォータ超過は `search_quota_until` のみを遮断し、`shared_quota_until` には影響させない。
- `yt::search` フォールバックと条件付き `videos.list` 補強：`ytapi.search_videos` が未設定、キー無効、クォータ超過、クールダウン、タイムアウト、通信エラー等で失敗した場合は `yt::search` へ透過的にフォールバックする。
  `yt/mod.rs` の `parse_search_jsonl` でも `HashSet` により `truncate(count)` より前に重複 `video_id` を排除する。
  `commands/search.rs` は事前フィルタ後の候補に対して、`ytapi.can_use(QuotaBucket::Shared)` が真かつ、いずれかの条件を満たす場合に限り `VIDEOS_BATCH_MAX`（50 件）チャンク単位で `ytapi.videos_list` を呼び出して補強後に再評価する（`filter::Matcher` の `has_video_desc_rules` が真、または `channel_id` 欠落かつブロック登録か `has_channel_id_rules` が真、または `channel_title` 欠落かつ `has_channel_title_rules` が真のとき）。
  `has_video_desc_rules` 等は有効な `literal` または空でない `RegexSet` のみを対象とし、`highlight` や不正正規表現のみで空になった集合は除外する。
  補強は通過した生存数が `count` に達した時点で以降のチャンクを打ち切り、補強呼び出し自体が失敗した場合は無補強のまま残りを返して検索失敗にしない。

回帰テストは `DB-YA-17` 〜 `DB-YA-21`（`search.list` パラメータ規約と `videos.list` 併用・`relatedToVideoId` 非送信、ページネーションと 2 ページ上限と `enough` 打ち切りと `HashSet` 重複排除、TTL 境界とクエリ切替と `on_key_changed` 無効化と `session_epoch` 通信中書き戻し保護、および独立テスト `search_session_inflight_key_change_prevents_stale_cache_writeback`、`Search` と `Shared` 独立遮断器、`statistics.viewCount` 境界と `to_search_result` の非 `UC` 除外）および `SR-01` 〜 `SR-04`（短応答での継続、取得先切替時の増分・上限管理、バッファ消費、ブロック除外）。

### 4.28 取り込み済みプレイリストの差分追記手動同期（FR-101、仕様決定 EG）

DB マイグレーション `v26` で `playlists` テーブルに `source_list_id TEXT` と `synced_at TEXT` を追加し、`Playlist`（`model/mod.rs` および `players.svelte.ts`）へ `sourceListId` と `syncedAt` を公開する。
`playlist_import`（`commands/library.rs` の `import_playlist_with`）は `extract_list_id` で抽出した値が `is_playlist_source_id`（空でない 128 バイト以下の ASCII 英数字と `_` と `-`）を満たす場合、項目登録後に `db.playlist_set_sync_meta` で `source_list_id` と `+00:00` UTC 形式の `synced_at` を永続化する。
手動作成したプレイリストおよび `list` パラメータのない URL からの取り込みでは両列とも `NULL` を保つ。

- リモート取得の共有と `playlist_sync`：`import_playlist_with` と新設の `sync_playlist_with` は共通ヘルパ `fetch_remote_playlist(url, list_id, fetch_title, ytapi, resolver, db)` を共有する。
  `playlist_sync(playlist_id)` は最初に `playlist_id > 0` と `playlist.source_list_id` の存在（手動作成リストは外部通信や `yt-dlp` を呼ばずに `invalid_input`、不在 ID は `DbError::NotFound`）および復元世代 `import_epoch`（`playlist_get_with_epoch`）を取得し、`build_playlist_sync_url`（動画 ID 起点の `RD<11文字>` と `RDAMVM<11文字>` は `/watch?v=<id>&list=<list_id>`、それ以外は `/playlist?list=<list_id>`）を組み立てたうえで `fetch_title = false` で `playlists.list` の 1 unit を省略したまま `ytapi.playlist_items`（`WL` や `HL` や `LM` や `LL` 系や `RD` 系および障害時は `yt::playlist_meta` フォールバック、公式 API の `HTTP 404` は非フォールバック `invalid_input`）を呼ぶ。
  `HTTP 200` で有効項目 0 件（空または全件非公開および削除済み）を受け取った場合は非破壊とし、エラーにせず `added_count = 0` と `synced_at` 更新のみで完了する。
  `playlist_sync` は画面遷移や再選択を起こさないよう `library://playlists_changed` を送出しない。
- 非破壊差分追記トランザクション（`db/library.rs`）：`playlist_sync_apply` は単一 SQLite トランザクション内で `import_dump` と同じ排他区間で加算される `import_epoch` および `source_list_id` の一致を照合（不一致時は `DbError::StaleSync` で中止し、通信中のバックアップ復元による別リストへの混入を防ぐ）したうえで、`playlist_add_many_tx`（`playlist_add_many_inner` と共有）を呼び、既存最大の次位置 `COALESCE(MAX(position) + 1, 0)` から未登録の `video_id` のみを `INSERT OR IGNORE` で末尾追記し、`video_upsert_with_published`（`COALESCE` により既存の非 NULL `published_at` を保持）でメタを補強したうえで `playlists.synced_at` を更新する。
  この方式により、ローカルの並べ替え順（FR-11）、手動で追加した動画、既存項目の位置（削除による空き番を含む）、および `queue_state.current_index` は書き換わらない（削除履歴テーブルは保持しないため、YouTube 側に残っている動画をローカル削除済みの場合は未登録扱いとして末尾へ再追加される）。
- エクスポート互換性と検証（`db/export.rs`）：`ExportPlaylist` の JSON へ `#[serde(default, skip_serializing_if = "Option::is_none")]` 付きで `sourceListId` と `syncedAt` を追加し、`EXPORT_FORMAT_VERSION = 1` を維持して旧形式 JSON との相互運用を保つ。
  `validate_dump` では `sourceListId` の `is_playlist_source_id` 判定と `syncedAt` の長さ上限（1〜64 バイト）および `util::iso8601_ms` 解析可能性を検査して不正値を拒否する。
- フロントエンド UI とページング整合（`src/lib/LibraryPlaylists.svelte`、`src/lib/library-page.svelte.ts`）：右ペインに `class:hidden={selectedPlaylist === null || selectedPlaylist.sourceListId === null}` による常時マウント（FR-80）の詳細ヘッダを配置し、項目をすべてローカル削除した後の空表示状態でも「同期」ボタンと `fmtDateTime(selectedPlaylist?.syncedAt)` による最終同期日時を表示する。
  `syncPlaylist` は `syncingId` による二重実行抑止と `listsReq` / `itemsReq` 世代ガードを持ち、`selectedId === plId && res.addedCount > 0 && (!plHasMore || plTailDirty)` のとき `afterPosition: null` から安全に再取得する（`removeItem` は末尾要素削除時に `plTailPos` を繰り下げて `plTailDirty` を立て、100 件ちょうどのリストで末尾削除後に同期して同じ位置番号が再利用されても取りこぼさない）。
  `addedCount > PL_PAGE` または `plTailDirty` 時は `limit` 指定で `plHasMore` を維持し、削除取り消し（`playlist_item_restore`）は `playlist_remove` が付与した `import_epoch` 照合と `syncReloadPromise`・`restoringIds`（ボタン無効化連動）で同期再取得と整合させる。

回帰テストは `DB-LD-44`（`v26` マイグレーションと既存行 `NULL` 維持）、`DB-LD-45`（非破壊追記と既存順および手動追加と `queue_state` 保持と `import_epoch` / `source_list_id` 不一致の `StaleSync` 拒否）、`DB-LD-46`（`ExportPlaylist` の前後互換と `validate_dump` 境界検証）、`DB-LD-47`（`playlist_import` 同期メタ保存、`playlist_sync` の 1 unit 節約と非破壊追記と空 `HTTP 200` と `404` 非フォールバックと手動リスト拒否と `RD` 視聴 URL 同期）、`DB-YA-22` および `DB-YA-23`（同期モード `fetch_title = false` のページネーションと空 200 とエラーおよび部分ページ失敗）、`PS-01` 〜 `PS-06`（フロント状態同期、再取得条件、多重抑止と選択変更、100 件超ページング、100 件末尾削除後の同期表示、ページング競合と削除復元完了逆転と再選択後復元と新規作成時の状態初期化）、`LN-05`（日英同期キーとプレースホルダー検証）。

### 4.29 一覧画面の横幅と動画タイトル表示（FR-102、仕様決定 EI）

一覧表示の見た目だけを調整する範囲であり、DB、コマンド、イベント、設定キーは変更しない。
ライブラリ画面は `src/routes/library/+page.svelte` の `.library` で本文幅を最大 1600px とし、それ以下のウィンドウ幅へ追従する。
フィード画面と同じ上限に揃えることで、広いウィンドウでも 860px の固定列へ閉じ込めない。

動画行は共有部品 `src/lib/VideoRow.svelte` に集約する。
タイトルは `display: -webkit-box` と `-webkit-line-clamp: 3` で最大 3 行に制限し、超過分は省略記号で示す。
ボタン形式とテキスト形式の双方へ同じ制限を当て、既存の `overflow-wrap: anywhere` で空白を含まない長い文字列のはみ出しも防ぐ。
全文は HTML `title` 属性で確認できる。
この制限はフィード、検索、ライブラリ、再生画面内の関連動画パネルへ共通に適用するが、再生画面の主タイトル `.player-title` は `VideoRow` ではないため対象外とする。

フィード画面の動画行は `src/routes/feed/+page.svelte` で `actionsPlacement` を指定せず、`VideoRow` 既定の `below` 配置を使う。
ボタンはタイトルとメタ情報の下に配置され、ライブラリや検索と同じ行構造になる。
通常一覧とチャンネル別グループは同じ `feedRow` snippet を通るため、配置差は生じない。
購読チャンネル一覧のチャンネル名ボタンは、ホバーテキストの先頭をチャンネル ID からチャンネル名へ改め、従来の操作補足「フィードを表示」を残す。

## 5. yt-dlp の呼び出し（技術方針 P）

用途はメタデータ取得と検索で、ストリーム解決そのものは mpv の `ytdl_hook` に委譲する。

| 用途 | 呼び出し |
|---|---|
| 動画詳細 | `yt-dlp -J <url>` |
| 検索 | `yt-dlp "ytsearch<N>:<query>" --dump-json --flat-playlist`（行単位の JSONL をストリーム的に読む仕様で、任意 API キー設定時は `ytapi` `SearchSession` 優先のフォールバック経路、§4.27） |
| チャンネル一覧の補完 | `yt-dlp <channel_url> --flat-playlist --dump-json` |
| プレイリスト取り込みと差分同期 | `yt-dlp <playlist_url> --flat-playlist --dump-single-json`（任意 API キー設定時は `ytapi` 優先、`WL`、`HL`、`LM`、`LL` 系、`RD` 系と障害時のフォールバック経路、§4.26、§4.28） |
| チャンネルの過去動画（バックフィル） | `yt-dlp <channel>/videos`・`<channel>/streams`・`<channel>/shorts` を `--flat-playlist` で区間取得（仕様決定 AN。1 回各タブ 100 件・暫定。`/shorts` は FR-55・仕様決定 CF で追加） |

運用面の決定を次に置く（Phase 1 確定事項）。

- **解決順**：`settings` の `ytdlp.path`（ユーザー指定）→ 同梱リソースの `yt-dlp` → PATH の `yt-dlp` の順に解決する
- **更新機構**：アプリ内の `ytdlp_update` コマンドが解決済みパスに対して `yt-dlp -U` を実行する
  システム管理のパスでは権限不足で失敗し得るため、失敗時は yt-dlp の出力をそのまま UI に返す。
- **状態表示**：`ytdlp_status` コマンドが解決パスと `--version` の出力を返し、解決不能時は UI に警告を出す
- **JS ランタイム**：yt-dlp の YouTube 解読用に deno を PATH で解決する前提とし、同梱の要否は配布フェーズで再検討する
- **PO Token**：要求される環境では yt-dlp 側の手順（`--cookies-from-browser` や外部プロバイダ）を利用する。
  アプリからの伝達経路は FR-86・仕様決定 DK で追加した。設定 `ytdlp.po_token`（空・未設定は未指定）の値を、
  YouTube へ問い合わせる yt-dlp 呼び出しへ `--extractor-args "youtube:po_token=<値>"` として自動構成する。
  対象は検索（任意 API キー設定時は `ytapi` 優先のフォールバック、§4.27）、チャンネル ID 解決（`@handle` は任意 API キー設定時 `ytapi` 優先のフォールバック、§4.26）、再生中動画のチャンネル解決、バックフィル、プレイリスト取り込み（任意 API キー設定時 `ytapi` 優先のフォールバック、§4.26）の各呼び出しと、
  ストリーム解決を担う mpv の ytdl_hook が起動する yt-dlp（`--ytdl-raw-options=extractor-args=<値>` で伝達、§4.1）。
  `--version` と `-U`（更新）は extractor を走らせないため対象外とする（暫定解釈）。
  値はトリムしてそのまま埋め込み、`<client>.<context>+<token>` 形式や `;` 以降の併記の解釈は yt-dlp 側に委ねる。
  変更は保存後の次の yt-dlp 呼び出しから有効（mpv 経路は起動引数のため次回の再生開始から）。
  汎用の extractor-args 設定キーは持たない（仕様決定 DK）
- **失敗の扱い**：タイムアウト、非ゼロ終了、JSON パース失敗を区別して記録し、解析失敗は生の先頭部分をログに残す

依存コマンドの設定画面公開と診断・初回誘導を次に置く（Phase 70、FR-72〜FR-75、仕様決定 CW・CX・CY・CZ）。

- **依存節**：設定画面の「依存コマンド」節に `ytdlp.path` のパス入力欄を置く（FR-72、仕様決定 CW）。空欄は自動検出（上記の解決順）で、保存後の次の yt-dlp 呼び出しから有効。同じ節に `ytdlp.po_token` の入力欄を置く（FR-86、仕様決定 DK）。空欄は未指定で、保存後の次の yt-dlp 呼び出しから有効
- **診断節**：`deps_status` コマンドが mpv・yt-dlp・deno の検出状況・バージョン・解決パスをこの順で返し、設定画面の「診断」節が一覧する（FR-74、仕様決定 CY）。mpv・deno は PATH 上の `<cmd> --version` で検出する（spawn 成功かつ終了コード 0 を検出とみなし、応答停止対策のタイムアウトは `yt::which_exists` と同じ 10 秒）。解決パスは PATH 解決名としてコマンド名を返す。yt-dlp は `YtDlpResolver` の解決順の結果を使う。`--version` 出力は先頭の非空行をバージョン表示に使う（mpv は後続行にビルド情報、deno は v8 / typescript の行が続くため）。3 件の検出は並行して行う
- **初回セットアップ**：設定 `setup.deps_shown` が on 系でない起動時に `setup_deps_pending` が true を返し、フロントは FR-74 の依存検出画面（診断節と同じ一覧部品）をオーバーレイで表示してセットアップを誘導する（FR-75、仕様決定 CZ）。「はじめる」で `setup.deps_shown` に `on` を保存して閉じ、次回以降は表示しない。判定の解釈は `feed.show_shorts` 系と同じ on 系受理集合（on/true/1/yes）
- **節フィルタ**：設定画面上部の絞り込み入力で、節のラベル文字列（見出しと項目名の i18n 解決値とコマンド名）への大小文字を区別しない部分一致で表示する節を絞る（FR-73、仕様決定 CX）。空・空白のみの入力は全節を表示する。非表示は hidden 切替で再マウントしない（§9.4 の方針に揃える暫定解釈）。判定は `settings-filter.ts` の純粋関数に集約し、節とラベルの対応は同ファイルの `SETTINGS_SECTION_DEFS` に登録する

## 6. InnerTube クライアントとチャットパイプライン

### 6.1 共有の土台

`innertube` モジュールは watch ページから `INNERTUBE_API_KEY`・`INNERTUBE_CONTEXT_CLIENT_VERSION`・`VISITOR_DATA` を一度だけ取得してキャッシュし、`post_json` を提供する。
このクライアントをチャットポーラーと関連動画取得（`next`）、概要欄取得（`player`）が共用する。

`next` 応答の関連動画は、2026-10 時点の WEB クライアントでは `lockupViewModel`（`contentType == LOCKUP_CONTENT_TYPE_VIDEO`）で返る。
パーサーは旧来の `compactVideoRenderer` / `videoWithContextRenderer` も併せてキー名で再帰探索し、レイアウト差分に耐える。
各フィールドの対応は、`contentId` → 動画 ID、`metadata.lockupMetadataViewModel.title.content` → タイトル、`metadataRows[0]` → チャンネル名、`metadataRows[1]` 先頭 → 短縮表記の再生数、アバター内 `browseEndpoint.browseId` → UC チャンネル ID、サムネイルオーバーレイの `thumbnailBadgeViewModel.text` → 動画長、とする。

`player` エンドポイントは再生中動画の概要欄パネル（FR-33、仕様決定 BB）が使い、`videoDetails.shortDescription` をそのまま返す。
なお、`youtube.api_key` が設定されている場合は `get_description` が `ytapi` `videos.list` を優先し、未設定時、失敗時、欠落時のみ本経路へフォールバックする（FR-98、仕様決定 ED）。
`playabilityStatus` が UNPLAYABLE の応答でも `videoDetails` は返るため、再生可否とは独立に概要欄を取得できる（2026-10 の実応答で確認）。
パネルは開くたびと再生中動画の切替（連続再生・ループ遷移）で取り直し、結果はキャッシュも DB 保存もしない。
表示側は改行を保持するプレーンテキストで、本文中の `http(s)` URL は `tauri-plugin-opener` の `openUrl` で既定ブラウザへ開き、`mm:ss` / `h:mm:ss` の時刻表記は `player_control` の `seek` でそのインスタンスへシークする。

### 6.2 チャットポーラー（仕様決定 F）

1. watch ページ HTML の `ytInitialData` から `liveChatRenderer.continuations` の初期継続トークンを得る
2. `POST /youtubei/v1/live_chat/get_live_chat?key=<apiKey>` に `context.client` と継続トークンを渡す
3. 応答の `actions[]` を `ChatEvent` に正規化し、`continuations[0].timeoutMs` だけ待って次を投げる
4. エラー時は指数バックオフ、終了時は継続トークンが消えるためループを抜ける

実装注記（2026-10 の実測値）:
継続エントリは `continuations[]` の各要素が `{<type>ContinuationData: {continuation, timeoutMs?}}` の形で、実応答では `invalidationContinuationData`（timeoutMs=10000）と初期の `reloadContinuationData` が確認できた。パーサーは種別に依らず `continuation` を持つ最初のエントリを採用する。
`timeoutMs` が欠落する場合の下限は 300ms とし、間引きを越えた過剰ポーリングを防ぐ。
アクションは `addChatItemAction.item` の renderer に加え、`replayChatItemAction.actions[]` の入れ子（アーカイブのリプレイチャット）も展開する。
削除アクションのキー名は 2026-10 時点で `removeChatItemAction`（旧名 `markChatItemAsDeletedAction` も併せて受理し、`targetItemId` を対象 ID とする）。

終了済み配信のアーカイブではリプレイ経路へ切り替える（FR-24、仕様決定 AQ）。
実機確認（2026-10）では、終了済み配信の watch 応答にも `reloadContinuationData` しか載らず、リプレイ系の継続エントリは出ない。
そのためルーティングは `ytInitialPlayerResponse` の放送窓で判定し、`endTimestamp` があり `isLiveNow` が真でないときを終了済みとみなして、初段トークンをそのまま `POST /youtubei/v1/live_chat/get_live_chat_replay` へ投げる（`get_live_chat` へ投げると 400 になる）。
予約配信のロビー（`isLiveNow: false` でも `endTimestamp` が無い）はライブ経路を維持する。
応答には `replayChatItemAction` と次の `liveChatReplayContinuationData` が入り、以降は同エンドポイントでこれを辿る。
併存する `playerSeekContinuationData`（シーク位置指定の継続）は、バッファ方式では使わない。
応答の `isReplay` フラグも確認できるが、現状はルーティングのみで識別する。
継続エントリから `liveChatReplayContinuationData` をリプレイとみなす判定（混在時はリプレイ優先）はそのまま維持し、watch が直接リプレイ継続を返す経路にも対応する。

- メッセージは `replayChatItemAction` の `videoOffsetTimeMsec`（アクションレベル）を内側アイテムへ伝播させ、`ChatEvent.video_offset_ms` として保持する
- ポーラーは再生位置 + 120 秒分を先読みしてオフセット昇順のバッファに持ち、250 ms 周期で mpv の再生位置と照合して `chat://message` へ流す。送出は NG 判定込みの `normalize_all` を共用する。同期位置は `chat_start` で起票されたインスタンスの `PlayerManager.position_of_instance` に固定する（`instance_id` 未指定時は `position_of` で同じ動画を再生中のいずれかの位置）。同一動画を複数窓で再生する場合、セッションは動画 ID ごとに 1 本で、同期先は最初にパネルを開いたインスタンスを優先する。同期先の窓が終了した場合は同じ動画を再生中の残りのいずれかへ移る（どの窓も無ければ位置を取れず送出だけ止まる）
- メモリは上限付きとする。送出済みは後方シークの巻き戻し窓として直近 1000 件だけ保持し、未送出の先読みも 2000 件を超えるときは送出が進むまで追加取得を休止する。捨てた区間への後方シークではその区間のチャットは再送されず、巻き戻し限界として `chat://status` に警告を出す（長時間配信での `items` 肥大対策）
- 後方シーク（位置が 2 秒超戻る）は未送出カーソルを近接時点へ戻して再アンカーする。再アンカー時に `chat://reset` を送り、パネル側は対象動画の既表示行を消してから再送分を表示する（シーク先より未来の発言が残らない）。再アンカー世代毎に item_id（削除イベントは対象 ID も）へ `#g<n>` 接尾辞を付け、表示側 dedup を避けて同じメッセージを再表示する
- 前方シークで大量に追い越した場合は近接時点の末尾 50 件だけ流して中間を飛ばす
- 継続トークンが尽き末尾を通過してもポーラーは終了せず、再生位置の監視を続ける（その後の後方シークで保持分を再送できるようにするため）。停止はパネル閉・プレイヤー終了時の利用者解除（`chat_stop`）が担う

プレミアずれ補正は実測推定と従来ヒューリスティックの二段方式とする（仕様決定 AQ の暫定方式を FR-71・仕様決定 CV で改訂）。従来方式は `ytInitialPlayerResponse` の `liveBroadcastDetails`（放送開始・終了）と `videoDetails.lengthSeconds`（動画長）を取り、放送時間 − 動画長を前置き分（カウントダウン等）とみなしてオフセットから引く。差が 30 秒超〜6 時間以内のときだけ適用し、情報欠落または差が 6 時間超なら未補正で警告を出す。
実測推定は従来方式が前置きを検出した場合に限り採否を判定する（暫定解釈）。リプレイで最初に届く（削除以外の）メッセージの投稿時刻 `timestampUsec` と動画開始の差を前置きの実測値とし、従来値との乖離が 60 秒（暫定）以内なら実測値を採用する。実測値が 0 以下なら補正しない。乖離が大きい場合や先頭メッセージの投稿時刻が取れない場合は従来値へフォールバックし、従来方式の補正不要・推定不能は実測推定で覆さない。
実測推定の「動画開始」は `liveBroadcastDetails.startTimestamp`（放送開始）を採用する暫定解釈とする。公開時刻（`publishDate`）は放送窓の抽出で未取得かつプレミアでどの時刻を指すか未観測のため使わない。先頭メッセージの投稿時刻を映像開始時点とみなす前提に立つため、ロビー中の発言がリプレイ先頭に来る形では実測値が小さく出て従来値と乖離し、従来値へフォールバックする。乖離の閾値 60 秒は暫定値で、先頭メッセージの到着遅れや時刻粒度を許容しつつ、実測の前提が崩れた形だけ従来方式へ戻す幅とした。

この推定は「放送時間と動画長の差が前置き起因」と仮定するヒューリスティックで、通常配信の末尾トリミング等で生じる同形の差とは区別できない。実測推定は先頭メッセージの実投稿時刻でこの差を検証するため、先頭メッセージが放送開始直後に来る形（60 秒以内の末尾トリミングや放送後トークで差が生じた場合）では実測値がほぼ 0 となり、誤った補正を小さく抑えられる。ただし差が 60 秒を超える末尾トリミングや、ロビー中の発言が先頭に来る短い前置きのプレミア公開（実測値が 0 近くで既存の補正を失う場合）は区別が付かないまま残る。誤判定時も差分を全チャットから引くため、チャットが実際より手前または後ろにずれうる点は従来どおりの既知の限界とする（ずれは補正量ぶんの一律オフセットで、発生条件も限定的）。

主な renderer の写像は次の通り。

| renderer | ChatEvent.kind |
|---|---|
| `liveChatTextMessageRenderer` | `text` |
| `liveChatPaidMessageRenderer` / `liveChatPaidStickerRenderer` | `superchat` |
| `liveChatMembershipItemRenderer` / `liveChatSponsorshipsGiftPurchaseAnnouncementRenderer` | `membership` |
| `removeChatItemAction` / `markChatItemAsDeletedAction` | `deleted` |
| その他 | `other`（UI では非表示） |

ポップアップ窓（FR-27、仕様決定 AT・AU）:

- ポップアップは `chat_popup_open` が動画単位に 1 窓で開く別 WebviewWindow（ラベル `chat-popup-<video_id>`、URL は `/chat?v=<videoId>&i=<instanceId>`）。同一動画への再要求は既存窓をフォーカスする
- 最前面は設定 `chat.popup_ontop`（`pip.default` と同じ受理集合、既定 `on`）で開き、窓内のピン切替は `setAlwaysOnTop` と `settings_set` への保存で反映する
- ポーラーの利用者はバックエンド側で video_id ごとの参照集合として保持する。埋め込みパネルは `panel:<instance_id>`、ポップアップは固定キー `popup` を登録し、集合が空になった時点でポーラーを止める。別ウィンドウの利用者をメイン窓のフロントが数えられないため、ポップアップの閉じは窓の破棄イベントで検知する
- 「パネルに戻す」は `chat_popup_return` が先にパネル利用者を登録してから `chat://open_panel` をメイン窓へ発行し、ポップアップを閉じる（切替中にポーラーは止まらない）。起票元インスタンスが同じ動画を再生中でなければ無効とする
- 位置とサイズは設定 `chat.popup_geometry`（`WxH+x+y`、論理ピクセル、FR-67・仕様決定 CR）へ保存する。移動・リサイズは `Moved` / `Resized` / `ScaleFactorChanged` の窓イベントで `PopupGeomTracker` が記録し、イベントが位置・サイズの片方しか持たないため両方を記憶してマージし、400ms の間引きで書き込む。破棄イベントで末尾分を確定する。次回 `chat_popup_open` で保存値を復元し、いずれのモニターとも 48px 以上重ならない位置は画面外として位置のみ既定（OS 任せ）に戻し、サイズは復元する。モニター列挙に失敗した場合は判定不能として保存値を信じる
- ポップアップの表示行は投稿時刻と本文のみで、superchat / membership のバッジは出さない（仕様決定 AU）。投稿者名は設定 `chat.popup_show_author` が on 系のときだけ出す（FR-68・仕様決定 CS）。文字サイズ `chat.popup_font_size`（10〜32px、既定 14）と内容の不透明度 `chat.popup_opacity`（0.2〜1.0、既定 1.0）はポップアップ窓側が `settings_get` で読み、ルート要素の `--chat-font-size` カスタムプロパティと `opacity` スタイルへ反映する（不透明度を窓枠ではなく内容の CSS opacity に掛けるのは暫定解釈）。3 設定とも `settings://changed` の購読で開いている窓へ即時に反映する。設定値の解釈の正は Rust 側 `chat/popup.rs` に置き、フロントの `chat-popup-logic.ts` が同一解釈を持つ
- `chat://message` / `chat://status` / `chat://reset` は埋め込みパネルと同じ経路で購読し、窓ごとの JS コンテキストで動画 ID へ直接振り分ける。窓を開く前に流れた分は受信できず、埋め込みパネルの蓄積分は引き継がない
- `chat_start` / `chat_stop` は埋め込みパネル利用者の登録・解除として扱い、パネル閉・ポップアップ閉・プレイヤー終了のいずれでも利用者解除を経由する
- 自動クローズ（FR-93、仕様決定 DV）：設定 `chat.popup_close_on_end`（既定 `on`、`chat/popup.rs` の `popup_close_on_end_enabled` と `chat-popup-logic.ts` の `popupCloseOnEndEnabled` が同一解釈）が有効なとき、バックエンドが対象動画のポップアップ窓へ `WebviewWindow::close` を呼ぶ
  ライブ配信経路では `ChatPoller::run_live` が `is_live_continuation_ended` により継続欠落またはリプレイ継続への切替を検知し、`chat://status` 通知後に `close_popup_on_live_end` で閉じる（通信エラー再試行や `run_replay` 末尾では閉じない）
  プレイヤー経路では `PlayerManager::close`、`spawn_emitter`（`close_instance` 終了および別動画への連続再生遷移）、`switch`（別動画読み替え成功後）について、管理表ロック内で `has_other_video_id`（遷移元インスタンスを除外した残存判定）により他プレイヤー不在を確認し、ロック解放後に `lib.rs` で配線した `VideoEndHook` 経由で `chat::popup::handle_player_video_end` を呼び、`should_close_popup_on_player_end` に従って窓を閉じる（`mpv` から `chat` への直接参照を持たない）
  DB 読み取り失敗時や `Db` 状態未取得時は閉じずに維持する

### 6.3 NG と送信のパイプライン

受信した `ChatEvent` は「NG 判定 → `chat://message` 送信」の順に流す。
チャットメッセージはライブ・リプレイとも DB へ保存しない（仕様決定 AV）。
NG メッセージも送信自体は行い、UI 側の表示だけをフィルタで制御する。
ハイライト判定（FR-69、仕様決定 CT）も同じ場所で行い、結果は `ng` と
独立した `hl` フラグとして `ChatEvent` に乗せて送る。UI は `hl` の行を
除去せず強調色で表示し、`ng` と `hl` が両方立つ発言は `ng` 側の
非表示を優先する。強調色は ChatList の `.highlight` クラスで付け、
埋め込みパネルとポップアップ窓（同じ行構成）の双方へ効く。

重複除去はセッション内の既処理 `item_id` 集合（上限 1 万件、超過分は古い順に破棄）が担い、応答内と処理済みの重複を除く。

## 7. NG フィルタエンジン（技術方針 M）

フィルタのモデルは `target`（`video_title` / `video_desc` / `channel_title` / `channel_id` / `chat_text` / `chat_author`）× `kind`（`literal` / `regex` / `highlight`）の組み合わせで、評価対象から独立した判定器にする。

- literal はパターン集合を Aho-Corasick で 1 回走査
- regex は `RegexSet` でプリコンパイルし、ヒットした集合だけ個別 `Regex` で詳細を取る
- highlight（FR-69、仕様決定 CT）は literal と同じ部分一致の照合を使うが、NG とは別の照合集合を持ち、マッチしたチャット発言を除去ではなく強調表示に使う。適用対象は `chat_text`（本文）と `chat_author`（投稿者名・チャンネル ID）で、NG と同じフィールド解決を踏襲する。動画系 target の highlight 行は登録できるが現行の評価経路では使わない（暫定解釈）
- `video_desc` はフィード経路の `videos.description`（遅延解決で保存した説明文、FR-85、仕様決定 DJ、§4.18）に加え、キーワード検索で `youtube.api_key` が有効かつ `Matcher::has_video_desc_rules()` が真のとき（`ytapi` `SearchSession` またはフォールバック時の条件付き `videos.list` 補強、FR-100、仕様決定 EF、§4.27）にも評価する。
  関連動画（`get_related`）および説明未解決または API キー未設定や補強失敗で説明文を持たない項目は `video_desc` の評価対象にしない暫定解釈（説明文が取れるまで NG にならない）
- フィルタ変更時にマッチャ全体を再構築する単純な方式にし、増分更新は行わない

`chat_author` フィルタは設定画面の「NG ユーザー」節（仕様決定 CU、FR-70）からも管理でき、そこでは NG 系種別（literal / regex）の `chat_author` 行だけを一覧・追加（部分一致で固定）・解除する。

チャンネルブロックはこのエンジンとは別に `blocked_channels` テーブルで扱い、クエリの `NOT IN` と、検索や関連の結果に対する後段フィルタで適用する（仕様決定 E）。

## 8. データベース設計（技術方針 K）

```sql
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE categories (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL,
  sort_order INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE channels (
  channel_id TEXT PRIMARY KEY,             -- UC... 形式
  title TEXT NOT NULL,
  thumbnail_url TEXT,
  category_id INTEGER REFERENCES categories(id) ON DELETE SET NULL,
  subscribed_at TEXT NOT NULL DEFAULT (datetime('now')),
  last_polled_at TEXT,
  rss_etag TEXT,
  rss_last_modified TEXT,
  backfill_videos_pos INTEGER NOT NULL DEFAULT 0,   -- /videos タブの取得済み件数（FR-21）
  backfill_streams_pos INTEGER NOT NULL DEFAULT 0,  -- /streams タブの取得済み件数（FR-21）
  backfill_shorts_pos INTEGER NOT NULL DEFAULT 0    -- /shorts タブの取得済み件数（FR-55、v19）
);

CREATE TABLE blocked_channels (
  channel_id TEXT PRIMARY KEY,
  title TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE videos (
  video_id TEXT PRIMARY KEY,
  channel_id TEXT NOT NULL,
  channel_title TEXT,
  title TEXT NOT NULL,
  thumbnail_url TEXT,
  published_at TEXT,
  duration_sec INTEGER,
  kind TEXT NOT NULL DEFAULT 'video'
    CHECK (kind IN ('video','short','live','upcoming','premiere')),
  is_read INTEGER NOT NULL DEFAULT 1,      -- フィード由来の新着のみ 0 で入る
  first_seen_at TEXT NOT NULL DEFAULT (datetime('now')),
  ingested INTEGER NOT NULL DEFAULT 0,     -- 0=ライブラリ由来のプレースホルダ、1=フィード投入済み
  kind_state INTEGER NOT NULL DEFAULT 0,   -- kind の判定状態: 0=未確定, 1=確定, 2=直近の試行が失敗
  meta_checked INTEGER NOT NULL DEFAULT 0, -- InnerTube メタ応答の試行済み印（投稿日時解決の重複抑止）
  description TEXT,                        -- 遅延解決済みの説明文（FR-85、v22）。
                                           -- NULL=未解決、''=解決済み・説明なし
  broadcast_state TEXT
    CHECK (broadcast_state IS NULL OR broadcast_state IN ('live', 'upcoming', 'ended')),
  broadcast_start_ms INTEGER,
  broadcast_checked_at_ms INTEGER
);

CREATE TABLE watch_history (
  video_id TEXT PRIMARY KEY,
  title TEXT NOT NULL,
  channel_id TEXT,
  channel_title TEXT,
  position_sec INTEGER NOT NULL DEFAULT 0,
  duration_sec INTEGER,
  last_watched_at TEXT NOT NULL DEFAULT (datetime('now')),
  completed INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE favorites (
  video_id TEXT PRIMARY KEY,
  added_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE playlists (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL,
  sort_order INTEGER NOT NULL DEFAULT 0,
  source_list_id TEXT,
  synced_at TEXT
);

CREATE TABLE playlist_items (
  playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
  video_id TEXT NOT NULL,
  position INTEGER NOT NULL,
  PRIMARY KEY (playlist_id, video_id)
);

CREATE TABLE watch_later (
  video_id TEXT PRIMARY KEY,
  added_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE filters (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  target TEXT NOT NULL CHECK (target IN
    ('video_title','video_desc','channel_title','channel_id','chat_text','chat_author')),
  kind TEXT NOT NULL CHECK (kind IN ('literal','regex','highlight')),
  pattern TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE queue_items (
  position INTEGER PRIMARY KEY,      -- 連番の順序キー。同一動画の重複を許容
  video_id TEXT NOT NULL,
  title TEXT NOT NULL,
  channel_title TEXT,
  thumbnail_url TEXT,
  uid INTEGER NOT NULL DEFAULT 0     -- 項目のユニーク ID（BG-10、仕様決定 BK）。
                                     -- v14 未満の行は 0 で、復元側で新規払い出しへ振り替える
);

CREATE TABLE queue_state (
  id INTEGER PRIMARY KEY,                -- 1 は一時キュー行、以降はプレイリストキュー行
  playlist_id INTEGER REFERENCES playlists(id) ON DELETE CASCADE,
                                         -- NULL は一時キュー。非 NULL はプレイリスト
                                         -- キュー（対象への FK、FR-48、仕様決定 BY）で、
                                         -- プレイリスト削除で行も消える
  current_index INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE live_waits (
  video_id TEXT PRIMARY KEY,           -- 同一動画の重複待機抑止は主キーで担保（FR-44）
  title TEXT NOT NULL,
  channel_id TEXT,
  channel_title TEXT,
  thumbnail_url TEXT,
  scheduled_start_ms INTEGER,          -- 予定開始（epoch ms）。不明は NULL
  registered_ms INTEGER NOT NULL       -- 登録時刻（epoch ms）。予定の無い項目の自動解除の起点
);

CREATE TABLE video_bookmarks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,  -- 個別削除・ラベル編集の対象 ID（FR-49）
  video_id TEXT NOT NULL,
  position_sec INTEGER NOT NULL,         -- 整数秒（time-pos の小数以下切り捨て）
  label TEXT NOT NULL,                   -- 既定は位置表記（"h:mm:ss" / "m:ss"）
  created_at TEXT NOT NULL DEFAULT (datetime('now')),
  UNIQUE (video_id, position_sec)        -- 同位置の重複保存を抑止（暫定解釈）
);

CREATE TABLE schema_migrations (
  version INTEGER PRIMARY KEY,
  applied_at TEXT NOT NULL DEFAULT (datetime('now'))
);
```

```sql
CREATE INDEX idx_videos_channel_pub ON videos(channel_id, published_at DESC, video_id);
CREATE INDEX idx_videos_unread ON videos(is_read, published_at DESC, video_id) WHERE is_read = 0;
CREATE INDEX idx_videos_feed_pub ON videos(published_at DESC, video_id) WHERE ingested = 1;
CREATE INDEX idx_history_recent ON watch_history(last_watched_at DESC);
CREATE UNIQUE INDEX idx_queue_state_playlist
  ON queue_state(playlist_id) WHERE playlist_id IS NOT NULL;
CREATE INDEX idx_videos_meta_resolve
  ON videos (first_seen_at DESC, video_id)
  WHERE kind_state <> 1 OR (published_at IS NULL AND meta_checked = 0) OR description IS NULL;
CREATE INDEX idx_videos_broadcast_active
  ON videos (broadcast_state, broadcast_checked_at_ms, video_id)
  WHERE ingested = 1 AND broadcast_state IN ('live', 'upcoming');
CREATE INDEX idx_videos_feed_broadcast
  ON videos (broadcast_state, published_at DESC, video_id)
  WHERE ingested = 1 AND broadcast_state IN ('live', 'upcoming');
```

設計上の注意を二点置く。

- `videos` は購読フィード由来の「未読管理を持つ一覧」と、視聴やお気に入りで登場した動画の双方を載せる最小の台帳とする
  検索や関連の結果は揮発データとして DB に積まない。
  `ingested` は 0 がライブラリ由来のプレースホルダ（フィードには表示せず、初回の RSS 到達またはバックフィル投入で本文を補完する）、1 がフィード投入済みを表す。
  バックフィル投入（`feed_backfill`）は RSS とは別経路で、新規行を既読・投入済みで挿入し、プレースホルダは既読のまま `ingested=1` に確定する。投入済みの既存行は投稿日・既読を含めて書き換えない（FR-21、仕様決定 AN）。
  `kind` の shorts は RSS が種別を持たないため、新規投入時に `youtube.com/shorts/<id>` へのリダイレクト非追跡 HEAD で非同期判定して書き戻す（仕様決定 V）。
  判定の失敗・未確定はメタの遅延解決基盤が定期的に再試行し、投稿日時の欠落と放送系 kind（`live`/`upcoming`/`premiere`）も同じ経路で後から埋める（FR-53・FR-56・FR-57、仕様決定 CD・CG・CH、§4.18）。
  `kind_state` は kind の判定状態（0=未確定 / 1=確定 / 2=直近の試行が失敗）、`meta_checked` は投稿日時解決のための InnerTube メタ応答の試行済み印（§4.18）。
  `description` は遅延解決で InnerTube `player` 応答の `videoDetails.shortDescription` を保存する説明列（FR-85、仕様決定 DJ。NULL=未解決、''=解決済み・説明なし）。`video_desc` NG フィルタの評価材料で、一覧取得時には返却ペイロードへ入れずフィルタ適用だけに使う。
- 履歴の保持は直近 10000 件を上限とし、超過分は最古のものからアプリ起動時に剪定する（仕様決定 AV）。マイグレーション `v24` で既存 `watch_history` のチャンネル欠損行（`NULL` および空文字）を `videos` 一致分から `NULLIF` 正規化しつつ一括バックフィルし、あわせて `feed_list_filtered` の全 4 分岐 `(unread_only, channel_id.is_some())` で `SCAN v` 素走査と `USE TEMP B-TREE` を排除するため 3 本の索引（`idx_videos_unread`・`idx_videos_feed_pub`・`idx_videos_channel_pub`）を `(..., published_at DESC, video_id)` 構成へ再構成した（仕様決定 DY、回帰テスト DB-LD-35、DB-LD-36 で `ANALYZE` 前後の実行計画を確認）。`feed_list_filtered` の各分岐は `(false, false)` が `idx_videos_feed_pub`、`(true, false)` が `idx_videos_unread`、`(false, true)` が `FROM videos v CROSS JOIN channels c` で `idx_videos_channel_pub`、`(true, true)` のみが `FROM videos v CROSS JOIN channels c` と `+v.is_read = 0`（部分索引 `idx_videos_unread` 回避）により `idx_videos_channel_pub` を確定選択する
- `queue_items` / `queue_state` はキューの永続化（FR-30・FR-48、仕様決定 AY・BY）。`queue_items.position` の連番を主キーとすることで同一動画の重複を許容し、表示メタは項目行へ持たせて `videos` 台帳を汚染しない。`uid` は項目のユニーク ID（BG-10、仕様決定 BK）で、フロントが採番した連番をそのまま保存・復元する。`queue_items` は一時キュー専用で、プレイリストキューの項目列は `playlist_items` を正として複製しない。`queue_state` の `playlist_id` NULL 行（id=1）が一時キューの現在位置、非 NULL 行がプレイリストキューの現在位置を持ち、対象プレイリストの削除で CASCADE する（v17 で単一行制約を外した）
- `live_waits` はライブ配信の待機リスト（FR-44、仕様決定 BT、§4.16）。`video_id` を主キーにして同一動画の重複待機を抑止し、表示メタは項目行へ持たせて `videos` 台帳を汚染しない（queue_items と同じ方針）。`scheduled_start_ms` は InnerTube の放送予定時刻（epoch ms）で、ポーラーが InnerTube 側の予定変更を検知したとき追随更新する。`registered_ms` は予定時刻を持たない項目の自動解除期限の起点（暫定解釈）
- `video_bookmarks` は動画内ブックマーク（FR-49、仕様決定 BZ、§4.17）。自動採番の `id` を個別削除・ラベル編集の対象 ID とし、UNIQUE (video_id, position_sec) で同位置の重複保存を抑止する（暫定解釈）。表示用タイトルは行に持たず、一覧取得時に `videos` 台帳 → `watch_history` の順で解決する（`video_meta_lookup` と同じ規則）
- `watch_later` は「あとで見る」（FR-59、仕様決定 CJ）。`favorites` と同じく `video_id` 主キーと登録日時だけを持ち、表示メタは `videos` 台帳へ `watch_later_add` が登録して一覧取得時に JOIN で取る。同一動画の再登録は `INSERT OR IGNORE` で追加日時を変えない冪等とする
- `playlists` はマイグレーション `v26` で同期元リスト ID `source_list_id` と最終同期日時 `synced_at`（`+00:00` UTC）を追加した（FR-101、仕様決定 EG）。
  手動作成プレイリストは両列とも `NULL` のまま保ち、ダンプ型 `ExportPlaylist` は `#[serde(default, skip_serializing_if = "Option::is_none")]` により `EXPORT_FORMAT_VERSION = 1` の前方および後方互換を保ったまま `validate_dump` で形式を検証する

## 9. エラーハンドリングと変更耐性

### 9.1 エラー型の棲み分け（技術方針 L）

モジュールごとに thiserror の enum（`MpvError`、`YtError`、`FeedError`、`DbError`、`DiagError`、`InnerTubeError`、`SponsorError`、`IpcError`、`YtApiError`）を持ち、通常のコマンド失敗は `commands` 層で `UiError` へ変換して UI には `{ code, message }` に直列化して返す。
YouTube Data API v3 の失敗は用途に応じて扱いを分け、接続テストは失敗を含めて `YtApiTestOutcome` で返し、プレイリスト取得では対象不在と公式 API 障害またはクォータ超過を区別して後者をフォールバックへ回す。
ポーラー系の長命タスクは連続失敗回数を追跡し、失敗内容を整形したメッセージとして `feed://status` や `chat://status` の劣化通知に変換する。

### 9.2 YouTube 仕様変更への構造

- ストリーム解決と検索は `yt` モジュール内の関数群（`resolve`・`search` 等）の向こうに隔離し、yt-dlp 実装の破損は更新で追従する（トレイト抽象化は第 2 の実装やテスト差し替えが必要になった時点で導入する。現状は未導入）
- InnerTube の自前実装は `get_live_chat`、`get_live_chat_replay`、`next`、`player`（および視聴ページの初期データ抽出）に限定し、パーサーは保存した応答 JSON の golden fixture で回帰テストする（技術方針 O）
- 仕様変更時に UI 側が壊れないよう、`chat` / `related` / `feed` の各劣化状態は独立したステータスとして UI に出す

### 9.3 ログ

`tracing` + ローリングファイル出力を標準とし、リリースビルドは INFO、開発は DEBUG を既定にする。
レスポンス原文の保存はデバッグ用途に限定し、継続トークンなど再送可能な値はマスクしてから残す（golden fixture も同様に匿名化する）。

### 9.4 WebKitGTK のヒットずれとプレイヤーカードの常時マウント

GPU なし環境（ソフトウェアレンダリング）の webkit2gtk で、DOM 要素のリマウントをきっかけに入力ヒット領域が描画位置から数十〜160px ずれたまま残る事象が確認された。
ボタンの見えている位置をクリックしても無反応になり、ずれた先の空白領域のクリックが別のボタンに誤爆として届く。
ずれた「終了」領域への誤爆で mpv が終了したり、当時存在した `chat_start` のクラッシュに当たってアプリが abort したりする実害もあった。

リフローを促す系の応急措置（display の再設定、ノードの cloneNode 置換、`translateZ`/`will-change` の付与、zoom、visibility、resize イベント送出、`contain`、pointer-events のトグル）はいずれもヒットマップを再同期させられなかった。
回復は webview の再作成か `location.reload()` に限られ、ずれは長時間運転で蓄積する性質を持つ。
一方で、リマウントされない要素はこのずれの影響を受けないことが確認できたため、対策は「リマウントを起こさない構造」とした。

プレイヤーカードは `src/lib/PlayerCards.svelte` に切り出し、`src/routes/+layout.svelte` で常時マウントする。
トップページ以外では wrapper に CSS の `display:none` を当てて隠すだけで、DOM の取り外しは行わない。
これに伴い、ページの再マウントに乗っていた間接的な処理は明示化した。

- 再生終了後の resumeHint 更新は、`players.svelte.ts` の `playbackHooks` 集合に `+page` がマウント中だけ登録する
- お気に入りとプレイリストの一覧は `page.url.pathname` を見る `$effect` で `/` へ戻るたびに再取得する
  取得結果の採用は発行順の最新のみとし、お気に入りやプレイリストのローカル編集はコミット後に必ず再取得して DB の内容に収束させる

ヒットずれ自体がプラットフォーム側の問題なので、ほかのリマウント要素でも同じ事象は起こり得る。
FR-80（仕様決定 DE）では、残る発生源として挙げていたパネルの開閉と一覧の再描画にも常時マウント化を拡大した。

拡大後の対象と方式は次のとおり。

- プレイヤーカード内のチャット・概要欄・関連動画の 3 パネル、キューパネルの 3 面タブ、行アクションのプレイリスト追加メニュー、更新確認ダイアログ、設定未保存確認ダイアログ、ライブラリ画面の 6 タブは常時マウントし、開閉・切替はラッパまたは要素の `class:hidden` で行う
- 一覧の「読み込み中・空・一覧」の出し分けブロック、およびフィルタ行・「さらに読み込む」ボタン・再開ヒント・設定右サイドバーの変更差分リストと通知メッセージ・DB / yt-dlp 状態表示のように、UI 状態やデータ有無で出入りする要素も同じく `class:hidden` で出し分ける
- ブックマークのラベル編集やプレイリスト名のリネームのような編集モード、購読状態・既読・音声デバイス列挙の成否で入れ替わる要素も同様とする
- 出し分けに使う `hidden` クラスは `src/app.css` のグローバル `.hidden { display: none !important; }` で定義する。切替対象の scoped style（display:flex/grid など）より詳細度で負けないよう `!important` を付ける

常時マウント化で「開くとマウントされる」に乗っていた取得処理は、開閉遷移を見る `$effect` へ移した。
`src/lib/remount-logic.ts` の `panelFetchKey` が「可視なら取得キー、非可視なら null」を返し、呼び出し側は戻り値の前回比較で取得を駆動する（RM-NN 系テスト）。
概要欄パネルは動画 ID をキーに渡すため、開いたまま連続再生・ループで再生動画が切り替わっても従来どおり取り直される。
関連動画パネルとライブラリの統計タブは固定キーを渡し、「開くたびに 1 回だけ取り直す」挙動を維持する。
いずれも世代番号と破棄フラグで、閉じた後や連続した取り直しに届く古い応答の上書きを防ぐ。

一方、次は暫定解釈として常時マウント化の対象外とした。

- 要素を伴わないテキスト断片の条件分岐（件数や追記表示）
- 同一スロットの排他的な表現バリアント（削除済みチャット表示、概要欄セグメントの種別、サムネイル代替表示、タイトルのボタン/テキスト）。常時マウント化すると常に死んだ DOM が残り、ずれの影響範囲も項目内部に限られるため
- `<select>` 内の条件付き `<option>`（ポップアップ内の選択肢はヒット対象にならない）
- 実行時に切り替わらない静的な分岐（`livewait`・`onplay`・`actionsPlacement` などの prop 固定分岐、チャットポップアップ窓かのウィンドウ種別判定）
- フィード一覧のチャンネル別グループ化の切替（レイアウト構造そのものが変わり、両レイアウトを常時マウントすると行コンポーネントが二重に配置されるため）
- トースト通知のように生成・消滅そのものが動作である一時要素とその内部

開発・検証環境（Windows、Chromium 系 WebView2）ではこのヒットずれは発生しないため、拡大後の対象について「開閉や再描画でずれが出ない」という受け入れ条件の実機検証は未検証である。
WebKitGTK 環境で今後同じ症状が観測された場合も、同じ方針（リマウントを避ける常時マウント化）を当てる。

## 10. セキュリティと権限

- WebView は `csp` を既定 `default-src 'self'`、サムネイル表示のために `img-src 'self' https://i.ytimg.com https://*.ggpht.com` だけを許可する
- 外部リンクは WebView 内遷移ではなくシステムブラウザに開く
- アカウント連携を持たないため Google アカウントの認証情報（OAuth トークンやログイン Cookie）の保存は発生しない（仕様決定 H）
- 一方、利用者自身がローカル環境向けに任意設定する非アカウント保護 5 キー（`ytdlp.po_token`、`ytdlp.path`、`mpv.extra_args`、`setup.deps_shown`、`youtube.api_key`）は秘密保護の対象とする（FR-86、FR-94、FR-97、仕様決定 DK、DX、EC）
  - 保護 5 キーは `data_export` の出力から除外し、`data_import` 時もダンプ側の値を読み飛ばしてローカルの既存値を保持する（行不在の未設定時は注入しない）
  - 秘匿キー（`youtube.api_key`、`ytdlp.po_token`）は `settings://changed` 送出時に `value` を空文字 `""` へ伏せ、設定 UI の入力欄と変更差分表示でも伏せ字化する
  - 診断情報 zip 出力（`diag_export`、§4.21）では設定名断片（`api_key`、`apikey` 等）、HTTP ヘッダ（`X-Goog-Api-Key`、`X-Api-Key`）、JSON キーを `***` でマスクし、YouTube Data API v3 通信は `?key=` クエリを禁止して `HeaderValue::set_sensitive(true)` 付き `X-Goog-Api-Key` ヘッダ、カスタム `Debug`、`reqwest::Error::without_url()` によりログ漏洩を防ぐ
- アプリの自動更新は tauri-plugin-updater で `latest.json`（GitHub Releases の `releases/latest/download/latest.json`）を確認する。起動時の自動確認と設定画面の手動確認を併用し、検知時は確認ダイアログ→承認でダウンロード・インストール・再起動する（FR-15、仕様決定 AB）。対象は AppImage と NSIS。更新成果物は minisign で署名し、公開鍵を `tauri.conf.json` の `plugins.updater.pubkey`、秘密鍵を GitHub Secrets（`TAURI_SIGNING_PRIVATE_KEY`）に置く。確認・ダウンロードはネイティブ側で行うため WebView の CSP には影響しない
- クリップボードへの書き込みは tauri-plugin-clipboard-manager 経由に限定し、capabilities では `clipboard-manager:allow-write-text` のみを許可する。読み取り権限は付けない（FR-34、仕様決定 BC）
- ファイル選択は tauri-plugin-dialog 経由に限定し、capabilities では `dialog:allow-open`・`dialog:allow-save`・`dialog:allow-message`（確認ダイアログ）のみを許可する（FR-62・FR-66、仕様決定 CM・CQ）

## 11. リポジトリ構成

```text
yt-browser/
  AGENTS.md / README.md / LICENSE
  .agents/
    invariants.json   # invariant-gate 向けのカスタム不変条件定義
  docs/               # 要件定義・設計書・決定記録・実装計画・実装履歴・検証手順・利用手引
  src-tauri/
    Cargo.toml
    tauri.conf.json
    capabilities/     # ウィンドウごとの権限定義（default・chat-popup）
    src/
      main.rs
      lib.rs          # generate_handler! によるコマンドハンドラ登録の実体
      commands/
      mpv/            # プロセス管理・IPC・プロパティ監視・mpv 窓の前面化（foreground.rs）・再生開始失敗診断（error_diag.rs）
      yt/             # yt-dlp 呼び出し層（バックエンド差し替え面）
      innertube/      # ytcfg 取得・post_json
      ytapi/          # YouTube Data API v3 クライアント、2 系統サーキットブレーカー、videos.list と channels.list と playlists.list と playlistItems.list と search.list（SearchSession）の照会（§4.24、§4.25、§4.26、§4.27）
      chat/           # get_live_chat ポーラー・正規化・ポップアップ窓の位置保存と表示設定の解釈（popup.rs）
      feed/           # RSS ポーラー
      livewait/       # ライブ配信待機のポーラー（§4.16）
      metaresolve/    # メタの遅延解決ワーカー（§4.18）
      sponsor/        # SponsorBlock
      filter/         # NG エンジン（literal、regex、highlight、対象ルール判定 §4.27）
      db/             # rusqlite・マイグレーション
      model/
      deep_link.rs    # yt-browser:// スキーム受信・保留バッファ・take_open_urls
      deps.rs         # 依存コマンド（mpv・yt-dlp・deno）の検出と初回セットアップ判定（§5）
      diag.rs         # 診断情報の zip エクスポートと秘匿マスク（§4.21）
      native_host.rs  # Native Messaging のホストモード・ローカル IPC・ホスト定義の自己登録
      error.rs        # UiError { code, message } への直列化と各エラー型からの変換
      ui.rs           # ui.* 表示設定の解釈の正（FR-76・FR-77・FR-81、§3.3）
      util.rs
    mpv/wheel.lua     # include_str! でバイナリに埋め込む同梱スクリプト
    tests/fixtures/   # golden fixture
  src/                # Svelte 5 + TypeScript（SvelteKit の静的出力）
    routes/           # 各画面（トップ・feed・search・library・settings・chat ポップアップ専用画面）
    lib/              # 画面部品（PlayerCards・ChatPanel・ChatList・DescPanel・RelatedPanel・QueuePanel・QueueButtons・VideoActions・VideoActionsMenu・VideoContextMenu・VideoRow・SeekBar・LiveWaitButton・LibraryFavorites・LibraryHistory・LibraryPlaylists・LibrarySearch・LibraryStats・LibraryWatchLater・SettingsBlockedSection・SettingsCategoriesSection・SettingsChatPopupSection・SettingsDepsSection・SettingsDiagSection・SettingsFeedSection・SettingsFiltersSection・SettingsHdrSection・SettingsLiveWaitSection・SettingsNgUsersSection・SettingsNoticesSection・SettingsOpsSection・SettingsPipSection・SettingsPlayerSection・SettingsQualitySection・SettingsShortcutsSection・SettingsSponsorSection・SettingsUiSection・SettingsUpdateSection・SettingsWheelSection・SettingsWindowSection・DepsDiagList・SetupWizard の各 .svelte）・i18n 基盤（i18n.ts・辞書の i18n-ja.ts / i18n-en.ts・現行ロケールの i18n-locale.svelte.ts）・共有状態（players・chat・notices・queue・updater・ab・bookmark・livewait・library-page の各 .svelte.ts、library-page.test.ts）・共有関数（library.ts）・行アクション配線（video-actions.svelte.ts）・deep link の解析と振り分け（deeplink.svelte.ts）・キーボードショートカット配線（shortcuts.svelte.ts）・表示フォーマッタ（format.ts）・PiP の UI 側定数（pip.ts）・画面別の純粋ロジックと定数（chat-logic・chat-popup-logic・queue-logic・feed-page-logic・search-page-logic・feed-settings・quality・seek-logic・ab-logic・pip-tile-logic・focus-logic・livewait-logic・bookmark-logic・history-logic・library-search-logic・stats-logic・nguser-logic・remount-logic・settings-filter・settings-diff-logic・settings-save-logic・ui-logic・context-menu-logic・shortcuts-logic・notice-logic・diag-logic・playback-error-logic・copy-link-logic・desc-logic・eof-logic・file-drop-logic・subtitle-logic・monitors・settings-consts の各 .ts。対応する *.test.ts と単独テスト init-retry.test.ts / deeplink-logic.test.ts / queue-import-guard.test.ts を併置）・表示設定の適用（ui-prefs.ts）・ナビアイコン（icons/ の通常版と選択時ソリッド版 SVG）
  extension/          # MV3 拡張（Native Messaging で本体ホストへ URL を渡して yt-browser:// を開く。manifest.json + background.js + popup.html/popup.js + 再生位置取得の content.js + 共有の純粋ロジック shared.js と shared.test.js）
  scripts/            # 開発・CI・リリース補助（docs 整合チェック・変更ファイル判定・バージョン更新・latest.json 生成とリリース成果物検証・単体テスト）と CDP 検証基盤（FR-84。cdp_client/e2e_dev/e2e_smoke と README.md の手順書）
  package.json
```

列挙は主要なものに留め、設定ファイルや生成物は省略している。
