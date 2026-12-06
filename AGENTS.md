# AGENTS.md

このリポジトリで作業するエージェントと開発者への規約。

## コードとテストを実装の正とする

- アプリが何をするかの正はコードとテストとする。このリポジトリでは開発ルール、コーディング規約、恒久不変条件だけを管理する。
- 要件定義、決定記録、設計、実装計画、実装履歴、検証手順、リリース運用手順は別管理のプライベートドキュメントリポジトリで管理する。このリポジトリのファイル、コミット、PR 本文にはその場所や URL を書かない。
- 過去の設計文書や計画文書とコードが矛盾する場合は、どちらを正とするか確認を求める。

## 変更は PR 経由

- 変更はすべて PR で出し、既定ブランチへの直接 push はしない。
- ブランチ名は `<type>/<短いスラッグ>`（例: `feat/...`、`fix/...`、`refactor/...`、`chore/...`）を標準とする。

## 言語と文体

- コミットメッセージ、PR のタイトルと本文、docs、コードコメントは日本語で書く。
- コード中の識別子は英語とする。
- docs の日本語は `shared-skills:japanese-tech-writing` の規範に従う。

## 秘密情報

- 認証情報やトークンをコードや文書、コミット、ログに平文で書かない。
- 本プロジェクトはアカウント連携や OAuth 認証を持たない。
- ユーザーが任意設定する外部 API キー（`youtube.api_key` 等）はローカル保護設定キーに含めてエクスポート除外およびインポート時ローカル保持とし、URL クエリへ載せず機微ヘッダ（`X-Goog-Api-Key`）のみで送信し、イベント送出と診断出力で伏せ字化する。

## 実装上の恒久ルール

- 設定画面の保存ヘルパ（`saveToggleSetting`・`saveStringSetting`・`saveOptionalRangeSetting`・`saveSettingBatch` / `BatchEntry`）を呼び出すときは、DB 書込成功直後に発火する必須コールバック `onCommitted` 内で `savedSnapshot` を更新する。ヘルパの戻り値（保存待ち中の画面変更との競合判定）を待ってから `savedSnapshot` を更新してはならない。
- Rust コードベース（`crates/ytb-core/src/`・`crates/ytb-gpui/src/`・`src-tauri/src/`）のモジュール依存方向は「上位層（`lib`・`main`・`commands`・`error`・`adapters`）→ ドメイン層 → 下位共有層（`db`・`model`・`util`・`ports`）」の 3 層一方向とし、`crates/ytb-core` は Tauri や GPUI へ依存せず、下位共有層からドメイン層・上位層への逆参照、ドメイン層から上位層への逆参照、および 2 ノード以上の循環依存を禁止する（`scripts/check_consistency.py` の check 19 で機械検証する）。この循環禁止は `mpv/player.rs` と `mpv/player_events.rs` のような同一ドメイン内部の兄弟サブモジュールにも及ぶ。ただし親 `mod.rs` の再エクスポートと子ファイルから親の型・定数・関数を参照する関係はモジュール階層として許容する。ドメイン層間の非循環な一方向参照は許容し、循環が生じる連携は直接参照せずコールバックやトレイトのフック面を定義して `lib.rs` または `commands` から注入する。
- `src/lib/library-page.svelte.ts` 周辺でプレイリストの非同期操作（同期、追加読み込み、削除、Undo 復元、並べ替え、作成、削除）を追加または変更するときは、単発の boolean ではなく相互排他（状態ロジックと UI `disabled` の双方）、エンティティ更新世代（`playlistMutSeq`）とスナップショット世代（`listsSnapshotSeq`）、直列化再取得（`refreshPlaylists`）、およびページングカーソル（`plTailPos`、`plHasMore`、`plTailDirty`）のダーティ管理と初期化を維持する。
- Rust 側で DB ロック外（`.await` や遅延 Undo スナップショット）をまたいで整数行 ID 基準の DB 書き込みを行うときは、ロック解放前に `Db::import_epoch` を取得し、最終書き込みトランザクション内で一致を再検証して不一致時は `DbError::StaleSync` 等で中断する。
- GPUI 版（`crates/ytb-gpui/src/`）で動画サムネイルやチャンネルアイコン等の外部画像を取得するときは、`ImageCache` の HTTP クライアントに `HttpClients::no_redirect` を用いてリダイレクトを抑止し、動画サムネイル解決時の `ytb_core::model::is_video_id` 検証と、`ImageCache::fetch_or_get_validated(..., is_allowed_thumbnail_url)`（`https` のみ、認証情報およびポート指定なし、`ytimg.com` / `*.ytimg.com` / `ggpht.com` / `*.ggpht.com` 許可）による送信前および応答 URL の二重検証を維持する（非検証の `ImageCache::fetch_or_get` を本番の画像取得経路から直接呼ばない）。また、非同期画像取得は状態ガードなしで毎フレーム再実行され得る形での `Render::render` 描画経路内起動を禁止し、一覧取得完了時、タブ復帰時、失敗フォールバック時、および仮想リストの可視バケット変化時（`last_prefetched_bucket != Some(bucket)` 等を先に状態記録して `window.defer` で予約する先読み）などイベント駆動で起動する（描画内の読み取り専用キャッシュ参照 `ImageCache::get` / `ThumbnailTracker::resolve` は許容）。
- `ShellView` ルート要素に `window.blur()` と共有オーバーレイ閉鎖（`close_video_context_menu`・`close_feed_dropdown` 等）を置く構成を維持する限り、フォーカスを保持するすべての GPUI コンポーネント（`TextInput`、`SeekBar`、`modal_overlay` 等）、オーバーレイ／ドロップダウン本体、および右クリックメニュー行の外に置かれる独立ドロップダウン／ポップオーバートリガー（`feed_dropdown_trigger` 等）は左および右双方の `on_mouse_down` で `cx.stop_propagation()` を行う（親行の右クリックメニューへ委譲する行内トリガー `video_actions` の `plus_btn` 等の左のみ停止、および右クリック専用トリガー行 `video_row` の右のみ停止は除外）。外部の入力欄（メニュー自身の内部 `context_menu.input` を除く）やシークバーがフォーカスを得た際は共有 `VideoContextMenu` および該当画面で表示され得るルート直下の共有ドロップダウン／ポップオーバー（`close_feed_dropdown` 等）を閉鎖する。共有オーバーレイを新規に開く／トグルするときは、既存オーバーレイや競合ドロップダウンの開閉状態をクリア（`close_video_context_menu`・`feed.close_dropdown` 等）するより先に、非表示になった入力欄の残存 `FocusHandle` を含む全 `TextInput` 対象の `blur_any_focused_text_input`（`has_any_focused_text_input_handle`）で `window.blur()` を呼ぶ（ショートカット抑止専用の `is_any_text_input_focused` / `has_visible_focused_text_input` とは責務を分離し、非表示入力の残存フォーカスでショートカットを恒久抑止しない）。その際、`ShellView::text_input_focus_states`（および `is_save_playlist_input_visible`・`is_bookmark_label_input_visible` 等）の各 `visible` 条件は実描画のマウント条件（タブ一致、パネル開閉、`panel_side_tab`、展開／編集フラグ、選択中キュー非空・編集中 ID 現存等の対象実在条件）と完全一致させ、新規 `TextInput` を追加する際も実マウント条件と一致する `visible` 条件で `ShellView::text_input_focus_states`（またはそこから呼び出される画面の `is_any_text_input_focused` ヘルパ）へ登録し、非 `Window` 経路の状態更新・非同期完了（`apply_queue_effects`・`refresh_bookmarks`・`remove_bookmark` 等）で条件付き `TextInput` の対象要素が消滅した際は対応する展開・編集フラグと入力（`set_text("", cx)`）もリセットする（対象要素を持たない常時マウント入力 `play_input`・`feed` 入力・`search` 入力等がタブ／パネル条件のみを持つ場合、単一画面ファイルのみの差分で既に配線済みの画面ヘルパへ追加する場合、GPUI `Context` / `App` を受け取らない純粋可視判定ヘルパ関数や純粋状態遷移メソッド本体（`QueueStore` の更新メソッド等）、および対象消滅を伴わない通常の閉鎖・キャンセル・保存完了経路（ボタン操作による `save_playlist_open = false`、`TextInputEvent::Cancel`、`ShortcutAction::QueueToggle`、ラベル保存完了等）は対象外）。内部 `TextInput` を持つオーバーレイ（`VideoContextMenu` 等）を `Escape` や `Cancel` で閉じるときはその内部 `TextInput` がフォーカス中であれば `window.blur()` を呼ぶ（内部入力を持たないドロップダウンの閉鎖や外部入力欄自身の `Cancel` では不要）。また、`TextInput` をフォーカス解除し得るすべての `window.blur()` / `win.blur()` 経路（`blur_any_focused_text_input`、ルート `on_mouse_down`、`on_select_playlist`、および新規の入力解除経路）では、`clear_marked_text(cx)`（全入力対象時は各画面所有の `feed.clear_marked_text`・`search.clear_marked_text` 等を含む `clear_all_text_input_marked_text(cx)`）または `set_text("", cx)`（`close_video_context_menu(cx)` 経由を含む）により孤立した MS-IME `marked_range` を同時解除し、新規 `TextInput` 追加時も `clear_all_text_input_marked_text`（または `ShellView::clear_all_text_input_marked_text` から呼び出される画面の `clear_marked_text` ヘルパ。単一画面ファイルのみの差分で既に配線済みの画面ヘルパへ追加する場合を含む）へ登録する（`window.blur()` 直後に `set_text("", cx)` を直接または `close_video_context_menu(cx)` 経由で呼ぶ `TextInputEvent::Cancel`・`Escape` 閉鎖経路、`TextInput` を含まないモーダル／セットアップ閉鎖の `window.blur()`（`dismiss_setup_wizard` 等）、および入力済み文字列を保持したまま `marked_range` のみ解除する `clear_marked_text` / `clear_all_text_input_marked_text` は許容）。あわせて `Escape` によるオーバーレイ閉鎖時はモーダルやセットアップ表示中（`setup_open` 等）およびオーバーレイ閉鎖と競合し得る対象画面・メニュー内の `TextInput` の `has_marked_text()`（MS-IME 未確定変換中）を必ず確認する。さらに、内部 `TextInput` を所有する共有オーバーレイ（`VideoContextMenu` 等）の閉鎖・トグル閉鎖・新規オープンおよび対象差し替え経路では、開閉ヘルパ（`close_video_context_menu`・`open_video_context_menu`・`toggle_video_context_menu_from_button` 等。`if is_open()` ガード内実行を含む）または `set_text("", cx)` 経由で内部 `TextInput` の入力文字列と `marked_range`（MS-IME 未確定状態）を必ず初期化し、UI 層から状態構造体の `close()`・`open_at()`・`toggle_from_button()` のみを直接呼んで内部入力を残留させない（GPUI `Context` / `App` を受け取らない純粋状態構造体の状態遷移メソッド本体、および内部入力を持たないドロップダウンは対象外）。また、非同期完了またはルート `on_mouse_down` 閉鎖を伴わない同期イベント・状態遷移（`player://ended`・`player://closed`・`RecvError::Lagged` 等。通常ボタン左クリック等のルート `on_mouse_down` 閉鎖済み経路は除外）で一覧置換または対象要素除外が行われたときは、当該操作で実際に画面から置換・除外される範囲に対応する共有オーバーレイおよび対象紐付きドロップダウン（画面全体置換なら該当 `source`、全画面横断除外なら該当 `channel_id` 等の対象識別子、特定画面内の部分除外なら該当 `source` かつ該当対象識別子、`FeedDropdownKind::ChannelCategory(channel_id)` 等）に限り閉鎖ヘルパ経由で閉じ、末尾追記型（`apply_load_more`）、同一条件のバックグラウンド再読込（`apply_reload` の `same_filter == true` 等）で対象 `video_id` が更新後一覧に存続している場合、他画面起票・非一致対象のオーバーレイ、および失敗・stale 分岐は維持する。
